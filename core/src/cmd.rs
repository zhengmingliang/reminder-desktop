//! 其它子命令的纯逻辑：把参数翻译成「要做什么」，再渲染成给人看的文本。
//!
//! 这一层不碰磁盘也不碰界面，只做解析与格式化的可测部分；真正的读写在
//! `app/src/cli.rs` 里完成——那边还要判断「界面是否在跑」来决定直接写库还是交给它。

use chrono::{DateTime, Local};

use crate::model::{millis_to_local, now_ms, Reminder, Schedule, Status};
use crate::schedule::{format_point, next_occurrence_ms};

/// 命令行支持的动作。`add` 单独走 `parse_add`，这里不重复。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    List { all: bool },
    Show { target: String },
    Done { target: String },
    Snooze { target: String, minutes: u32 },
    Pause { target: String },
    Resume { target: String },
    Remove { target: String, hard: bool },
    Export { ics: bool },
    Import { path: String },
    Backup,
    Help,
}

/// 把子命令名与参数解析成动作。未知子命令返回错误，由调用方打印用法。
pub fn parse_command(name: &str, args: &[String]) -> Result<Command, String> {
    let first = || -> Result<String, String> {
        args.first()
            .cloned()
            .ok_or_else(|| format!("{name} 需要指定一条提醒（id 或列表里的序号）"))
    };
    match name {
        "list" | "ls" => Ok(Command::List {
            // 默认只看还会响的；--all 连已触发与已停用一起列。
            all: args.iter().any(|arg| arg == "--all" || arg == "-a"),
        }),
        "show" => Ok(Command::Show { target: first()? }),
        "done" => Ok(Command::Done { target: first()? }),
        "snooze" => {
            let target = first()?;
            let spec = args
                .get(1)
                .ok_or_else(|| "snooze 需要时长，例如 snooze 3 10m".to_string())?;
            let minutes = parse_snooze_arg(spec)?;
            Ok(Command::Snooze { target, minutes })
        }
        "pause" => Ok(Command::Pause { target: first()? }),
        "resume" => Ok(Command::Resume { target: first()? }),
        "rm" | "remove" | "delete" => Ok(Command::Remove {
            target: first()?,
            hard: args.iter().any(|arg| arg == "--hard"),
        }),
        "import" => Ok(Command::Import {
            path: args
                .first()
                .cloned()
                .ok_or_else(|| "import 需要指定文件路径".to_string())?,
        }),
        "export" => Ok(Command::Export {
            ics: args.iter().any(|arg| arg == "--ics"),
        }),
        "backup" => Ok(Command::Backup),
        "help" | "-h" | "--help" => Ok(Command::Help),
        other => Err(format!("未知子命令：{other}")),
    }
}

/// `snooze 3 10m` 里的时长：支持 10 / 10m / 1h / 2d。
pub fn parse_snooze_arg(spec: &str) -> Result<u32, String> {
    let minutes = crate::cli::parse_duration_minutes(spec)?;
    if minutes == 0 {
        return Err("稍后时长要大于 0".into());
    }
    if minutes > crate::validate::SNOOZE_MAX {
        return Err(format!("稍后时长最多 {} 分钟", crate::validate::SNOOZE_MAX));
    }
    Ok(minutes)
}

/// 命令行里怎么指一条提醒：先按 id 前缀（完整 id 也行），再按列表序号。
///
/// `visible` 必须是调用方按同样顺序渲染给用户的那份列表，否则序号会对不上。
pub fn resolve_target<'a>(visible: &[&'a Reminder], target: &str) -> Result<&'a Reminder, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("请给出提醒的 id 或序号".into());
    }
    // 纯数字先当序号处理，这样 `done 3` 最直观。
    // 但 id 前缀也可能是数字（uuid 里就有），所以长于一两位的数字按 id 前缀处理：
    // 序号最多四位数已经够用，而 id 前缀写三位以上才有意义。
    if let Ok(index) = target.parse::<usize>() {
        if target.len() > 4 {
            return resolve_by_id_prefix(visible, target);
        }
        if index == 0 {
            return Err("序号从 1 开始".into());
        }
        return visible
            .get(index - 1)
            .copied()
            .ok_or_else(|| format!("没有第 {index} 条，列表里只有 {} 条", visible.len()));
    }
    resolve_by_id_prefix(visible, target)
}

