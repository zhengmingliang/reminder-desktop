//! 提醒产生的通知。
//!
//! 找得到消息通知模块（`alianga-notify`）时，把标题和正文交给它，
//! 由它扇出到已保存的渠道，并带上桌面通知和系统通知。
//! 模块没装、或明确失败时，仍按原来的系统通知兜底：
//! Linux 的 `notify-send`、Windows Toast、macOS 通知中心。
//! 纯 Wayland 拿不到可靠的弹窗置顶，所以没有模块时也会发这条兜底；
//! X11 默认只弹窗，可用 `REMINDER_SYSTEM_NOTIFY=1` 强制兜底。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// 通知交给了谁。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// 已交给消息通知模块，由它扇出。调用方不要再发系统通知。
    Routed,
    /// 本进程直接发了系统通知。
    Local,
    /// 当前会话不需要系统通知，也没有消息通知模块。
    Skipped,
}

/// 是否需要发送系统通知兜底。
///
/// - Linux 只有纯 Wayland 需要：X11 下弹窗能被可靠置顶。
/// - Windows / macOS 一律需要：通知中心里的条目是持久的，全屏应用也压不住，
///   正好补上「弹窗被挡住」这个缺口。
pub fn enabled() -> bool {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        // 允许用户显式关掉，排查时用。
        return !std::env::var("REMINDER_SYSTEM_NOTIFY")
            .is_ok_and(|value| value == "0" || value == "off");
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return true;
    }
    // 排查用：任意会话下强制开启。
    std::env::var("REMINDER_SYSTEM_NOTIFY").is_ok_and(|value| value == "1" || value == "always")
}

/// 系统通知兜底的延迟：弹窗先弹，仍未处理才补发，不再两者同时出现。
/// 弹窗被确认、稍后或关掉后，兜底随弹窗槽位一起取消。
pub const FALLBACK_DELAY_MS: u64 = 10 * 60 * 1000;

/// 该不该安排一次延迟兜底：安静时段（静音弹窗）与明确关掉兜底的会话都不排。
pub fn fallback_delay(enabled: bool, quiet: bool) -> Option<u64> {
    if quiet || !enabled {
        return None;
    }
    Some(FALLBACK_DELAY_MS)
}

/// 把一条提醒送出去。装了消息通知模块就路由过去；否则走本机系统通知。
pub fn dispatch(title: &str, body: &str) -> Result<Dispatch, String> {
    if let Some(bin) = bridge_program() {
        let title = title.to_string();
        let body = body.to_string();
        thread::Builder::new()
            .name("notify-bridge".into())
            .spawn(move || {
                if !forward(&bin, &title, &body) && enabled() {
                    if let Err(error) = send(&title, &body) {
                        eprintln!("系统通知未送达：{error}");
                    }
                }
            })
            .map_err(|error| format!("无法把通知交给消息通知模块：{error}"))?;
        return Ok(Dispatch::Routed);
    }
    if !enabled() {
        return Ok(Dispatch::Skipped);
    }
    send(title, body)?;
    Ok(Dispatch::Local)
}

/// 消息通知模块的可执行文件。`REMINDER_NOTIFY_BRIDGE=0` 时关闭路由。
pub fn bridge_program() -> Option<PathBuf> {
    if std::env::var("REMINDER_NOTIFY_BRIDGE").is_ok_and(|value| value == "0" || value == "off") {
        return None;
    }
    if let Some(configured) = std::env::var_os("ALIANGA_NOTIFY_BIN") {
        let path = PathBuf::from(&configured);
        if path.is_file() {
            return Some(path);
        }
        eprintln!("ALIANGA_NOTIFY_BIN 指向的文件不存在：{}", path.display());
        return None;
    }
    if let Some(path) = home_bin() {
        return Some(path);
    }
    let system = PathBuf::from("/usr/local/bin/alianga-notify");
    if system.is_file() {
        return Some(system);
    }
    search_path()
}

/// `alianga-notify send` 的参数。标题和正文单独成参，不经过 shell。
pub fn bridge_arguments(title: &str, body: &str) -> Vec<String> {
    vec![
        "send".into(),
        "--title".into(),
        clip(title, 200),
        "--content".into(),
        clip(body, 3500),
        "--all".into(),
        "--local".into(),
        "--source".into(),
        "reminder-desktop".into(),
        "--json".into(),
    ]
}

fn forward(bin: &Path, title: &str, body: &str) -> bool {
    let mut child = match Command::new(bin)
        .args(bridge_arguments(title, body))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("无法启动消息通知模块：{error}");
            return false;
        }
    };
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < Duration::from_secs(20) => {
                thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("消息通知模块 20 秒内没有返回");
                return false;
            }
            Err(error) => {
                eprintln!("等待消息通知模块失败：{error}");
                return false;
            }
        }
    };
    match status.code() {
        Some(0) | Some(3) => true,
        other => {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = Read::read_to_string(&mut pipe, &mut stderr);
            }
            eprintln!("消息通知模块退出码 {other:?}：{}", stderr.trim());
            false
        }
    }
}

fn home_bin() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let candidate = PathBuf::from(home).join(".local/bin/alianga-notify");
    candidate.is_file().then_some(candidate)
}

fn search_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(if cfg!(windows) {
            "alianga-notify.cmd"
        } else {
            "alianga-notify"
        });
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect()
}

/// 发送一条系统通知。失败返回错误说明，由调用方记日志，不影响弹窗本身。
pub fn send(title: &str, body: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        send_linux(title, body)
    }
    #[cfg(target_os = "windows")]
    {
        send_windows(title, body)
    }
    #[cfg(target_os = "macos")]
    {
        send_macos(title, body)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (title, body);
        Err("当前平台没有系统通知兜底通道".into())
    }
}

