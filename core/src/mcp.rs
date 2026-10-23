//! MCP（Model Context Protocol）的 stdio 子集：只做「列工具」和「调用立即弹窗」。
//!
//! 传输用 LSP 风格的 `Content-Length` 帧，也接受一行一个 JSON，方便手测。
//! 这一层不弹窗，只把 `tools/call popup` 翻译成结构化的一步，由界面进程去执行。

use serde_json::{json, Value};

use crate::instant::check_text;
use crate::VERSION;

const MAX_FRAME: usize = 1024 * 1024;
const DEFAULT_PROTOCOL: &str = "2024-11-05";

/// 解析出的一步。`Send` 的字节已经是完整的一帧，调用方原样写到 stdout 并 flush。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// 通知，或者不需要应答的消息。
    Quiet,
    /// 直接回给客户端的一帧。
    Send(Vec<u8>),
    /// 客户端要弹窗。`id_json` 为空表示这是一条通知，弹完不必再回包。
    Popup {
        id_json: String,
        title: String,
        body: String,
    },
}

/// 把尚未拼完的输入攒起来。一次 `push` 可能吐出零条或多条消息。
#[derive(Debug, Default)]
pub struct Parser {
    buf: Vec<u8>,
}

impl Parser {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// 缓冲区里只剩空白时，对端关掉输入可以正常结束，不算半条消息。
    pub fn is_idle(&self) -> bool {
        self.buf.iter().all(|byte| byte.is_ascii_whitespace())
    }

    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Step>, String> {
        self.buf.extend_from_slice(data);
        let mut steps = Vec::new();
        while let Some(step) = self.next_step()? {
            steps.push(step);
        }
        Ok(steps)
    }

    fn next_step(&mut self) -> Result<Option<Step>, String> {
        self.skip_ws();
        if self.buf.is_empty() {
            return Ok(None);
        }
        if self.buf[0] == b'{' {
            return self.next_bare_json();
        }
        if self.buf[0].is_ascii_alphabetic() {
            return self.next_framed();
        }
        Err("无法识别的 MCP 消息：既不是 JSON 也不是 Content-Length 帧".into())
    }

    fn skip_ws(&mut self) {
        let skip = self
            .buf
            .iter()
            .position(|byte| !byte.is_ascii_whitespace())
            .unwrap_or(self.buf.len());
        if skip > 0 {
            self.buf.drain(..skip);
        }
    }

    fn next_bare_json(&mut self) -> Result<Option<Step>, String> {
        // 1.0.154 的 Deserializer 没有 byte_offset，流迭代器有，用来切掉已读完的一条。
        let mut stream = serde_json::Deserializer::from_slice(&self.buf).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let consumed = stream.byte_offset();
                self.buf.drain(..consumed);
                Ok(Some(dispatch(&value)))
            }
            Some(Err(error)) if error.is_eof() => Ok(None),
            Some(Err(error)) => Err(format!("JSON 无法解析：{error}")),
            None => Ok(None),
        }
    }

    fn next_framed(&mut self) -> Result<Option<Step>, String> {
        let Some(header_end) = header_end(&self.buf) else {
            if self.buf.len() > 64 * 1024 {
                return Err("MCP 头过长".into());
            }
            return Ok(None);
        };
        let length = content_length(&self.buf[..header_end])?;
        if self.buf.len() < header_end + length {
            return Ok(None);
        }
        let body = self.buf[header_end..header_end + length].to_vec();
        self.buf.drain(..header_end + length);
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => Ok(Some(dispatch(&value))),
            Err(error) => Ok(Some(Step::Send(frame_json(&json_rpc_error(
                Value::Null,
                -32700,
                &format!("JSON 无法解析：{error}"),
            ))))),
        }
    }
}

fn header_end(buf: &[u8]) -> Option<usize> {
    let crlf = buf
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4);
    let lf = buf
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|index| index + 2);
    match (crlf, lf) {
        (Some(crlf), Some(lf)) => Some(crlf.min(lf)),
        (Some(end), None) | (None, Some(end)) => Some(end),
        (None, None) => None,
    }
}

