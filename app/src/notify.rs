//! Wayland 会话下的兜底提醒：在弹窗之外再发一条系统通知。
//! 纯 Wayland 拿不到全局光标坐标，弹窗的定位与置顶也不一定被合成器尊重，
//! 因此到期提醒在 Wayland 下额外发一条系统通知，确保用户一定看得到。
//! X11 / Windows / macOS 上弹窗行为可靠，默认不发；可用环境变量强制开启便于排查。

use std::process::Command;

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

    #[test]
    fn override_env_forces_notifications_on() {
        // 该环境变量仅此处使用，测前清空、测后还原，避免影响其它测试。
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
}