/// 按完整 id 或前缀找；撞车时报「有几条」，不瞎猜。
fn resolve_by_id_prefix<'a>(
    visible: &[&'a Reminder],
    target: &str,
) -> Result<&'a Reminder, String> {
    if let Some(hit) = visible.iter().find(|item| item.id == target) {
        return Ok(*hit);
    }
    let matches: Vec<&Reminder> = visible
        .iter()
        .copied()
        .filter(|item| item.id.starts_with(target))
        .collect();
    match matches.len() {
        0 => Err(format!("找不到 id 以 {target} 开头的提醒")),
        1 => Ok(matches[0]),
        _ => Err(format!(
            "id 以 {target} 开头的提醒有 {} 条，请多写几位",
            matches.len()
        )),
    }
}

/// 在全部提醒（含回收站、已触发、已停用）里按序号或 id 前缀找一条。
///
/// 序号在这里同样按 `list --all` 的顺序解释，方便用户先 `list --all` 再按序号操作。
pub fn resolve_in_all<'a>(
    reminders: &'a [Reminder],
    target: &str,
    now: DateTime<Local>,
) -> Result<&'a Reminder, String> {
    if let Ok(index) = target.trim().parse::<usize>() {
        if target.trim().len() > 4 {
            // 长数字是 id 前缀，直接走 id 匹配。
            // 这里必须和下面非数字分支用同一份候选集（含回收站）：
            // uuid 前几位可能正好全是数字（约 6% 的 id），落到这条分支上，
            // 用 visible_reminders 会把回收站里的条目滤掉，导致按 id 找不到它。
            return resolve_target(&all_candidates(reminders), target);
        }
        // 纯数字先按「默认 list」的序号解释——这是用户刚看到的那份列表；
        // 越界时退到 `list --all` 的顺序，这样 `pause 3` 之后还能 `resume 3`。
        let visible = visible_reminders(reminders, false, now);
        match resolve_target(&visible, target) {
            Ok(hit) => return Ok(hit),
            Err(first_error) => {
                let all = visible_reminders(reminders, true, now);
                if index <= all.len() {
                    return resolve_target(&all, target);
                }
                return Err(first_error);
            }
        }
    }
    resolve_target(&all_candidates(reminders), target)
}

/// 按 id 找时的候选集：未删除的在前，回收站的在后——回收站里的条目仍能按 id 找到，
/// 只是不参与序号。序号由 visible_reminders 决定，与这里无关。
fn all_candidates(reminders: &[Reminder]) -> Vec<&Reminder> {
    let mut all: Vec<&Reminder> = reminders.iter().filter(|item| !item.is_deleted()).collect();
    for item in reminders.iter().filter(|item| item.is_deleted()) {
        all.push(item);
    }
    all
}

/// 按 id 取标题，找不到给空串（调用方已经确认过 id 存在）。
pub fn title_of(reminders: &[Reminder], id: &str) -> String {
    reminders
        .iter()
        .find(|item| item.id == id)
        .map(|item| item.title.clone())
        .unwrap_or_default()
}

/// `list` 能看到哪些：默认排除回收站、已触发、已停用以及次数用完的循环。
/// 顺序与 `list` 输出一致——`pause 2` 指的就是这第 2 条。
pub fn visible_reminders(
    reminders: &[Reminder],
    all: bool,
    now: DateTime<Local>,
) -> Vec<&Reminder> {
    let mut items: Vec<&Reminder> = reminders
        .iter()
        .filter(|item| !item.is_deleted())
        .filter(|item| {
            if all {
                return true;
            }
            item.enabled && item.status != Status::Fired && next_occurrence_ms(item).is_some()
        })
        .collect();
    // 有下一次触发的按时间正序排在前面，其余（已触发、已停用）按标题排在后面。
    items.sort_by(|left, right| {
        let left_next = next_occurrence_ms(left).unwrap_or(i64::MAX);
        let right_next = next_occurrence_ms(right).unwrap_or(i64::MAX);
        left_next
            .cmp(&right_next)
            .then(left.title.cmp(&right.title))
    });
    let _ = now;
    items
}

