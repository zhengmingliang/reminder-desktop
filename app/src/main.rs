#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod action;
mod autostart;
mod cli;
mod cmd;
mod glue;
mod hotkey;
mod instance;
mod logutil;
mod mcp;
mod menu_watch;
mod notify;
mod popup_cmd;
mod runtime;
mod session;
// 只有 Linux 的 StatusNotifier 路径需要回查会话总线。
#[cfg(target_os = "linux")]
mod sni;
mod system_theme;
mod update;
mod xembed_tray;

use chrono::Local;
use reminder_core::{build_reminder, decode_bytes, next_cron_times, Draft, DEFAULT_CHIME};

fn main() {
    let code = match run() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("桌面提醒：{error}");
            1
        }
    };
    std::process::exit(code);
}

const USAGE: &str = "\
用法：
  reminder add <标题> --in 5m [--body 正文] [--early 1m]   5 分钟后提醒（也可用 1h、2d、45）
  reminder add <标题> --at 09:30 [--early 10m]             今天 09:30（已过则顺延到明天）
  reminder add <标题> --cron \"0 9 * * 1-5\"                按 Cron 周期提醒
  --early 表示到点前先弹一次提示。
  reminder list / show / done / snooze / pause / resume / rm / export / backup
                                                   管理已有提醒，详见 reminder help
  reminder --popup --title <标题> [--body <正文>]  马上弹出原生提醒窗口，命令不等待关闭
  reminder popup <标题> [--body <正文>]            同上
  reminder --mcp                                   用标准输入输出提供 popup 工具，供外部程序调用

直接运行 reminder 打开界面。

其它参数：
  --check         不打开窗口，做一遍自检后退出
  --hidden        后台启动：不显示主窗口，只留托盘图标与提醒调度（开机自启用）
  --smoke         打开窗口后马上退出
  --after-update  更新替换后由旧进程拉起，多等一会儿再判断有没有别的实例
  --popup-run     前台显示立即弹窗，直到关掉才退出（--popup 内部会拉起它）";

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match entry(&args) {
        Entry::Check => {
            self_check()?;
            println!("ok");
            Ok(())
        }
        Entry::Add => cli::run(&args[1..]),
        Entry::Todo => cli::run_todo(&args[1..]),
        Entry::Command => cmd::run(&args),
        Entry::Unknown(token) => Err(format!("未知子命令：{token}\n\n{USAGE}")),
        Entry::Mcp => mcp::serve(&args),
        Entry::Popup => popup_cmd::run(&args),
        Entry::Gui => glue::run(
            args.iter().any(|arg| arg == "--smoke"),
            args.iter().any(|arg| arg == "--after-update"),
            args.iter().any(|arg| arg == "--hidden"),
        ),
    }
}

/// 先认原有子命令，再认新增的 `--popup` / `--mcp`。
/// `list --popup` 这种老写法仍走原来的 list，不会被新旗标抢走。
#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Check,
    Add,
    Todo,
    Command,
    Unknown(String),
    Mcp,
    Popup,
    Gui,
}

fn entry(args: &[String]) -> Entry {
    if args.iter().any(|arg| arg == "--check") {
        return Entry::Check;
    }
    if args.first().map(String::as_str) == Some("todo") {
        return Entry::Todo;
    }
    if cli::is_add(args) {
        return Entry::Add;
    }
    if cmd::is_command(args) {
        return Entry::Command;
    }
    if args.first().is_some_and(|arg| arg == "popup")
        || args
            .iter()
            .any(|arg| arg == "--popup" || arg == "--popup-run")
    {
        return Entry::Popup;
    }
    if args.iter().any(|arg| arg == "--mcp") {
        return Entry::Mcp;
    }
    match args.first().map(String::as_str) {
        Some(token) if !token.starts_with('-') => Entry::Unknown(token.to_string()),
        _ => Entry::Gui,
    }
}

fn self_check() -> Result<(), String> {
    let now = Local::now();
    let mut draft = Draft::blank();
    draft.title = "自检".into();
    draft.minutes = "1".into();
    build_reminder(&draft, None, now, 0).map_err(|report| {
        report
            .errors
            .into_iter()
            .map(|error| error.message)
            .collect::<Vec<_>>()
            .join("；")
    })?;
    let times = next_cron_times("0 9 * * 1-5", now, 10)?;
    if times.len() != 10 {
        return Err("Cron 预览没有算出 10 次".into());
    }
    decode_bytes(DEFAULT_CHIME)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn existing_subcommands_keep_their_route() {
        assert_eq!(entry(&args(&["--check"])), Entry::Check);
        assert_eq!(entry(&args(&["--check", "--popup"])), Entry::Check);
        assert_eq!(entry(&args(&["add", "喝水", "--in", "5m"])), Entry::Add);
        assert_eq!(
            entry(&args(&["add", "喝水", "--in", "5m", "--popup"])),
            Entry::Add
        );
        assert_eq!(entry(&args(&["list", "--popup"])), Entry::Command);
        assert_eq!(entry(&args(&["help"])), Entry::Command);
        assert_eq!(entry(&args(&["--hidden"])), Entry::Gui);
        assert_eq!(entry(&[]), Entry::Gui);
        assert!(matches!(entry(&args(&["nope"])), Entry::Unknown(_)));
    }

    #[test]
    fn popup_and_mcp_are_opt_in() {
        assert_eq!(entry(&args(&["--popup", "--title", "甲"])), Entry::Popup);
        assert_eq!(entry(&args(&["popup", "甲"])), Entry::Popup);
        assert_eq!(
            entry(&args(&["--popup-run", "--title", "甲"])),
            Entry::Popup
        );
        assert_eq!(entry(&args(&["--mcp"])), Entry::Mcp);
    }
}
