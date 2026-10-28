//! 命令行子命令：`add` 之外的读写操作。
//!
//! 两条路径，和 `add` 保持一致：
//! - 没有界面在跑：直接读写数据文件。
//! - 界面在跑：只读操作（list / show / export）照常；写操作拒绝并提示先退出，
//!   因为界面内存里有一份数据，外部改文件会被它下一次保存覆盖掉。
//!
//! 指代一条提醒有两种写法，规则刻意做得死板：
//! - **序号**：只对 `list` 的输出生效，也就是「还会响的那批」。这样 `list` 看到第 3 条，
//!   `pause 3` 就一定是它，不会因为内部候选列表不同而指到别的条目。
//! - **id 前缀**：在全部提醒（含回收站）里找，暂停中的、已触发的都能用。

use std::fs;
use std::path::Path;

use chrono::Local;
use reminder_core::cmd::{
    format_detail, format_row, parse_command, resolve_in_all, title_of, visible_reminders, Command,
};
use reminder_core::validate::set_enabled;
use reminder_core::{default_data_dir, to_ics, to_json, Store};

use crate::instance;

/// 是否是本模块负责的子命令。
pub fn is_command(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some(
            "list"
                | "ls"
                | "show"
                | "done"
                | "snooze"
                | "pause"
                | "resume"
                | "rm"
                | "remove"
                | "delete"
                | "export"
                | "import"
                | "backup"
                | "help"
                | "-h"
                | "--help"
        )
    )
}

/// 执行子命令。`args` 含子命令名本身。
pub fn run(args: &[String]) -> Result<(), String> {
    let name = args.first().map(String::as_str).unwrap_or("help");
    let command = parse_command(name, &args[1..])?;
    if command == Command::Help {
        print_usage();
        return Ok(());
    }
    let data_dir = default_data_dir();
    fs::create_dir_all(&data_dir).map_err(|error| format!("无法创建数据目录：{error}"))?;
    let now = Local::now();

    // 只读命令不受「界面在跑」限制；写命令要先确认没有别的实例。
    let read_only = matches!(
        command,
        Command::List { .. } | Command::Show { .. } | Command::Export { .. }
    );
    if !read_only && instance::try_primary(&data_dir)?.is_none() {
        return Err(refuse_message());
    }

    match command {
        Command::List { all } => list(&data_dir, all, now),
        Command::Show { target } => show(&data_dir, &target, now),
        Command::Export { ics } => export(&data_dir, ics, now),
        Command::Import { path } => import(&data_dir, &path),
        Command::Backup => backup(&data_dir),
        Command::Done { target } => done(&data_dir, &target, now),
        Command::Snooze { target, minutes } => snooze(&data_dir, &target, minutes, now),
        Command::Pause { target } => set_enabled_cmd(&data_dir, &target, false, now),
        Command::Resume { target } => set_enabled_cmd(&data_dir, &target, true, now),
        Command::Remove { target, hard } => remove(&data_dir, &target, hard, now),
        Command::Help => unreachable!("上面已经处理"),
    }
}

fn open_store(data_dir: &Path) -> Store {
    Store::open(data_dir.join("reminders.json"))
}

fn list(data_dir: &Path, all: bool, now: chrono::DateTime<Local>) -> Result<(), String> {
    let store = open_store(data_dir);
    let visible = visible_reminders(&store.reminders, all, now);
    if visible.is_empty() {
        println!(
            "{}",
            if all {
                "没有任何提醒。"
            } else {
                "没有待触发的提醒（加 --all 看全部）。"
            }
        );
        return Ok(());
    }
    for (index, reminder) in visible.iter().enumerate() {
        println!("{}", format_row(index + 1, reminder, now));
    }
    println!();
    let mut tail = format!("共 {} 条", visible.len());
    if all {
        tail.push_str("（含已触发与已停用）");
    } else {
        tail.push_str("待触发；序号以这份输出为准，加 --all 看全部");
    }
    if store.trash_count() > 0 {
        tail.push_str(&format!("，回收站另有 {} 条", store.trash_count()));
    }
    println!("{tail}");
    Ok(())
}

fn show(data_dir: &Path, target: &str, now: chrono::DateTime<Local>) -> Result<(), String> {
    let store = open_store(data_dir);
    let reminder = resolve_in_all(&store.reminders, target, now)?;
    println!("{}", format_detail(reminder, now));
    Ok(())
}