/// 列表键盘导航：按下上下键后，选中项应该落在第几个。
///
/// `current` 是当前选中项在列表里的下标，None 表示还没选中。
/// 返回 None 表示列表为空、没有可选项。到头之后不循环，停在边界上——
/// 提醒列表不是菜单，转圈跳回顶部容易误操作。
pub fn move_selection(len: usize, current: Option<usize>, delta: i32) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    let Some(current) = current else {
        // 还没选中时：向下从第一条开始，向上从最后一条开始。
        return Some(if delta >= 0 { 0 } else { last });
    };
    let current = current.min(last);
    let next = if delta < 0 {
        current.saturating_sub(delta.unsigned_abs() as usize)
    } else {
        current.saturating_add(delta as usize).min(last)
    };
    Some(next)
}

/// 单条提醒的一行摘要：`1. 交季度报表  明天 09:00  循环  紧急  [3f2a]`
pub fn format_row(index: usize, reminder: &Reminder, now: DateTime<Local>) -> String {
    let when = match next_occurrence_ms(reminder) {
        Some(ms) => format_point(millis_to_local(ms), now, false),
        None if matches!(reminder.schedule, Schedule::Someday { .. }) => {
            if reminder.acknowledged_at_ms.is_some() {
                "已完成".to_string()
            } else {
                match &reminder.schedule {
                    Schedule::Someday { due_at_ms, .. } => match due_at_ms {
                        Some(ms) => {
                            let days =
                                (millis_to_local(*ms).date_naive() - now.date_naive()).num_days();
                            match days {
                                ..=0 if days < 0 => format!("逾期 {} 天", -days),
                                0 => "今天到期".to_string(),
                                1 => "明天到期".to_string(),
                                _ => format!("{} 截止", millis_to_local(*ms).format("%m-%d")),
                            }
                        }
                        None => "随时".to_string(),
                    },
                    _ => "待办".to_string(),
                }
            }
        }
        None => match reminder.status {
            Status::Fired => {
                if reminder.acknowledged_at_ms.is_some() {
                    "已完成".to_string()
                } else {
                    "已触发".to_string()
                }
            }
            _ => "已停用".to_string(),
        },
    };
    let kind = match &reminder.schedule {
        Schedule::Delay { .. } => "延迟",
        Schedule::At { .. } => "指定",
        Schedule::Cron { .. } => "循环",
        Schedule::Someday { .. } => "待办",
    };
    // 按列拼，缺的列留空，保证 id 那一列纵向对得齐。
    let priority = if reminder.priority == crate::model::Priority::Normal {
        String::new()
    } else {
        reminder.priority.label().to_string()
    };
    let tag = if reminder.tag_text().is_empty() {
        String::new()
    } else {
        format!("#{}", reminder.tag_text())
    };
    let columns = [
        format!("{index}. {}", reminder.title),
        when,
        kind.to_string(),
        priority,
        tag,
        short_id(&reminder.id),
    ];
    // 序号列本身宽度随条数变，后面几列按固定顺序用两空格隔开。
    let mut line = columns[0].clone();
    for column in columns.iter().skip(1) {
        line.push_str(tab());
        line.push_str(column);
    }
    line
}