fn content_length(header: &[u8]) -> Result<usize, String> {
    let text = String::from_utf8_lossy(header);
    for line in text.split(['\n', '\r']).filter(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("Content-Length") {
            let length: usize = value
                .trim()
                .parse()
                .map_err(|_| format!("Content-Length 不是整数：{}", value.trim()))?;
            if length > MAX_FRAME {
                return Err(format!("MCP 消息超过 {MAX_FRAME} 字节"));
            }
            return Ok(length);
        }
    }
    Err("MCP 帧缺少 Content-Length".into())
}

/// 把一条 JSON-RPC 消息变成客户端该做的一步。
pub fn dispatch(message: &Value) -> Step {
    if !message.is_object() {
        return Step::Send(frame_json(&json_rpc_error(
            Value::Null,
            -32600,
            "请求必须是 JSON 对象",
        )));
    }
    let method = message.get("method").and_then(Value::as_str);
    let Some(method) = method else {
        // 客户端发来的应答（带 result / error）我们不回。
        return Step::Quiet;
    };
    let id = message.get("id").cloned();
    if id.is_none() {
        return dispatch_notification(method, message.get("params").unwrap_or(&Value::Null));
    }
    let id = id.unwrap_or(Value::Null);
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => Step::Send(frame_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": initialize_result(params.get("protocolVersion").and_then(Value::as_str).unwrap_or("")),
        }))),
        "ping" => Step::Send(frame_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {},
        }))),
        "tools/list" => Step::Send(frame_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": [popup_tool()] },
        }))),
        "tools/call" => dispatch_call(id, &params),
        other => Step::Send(frame_json(&json_rpc_error(
            id,
            -32601,
            &format!("不支持的方法：{other}"),
        ))),
    }
}

fn dispatch_notification(method: &str, params: &Value) -> Step {
    // 没有 id 的 tools/call 仍要弹，只是不再回包。其它通知忽略。
    if method == "tools/call" {
        return match popup_from_params(params) {
            Ok((title, body)) => Step::Popup {
                id_json: String::new(),
                title,
                body,
            },
            Err(_) => Step::Quiet,
        };
    }
    Step::Quiet
}

fn dispatch_call(id: Value, params: &Value) -> Step {
    let id_json = serde_json::to_string(&id).unwrap_or_else(|_| "null".to_string());
    let name = params.get("name").and_then(Value::as_str);
    let Some(name) = name else {
        return Step::Send(frame_json(&json_rpc_error(
            id,
            -32602,
            "tools/call 缺少 name",
        )));
    };
    if name != "popup" {
        return Step::Send(tool_reply(&id_json, &format!("没有这个工具：{name}"), true));
    }
    match popup_from_params(params) {
        Ok((title, body)) => Step::Popup {
            id_json,
            title,
            body,
        },
        Err(message) => Step::Send(tool_reply(&id_json, &message, true)),
    }
}

fn popup_from_params(params: &Value) -> Result<(String, String), String> {
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !arguments.is_object() && !arguments.is_null() {
        return Err("arguments 必须是对象".into());
    }
    let title = match arguments.get("title") {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(_) => return Err("title 必须是字符串".into()),
        None => return Err("请给出提醒标题".into()),
    };
    let body = match arguments.get("body") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(_) => return Err("body 必须是字符串".into()),
    };
    check_text(&title, &body)?;
    Ok((title, body))
}

fn initialize_result(client_protocol: &str) -> Value {
    json!({
        "protocolVersion": negotiate_protocol(client_protocol),
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "reminder-desktop", "version": VERSION },
    })
}

/// 客户端报了 `YYYY-MM-DD` 形式的协议版本就原样答应，避免新客户端因为版本号对不上而断开。
fn negotiate_protocol(client_protocol: &str) -> String {
    let bytes = client_protocol.as_bytes();
    if bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        client_protocol.to_string()
    } else {
        DEFAULT_PROTOCOL.to_string()
    }
}

fn popup_tool() -> Value {
    json!({
        "name": "popup",
        "description": "立即弹出一条桌面提醒。窗口与应用内到期提醒相同，调用后马上返回，不等待用户关闭。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "提醒标题" },
                "body": { "type": "string", "description": "提醒正文，可省略" }
            },
            "required": ["title"]
        }
    })
}