fn export(data_dir: &Path, ics: bool, now: chrono::DateTime<Local>) -> Result<(), String> {
    let store = open_store(data_dir);
    let dir = data_dir.join("export");
    fs::create_dir_all(&dir).map_err(|error| format!("无法创建导出目录：{error}"))?;
    let stamp = now.format("%Y%m%d-%H%M%S");
    let (name, text) = if ics {
        (
            format!("reminders-{stamp}.ics"),
            to_ics(&store.reminders, now),
        )
    } else {
        (
            format!("reminders-{stamp}.json"),
            to_json(&store.reminders, now)?,
        )
    };
    let path = dir.join(name);
    fs::write(&path, text).map_err(|error| format!("写入导出文件失败：{error}"))?;
    // 只打路径，脚本里可以直接接着处理。
    println!("{}", path.display());
    Ok(())
}

/// 从 JSON 导出或 .ics 日历导入，和界面上的「导入」走同一套合并逻辑。
fn import(data_dir: &Path, path: &str) -> Result<(), String> {
    let file = Path::new(path);
    let text = fs::read_to_string(file).map_err(|error| format!("读取文件失败：{error}"))?;
    let looks_like_ics = file
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ics"))
        || text.contains("BEGIN:VCALENDAR");
    let (incoming, skipped_note) = if looks_like_ics {
        let report = reminder_core::from_ics(&text, Local::now())?;
        let note = if report.skipped.is_empty() {
            String::new()
        } else {
            format!("，跳过 {} 条无法导入的日程", report.skipped.len())
        };
        for reason in &report.skipped {
            eprintln!("跳过：{reason}");
        }
        (report.reminders, note)
    } else {
        (reminder_core::from_json(&text)?, String::new())
    };
    let mut store = open_store(data_dir);
    let (added, skipped) = store.merge_import(incoming, Local::now().timestamp_millis())?;
    println!("已导入 {added} 条，跳过 {skipped} 条（已存在或在回收站）{skipped_note}");
    Ok(())
}

fn backup(data_dir: &Path) -> Result<(), String> {
    let mut store = open_store(data_dir);
    // 备份目录跟界面共用 settings.json：界面配了外置目录，命令行也写进同一个地方。
    let settings = reminder_core::load_settings(&reminder_core::settings_path(data_dir));
    if !settings.backup_dir.trim().is_empty() {
        store.set_backup_dir(Some(std::path::PathBuf::from(settings.backup_dir.trim())))?;
    }
    let path = store.backup()?;
    println!("已备份到 {}", path.display());
    Ok(())
}

fn done(data_dir: &Path, target: &str, now: chrono::DateTime<Local>) -> Result<(), String> {
    let mut store = open_store(data_dir);
    let id = resolve_in_all(&store.reminders, target, now)?.id.clone();
    let (title, status) = store
        .reminders
        .iter()
        .find(|item| item.id == id)
        .map(|item| (item.title.clone(), item.status))
        .ok_or_else(|| "这条提醒刚刚被删掉了".to_string())?;
    if status != reminder_core::Status::Fired {
        return Err(format!(
            "「{title}」还没触发过，标成已完成没有意义。要停掉它请用 pause。"
        ));
    }
    store
        .acknowledge(&id, now.timestamp_millis())
        .map_err(|error| format!("标记完成失败：{error}"))?;
    println!("已把「{title}」标为已完成");
    Ok(())
}

fn snooze(
    data_dir: &Path,
    target: &str,
    minutes: u32,
    now: chrono::DateTime<Local>,
) -> Result<(), String> {
    let mut store = open_store(data_dir);
    let id = resolve_in_all(&store.reminders, target, now)?.id.clone();
    let reminder = store
        .reminders
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or_else(|| "这条提醒刚刚被删掉了".to_string())?;
    let title = reminder.title.clone();
    reminder_core::validate::arm_snooze(reminder, minutes, now)?;
    store.record_event(
        reminder_core::HistoryKind::Snoozed,
        &id,
        &title,
        format!("命令行稍后 {} 分钟", minutes),
        now.timestamp_millis(),
    );
    store.save().map_err(|error| format!("保存失败：{error}"))?;
    println!("「{title}」会在 {} 之后再响", human_minutes(minutes));
    Ok(())
}

