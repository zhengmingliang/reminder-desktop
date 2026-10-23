//! 立即弹窗的进程级自测。
//!
//! 不打开窗口的部分（原有子命令、干跑、MCP 帧）在任何环境都跑。
//! 真的弹出窗口需要显示器：Linux 上看 `DISPLAY` / `WAYLAND_DISPLAY`，
//! 其它系统要用 `REMINDER_POPUP_GUI_TEST=1` 打开，避免 CI 在没有桌面时卡死。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_reminder-desktop");

fn temp_xdg(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rd-popup-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn gui_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::var("REMINDER_POPUP_GUI_TEST").ok().as_deref() == Some("1")
    }
}

struct KillOnDrop(Option<u32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status();
        }
    }
}

fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if ready() {
            return true;
        }
        thread::sleep(Duration::from_millis(40));
    }
    false
}

fn process_gone(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        !Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

#[test]
fn existing_commands_keep_their_output() {
    let xdg = temp_xdg("add");
    let home = xdg.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let added = Command::new(BIN)
        .args(["add", "喝水", "--in", "5m", "--body", "起来走走"])
        .env("XDG_DATA_HOME", &xdg)
        .env("HOME", &home)
        .output()
        .expect("add 应能启动");
    let stdout = String::from_utf8_lossy(&added.stdout);
    assert!(
        added.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert!(stdout.contains("已添加提醒：喝水"), "{stdout}");
    assert!(!stdout.contains("已弹出提醒"));

    let rejected = Command::new(BIN)
        .args(["add", "喝水", "--in", "5m", "--popup"])
        .env("XDG_DATA_HOME", &xdg)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let err = String::from_utf8_lossy(&rejected.stderr);
    assert!(err.contains("未知选项：--popup"), "{err}");

    let listed = Command::new(BIN)
        .args(["list"])
        .env("XDG_DATA_HOME", &xdg)
        .env("HOME", &home)
        .output()
        .unwrap();
    let list_out = String::from_utf8_lossy(&listed.stdout);
    assert!(listed.status.success(), "{list_out}");
    assert!(list_out.contains("喝水"), "{list_out}");

    let check = Command::new(BIN)
        .arg("--check")
        .env("XDG_DATA_HOME", &xdg)
        .output()
        .unwrap();
    assert!(check.status.success());
    assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "ok");
    let _ = std::fs::remove_dir_all(&xdg);
}

#[test]
fn dry_run_prints_without_a_window() {
    let xdg = temp_xdg("dry");
    let ready = xdg.join("ready");
    let started = Instant::now();
    let output = Command::new(BIN)
        .args(["--popup", "--title", "干跑标题", "--body", "干跑正文"])
        .env("XDG_DATA_HOME", &xdg)
        .env("REMINDER_POPUP_DRY_RUN", "1")
        .env("REMINDER_POPUP_READY_FILE", &ready)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("已弹出提醒：干跑标题"), "{stdout}");
    assert!(!ready.exists(), "干跑不应创建窗口");
    let _ = std::fs::remove_dir_all(&xdg);
}