/// 工具调用的应答。`is_error` 为真时客户端能看见失败原因，但连接本身不断。
pub fn tool_reply(id_json: &str, text: &str, is_error: bool) -> Vec<u8> {
    let id: Value = serde_json::from_str(id_json).unwrap_or(Value::Null);
    frame_json(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": is_error,
        }
    }))
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

fn frame_json(value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    frame(&body)
}

/// `Content-Length` 帧。长度按字节计，头和正文之间是空行。
pub fn frame(body: &[u8]) -> Vec<u8> {
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut bytes = header.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_frame(bytes: &[u8]) -> Value {
        let text = std::str::from_utf8(bytes).unwrap();
        let body = text.split("\r\n\r\n").nth(1).expect("帧里应有空行");
        let header = text.split("\r\n\r\n").next().unwrap();
        let length: usize = header
            .trim_start_matches("Content-Length:")
            .trim()
            .parse()
            .unwrap();
        assert_eq!(body.len(), length);
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn content_length_and_bare_json_both_parse_when_split() {
        let raw = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping"
        }))
        .unwrap();
        let framed = frame(&raw);
        let mut parser = Parser::new();
        assert!(parser.push(&framed[..6]).unwrap().is_empty());
        let steps = parser.push(&framed[6..]).unwrap();
        match &steps[..] {
            [Step::Send(bytes)] => {
                let value = decode_frame(bytes);
                assert!(value.get("result").is_some());
                assert_eq!(value["id"], 1);
            }
            other => panic!("意外的一步：{other:?}"),
        }

        let mut parser = Parser::new();
        let steps = parser
            .push(br#"{"jsonrpc":"2.0","id":2,"method":"ping"}{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .unwrap();
        assert!(matches!(steps[0], Step::Send(_)));
        assert_eq!(steps[1], Step::Quiet);
        assert!(parser.is_idle());
    }

    #[test]
    fn initialize_echoes_protocol_and_lists_popup_tool() {
        let init = json!({
            "jsonrpc": "2.0",
            "id": "a",
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } }
        });
        match dispatch(&init) {
            Step::Send(bytes) => {
                let value = decode_frame(&bytes);
                assert_eq!(value["result"]["protocolVersion"], "2025-03-26");
                assert_eq!(value["result"]["serverInfo"]["name"], "reminder-desktop");
            }
            other => panic!("意外：{other:?}"),
        }
        match dispatch(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"})) {
            Step::Send(bytes) => {
                let value = decode_frame(&bytes);
                assert_eq!(value["result"]["tools"][0]["name"], "popup");
            }
            other => panic!("意外：{other:?}"),
        }
    }

    #[test]
    fn tools_call_becomes_popup_and_rejects_a_missing_title() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "popup", "arguments": { "title": "构建完成", "body": "通过了" } }
        });
        match dispatch(&call) {
            Step::Popup {
                id_json,
                title,
                body,
            } => {
                assert_eq!(id_json, "7");
                assert_eq!(title, "构建完成");
                assert_eq!(body, "通过了");
            }
            other => panic!("意外：{other:?}"),
        }
        match dispatch(&json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "popup", "arguments": {} }
        })) {
            Step::Send(bytes) => {
                let value = decode_frame(&bytes);
                assert_eq!(value["result"]["isError"], true);
                assert!(value["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("标题"));
            }
            other => panic!("意外：{other:?}"),
        }
    }

    #[test]
    fn unknown_method_is_an_error_and_notifications_stay_quiet() {
        match dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"nope"})) {
            Step::Send(bytes) => {
                let value = decode_frame(&bytes);
                assert_eq!(value["error"]["code"], -32601);
            }
            other => panic!("意外：{other:?}"),
        }
        assert_eq!(
            dispatch(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
            Step::Quiet
        );
    }

    #[test]
    fn tool_reply_roundtrips_the_id() {
        let bytes = tool_reply("\"abc\"", "已弹出提醒：甲", false);
        let value = decode_frame(&bytes);
        assert_eq!(value["id"], "abc");
        assert_eq!(value["result"]["isError"], false);
        assert_eq!(value["result"]["content"][0]["text"], "已弹出提醒：甲");
    }
}
