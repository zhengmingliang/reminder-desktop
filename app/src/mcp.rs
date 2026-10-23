//! `reminder --mcp`：用标准输入输出提供一个只含 `popup` 工具的 MCP 服务。
//!
//! stdout 只写协议帧。弹窗在别的进程里显示，这次调用回包后就结束，不等用户关窗口。

use std::io::{self, Read, Write};

use reminder_core::mcp::{Parser, Step};

use crate::popup_cmd;

/// 跑到标准输入关掉为止。协议错误返回给 `main`，由它写到 stderr。
pub fn serve(args: &[String]) -> Result<(), String> {
    for arg in args {
        if arg != "--mcp" {
            return Err(format!(
                "--mcp 不接受其它参数（收到 {arg}）。用法：reminder --mcp"
            ));
        }
    }
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stdout = io::stdout();
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut parser = Parser::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = reader
            .read(&mut chunk)
            .map_err(|error| format!("读取 MCP 输入失败：{error}"))?;
        if read == 0 {
            if parser.is_idle() {
                return Ok(());
            }
            return Err("MCP 输入在一条消息中间断开了".into());
        }
        let steps = parser
            .push(&chunk[..read])
            .map_err(|error| format!("MCP 消息无法解析：{error}"))?;
        for step in steps {
            dispatch(&mut writer, step)?;
        }
    }
}

fn dispatch(writer: &mut impl Write, step: Step) -> Result<(), String> {
    match step {
        Step::Quiet => Ok(()),
        Step::Send(bytes) => write_frame(writer, &bytes),
        Step::Popup {
            id_json,
            title,
            body,
        } => {
            let (text, is_error) = match popup_cmd::launch(&title, &body) {
                Ok(message) => (message, false),
                Err(error) => (error, true),
            };
            if id_json.is_empty() {
                return Ok(());
            }
            write_frame(
                writer,
                &reminder_core::mcp::tool_reply(&id_json, &text, is_error),
            )
        }
    }
}

fn write_frame(writer: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    writer
        .write_all(bytes)
        .and_then(|_| writer.flush())
        .map_err(|error| format!("写出 MCP 应答失败：{error}"))
}