#[test]
fn popup_returns_immediately_and_process_exits() {
    if !gui_available() {
        eprintln!("没有显示器，跳过真弹窗检查");
        return;
    }
    let xdg = temp_xdg("gui");
    for round in 0..3 {
        let ready = xdg.join(format!("ready-{round}"));
        let done = xdg.join(format!("done-{round}"));
        let title = format!("自测标题{round}");
        let started = Instant::now();
        let output = Command::new(BIN)
            .args([
                "--popup",
                "--title",
                &title,
                "--body",
                "自测正文，应完整出现在弹窗里",
            ])
            .env("XDG_DATA_HOME", &xdg)
            .env("REMINDER_POPUP_AUTOCLOSE_MS", "1200")
            .env("REMINDER_POPUP_READY_FILE", &ready)
            .env("REMINDER_POPUP_DONE_FILE", &done)
            .output()
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "第 {round} 次命令被弹窗堵住了，用了 {:?}",
            started.elapsed()
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&format!("已弹出提醒：{title}")), "{stdout}");

        assert!(
            wait_until(Duration::from_secs(8), || ready.is_file()),
            "第 {round} 次弹窗没有显示：{}",
            std::fs::read_to_string(&done).unwrap_or_default()
        );
        let pid: u32 = std::fs::read_to_string(&ready)
            .unwrap()
            .trim()
            .parse()
            .expect("ready 文件应是进程号");
        let _guard = KillOnDrop(Some(pid));
        // 窗口标题画在客户区内，X11 的 WM_NAME 仍是程序名，和现有提醒弹窗一样。
        // 用 _NET_WM_PID 确认这次进程真的映射出了窗口。
        assert!(
            window_belongs_to(pid),
            "进程 {pid} 没有映射出提醒窗口（标题：{title}）"
        );
        assert!(
            wait_until(Duration::from_secs(12), || done.is_file()),
            "第 {round} 次弹窗没有退出"
        );
        let done_text = std::fs::read_to_string(&done).unwrap();
        assert_eq!(done_text, "ok", "{done_text}");
        assert!(
            wait_until(Duration::from_secs(3), || process_gone(pid)),
            "弹窗进程 {pid} 退出后仍留在进程表里"
        );
        // 进程已经没了，别在 Drop 里误杀一个被系统复用的 pid。
        std::mem::forget(_guard);
    }
    let request = xdg.join("reminder-desktop").join("popup.request");
    assert!(!request.exists(), "独立弹窗不应留下请求文件");
    let _ = std::fs::remove_dir_all(&xdg);
}

/// 这个进程有没有一个已经映射出来的 `reminder-desktop` 窗口。
///
/// 没有 `xwininfo` / `xprop` 时退回 ready 文件（`show` 成功之后才写）作为证明。
fn window_belongs_to(pid: u32) -> bool {
    wait_until(Duration::from_secs(3), || window_pid_mapped(pid))
}

fn window_pid_mapped(pid: u32) -> bool {
    let Ok(tree) = Command::new("xwininfo").args(["-root", "-tree"]).output() else {
        return true;
    };
    if !tree.status.success() {
        return true;
    }
    let text = String::from_utf8_lossy(&tree.stdout);
    let mut candidates = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.contains("(\"reminder-desktop\"") {
            continue;
        }
        if let Some(id) = line.split_whitespace().next() {
            if id.starts_with("0x") {
                candidates.push(id.to_string());
            }
        }
    }
    if candidates.is_empty() {
        return false;
    }
    let mut queried = false;
    let needle = pid.to_string();
    for id in candidates {
        let Ok(prop) = Command::new("xprop")
            .args(["-id", &id, "_NET_WM_PID"])
            .output()
        else {
            return true;
        };
        queried = true;
        let body = String::from_utf8_lossy(&prop.stdout);
        if body.split('=').nth(1).is_some_and(|rest| {
            rest.split_whitespace()
                .next()
                .is_some_and(|value| value == needle)
        }) {
            return true;
        }
    }
    !queried
}