/// Windows：优先走 WinRT Toast（PowerShell 调 Windows.UI.Notifications），
/// 退回 `msg` 弹窗。Toast 的好处是进通知中心，全屏应用也压不住。
#[cfg(target_os = "windows")]
fn send_windows(title: &str, body: &str) -> Result<(), String> {
    let script = r#"
$ErrorActionPreference = 'Stop'
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null
$template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02)
$nodes = $template.GetElementsByTagName('text')
$nodes.Item(0).AppendChild($template.CreateTextNode($env:REMINDER_TOAST_TITLE)) > $null
$nodes.Item(1).AppendChild($template.CreateTextNode($env:REMINDER_TOAST_BODY)) > $null
$toast = [Windows.UI.Notifications.ToastNotification]::new($template)
$appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
"#;
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("REMINDER_TOAST_TITLE", title)
        .env("REMINDER_TOAST_BODY", body)
        .output()
        .map_err(|error| format!("无法调用 powershell：{error}"))?;
    if output.status.success() {
        return Ok(());
    }
    // Toast 不可用（老系统、被组策略关掉）时退回 msg 弹窗，至少让人看到。
    let fallback = Command::new("msg")
        .args(["*", "/TIME:600", &format!("{title}\n{body}")])
        .output();
    match fallback {
        Ok(result) if result.status.success() => Ok(()),
        _ => Err(format!(
            "Toast 发送失败（退出码 {:?}），msg 也不可用",
            output.status.code()
        )),
    }
}

/// macOS：走 `osascript` 调 AppleScript 的 display notification。
/// 不需要额外依赖，也不需要用户授权通知权限之外的配置。
#[cfg(target_os = "macos")]
fn send_macos(title: &str, body: &str) -> Result<(), String> {
    let script = format!(
        "display notification {} with title {}",
        applescript_string(body),
        applescript_string(title)
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|error| format!("无法调用 osascript：{error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!(
            "osascript 退出码 {:?}：{stderr}",
            output.status.code()
        ))
    }
}

/// AppleScript 字符串字面量：双引号包起来，内部引号和反斜杠要转义。
#[cfg(target_os = "macos")]
fn applescript_string(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(target_os = "linux")]
fn send_linux(title: &str, body: &str) -> Result<(), String> {
    // 危急级别让通知停留在屏幕上，直到用户处理；固定应用名，便于通知中心归类。
    let output = Command::new("notify-send")
        .args(["-a", "桌面提醒", "-u", "critical", title, body])
        .output()
        .map_err(|error| format!("无法调用 notify-send：{error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!(
            "notify-send 退出码 {:?}：{stderr}",
            output.status.code()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 这几个测试会改进程环境变量，必须串行。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// 延迟兜底的排期规则：安静时段和明确关掉的会话都不排，其余等延迟到期。
    #[test]
    fn fallback_delay_follows_quiet_and_enabled() {
        assert_eq!(fallback_delay(true, true), None, "勿扰静音不排兜底");
        assert_eq!(fallback_delay(false, false), None, "会话不需要就不排");
        assert_eq!(
            fallback_delay(true, false),
            Some(FALLBACK_DELAY_MS),
            "正常会话排一次延迟兜底"
        );
    }

    #[test]
    fn override_env_forces_notifications_on() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var("REMINDER_SYSTEM_NOTIFY").ok();
        std::env::set_var("REMINDER_SYSTEM_NOTIFY", "1");
        assert!(enabled());
        // Wayland 会话本身就会开启兜底，关闭断言只在非 Wayland 下成立。
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            std::env::set_var("REMINDER_SYSTEM_NOTIFY", "off");
            assert!(!enabled());
        }
        match saved {
            Some(value) => std::env::set_var("REMINDER_SYSTEM_NOTIFY", value),
            None => std::env::remove_var("REMINDER_SYSTEM_NOTIFY"),
        }
    }

    #[test]
    fn bridge_arguments_route_every_channel() {
        let args = bridge_arguments("开会", "十分钟后");
        assert_eq!(args[0], "send");
        assert_eq!(args[1], "--title");
        assert_eq!(args[2], "开会");
        assert!(args.iter().any(|arg| arg == "--all"));
        assert!(args.iter().any(|arg| arg == "--local"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--source" && pair[1] == "reminder-desktop"));
    }

    #[test]
    fn bridge_off_ignores_configured_binary() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved_bridge = std::env::var("REMINDER_NOTIFY_BRIDGE").ok();
        let saved_bin = std::env::var("ALIANGA_NOTIFY_BIN").ok();
        std::env::set_var("REMINDER_NOTIFY_BRIDGE", "0");
        std::env::set_var("ALIANGA_NOTIFY_BIN", "/tmp/alianga-notify-not-used");
        assert!(bridge_program().is_none());
        restore("REMINDER_NOTIFY_BRIDGE", saved_bridge);
        restore("ALIANGA_NOTIFY_BIN", saved_bin);
    }

    #[test]
    fn bridge_uses_existing_binary() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved_bridge = std::env::var("REMINDER_NOTIFY_BRIDGE").ok();
        let saved_bin = std::env::var("ALIANGA_NOTIFY_BIN").ok();
        let path = std::env::temp_dir().join(format!("alianga-notify-test-{}", std::process::id()));
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        std::env::remove_var("REMINDER_NOTIFY_BRIDGE");
        std::env::set_var("ALIANGA_NOTIFY_BIN", &path);
        assert_eq!(bridge_program().unwrap(), path);
        let _ = std::fs::remove_file(&path);
        restore("REMINDER_NOTIFY_BRIDGE", saved_bridge);
        restore("ALIANGA_NOTIFY_BIN", saved_bin);
    }

    fn restore(key: &str, saved: Option<String>) {
        match saved {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}