/// 详细视图：`show` 用。
pub fn format_detail(reminder: &Reminder, now: DateTime<Local>) -> String {
    let mut out = String::new();
    out.push_str(&format!("标题：{}\n", reminder.title));
    out.push_str(&format!("id：{}\n", reminder.id));
    if !reminder.body.trim().is_empty() {
        out.push_str(&format!("正文：{}\n", reminder.body.trim()));
    }
    if reminder.completion_count > 0 {
        let mut line = format!("已完成：{} 次", reminder.completion_count);
        if let Some(ms) = reminder.completed_at_ms {
            line.push_str(&format!(
                "（最近 {}）",
                millis_to_local(ms).format("%Y-%m-%d %H:%M")
            ));
        }
        out.push_str(&line);
        out.push('\n');
    }
    let schedule = match &reminder.schedule {
        Schedule::Delay { minutes, .. } => format!("{minutes} 分钟后"),
        Schedule::At { fire_at_ms } => {
            format!(
                "指定时间 {}",
                millis_to_local(*fire_at_ms).format("%Y-%m-%d %H:%M")
            )
        }
        Schedule::Someday {
            start_at_ms,
            due_at_ms,
        } => {
            let start = start_at_ms
                .map(|ms| millis_to_local(ms).format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "随时".into());
            let due = due_at_ms
                .map(|ms| millis_to_local(ms).format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "不限".into());
            format!("待办（{start} 开始，{due} 截止）")
        }
        Schedule::Cron {
            expression,
            end_date_ms,
            max_occurrences,
        } => {
            let mut text = format!("Cron {expression}");
            if let Some(end) = end_date_ms {
                text.push_str(&format!(
                    "，到 {} 为止",
                    millis_to_local(*end).format("%Y-%m-%d")
                ));
            }
            if let Some(max) = max_occurrences {
                text.push_str(&format!("，最多 {max} 次"));
            }
            text
        }
    };
    out.push_str(&format!("计划：{schedule}\n"));
    out.push_str(&format!("状态：{}\n", status_text(reminder, now_ms(now))));
    if let Some(next) = next_occurrence_ms(reminder) {
        out.push_str(&format!(
            "下次：{}\n",
            format_point(millis_to_local(next), now, true)
        ));
    }
    out.push_str(&format!("重要度：{}\n", reminder.priority.label()));
    if !reminder.tag_text().is_empty() {
        out.push_str(&format!("标签：{}\n", reminder.tag_text()));
    }
    if let Some(left) = reminder.snooze_remaining() {
        out.push_str(&format!("稍后：还能 {left} 次\n"));
    }
    if let Some(action) = &reminder.action {
        let mode = if reminder.action_auto {
            "（到期自动执行）"
        } else {
            ""
        };
        out.push_str(&format!("附加动作：{}{mode}\n", action.log_text()));
    }
    out.trim_end().to_string()
}

fn status_text(reminder: &Reminder, now_ms: i64) -> &'static str {
    if reminder.is_deleted() {
        return "回收站";
    }
    // 过期却没被清掉的稍后不算「稍后提醒中」——它只是在等调度线程处理。
    if reminder
        .snooze_until_ms
        .filter(|until| *until > now_ms)
        .is_some()
        && reminder.enabled
    {
        return "稍后提醒中";
    }
    match reminder.status {
        Status::Fired => {
            if reminder.acknowledged_at_ms.is_some() {
                "已完成"
            } else {
                "已触发未确认"
            }
        }
        Status::Recurring => {
            if reminder.enabled {
                "循环中"
            } else {
                "已停用"
            }
        }
        Status::Pending => {
            if reminder.enabled {
                "待触发"
            } else {
                "已停用"
            }
        }
    }
}