fn set_enabled_cmd(
    data_dir: &Path,
    target: &str,
    enabled: bool,
    now: chrono::DateTime<Local>,
) -> Result<(), String> {
    let mut store = open_store(data_dir);
    let id = resolve_in_all(&store.reminders, target, now)?.id.clone();
    let reminder = store
        .reminders
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or_else(|| "这条提醒刚刚被删掉了".to_string())?;
    let title = reminder.title.clone();
    set_enabled(reminder, enabled, now)?;
    store.record_event(
        if enabled {
            reminder_core::HistoryKind::Resumed
        } else {
            reminder_core::HistoryKind::Paused
        },
        &id,
        &title,
        if enabled {
            "命令行启用"
        } else {
            "命令行暂停"
        },
        now.timestamp_millis(),
    );
    store.save().map_err(|error| format!("保存失败：{error}"))?;
    println!("已{}「{title}」", if enabled { "启用" } else { "暂停" });
    Ok(())
}

fn remove(
    data_dir: &Path,
    target: &str,
    hard: bool,
    now: chrono::DateTime<Local>,
) -> Result<(), String> {
    let mut store = open_store(data_dir);
    let id = resolve_in_all(&store.reminders, target, now)?.id.clone();
    let title = title_of(&store.reminders, &id);
    if hard {
        store.purge(&id)?;
        println!("已彻底删除「{title}」");
    } else {
        store.delete(&id, now.timestamp_millis())?;
        println!("已把「{title}」移入回收站（彻底删除用 rm --hard）");
    }
    Ok(())
}

fn refuse_message() -> String {
    "界面正在运行，为避免两边互相覆盖，写操作请先退出程序（托盘菜单「退出程序」）。\n\
     只读的 list / show / export 不受影响。"
        .to_string()
}

/// 分钟数转人话：90 → 「1 小时 30 分钟」。
fn human_minutes(minutes: u32) -> String {
    let hours = minutes / 60;
    let rest = minutes % 60;
    match (hours, rest) {
        (0, _) => format!("{rest} 分钟"),
        (_, 0) => format!("{hours} 小时"),
        _ => format!("{hours} 小时 {rest} 分钟"),
    }
}

fn print_usage() {
    println!(
        "\
用法：
  reminder add <标题> --in 5m [--at 09:30] [--cron \"0 9 * * 1-5\"]   新建提醒
  reminder list [--all]                          列出提醒（--all 含已触发/已停用）
  reminder show <序号|id>                        看一条的详情
  reminder done <序号|id>                        把已触发的标记为完成
  reminder snooze <序号|id> <时长>               稍后提醒（10m / 1h / 45）
  reminder pause <序号|id>                       暂停一条
  reminder resume <序号|id>                      重新启用一条
  reminder rm <序号|id> [--hard]                 移入回收站 / 彻底删除
  reminder export [--ics]                        导出 JSON 或日历文件（打印路径）
  reminder import <文件>                        导入 JSON 导出或 .ics 日历（合并，不覆盖）
  reminder backup                                立即备份一份
  reminder help                                  显示这段说明
  reminder --popup --title <标题> [--body <正文>] 马上弹出原生提醒，命令不等待关闭
  reminder --mcp                                 标准输入输出上的 popup 工具

序号以 `list` 的输出为准（默认只列还会响的）；暂停中的、已触发的、回收站里的用 id 前缀指。
id 可以只写前几位。写操作需要先退出正在运行的界面。
直接运行 reminder 打开界面。立即弹窗与 MCP 的参数见 docs/instant-popup.md。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_minutes_reads_naturally() {
        assert_eq!(human_minutes(5), "5 分钟");
        assert_eq!(human_minutes(60), "1 小时");
        assert_eq!(human_minutes(90), "1 小时 30 分钟");
        assert_eq!(human_minutes(1440), "24 小时");
    }

    #[test]
    fn is_command_recognizes_every_subcommand() {
        for name in [
            "list", "ls", "show", "done", "snooze", "pause", "resume", "rm", "remove", "delete",
            "export", "backup", "help",
        ] {
            assert!(is_command(&[name.to_string()]), "{name} 应被识别");
        }
        assert!(!is_command(&["add".to_string()]));
        assert!(!is_command(&[]));
    }
}