#[test]
fn mcp_lists_the_tool_and_returns_before_the_window_closes() {
    let xdg = temp_xdg("mcp");
    let mut client = Mcp::start(&xdg, &[("REMINDER_POPUP_DRY_RUN", "1")]);
    let init = client.request(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
    );
    assert!(init.contains("2025-03-26"), "{init}");
    client.notify(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let tools = client.request(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    assert!(tools.contains("\"popup\""), "{tools}");
    let missing = client.request(
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"popup","arguments":{}}}"#,
    );
    assert!(missing.contains("true"), "{missing}");
    assert!(missing.contains("标题"), "{missing}");

    let rss_before = rss_kb(client.pid());
    for index in 0..20 {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":{index},"method":"tools/call","params":{{"name":"popup","arguments":{{"title":"干跑{index}","body":"正文"}}}}}}"#
        );
        let reply = client.request(&body);
        assert!(reply.contains("已弹出提醒"), "{reply}");
        assert!(reply.contains("false"), "{reply}");
    }
    let rss_after = rss_kb(client.pid());
    if let (Some(before), Some(after)) = (rss_before, rss_after) {
        let growth = after.saturating_sub(before);
        assert!(
            growth < 8 * 1024,
            "连续调用后常驻进程 RSS 涨了 {growth} KB，疑似泄漏"
        );
    }
    let pong = client.request(r#"{"jsonrpc":"2.0","id":"ping","method":"ping"}"#);
    assert!(pong.contains("ping"), "{pong}");
    client.stop();

    if !gui_available() {
        eprintln!("没有显示器，跳过 MCP 真弹窗检查");
        let _ = std::fs::remove_dir_all(&xdg);
        return;
    }

    let ready = xdg.join("mcp-ready");
    let done = xdg.join("mcp-done");
    let mut client = Mcp::start(
        &xdg,
        &[
            ("REMINDER_POPUP_AUTOCLOSE_MS", "2500"),
            ("REMINDER_POPUP_READY_FILE", ready.to_str().unwrap()),
            ("REMINDER_POPUP_DONE_FILE", done.to_str().unwrap()),
        ],
    );
    let _ = client.request(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{}}}"#,
    );
    client.notify(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let started = Instant::now();
    let reply = client.request(
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"popup","arguments":{"title":"外部任务完成","body":"关键事件"}}}"#,
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "MCP 工具调用等了弹窗 {:?} 才返回",
        started.elapsed()
    );
    assert!(reply.contains("已弹出提醒：外部任务完成"), "{reply}");
    assert!(reply.contains("false"), "{reply}");
    assert!(
        !done.is_file() || started.elapsed() < Duration::from_millis(1500),
        "回包不该拖到窗口关闭之后"
    );
    assert!(
        wait_until(Duration::from_secs(10), || ready.is_file()),
        "MCP 没有把弹窗拉起来"
    );
    let pid: u32 = std::fs::read_to_string(&ready)
        .unwrap()
        .trim()
        .parse()
        .expect("ready 文件应是进程号");
    let guard = KillOnDrop(Some(pid));
    assert!(
        window_belongs_to(pid),
        "MCP 拉起的进程 {pid} 没有映射出窗口"
    );
    assert!(wait_until(Duration::from_secs(12), || done.is_file()));
    assert_eq!(std::fs::read_to_string(&done).unwrap(), "ok");
    assert!(
        wait_until(Duration::from_secs(3), || process_gone(pid)),
        "MCP 弹窗进程 {pid} 退出后仍留在进程表里"
    );
    std::mem::forget(guard);
    client.stop();
    let _ = std::fs::remove_dir_all(&xdg);
}

#[cfg(target_os = "linux")]
fn rss_kb(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("VmRSS:") else {
            continue;
        };
        return rest.split_whitespace().next()?.parse().ok();
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn rss_kb(_pid: u32) -> Option<u64> {
    None
}

struct Mcp {
    child: Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<Result<String, String>>,
}

impl Mcp {
    fn start(xdg: &Path, extra: &[(&str, &str)]) -> Self {
        let mut command = Command::new(BIN);
        command
            .arg("--mcp")
            .env("XDG_DATA_HOME", xdg)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in extra {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("MCP 服务应能启动");
        let stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || loop {
            match read_frame(&mut stdout) {
                Ok(text) => {
                    if tx.send(Ok(text)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                    break;
                }
            }
        });
        Self { child, stdin, rx }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn request(&mut self, body: &str) -> String {
        self.send(body);
        match self.rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(text)) => text,
            Ok(Err(error)) => panic!("读 MCP 应答失败：{error}"),
            Err(_) => panic!("MCP 应答超时：{body}"),
        }
    }

    fn notify(&mut self, body: &str) {
        self.send(body);
    }

    fn send(&mut self, body: &str) {
        let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        self.stdin.write_all(frame.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_frame(input: &mut impl Read) -> Result<String, String> {
    let mut header = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        let n = input.read(&mut byte).map_err(|error| error.to_string())?;
        if n == 0 {
            return Err("MCP 输出已关闭".into());
        }
        header.push(byte[0]);
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
        if header.len() > 4096 {
            return Err("MCP 头过长".into());
        }
    }
    let text = String::from_utf8_lossy(&header);
    let length: usize = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Content-Length:"))
        .ok_or_else(|| format!("缺少 Content-Length：{text}"))?
        .trim()
        .parse::<usize>()
        .map_err(|error: std::num::ParseIntError| error.to_string())?;
    let mut body = vec![0u8; length];
    input
        .read_exact(&mut body)
        .map_err(|error| error.to_string())?;
    String::from_utf8(body).map_err(|error| error.to_string())
}