/// id 太长，列表里只留前 8 位，够 `show`/`done` 用前缀匹配。
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// 表格用两空格对齐；中文宽度不一时强求完美不现实，够读就行。
fn tab() -> &'static str {
    "  "
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Draft, Kind};
    use crate::validate::build_reminder;
    use chrono::TimeZone;

    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 10, 20, 10, 0, 0).unwrap()
    }

    fn item(title: &str, minutes: &str) -> Reminder {
        let mut draft = Draft::blank();
        draft.title = title.into();
        draft.kind = Kind::Delay;
        draft.minutes = minutes.into();
        build_reminder(&draft, None, now(), 0).unwrap()
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn parse_command_covers_every_subcommand() {
        assert_eq!(
            parse_command("list", &[]).unwrap(),
            Command::List { all: false }
        );
        assert_eq!(
            parse_command("ls", &args(&["-a"])).unwrap(),
            Command::List { all: true }
        );
        assert_eq!(
            parse_command("done", &args(&["3"])).unwrap(),
            Command::Done { target: "3".into() }
        );
        assert_eq!(
            parse_command("snooze", &args(&["3", "1h"])).unwrap(),
            Command::Snooze {
                target: "3".into(),
                minutes: 60
            }
        );
        assert_eq!(
            parse_command("rm", &args(&["7", "--hard"])).unwrap(),
            Command::Remove {
                target: "7".into(),
                hard: true
            }
        );
        assert_eq!(
            parse_command("export", &args(&["--ics"])).unwrap(),
            Command::Export { ics: true }
        );
        assert_eq!(parse_command("backup", &[]).unwrap(), Command::Backup);
        assert_eq!(parse_command("help", &[]).unwrap(), Command::Help);
        assert!(parse_command("nope", &[]).is_err());
    }

    #[test]
    fn parse_command_requires_target_and_duration() {
        assert!(parse_command("done", &[]).is_err());
        assert!(parse_command("snooze", &args(&["3"])).is_err());
        assert!(parse_command("snooze", &args(&["3", "0"])).is_err());
        assert!(parse_command("snooze", &args(&["3", "999d"])).is_err());
    }

    /// 序号与 id 前缀都能指到同一条；序号从 1 开始，越界要说清。
    #[test]
    fn resolve_target_accepts_index_and_id_prefix() {
        let a = item("甲", "30");
        let b = item("乙", "60");
        let visible = vec![&a, &b];
        assert_eq!(resolve_target(&visible, "1").unwrap().title, "甲");
        assert_eq!(resolve_target(&visible, "2").unwrap().title, "乙");
        assert_eq!(
            resolve_target(&visible, &a.id).unwrap().id,
            a.id,
            "完整 id 也能用"
        );
        assert_eq!(
            resolve_target(&visible, &a.id[..6]).unwrap().id,
            a.id,
            "id 前缀也能用"
        );
        assert!(resolve_target(&visible, "0")
            .unwrap_err()
            .contains("从 1 开始"));
        assert!(resolve_target(&visible, "9")
            .unwrap_err()
            .contains("只有 2 条"));
        assert!(resolve_target(&visible, "zzzz").is_err());
    }

    /// 纯数字的 id 前缀要按 id 找，不能当成序号。
    #[test]
    fn numeric_id_prefix_is_not_a_sequence_number() {
        let mut a = item("甲", "30");
        a.id = "33333331-aaaa".into();
        let visible = vec![&a];
        assert_eq!(
            resolve_target(&visible, "33333333").unwrap_err(),
            "找不到 id 以 33333333 开头的提醒"
        );
        assert_eq!(resolve_target(&visible, "33333331").unwrap().title, "甲");
        // 四位以内仍然是序号。
        assert_eq!(resolve_target(&visible, "1").unwrap().title, "甲");
    }

    /// 前缀撞车时要报「有几条」，不能瞎猜一条。
    #[test]
    fn resolve_target_reports_ambiguous_prefix() {
        let mut a = item("甲", "30");
        let mut b = item("乙", "60");
        a.id = "abcd1111".into();
        b.id = "abcd2222".into();
        let visible = vec![&a, &b];
        let error = resolve_target(&visible, "abcd").unwrap_err();
        assert!(error.contains("有 2 条"), "{error}");
    }

    /// 默认只看还会响的；--all 才带上已触发与已停用。
    #[test]
    fn visible_reminders_hides_done_and_paused_by_default() {
        let pending = item("待触发", "30");
        let mut fired = item("已触发", "30");
        crate::validate::apply_fire(&mut fired, now().timestamp_millis(), now());
        let mut paused = item("已停用", "30");
        paused.enabled = false;
        let mut trashed = item("回收站", "30");
        trashed.deleted_at_ms = Some(1);
        let all = vec![pending, fired, paused, trashed];

        let visible = visible_reminders(&all, false, now());
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].title, "待触发");

        let everything = visible_reminders(&all, true, now());
        assert_eq!(everything.len(), 3, "回收站永远不进列表");
    }

    /// 序号先按默认 list 解释；越界后按 list --all 解释，所以 pause 3 之后 resume 3 还能用。
    #[test]
    fn resolve_in_all_prefers_default_list_then_falls_back() {
        let a = item("甲", "30");
        let mut b = item("乙", "60");
        b.enabled = false;
        let all = vec![a, b];
        let now = now();
        // 默认 list 只有 1 条，序号 1 命中它。
        assert_eq!(resolve_in_all(&all, "1", now).unwrap().title, "甲");
        // 序号 2 越界，退到 list --all 的顺序：第 2 条是停用的「乙」。
        assert_eq!(resolve_in_all(&all, "2", now).unwrap().title, "乙");
        // 完全没有的序号要报错。
        assert!(resolve_in_all(&all, "9", now).is_err());
        // 回收站里的条目只能按 id 找到。
        // id 前 6 位写死成数字：uuid 前几位正好是数字时（约 6% 的概率）会走
        // 「长数字按 id 前缀」那条分支，这里必须固定下来，否则这个测试会偶发失败。
        let mut trashed = item("丙", "90");
        trashed.id = "13182900-dead-beef-dead-beefdeadbeef".into();
        trashed.deleted_at_ms = Some(1);
        let with_trash = vec![
            resolve_in_all(&all, "1", now).unwrap().clone(),
            trashed.clone(),
        ];
        assert_eq!(
            resolve_in_all(&with_trash, &trashed.id[..6], now)
                .unwrap()
                .title,
            "丙"
        );
        assert_eq!(title_of(&with_trash, &trashed.id), "丙");
        assert_eq!(title_of(&with_trash, "nope"), "");
    }

    /// 上下键移动：到头停住、没选中时从两端进入、空列表返回 None。
    #[test]
    fn move_selection_stops_at_both_ends() {
        assert_eq!(move_selection(0, None, 1), None);
        assert_eq!(
            move_selection(3, None, 1),
            Some(0),
            "没选中时向下从第一条开始"
        );
        assert_eq!(
            move_selection(3, None, -1),
            Some(2),
            "没选中时向上从最后一条开始"
        );
        assert_eq!(move_selection(3, Some(0), 1), Some(1));
        assert_eq!(move_selection(3, Some(2), 1), Some(2), "到底要停住，不循环");
        assert_eq!(move_selection(3, Some(0), -1), Some(0), "到顶要停住");
        assert_eq!(move_selection(3, Some(1), 5), Some(2), "一次跨多行也不越界");
        assert_eq!(
            move_selection(3, Some(9), 1),
            Some(2),
            "旧下标越界时先夹回来"
        );
    }

    /// 界面的 Home / End 直接派发一个超出列表长度的步长，靠这里的截断落到首尾。
    /// 步长取 100 万，远大于 5000 条的上限，任何合法列表都不会溢出。
    #[test]
    fn move_selection_lands_on_both_ends_for_huge_steps() {
        assert_eq!(
            move_selection(3, Some(1), -1_000_000),
            Some(0),
            "Home 落到第一条"
        );
        assert_eq!(
            move_selection(3, Some(1), 1_000_000),
            Some(2),
            "End 落到最后一条"
        );
        // 单条列表同样安全。
        assert_eq!(move_selection(1, Some(0), 1_000_000), Some(0));
        assert_eq!(move_selection(1, Some(0), -1_000_000), Some(0));
    }

    #[test]
    fn format_row_and_detail_read_well() {
        let mut a = item("交季度报表", "30");
        a.priority = crate::model::Priority::Urgent;
        a.tag = Some("工作".into());
        let row = format_row(1, &a, now());
        assert!(row.starts_with("1. 交季度报表"), "{row}");
        assert!(row.contains("紧急"), "{row}");
        assert!(row.contains("#工作"), "{row}");
        assert!(row.contains(&short_id(&a.id)), "{row}");

        let detail = format_detail(&a, now());
        assert!(detail.contains("标题：交季度报表"));
        assert!(detail.contains("重要度：紧急"));
        assert!(detail.contains("状态：待触发"));
        assert!(detail.contains("标签：工作"));
        assert!(detail.contains(&a.id), "详细视图要给完整 id");
    }
}
