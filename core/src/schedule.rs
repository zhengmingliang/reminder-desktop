use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike};

use crate::model::{millis_to_local, now_ms, Priority, Reminder, Schedule, Status};
use crate::validate::parse_cron;
use croner::Cron;

/// 一次到点。`missed` 是被合并掉的更早次数，弹窗只展示最近这一次。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueHit {
    pub id: String,
    pub occurrence_ms: i64,
    pub missed: u32,
    pub late: bool,
    pub snooze: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListText {
    pub summary: String,
    pub when_text: String,
    pub badge: String,
    pub badge_kind: String,
    pub fired_at_text: String,
    pub scheduled_text: String,
    /// 相对时间（如「5 分钟后」），概览大字用；无下一次触发时为空。
    pub distance_text: String,
    /// 重要度短标签（低 / 普通 / 重要 / 紧急），列表行与弹窗都用它。
    pub priority: String,
    /// 重要度类别：low / normal / high / urgent，界面据此决定要不要上色。
    pub priority_kind: String,
}

/// 把窗口外框放到某块显示器的正中，再按已打开弹窗的序号稍微错开。
/// 显示器坐标可以是负数（主屏右侧或左侧的副屏），窗口不会被推出该屏幕。
pub fn center_on_monitor(
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
    win_w: u32,
    win_h: u32,
    stack_index: u32,
) -> (i32, i32) {
    let win_w = win_w.max(1);
    let win_h = win_h.max(1);
    let base_x = mon_x + (mon_w as i32 - win_w as i32) / 2;
    let base_y = mon_y + (mon_h as i32 - win_h as i32) / 2;
    let shift = (stack_index as i32 % 6) * 28;
    let max_x = mon_x + mon_w as i32 - win_w as i32;
    let max_y = mon_y + mon_h as i32 - win_h as i32;
    let x = (base_x + shift).clamp(mon_x, max_x.max(mon_x));
    let y = (base_y + shift).clamp(mon_y, max_y.max(mon_y));
    (x, y)
}

/// 一次提前提示。`occurrence_ms` 是真正的触发点，`early_minutes` 是提前了多少分钟。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EarlyHit {
    pub id: String,
    pub occurrence_ms: i64,
    pub early_minutes: u32,
}

/// 一次被跳过的触发点。到点时不弹窗，只把计划推进过这一点。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedHit {
    pub id: String,
    pub occurrence_ms: i64,
}

pub fn due_reminders(reminders: &[Reminder], now: DateTime<Local>) -> Vec<DueHit> {
    let mut hits: Vec<(Priority, i64, DueHit)> = Vec::new();
    for reminder in reminders {
        if let Some(hit) = due_one(reminder, now) {
            // 同一批到期的提醒：紧急的先弹，其次重要的，同级仍按到期先后。
            hits.push((reminder.priority, hit.occurrence_ms, hit));
        }
    }
    // 稳定排序：同级同刻保持数据原本的顺序，弹窗顺序不会天天变。
    hits.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    hits.into_iter().map(|(_, _, hit)| hit).collect()
}

/// 这批提醒里是否有「紧急」级别——勿扰时段要为它破例。
pub fn has_urgent(reminders: &[Reminder], hits: &[DueHit]) -> bool {
    hits.iter().any(|hit| {
        reminders
            .iter()
            .find(|item| item.id == hit.id)
            .is_some_and(|item| item.priority.breaks_dnd())
    })
}

/// Cron 是否已结束：超过结束日期，或已触发次数达到上限。
fn cron_finished(
    reminder: &Reminder,
    end_date_ms: Option<i64>,
    max_occurrences: Option<u32>,
) -> bool {
    if let Some(max) = max_occurrences {
        if reminder.occurrence_count >= max {
            return true;
        }
    }
    if let Some(end_ms) = end_date_ms {
        if let Some(next_ms) = next_cron_ms(reminder) {
            if next_ms > end_ms {
                return true;
            }
        }
    }
    false
}

/// Cron 下一次触发点（毫秒）。
fn next_cron_ms(reminder: &Reminder) -> Option<i64> {
    let Schedule::Cron { expression, .. } = &reminder.schedule else {
        return None;
    };
    let origin_ms = reminder
        .last_occurrence_ms
        .unwrap_or(reminder.created_at_ms);
    next_cron_after(expression, origin_ms)
}

/// 从 origin 之后找 expression 的下一次触发点。
fn next_cron_after(expression: &str, origin_ms: i64) -> Option<i64> {
    let cron = parse_cron(expression).ok()?;
    cron.find_next_occurrence(&millis_to_local(origin_ms), false)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// 这条提醒是不是正卡在「稍后提醒」里等时间到。
///
/// 只看字段有没有是不够的：稍后时间到了却没人清除（程序那时没在跑，或睡眠唤醒跨过了
/// 那个点），字段会一直留着。此时它早已到期、正等着被处理，再按「正在稍后」展示
/// 会让用户以为这条被推迟了。所以：过了点的稍后一律当作不存在。
/// 真正的清除由调度线程做（due_reminders 命中后 finish_snooze），这里只管展示口径。
pub fn snooze_pending_ms(reminder: &Reminder, now_ms: i64) -> Option<i64> {
    reminder.snooze_until_ms.filter(|until| *until > now_ms)
}

/// 下一次触发点（毫秒）。暂停、稍后期间或已完成的一次性提醒返回 None。
pub fn next_occurrence_ms(reminder: &Reminder) -> Option<i64> {
    if reminder.is_deleted() {
        return None;
    }
    if !reminder.enabled || reminder.snooze_until_ms.is_some() {
        return None;
    }
    match &reminder.schedule {
        Schedule::Delay { fire_at_ms, .. } | Schedule::At { fire_at_ms }
            if reminder.status == Status::Pending =>
        {
            Some(*fire_at_ms)
        }
        Schedule::Cron {
            expression,
            end_date_ms,
            max_occurrences,
        } if reminder.status != Status::Fired => {
            if cron_finished(reminder, *end_date_ms, *max_occurrences) {
                return None;
            }
            let next = next_cron_ms(reminder)?;
            // 被跳过的一次不算「下一次」，预告它后面的那次。
            if reminder.skip_occurrence_ms == Some(next) {
                let after = next_cron_after(expression, next)?;
                if let Some(end_ms) = end_date_ms {
                    if after > *end_ms {
                        return None;
                    }
                }
                return Some(after);
            }
            Some(next)
        }
        // 待办没有触发点：调度完全跳过，勾选状态与调度无关。
        Schedule::Someday { .. } => None,
        _ => None,
    }
}

/// 到点前该弹「提前提醒」的条目。每个触发点只弹一次，真实触发不受影响。
pub fn early_reminders(reminders: &[Reminder], now: DateTime<Local>) -> Vec<EarlyHit> {
    let mut hits = Vec::new();
    let now_ms = now_ms(now);
    for reminder in reminders {
        if reminder.early_minutes == 0 {
            continue;
        }
        let Some(occurrence_ms) = next_occurrence_ms(reminder) else {
            continue;
        };
        let early_ms = occurrence_ms - i64::from(reminder.early_minutes) * 60_000;
        if early_ms > now_ms || occurrence_ms <= now_ms {
            continue;
        }
        if reminder.early_notice_sent_ms == Some(occurrence_ms) {
            continue;
        }
        hits.push(EarlyHit {
            id: reminder.id.clone(),
            occurrence_ms,
            early_minutes: reminder.early_minutes,
        });
    }
    hits
}

/// 到点该静默跳过的条目：把计划推进过被跳过的触发点，不弹窗。
pub fn skipped_reminders(reminders: &[Reminder], now: DateTime<Local>) -> Vec<SkippedHit> {
    let mut hits = Vec::new();
    let now_ms = now_ms(now);
    for reminder in reminders {
        let Some(skip_ms) = reminder.skip_occurrence_ms else {
            continue;
        };
        if reminder.is_deleted() {
            continue;
        }
        if skip_ms > now_ms || !reminder.enabled || reminder.snooze_until_ms.is_some() {
            continue;
        }
        if !matches!(reminder.schedule, Schedule::Cron { .. }) || reminder.status == Status::Fired {
            continue;
        }
        let origin_ms = reminder
            .last_occurrence_ms
            .unwrap_or(reminder.created_at_ms);
        // 只推进还没过去的跳过点；已经被更晚触发点盖过的不用再动。
        if skip_ms > origin_ms {
            hits.push(SkippedHit {
                id: reminder.id.clone(),
                occurrence_ms: skip_ms,
            });
        }
    }
    hits
}

fn due_one(reminder: &Reminder, now: DateTime<Local>) -> Option<DueHit> {
    if reminder.is_deleted() {
        return None;
    }
    if !reminder.enabled {
        return None;
    }
    let now_ms = now_ms(now);
    if let Some(until) = reminder.snooze_until_ms {
        if now_ms < until {
            return None;
        }
        return Some(DueHit {
            id: reminder.id.clone(),
            occurrence_ms: until,
            missed: 0,
            late: now_ms > until + 30_000,
            snooze: true,
        });
    }
    match &reminder.schedule {
        Schedule::Delay { fire_at_ms, .. } | Schedule::At { fire_at_ms } => {
            if reminder.status != Status::Pending || *fire_at_ms > now_ms {
                return None;
            }
            Some(DueHit {
                id: reminder.id.clone(),
                occurrence_ms: *fire_at_ms,
                missed: 0,
                late: now_ms > fire_at_ms + 30_000,
                snooze: false,
            })
        }
        Schedule::Cron {
            expression,
            end_date_ms,
            max_occurrences,
        } => {
            if reminder.status == Status::Fired {
                return None;
            }
            if let Some(max) = max_occurrences {
                if reminder.occurrence_count >= *max {
                    return None;
                }
            }
            let cron = parse_cron(expression).ok()?;
            let origin_ms = reminder
                .last_occurrence_ms
                .unwrap_or(reminder.created_at_ms);
            let (latest, missed) = latest_cron_hit(&cron, millis_to_local(origin_ms), now)?;
            let occurrence_ms = latest.timestamp_millis();
            // 被跳过的触发点不弹窗，由 skipped_reminders 单独推进。
            if reminder.skip_occurrence_ms == Some(occurrence_ms) {
                return None;
            }
            // 结束日期之后的触发点不再弹。
            if let Some(end_ms) = end_date_ms {
                if occurrence_ms > *end_ms {
                    return None;
                }
            }
            Some(DueHit {
                id: reminder.id.clone(),
                occurrence_ms,
                missed,
                late: missed == 0 && now_ms > occurrence_ms + 30_000,
                snooze: false,
            })
        }
        // 待办永远不到期：它躺在列表里等勾选，不弹窗。
        Schedule::Someday { .. } => None,
    }
}

/// 从 origin 之后找到不超过 now 的最近一次。超过 120 次就停止精确计数，避免每分钟表达式在长期离线后卡住。
fn latest_cron_hit(
    cron: &Cron,
    origin: DateTime<Local>,
    now: DateTime<Local>,
) -> Option<(DateTime<Local>, u32)> {
    let mut cursor = origin;
    let mut latest = None;
    let mut extra = 0u32;
    for _ in 0..120 {
        let Ok(next) = cron.find_next_occurrence(&cursor, false) else {
            break;
        };
        if next > now {
            break;
        }
        if latest.is_some() {
            extra = extra.saturating_add(1);
        }
        latest = Some(next);
        cursor = next;
    }
    let mut truncated = false;
    if let Some(found) = latest {
        if matches!(cron.find_next_occurrence(&found, false), Ok(more) if more <= now) {
            truncated = true;
            if let Some(tail) = binary_latest(cron, found, now) {
                latest = Some(tail);
            }
        }
    }
    let latest = latest.filter(|time| *time > origin)?;
    Some((latest, if truncated { 100 } else { extra }))
}

fn binary_latest(
    cron: &Cron,
    after: DateTime<Local>,
    now: DateTime<Local>,
) -> Option<DateTime<Local>> {
    let mut lo = after;
    let mut hi = now;
    let mut best = None;
    for _ in 0..48 {
        if hi <= lo {
            break;
        }
        let mid = lo + (hi - lo) / 2;
        match cron.find_next_occurrence(&mid, true) {
            Ok(hit) if hit <= now && hit > after => {
                best = Some(hit);
                lo = hit + Duration::seconds(1);
            }
            _ => hi = mid,
        }
    }
    best
}

/// 下一次尚未处理的触发点，供调度线程决定要睡多久。
pub fn next_wake(reminders: &[Reminder], now: DateTime<Local>) -> Option<DateTime<Local>> {
    let mut best: Option<DateTime<Local>> = None;
    for reminder in reminders {
        // 已移入回收站的条目不再参与调度；漏掉会让调度线程带着锁忙转。
        if reminder.is_deleted() {
            continue;
        }
        if !reminder.enabled {
            continue;
        }
        if let Some(until) = reminder.snooze_until_ms {
            let time = millis_to_local(until);
            if time <= now {
                return Some(now);
            }
            best = Some(match best {
                Some(prev) if prev < time => prev,
                _ => time,
            });
            continue;
        }
        let candidate = match &reminder.schedule {
            Schedule::Delay { fire_at_ms, .. } | Schedule::At { fire_at_ms }
                if reminder.status == Status::Pending =>
            {
                Some(millis_to_local(*fire_at_ms))
            }
            Schedule::Cron { .. } if reminder.status != Status::Fired => {
                next_occurrence_ms(reminder).map(millis_to_local)
            }
            // 待办不参与调度：全列表都是待办时调度线程按 5 秒节奏空转等待即可。
            Schedule::Someday { .. } => None,
            _ => None,
        };
        if let Some(time) = candidate {
            if time <= now {
                return Some(now);
            }
            best = Some(match best {
                Some(prev) if prev < time => prev,
                _ => time,
            });
            // 设了提前提醒时，提前点也要唤醒一次，否则会睡到真实触发点才弹。
            if reminder.early_minutes > 0
                && reminder.early_notice_sent_ms != Some(time.timestamp_millis())
            {
                let early = time - Duration::minutes(i64::from(reminder.early_minutes));
                if early <= now {
                    return Some(now);
                }
                best = Some(match best {
                    Some(prev) if prev < early => prev,
                    _ => early,
                });
            }
        }
    }
    best
}

/// 待办那一行的小字：截止优先，其次开始，什么都没有就是「无时间」。
/// 已逾期最要紧，单独点出来。
fn todo_meta(reminder: &Reminder, now: DateTime<Local>) -> String {
    let Schedule::Someday {
        start_at_ms,
        due_at_ms,
    } = &reminder.schedule
    else {
        return String::new();
    };
    let today = now.date_naive();
    if let Some(due_ms) = due_at_ms {
        let due = millis_to_local(*due_ms).date_naive();
        let days = (due - today).num_days();
        return match days {
            ..=0 if days < 0 => format!("已逾期 {} 天", -days),
            0 => "今天到期".to_string(),
            1 => "明天到期".to_string(),
            _ => format!("{} 到期", due.format("%m-%d")),
        };
    }
    if let Some(start_ms) = start_at_ms {
        let start = millis_to_local(*start_ms).date_naive();
        let days = (start - today).num_days();
        return match days {
            ..=0 => "已开始".to_string(),
            1 => "明天开始".to_string(),
            _ => format!("{} 开始", start.format("%m-%d")),
        };
    }
    "无时间".to_string()
}

/// 这条是不是待办（不定时间、等勾选的那种）。
pub fn is_todo(reminder: &Reminder) -> bool {
    matches!(reminder.schedule, Schedule::Someday { .. })
}

/// 这次触发有没有被按下「已完成」：完成时间晚于最近触发时间即是本次
/// （完成必然发生在弹窗出现之后，取严格大于）。
pub fn completed_this_time(reminder: &Reminder) -> bool {
    match (reminder.completed_at_ms, reminder.last_fired_at_ms) {
        (Some(completed), Some(fired)) => completed > fired,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

pub fn list_texts(reminder: &Reminder, now: DateTime<Local>) -> ListText {
    let todo = is_todo(reminder);
    let (badge, badge_kind) = if todo {
        if reminder.acknowledged_at_ms.is_some() {
            ("已完成", "todo-done")
        } else {
            ("待办", "todo")
        }
    } else if snooze_pending_ms(reminder, now_ms(now)).is_some() && reminder.enabled {
        // 过期的稍后不算「正在稍后」：它只是还没被调度线程清掉，继续显示「稍后」
        // 会让用户以为这条被推迟了，实际它早已到期、正等着被处理。
        ("稍后", "snooze")
    } else if reminder.status == Status::Fired {
        // 三种收场：按过「已完成」的是真完成；只点过「知道了」的是已确认；
        // 直接关掉弹窗的只算已触发。
        if completed_this_time(reminder) {
            ("已完成", "done")
        } else if reminder.acknowledged_at_ms.is_some() {
            ("已确认", "done")
        } else {
            ("已触发", "fired")
        }
    } else if !reminder.enabled {
        ("已暂停", "paused")
    } else if matches!(reminder.schedule, Schedule::Cron { .. }) {
        ("循环", "recurring")
    } else {
        ("待触发", "pending")
    };

    let summary = match &reminder.schedule {
        Schedule::Delay { minutes, .. } => format!("延迟 · {minutes} 分钟"),
        Schedule::At { fire_at_ms } => {
            format!(
                "指定时间 · {}",
                format_point(millis_to_local(*fire_at_ms), now, false)
            )
        }
        Schedule::Cron { expression, .. } => {
            let shown = if expression.chars().count() > 28 {
                format!("{}…", expression.chars().take(28).collect::<String>())
            } else {
                expression.clone()
            };
            if reminder.completion_count > 0 {
                format!("Cron · {shown} · 已完成 {} 次", reminder.completion_count)
            } else {
                format!("Cron · {shown}")
            }
        }
        Schedule::Someday { .. } => "待办".to_string(),
    };

    let when_text = if todo {
        match reminder.acknowledged_at_ms {
            Some(ms) => format!("完成于 {}", format_point(millis_to_local(ms), now, false)),
            None => todo_meta(reminder, now),
        }
    } else if let Some(until) = reminder.snooze_until_ms.filter(|_| reminder.enabled) {
        format!("稍后 · {}", format_point(millis_to_local(until), now, true))
    } else if reminder.status == Status::Fired {
        let verb = if completed_this_time(reminder) {
            "完成于"
        } else {
            "已于"
        };
        match reminder.last_fired_at_ms {
            Some(ms) => format!("{verb} {}", format_point(millis_to_local(ms), now, true)),
            // 没有 last_fired 时跟着徽标走，别跟「已完成」的徽标唱反调。
            None => badge.to_string(),
        }
    } else if !reminder.enabled {
        match &reminder.schedule {
            Schedule::Delay { .. } => "暂停 · 启用后从当前时间重新计时".to_string(),
            Schedule::At { fire_at_ms } => {
                format!(
                    "暂停 · {}",
                    format_point(millis_to_local(*fire_at_ms), now, false)
                )
            }
            Schedule::Cron { .. } => "暂停 · 启用后从下一周期继续".to_string(),
            Schedule::Someday { .. } => "已暂停".to_string(),
        }
    } else {
        match next_fire_display(reminder, now) {
            Some(text) => text,
            None => "等待下一周期".to_string(),
        }
    };

    let fired_at_text = reminder
        .last_fired_at_ms
        .map(|ms| format_point(millis_to_local(ms), now, false))
        .unwrap_or_default();
    let scheduled_text = snooze_pending_ms(reminder, now_ms(now))
        .filter(|_| reminder.enabled)
        .map(|ms| format_point(millis_to_local(ms), now, true))
        .unwrap_or_else(|| match &reminder.schedule {
            Schedule::Delay { fire_at_ms, .. } | Schedule::At { fire_at_ms } => {
                format_point(millis_to_local(*fire_at_ms), now, false)
            }
            Schedule::Cron { .. } | Schedule::Someday { .. } => String::new(),
        });
    // 相对时间：仅对已启用且确有下一次触发的提醒给出（概览「下一次提醒」大字）。
    let distance_text = if reminder.enabled && reminder.status != Status::Fired {
        let next_at: Option<DateTime<Local>> =
            if let Some(until) = snooze_pending_ms(reminder, now_ms(now)) {
                Some(millis_to_local(until))
            } else {
                match &reminder.schedule {
                    Schedule::Delay { fire_at_ms, .. } | Schedule::At { fire_at_ms } => {
                        Some(millis_to_local(*fire_at_ms))
                    }
                    Schedule::Cron { .. } => next_occurrence_ms(reminder).map(millis_to_local),
                    Schedule::Someday { .. } => None,
                }
            };
        next_at
            .filter(|at| *at > now)
            .map(|at| format_distance(now, at))
            .unwrap_or_default()
    } else {
        String::new()
    };

    ListText {
        summary,
        when_text,
        badge: badge.to_string(),
        badge_kind: badge_kind.to_string(),
        fired_at_text,
        scheduled_text,
        distance_text,
        priority: reminder.priority.label().to_string(),
        priority_kind: match reminder.priority {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
            Priority::Urgent => "urgent",
        }
        .to_string(),
    }
}

fn next_fire_display(reminder: &Reminder, now: DateTime<Local>) -> Option<String> {
    match &reminder.schedule {
        Schedule::Delay { fire_at_ms, .. } => {
            Some(format_point(millis_to_local(*fire_at_ms), now, true))
        }
        Schedule::At { fire_at_ms } => Some(format_point(millis_to_local(*fire_at_ms), now, false)),
        Schedule::Cron { .. } => {
            let next = next_occurrence_ms(reminder)?;
            Some(format_point(millis_to_local(next), now, false))
        }
        Schedule::Someday { .. } => None,
    }
}

pub fn format_point(target: DateTime<Local>, now: DateTime<Local>, with_seconds: bool) -> String {
    let clock = if with_seconds && target.second() != 0 {
        target.format("%H:%M:%S").to_string()
    } else {
        target.format("%H:%M").to_string()
    };
    let today = now.date_naive();
    let day = target.date_naive();
    if day == today {
        format!("今天 {clock}")
    } else if day == today + Duration::days(1) {
        format!("明天 {clock}")
    } else if day == today - Duration::days(1) {
        format!("昨天 {clock}")
    } else if target.year() == now.year() {
        format!("{} {clock}", target.format("%m-%d"))
    } else {
        format!("{} {clock}", target.format("%Y-%m-%d"))
    }
}

pub fn format_preview_line<Tz: TimeZone>(target: DateTime<Tz>, now_year: i32) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let weekday = match target.weekday() {
        chrono::Weekday::Mon => "周一",
        chrono::Weekday::Tue => "周二",
        chrono::Weekday::Wed => "周三",
        chrono::Weekday::Thu => "周四",
        chrono::Weekday::Fri => "周五",
        chrono::Weekday::Sat => "周六",
        chrono::Weekday::Sun => "周日",
    };
    if target.year() == now_year {
        format!("{} {weekday}", target.format("%m-%d %H:%M"))
    } else {
        format!("{} {weekday}", target.format("%Y-%m-%d %H:%M"))
    }
}

pub fn format_distance(from: DateTime<Local>, to: DateTime<Local>) -> String {
    let secs = (to - from).num_seconds();
    if secs <= 0 {
        return "已到点".to_string();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days} 天"));
    }
    if hours > 0 {
        parts.push(format!("{hours} 小时"));
    }
    if minutes > 0 || parts.is_empty() {
        parts.push(format!("{minutes} 分钟"));
    }
    format!("{}后", parts.join(" "))
}

/// 弹窗里「下次提醒」的推荐值：基于当前时间算下一个合适的时点，并说明怎么来的。
///
/// 之前弹窗里写死一个「明早 9:00」，下午三点弹出来的提醒点它要等十几个小时，
/// 而它的实际计算还差几分钟（用的是「到今天 9 点的分钟数」再硬加一天）。
/// 这里改成按当前时间推荐：工作时段内取下一个半点，时段外推到下一个 09:00。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnoozeSuggestion {
    /// 距现在多少分钟；给「稍后」用，至少 1。
    pub minutes: u32,
    /// 目标时间的短文案，例如「今天 10:30」「明天 09:00」。
    pub label: String,
    /// 计算依据，弹窗里直接展示，让用户知道这个点是怎么来的。
    pub basis: String,
}

/// 工作时段：区间内按半点顺延，区间外一律推到下一个 09:00。
pub const WORK_START_HOUR: u32 = 9;
pub const WORK_END_HOUR: u32 = 18;
/// 推荐值至少要比现在晚这么多分钟，否则「稍后」刚设完就响，等于没设。
const MIN_SUGGEST_GAP_MINUTES: i64 = 15;

/// 按当前时间推荐下一次提醒的时点。
pub fn suggest_next_point(now: DateTime<Local>) -> SnoozeSuggestion {
    let start = at_clock(now.date_naive(), WORK_START_HOUR, 0);
    let end = at_clock(now.date_naive(), WORK_END_HOUR, 0);
    let next_start = at_clock(now.date_naive() + Duration::days(1), WORK_START_HOUR, 0);
    // 已经下班：下一个工作时段起点，也就是明天 09:00。
    // 其余情况（还没上班 / 正在上班）统一走「至少 15 分钟后的第一个半点」，
    // 再拿开工点兜底——否则 08:59 会推荐出 09:00 这种「一分钟后再响」的点。
    let target = if now >= end {
        next_start
    } else {
        let earliest = now + Duration::minutes(MIN_SUGGEST_GAP_MINUTES);
        let mut candidate = ceil_to_half_hour(earliest);
        if candidate < start {
            candidate = start;
        }
        // 顺延出工作时段就没意义了：与其 18:30 再弹一次，不如等明天开工。
        if candidate >= end {
            candidate = next_start;
        }
        candidate
    };
    let minutes = (target - now).num_minutes().max(1);
    let label = format_point(target, now, false);
    let window = format!("{:02}:00–{:02}:00", WORK_START_HOUR, WORK_END_HOUR);
    let basis = if now < start {
        format!(
            "依据：现在 {} 早于工作时段 {}，取最近的可用点 {}",
            now.format("%H:%M"),
            window,
            target.format("%H:%M")
        )
    } else if now >= end {
        format!(
            "依据：现在 {} 已过工作时段 {}，取下一个开工点 明天 {:02}:00",
            now.format("%H:%M"),
            window,
            WORK_START_HOUR
        )
    } else {
        format!(
            "依据：工作时段 {} 内，取 15 分钟后的下一个整点或半点 {}",
            window,
            target.format("%H:%M")
        )
    };
    SnoozeSuggestion {
        minutes: u32::try_from(minutes).unwrap_or(1).max(1),
        label,
        basis,
    }
}

/// 把某个本地日期的 H:00 转成时刻；夏令时跳过或重复时退到最近的有效时刻。
fn at_clock(day: chrono::NaiveDate, hour: u32, minute: u32) -> DateTime<Local> {
    let naive = day
        .and_hms_opt(hour, minute, 0)
        .unwrap_or_else(|| day.and_hms_opt(0, 0, 0).expect("日期合法"));
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(value) | chrono::LocalResult::Ambiguous(value, _) => value,
        // 这个钟点在时区切换时不存在（例如 02:30 被跳过）：往后挪一小时再试。
        chrono::LocalResult::None => Local
            .from_local_datetime(&(naive + Duration::hours(1)))
            .single()
            .unwrap_or_else(|| {
                Local
                    .from_local_datetime(&(naive + Duration::hours(2)))
                    .unwrap()
            }),
    }
}

/// 向上取整到下一个整点或半点。
fn ceil_to_half_hour(at: DateTime<Local>) -> DateTime<Local> {
    let minute = at.minute();
    let second = at.second();
    let base = at
        .with_second(0)
        .and_then(|value| value.with_nanosecond(0))
        .unwrap_or(at);
    let step = if minute < 30 {
        30 - minute
    } else {
        60 - minute
    };
    // 正好落在整点/半点且没有余秒时不再往前推一格。
    let bumped = if second == 0 && (minute == 0 || minute == 30) {
        base
    } else {
        base + Duration::minutes(i64::from(step))
    };
    at_clock(bumped.date_naive(), bumped.hour(), bumped.minute())
}

/// 概览「今天时间线」里的一行。kind：fired / snooze / missed / pending / now。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEntry {
    pub at_ms: i64,
    pub time_text: String,
    pub title: String,
    pub status: String,
    pub kind: String,
    pub is_next: bool,
}

/// 汇总今天 0 点到 24 点之间所有会触发的时点（含已触发 / 已错过 / 已稍后），
/// 过去的排在前面，未来的排在后面，第一个未来项标记为 is_next。
pub fn today_timeline(reminders: &[Reminder], now: DateTime<Local>) -> Vec<TimelineEntry> {
    let start = local_day_start(now);
    let end = start + Duration::days(1);
    let start_ms = local_to_millis(start);
    let end_ms = local_to_millis(end);
    let now_ms = local_to_millis(now);

    let mut entries: Vec<TimelineEntry> = Vec::new();
    // 同一个表达式往往被多条提醒共用，按表达式缓存解析结果，避免每条都重新 parse_cron。
    let mut cron_cache: std::collections::HashMap<&str, Cron> = std::collections::HashMap::new();
    for reminder in reminders {
        let mut push = |at_ms: i64, kind: &str, status: &str| {
            if at_ms < start_ms || at_ms >= end_ms {
                return;
            }
            let time_text = millis_to_local(at_ms).format("%H:%M").to_string();
            entries.push(TimelineEntry {
                at_ms,
                time_text,
                title: reminder.title.clone(),
                status: status.to_string(),
                kind: kind.to_string(),
                is_next: false,
            });
        };
        // 已被推迟到今天的触发点（过期的稍后不算推迟，它已经到期了）。
        if reminder.enabled {
            if let Some(until) = snooze_pending_ms(reminder, now_ms) {
                push(until, "snooze", "已稍后");
            }
        }
        match &reminder.schedule {
            Schedule::Delay { fire_at_ms, .. } | Schedule::At { fire_at_ms } => {
                let fired = reminder
                    .last_fired_at_ms
                    .map(|fired| fired >= *fire_at_ms)
                    .unwrap_or(false);
                let (kind, status) = if fired {
                    ("fired", "已触发")
                } else if *fire_at_ms <= now_ms {
                    ("missed", "已错过")
                } else {
                    ("pending", "待触发")
                };
                push(*fire_at_ms, kind, status);
            }
            // 待办没有触发点，不进「今天时间线」。
            Schedule::Someday { .. } => {}
            Schedule::Cron { expression, .. } => {
                if !cron_cache.contains_key(expression.as_str()) {
                    match parse_cron(expression) {
                        Ok(parsed) => {
                            cron_cache.insert(expression.as_str(), parsed);
                        }
                        Err(_) => continue,
                    }
                }
                let cron = &cron_cache[expression.as_str()];
                let mut cursor = if reminder.created_at_ms > start_ms {
                    millis_to_local(reminder.created_at_ms)
                } else {
                    start
                };
                for _ in 0..64 {
                    let Ok(next) = cron.find_next_occurrence(&cursor, false) else {
                        break;
                    };
                    if next >= end {
                        break;
                    }
                    let at_ms = local_to_millis(next);
                    let fired = reminder
                        .last_fired_at_ms
                        .map(|fired| fired >= at_ms)
                        .unwrap_or(false);
                    let (kind, status) = if fired {
                        ("fired", "已触发")
                    } else if at_ms <= now_ms {
                        ("missed", "已错过")
                    } else {
                        ("pending", "待触发")
                    };
                    push(at_ms, kind, status);
                    cursor = next + Duration::seconds(1);
                }
            }
        }
    }
    entries.sort_by_key(|entry| entry.at_ms);

    // 第一个未来项就是「下一次提醒」，展示相对时间。
    if let Some(next) = entries.iter_mut().find(|entry| entry.at_ms > now_ms) {
        next.is_next = true;
        next.status = format_distance(now, millis_to_local(next.at_ms));
    }

    // 条目太多时做窗口截断：过去保留最近 4 条，未来保留最近 8 条。
    if entries.len() > 12 {
        let past_end = entries
            .iter()
            .position(|entry| entry.at_ms > now_ms)
            .unwrap_or(entries.len());
        let (past, future) = entries.split_at(past_end);
        let past_from = past.len().saturating_sub(4);
        let future_to = future.len().min(8);
        let mut kept: Vec<TimelineEntry> = past[past_from..].to_vec();
        kept.extend_from_slice(&future[..future_to]);
        entries = kept;
    }

    // 在「现在」的位置插入分割线：过去与未来都存在时才有意义。
    if entries.iter().any(|entry| entry.at_ms > now_ms) {
        let at = entries
            .iter()
            .position(|entry| entry.at_ms > now_ms)
            .unwrap_or(entries.len());
        entries.insert(
            at,
            TimelineEntry {
                at_ms: now_ms,
                time_text: now.format("%H:%M").to_string(),
                title: String::new(),
                status: "现在".to_string(),
                kind: "now".to_string(),
                is_next: false,
            },
        );
    }
    entries
}

/// 概览「最近记录」里的一行。kind：ok / warn / danger。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordEntry {
    pub time_text: String,
    pub title: String,
    pub status: String,
    pub kind: String,
}

/// 列表「按时间」排列时的分组：待触发的按下次触发时间分今天 / 明天 / 本周（2-7 天）/ 更远，
/// 已停用、已触发未确认、已完成的各归一组。分组标识和「按状态」那套共用。
pub fn time_bucket(reminder: &Reminder, now: DateTime<Local>) -> &'static str {
    // 待办不按时间分档：勾掉之前一直在「待办」组里，勾掉进「待办 · 已完成」。
    if matches!(reminder.schedule, Schedule::Someday { .. }) {
        return if reminder.acknowledged_at_ms.is_some() {
            "todo-done"
        } else {
            "todo"
        };
    }
    if !reminder.enabled {
        return "paused";
    }
    if reminder.status == Status::Fired {
        return if reminder.acknowledged_at_ms.is_some() {
            "done"
        } else {
            "fired"
        };
    }
    // 用 next_occurrence_ms 而不是 next_wake：后者把「提前提醒点」也算进唤醒时间，
    // 于是同一条明天 9 点的提醒会因为它自己的提前量（提前 10 小时 → 提前点落在今天）
    // 在「今天」和「明天」两组之间跳。分组要看真实触发点。
    let Some(next_ms) = next_occurrence_ms(reminder) else {
        return "later";
    };
    let next = millis_to_local(next_ms);
    match (next.date_naive() - now.date_naive()).num_days() {
        ..=0 => "today",
        1 => "tomorrow",
        2..=7 => "week",
        _ => "later",
    }
}

/// 用每条提醒的最近一次触发时间拼出最近记录，最多 4 条。
pub fn recent_records(reminders: &[Reminder], now: DateTime<Local>) -> Vec<RecordEntry> {
    let mut fired: Vec<(i64, RecordEntry)> = Vec::new();
    for reminder in reminders {
        let Some(ms) = reminder.last_fired_at_ms else {
            continue;
        };
        let (status, kind) = if reminder.snooze_count > 0 {
            ("已稍后", "warn")
        } else {
            ("已确认", "ok")
        };
        let at = millis_to_local(ms);
        fired.push((
            ms,
            RecordEntry {
                time_text: format_point(at, now, false),
                title: reminder.title.clone(),
                status: status.to_string(),
                kind: kind.to_string(),
            },
        ));
    }
    // 按时间戳排，不能按 time_text 排：后者是「今天 09:00」「昨天 22:00」这类
    // 渲染后的文字，字典序下「昨天…」会排到「今天…」前面，跨天顺序错乱。
    fired.sort_by(|left, right| right.0.cmp(&left.0));
    fired.truncate(4);
    let mut out = Vec::new();
    for (_, entry) in fired {
        out.push(entry);
    }
    out
}

fn local_day_start(now: DateTime<Local>) -> DateTime<Local> {
    let naive = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap_or_else(|| now.naive_local());
    Local.from_local_datetime(&naive).single().unwrap_or(now)
}

fn local_to_millis(time: DateTime<Local>) -> i64 {
    time.timestamp_millis()
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::model::{Schedule, Status, REMINDER_CAP};
    use chrono::TimeZone;

    fn fixed(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(y, m, d, h, mi, s)
            .single()
            .expect("valid")
    }

    /// 调度对待办完全免疫：不唤醒、不到期、不提前。
    #[test]
    fn scheduler_ignores_todos() {
        let now = fixed(2026, 10, 27, 12, 0, 0);
        let todo = sample(
            Schedule::Someday {
                start_at_ms: None,
                due_at_ms: None,
            },
            true,
            Status::Pending,
        );
        assert_eq!(next_wake(std::slice::from_ref(&todo), now), None);
        assert!(due_reminders(std::slice::from_ref(&todo), now).is_empty());
        assert!(early_reminders(std::slice::from_ref(&todo), now).is_empty());
        assert_eq!(next_occurrence_ms(&todo), None);
        assert_eq!(time_bucket(&todo, now), "todo");

        // 文案：无时间 / 今天到期 / 已逾期。
        let text = list_texts(&todo, now);
        assert_eq!(text.badge, "待办");
        assert_eq!(text.badge_kind, "todo");
        assert_eq!(text.when_text, "无时间");
        assert_eq!(text.summary, "待办");

        let due_today = sample(
            Schedule::Someday {
                start_at_ms: None,
                due_at_ms: Some(local_to_millis(now)),
            },
            true,
            Status::Pending,
        );
        assert_eq!(list_texts(&due_today, now).when_text, "今天到期");

        let overdue = sample(
            Schedule::Someday {
                start_at_ms: None,
                due_at_ms: Some(local_to_millis(now - Duration::days(3))),
            },
            true,
            Status::Pending,
        );
        assert_eq!(list_texts(&overdue, now).when_text, "已逾期 3 天");

        // 勾选后：进「待办 · 已完成」，带完成时间。
        let mut done = overdue;
        done.acknowledged_at_ms = Some(local_to_millis(now));
        let text = list_texts(&done, now);
        assert_eq!(text.badge, "已完成");
        assert_eq!(text.badge_kind, "todo-done");
        assert!(text.when_text.starts_with("完成于"));

        // 一整页待办也不该把调度线程吵醒。
        let todos: Vec<Reminder> = (0..50)
            .map(|_| {
                sample(
                    Schedule::Someday {
                        start_at_ms: None,
                        due_at_ms: None,
                    },
                    true,
                    Status::Pending,
                )
            })
            .collect();
        assert_eq!(next_wake(&todos, now), None);
    }

    fn sample(schedule: Schedule, enabled: bool, status: Status) -> Reminder {
        Reminder {
            id: "a".into(),
            title: "t".into(),
            body: String::new(),
            schedule,
            completed_at_ms: None,
            completion_count: 0,
            sound_enabled: true,
            sound_path: None,
            enabled,
            status,
            created_at_ms: 0,
            updated_at_ms: 0,
            last_fired_at_ms: None,
            last_occurrence_ms: None,
            snooze_until_ms: None,
            snooze_count: 0,
            early_minutes: 0,
            early_notice_sent_ms: None,
            occurrence_count: 0,
            skip_occurrence_ms: None,
            acknowledged_at_ms: None,
            tag: None,
            deleted_at_ms: None,
            priority: Priority::Normal,
            max_snooze: None,
            action: None,
            action_auto: false,
        }
    }

    /// 推荐值要跟着当前时间走：工作时段内顺延到半点，时段外推到下一个开工点。
    #[test]
    fn suggest_next_point_follows_work_hours() {
        // 工作时段内：从「现在 + 15 分钟」往上取最近的整点/半点。
        let got = suggest_next_point(fixed(2026, 10, 20, 10, 5, 0));
        assert_eq!(got.label, "今天 10:30", "10:05 → 下一个半点 10:30");
        assert_eq!(got.minutes, 25);
        assert!(
            got.basis.contains("10:30"),
            "依据里要写出取到的点：{}",
            got.basis
        );

        // 刚好落在半点上：再加 15 分钟就跨到下一格，不能原地不动。
        let got = suggest_next_point(fixed(2026, 10, 20, 10, 30, 0));
        assert_eq!(got.label, "今天 11:00", "10:30 → 11:00，避免立刻再响");

        // 还差几分钟就到半点：也要跨过去，保证至少 15 分钟间隔。
        let got = suggest_next_point(fixed(2026, 10, 20, 10, 20, 0));
        assert_eq!(
            got.label, "今天 11:00",
            "10:20 距 10:30 只剩 10 分钟，取 11:00"
        );

        // 上班前：等今天开工。
        let got = suggest_next_point(fixed(2026, 10, 20, 7, 40, 0));
        assert_eq!(got.label, "今天 09:00");
        assert_eq!(got.minutes, 80);

        // 下班后：等明天开工，而不是「再加一天」那种差几分钟的算法。
        let got = suggest_next_point(fixed(2026, 10, 20, 23, 6, 0));
        assert_eq!(got.label, "明天 09:00");
        assert_eq!(got.minutes, 9 * 60 + 54, "23:06 到明天 09:00 是 594 分钟");
        assert!(got.basis.contains("已过工作时段"), "依据：{}", got.basis);

        // 临近下班：顺延出工作时段就没意义，直接推到明天开工。
        let got = suggest_next_point(fixed(2026, 10, 20, 17, 55, 0));
        assert_eq!(got.label, "明天 09:00", "17:55 + 15 分钟已过 18:00");
    }

    /// 跨天时「明天 / 后天」要说清楚，分钟数不能算少。
    #[test]
    fn suggest_next_point_never_lands_in_the_past() {
        for (hour, minute) in [
            (0u32, 0u32),
            (8, 59),
            (9, 0),
            (12, 0),
            (17, 45),
            (18, 0),
            (23, 59),
        ] {
            let now = fixed(2026, 10, 20, hour, minute, 0);
            let got = suggest_next_point(now);
            assert!(
                got.minutes >= 1,
                "{hour}:{minute} 的推荐值分钟数异常：{got:?}"
            );
            assert!(
                got.minutes > 24 * 60 || got.minutes >= 15,
                "{hour}:{minute} 推荐得太近：{got:?}"
            );
        }
    }

    /// 「按时间」排列时的分档：今天 / 明天 / 本周 / 更远，停用与已完成各归一组。
    #[test]
    fn time_bucket_splits_by_next_occurrence() {
        let now = fixed(2026, 10, 20, 10, 0, 0);
        let at = |day: u32, hour: u32| {
            sample(
                Schedule::At {
                    fire_at_ms: fixed(2026, 10, day, hour, 0, 0).timestamp_millis(),
                },
                true,
                Status::Pending,
            )
        };

        assert_eq!(time_bucket(&at(20, 23), now), "today", "当天还没到的算今天");
        assert_eq!(time_bucket(&at(21, 9), now), "tomorrow", "隔一天是明天");
        assert_eq!(time_bucket(&at(23, 9), now), "week", "3 天后算本周");
        assert_eq!(time_bucket(&at(27, 9), now), "week", "正好 7 天仍算本周");
        assert_eq!(time_bucket(&at(28, 9), now), "later", "超过 7 天算更远");

        let mut paused = at(20, 23);
        paused.enabled = false;
        assert_eq!(time_bucket(&paused, now), "paused", "停用不看时间");

        let mut fired = at(20, 9);
        fired.status = Status::Fired;
        assert_eq!(time_bucket(&fired, now), "fired", "触发了没确认是待处理");
        fired.acknowledged_at_ms = Some(now.timestamp_millis());
        assert_eq!(time_bucket(&fired, now), "done", "确认过的算已完成");
    }

    /// 一次性提醒触发后：点过「知道了」是已完成，直接关掉弹窗的只算已触发。
    #[test]
    fn fired_badge_splits_acknowledged_and_ignored() {
        let now = fixed(2026, 10, 20, 10, 0, 0);
        let mut item = sample(
            Schedule::At {
                fire_at_ms: now.timestamp_millis(),
            },
            true,
            Status::Fired,
        );
        let texts = list_texts(&item, now);
        assert_eq!(texts.badge, "已触发");
        assert_eq!(texts.badge_kind, "fired");

        item.acknowledged_at_ms = Some(now.timestamp_millis());
        let texts = list_texts(&item, now);
        assert_eq!(texts.badge, "已确认", "只点「知道了」是已确认，不是已完成");
        assert_eq!(texts.badge_kind, "done");
        assert!(item.acknowledged_on(now));
        assert!(!item.acknowledged_on(fixed(2026, 10, 21, 10, 0, 0)));

        // 按下「已完成」：徽标升为已完成，时间副词跟着变。
        item.last_fired_at_ms = Some((now - Duration::minutes(1)).timestamp_millis());
        item.completed_at_ms = Some(now.timestamp_millis());
        let texts = list_texts(&item, now);
        assert_eq!(texts.badge, "已完成");
        assert!(texts.when_text.starts_with("完成于"));

        // 重复提醒的完成次数进摘要行。
        item.completion_count = 12;
        item.schedule = Schedule::Cron {
            expression: "0 9 * * 1-5".into(),
            end_date_ms: None,
            max_occurrences: None,
        };
        let texts = list_texts(&item, now);
        assert!(texts.summary.contains("已完成 12 次"), "{}", texts.summary);

        // 下一次触发过后，完成记录退为历史：徽标回到「已确认」，副词变回「已于」。
        item.last_fired_at_ms = Some(now.timestamp_millis());
        let texts = list_texts(&item, now);
        assert_eq!(texts.badge, "已确认");
        assert!(texts.when_text.starts_with("已于"));
    }

    #[test]
    fn centers_primary_and_negative_monitor() {
        assert_eq!(center_on_monitor(0, 0, 1920, 1080, 400, 300, 0), (760, 390));
        assert_eq!(
            center_on_monitor(-1920, 0, 1920, 1080, 400, 300, 0),
            (-1160, 390)
        );
        let (x, y) = center_on_monitor(0, 0, 800, 600, 400, 300, 5);
        assert!(x >= 0 && y >= 0);
        assert!(x + 400 <= 800);
        assert!(y + 300 <= 600);
    }

    #[test]
    fn window_larger_than_monitor_stays_at_origin() {
        assert_eq!(center_on_monitor(10, 20, 100, 80, 400, 300, 3), (10, 20));
    }

    #[test]
    fn one_shot_due_only_when_armed_and_time_reached() {
        let now = fixed(2026, 10, 17, 12, 0, 0);
        let past = now_ms(now - Duration::minutes(1));
        let future = now_ms(now + Duration::minutes(5));
        let due = sample(Schedule::At { fire_at_ms: past }, true, Status::Pending);
        assert!(due_reminders(&[due], now)[0].late);
        let waiting = sample(Schedule::At { fire_at_ms: future }, true, Status::Pending);
        assert!(due_reminders(&[waiting], now).is_empty());
        let paused = sample(
            Schedule::Delay {
                minutes: 5,
                fire_at_ms: past,
            },
            false,
            Status::Pending,
        );
        assert!(due_reminders(&[paused], now).is_empty());
        let fired = sample(Schedule::At { fire_at_ms: past }, true, Status::Fired);
        assert!(due_reminders(&[fired], now).is_empty());
    }

    #[test]
    fn cron_fires_once_and_collapses_missed_slots() {
        let now = fixed(2026, 10, 17, 12, 0, 10);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(fixed(2026, 10, 17, 8, 0, 0));
        reminder.last_occurrence_ms = Some(reminder.created_at_ms);
        let hits = due_reminders(&[reminder.clone()], now);
        assert_eq!(hits.len(), 1);
        let shown = millis_to_local(hits[0].occurrence_ms);
        assert_eq!(shown.hour(), 12);
        assert_eq!(shown.minute(), 0);
        assert!(hits[0].missed >= 1);

        reminder.last_occurrence_ms = Some(hits[0].occurrence_ms);
        assert!(due_reminders(&[reminder], now).is_empty());
    }

    #[test]
    fn fresh_cron_does_not_backfill_before_save() {
        let now = fixed(2026, 10, 17, 12, 30, 0);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "* * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(now);
        reminder.last_occurrence_ms = Some(now_ms(now));
        assert!(due_reminders(&[reminder], now).is_empty());
    }

    #[test]
    fn snooze_waits_then_fires_a_one_shot_again() {
        let now = fixed(2026, 10, 17, 12, 0, 0);
        let mut reminder = sample(
            Schedule::At {
                fire_at_ms: now_ms(now - Duration::hours(1)),
            },
            false,
            Status::Fired,
        );
        crate::validate::arm_snooze(&mut reminder, 15, now).unwrap();
        assert!(due_reminders(&[reminder.clone()], now).is_empty());
        // 自定义时长：任意分钟数都收，只有越界才拒绝。
        assert!(crate::validate::arm_snooze(&mut reminder.clone(), 7, now).is_ok());
        assert!(crate::validate::arm_snooze(&mut reminder.clone(), 0, now).is_err());
        assert!(crate::validate::arm_snooze(
            &mut reminder.clone(),
            crate::validate::SNOOZE_MAX + 1,
            now
        )
        .is_err());
        let later = now + Duration::minutes(15);
        let hits = due_reminders(&[reminder.clone()], later);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snooze);
        crate::validate::finish_snooze(&mut reminder, later);
        assert_eq!(reminder.status, Status::Fired);
        assert!(!reminder.enabled);
        assert!(reminder.snooze_until_ms.is_none());
        assert!(due_reminders(&[reminder], later).is_empty());
    }

    /// 次数上限：拖满 max_snooze 次后不再允许稍后，且不限次数时永远可以拖。
    #[test]
    fn snooze_stops_at_max_snooze() {
        let now = fixed(2026, 10, 17, 12, 0, 0);
        let mut reminder = sample(
            Schedule::At {
                fire_at_ms: now_ms(now - Duration::hours(1)),
            },
            false,
            Status::Fired,
        );
        reminder.max_snooze = Some(2);
        assert_eq!(reminder.snooze_remaining(), Some(2));
        assert!(reminder.can_snooze());

        crate::validate::arm_snooze(&mut reminder, 5, now).unwrap();
        assert_eq!(reminder.snooze_count, 1);
        assert_eq!(reminder.snooze_remaining(), Some(1));
        crate::validate::arm_snooze(&mut reminder, 5, now).unwrap();
        assert_eq!(reminder.snooze_remaining(), Some(0));
        assert!(!reminder.can_snooze());
        let error = crate::validate::arm_snooze(&mut reminder, 5, now).unwrap_err();
        assert!(error.contains("最多稍后 2 次"), "提示要说清上限：{error}");

        // 上限 0 等于完全不给稍后。
        let mut never = reminder.clone();
        never.max_snooze = Some(0);
        never.snooze_count = 0;
        assert!(!never.can_snooze());

        // 不设上限时一直可以拖。
        let mut endless = reminder.clone();
        endless.max_snooze = None;
        endless.snooze_count = 999;
        assert!(endless.can_snooze());
        assert_eq!(endless.snooze_remaining(), None);
    }

    #[test]
    fn snoozed_cron_does_not_dump_missed_slots() {
        let now = fixed(2026, 10, 17, 12, 0, 0);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(now - Duration::hours(5));
        reminder.last_occurrence_ms = Some(reminder.created_at_ms);
        crate::validate::arm_snooze(&mut reminder, 30, now).unwrap();
        assert!(due_reminders(std::slice::from_ref(&reminder), now).is_empty());
        let later = now + Duration::minutes(30);
        let hits = due_reminders(std::slice::from_ref(&reminder), later);
        assert!(hits[0].snooze);
        crate::validate::finish_snooze(&mut reminder, later);
        assert!(reminder.enabled);
        assert_eq!(reminder.status, Status::Recurring);
        assert!(due_reminders(std::slice::from_ref(&reminder), later).is_empty());
    }

    #[test]
    fn sleep_wake_backfills_a_much_later_one_shot_and_rechecks_immediately() {
        let scheduled = fixed(2026, 10, 17, 9, 0, 0);
        let wake = fixed(2026, 10, 17, 18, 30, 0); // 电脑睡了 9.5 小时
        let reminder = sample(
            Schedule::At {
                fire_at_ms: now_ms(scheduled),
            },
            true,
            Status::Pending,
        );
        let hits = due_reminders(std::slice::from_ref(&reminder), wake);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].late, "唤醒时已过点，应标记为错过");
        assert_eq!(
            hits[0].occurrence_ms,
            now_ms(scheduled),
            "补发仍显示原定时刻"
        );
        // 调度线程不该再长睡：过期的提醒应让下一次唤醒立刻返回 now。
        assert_eq!(next_wake(std::slice::from_ref(&reminder), wake), Some(wake));
    }

    #[test]
    fn offline_minute_cron_collapses_to_latest_and_caps_the_count() {
        let origin = fixed(2026, 10, 10, 9, 0, 0);
        let now = origin + Duration::days(5);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "* * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(origin);
        reminder.last_occurrence_ms = Some(now_ms(origin));
        let hits = due_reminders(std::slice::from_ref(&reminder), now);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].missed, 100, "长期离线后错过次数封顶，不逐条补发");
        let at = millis_to_local(hits[0].occurrence_ms);
        assert!(
            at <= now && now - at < Duration::seconds(60),
            "只取最近一次"
        );
    }

    #[test]
    fn clock_jump_backward_does_not_fire_a_pending_one_shot_early() {
        let armed = fixed(2026, 10, 17, 12, 0, 0);
        let reminder = sample(
            Schedule::At {
                fire_at_ms: now_ms(armed),
            },
            true,
            Status::Pending,
        );
        let earlier = armed - Duration::hours(1); // 手动把时间往回调了一小时
        assert!(due_reminders(std::slice::from_ref(&reminder), earlier).is_empty());
        assert_eq!(
            next_wake(std::slice::from_ref(&reminder), earlier),
            Some(armed),
            "回拨后应等到原定时刻，而不是立刻触发"
        );
        assert_eq!(
            due_reminders(std::slice::from_ref(&reminder), armed).len(),
            1
        );
    }

    #[test]
    fn clock_jump_forward_marks_the_one_shot_late() {
        let armed = fixed(2026, 10, 17, 12, 0, 0);
        let reminder = sample(
            Schedule::At {
                fire_at_ms: now_ms(armed),
            },
            true,
            Status::Pending,
        );
        let jumped = armed + Duration::hours(2); // 手动把时间调快了两小时
        let hits = due_reminders(std::slice::from_ref(&reminder), jumped);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].late);
    }

    #[test]
    fn early_window_fires_once_and_the_real_fire_still_happens() {
        let fire = fixed(2026, 10, 17, 12, 0, 0);
        let mut reminder = sample(
            Schedule::At {
                fire_at_ms: now_ms(fire),
            },
            true,
            Status::Pending,
        );
        reminder.early_minutes = 10;
        // 提前窗口（11:50）之前不弹。
        assert!(early_reminders(
            std::slice::from_ref(&reminder),
            fire - Duration::minutes(11)
        )
        .is_empty());
        // 进入窗口弹一次。
        let hits = early_reminders(
            std::slice::from_ref(&reminder),
            fire - Duration::minutes(10),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].occurrence_ms, now_ms(fire));
        assert_eq!(hits[0].early_minutes, 10);
        // 窗口内不触发真实提醒。
        assert!(due_reminders(
            std::slice::from_ref(&reminder),
            fire - Duration::minutes(10)
        )
        .is_empty());
        // 标记后同一触发点不再弹。
        crate::validate::mark_early_sent(&mut reminder, now_ms(fire), fire - Duration::minutes(10));
        assert!(
            early_reminders(std::slice::from_ref(&reminder), fire - Duration::minutes(9))
                .is_empty()
        );
        // 到点后提前提醒不再补，真实提醒照常。
        assert!(early_reminders(std::slice::from_ref(&reminder), fire).is_empty());
        assert_eq!(
            due_reminders(std::slice::from_ref(&reminder), fire).len(),
            1
        );
    }

    #[test]
    fn early_skips_zero_minutes_paused_fired_and_snoozed() {
        let fire = fixed(2026, 10, 17, 12, 0, 0);
        let in_window = fire - Duration::minutes(5);
        let zero = sample(
            Schedule::At {
                fire_at_ms: now_ms(fire),
            },
            true,
            Status::Pending,
        );
        assert!(early_reminders(std::slice::from_ref(&zero), in_window).is_empty());
        let mut paused = sample(
            Schedule::At {
                fire_at_ms: now_ms(fire),
            },
            false,
            Status::Pending,
        );
        paused.early_minutes = 10;
        assert!(early_reminders(std::slice::from_ref(&paused), in_window).is_empty());
        let mut fired = sample(
            Schedule::At {
                fire_at_ms: now_ms(fire),
            },
            true,
            Status::Fired,
        );
        fired.early_minutes = 10;
        assert!(early_reminders(std::slice::from_ref(&fired), in_window).is_empty());
        let mut snoozed = sample(
            Schedule::At {
                fire_at_ms: now_ms(fire),
            },
            true,
            Status::Pending,
        );
        snoozed.early_minutes = 10;
        snoozed.snooze_until_ms = Some(now_ms(fire + Duration::minutes(5)));
        assert!(early_reminders(std::slice::from_ref(&snoozed), in_window).is_empty());
    }

    #[test]
    fn early_uses_the_next_cron_occurrence() {
        let origin = fixed(2026, 10, 17, 11, 0, 0);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(origin);
        reminder.last_occurrence_ms = Some(now_ms(origin));
        reminder.early_minutes = 10;
        // 下一个整点是 12:00，提前窗口从 11:50 开始。
        assert!(early_reminders(
            std::slice::from_ref(&reminder),
            fixed(2026, 10, 17, 11, 49, 0)
        )
        .is_empty());
        let hits = early_reminders(
            std::slice::from_ref(&reminder),
            fixed(2026, 10, 17, 11, 50, 0),
        );
        assert_eq!(hits.len(), 1);
        let occurrence = millis_to_local(hits[0].occurrence_ms);
        assert_eq!((occurrence.hour(), occurrence.minute()), (12, 0));
        crate::validate::mark_early_sent(&mut reminder, hits[0].occurrence_ms, origin);
        assert!(early_reminders(
            std::slice::from_ref(&reminder),
            fixed(2026, 10, 17, 11, 55, 0)
        )
        .is_empty());
    }

    #[test]
    fn cron_stops_after_end_date_and_max_occurrences() {
        let origin = fixed(2026, 10, 17, 8, 0, 0);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: Some(now_ms(fixed(2026, 10, 17, 12, 0, 0))),
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(origin);
        reminder.last_occurrence_ms = Some(now_ms(origin));
        // 11:00 的触发点在结束日期前，正常弹。
        let hits = due_reminders(
            std::slice::from_ref(&reminder),
            fixed(2026, 10, 17, 11, 0, 10),
        );
        assert_eq!(hits.len(), 1);
        // 13:00 再看：最近一次触发点 13:00 已过结束时间 12:00，不弹。
        assert!(due_reminders(
            std::slice::from_ref(&reminder),
            fixed(2026, 10, 17, 13, 0, 10)
        )
        .is_empty());
        // 把已处理的触发点推进到 13:00 后，next_occurrence 应返回 None（下一个 14:00 超过结束日期）。
        reminder.last_occurrence_ms = Some(now_ms(fixed(2026, 10, 17, 13, 0, 0)));
        assert_eq!(
            next_occurrence_ms(&reminder),
            None,
            "下一个整点 14:00 超过结束日期"
        );

        // 次数限制：已触发 3 次、上限 3 次后不再弹。
        let mut capped = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: Some(3),
            },
            true,
            Status::Recurring,
        );
        capped.created_at_ms = now_ms(origin);
        capped.last_occurrence_ms = Some(now_ms(origin));
        capped.occurrence_count = 2;
        let later = fixed(2026, 10, 17, 9, 0, 10);
        assert_eq!(due_reminders(std::slice::from_ref(&capped), later).len(), 1);
        crate::validate::apply_fire(&mut capped, now_ms(fixed(2026, 10, 17, 9, 0, 0)), later);
        assert_eq!(capped.occurrence_count, 3);
        assert!(due_reminders(
            std::slice::from_ref(&capped),
            fixed(2026, 10, 17, 10, 0, 10)
        )
        .is_empty());
        assert_eq!(next_occurrence_ms(&capped), None);
    }

    #[test]
    fn next_wake_also_wakes_at_the_early_point() {
        let fire = fixed(2026, 10, 17, 12, 0, 0);
        let mut reminder = sample(
            Schedule::At {
                fire_at_ms: now_ms(fire),
            },
            true,
            Status::Pending,
        );
        reminder.early_minutes = 10;
        let early = fire - Duration::minutes(10);
        assert_eq!(
            next_wake(
                std::slice::from_ref(&reminder),
                fire - Duration::minutes(30)
            ),
            Some(early),
            "应先睡到提前点"
        );
        // 提前提醒已发出后，下一次唤醒回到真实触发点。
        reminder.early_notice_sent_ms = Some(now_ms(fire));
        assert_eq!(
            next_wake(std::slice::from_ref(&reminder), fire - Duration::minutes(9)),
            Some(fire)
        );
        // 提前点已过但还没发过：立刻唤醒去补弹。
        reminder.early_notice_sent_ms = None;
        assert_eq!(
            next_wake(std::slice::from_ref(&reminder), fire - Duration::minutes(8)),
            Some(fire - Duration::minutes(8))
        );
    }

    /// 分组要看真实触发点，不能被「提前提醒」的时间带跑：
    /// 同一条明天 9 点的提醒，无论提前量多大都该在「明天」组。
    #[test]
    fn time_bucket_ignores_the_early_notice_point() {
        let now = fixed(2026, 10, 20, 12, 0, 0);
        let tomorrow_9 = Local.with_ymd_and_hms(2026, 10, 21, 9, 0, 0).unwrap();
        let mut r = sample(
            Schedule::At {
                fire_at_ms: now_ms(tomorrow_9),
            },
            true,
            Status::Pending,
        );
        for early in [0u32, 10, 600] {
            r.early_minutes = early;
            assert_eq!(
                time_bucket(&r, now),
                "tomorrow",
                "提前 {early} 分钟不该改变分组（它是明天 9 点的提醒）"
            );
        }
    }

    /// 最近记录按时间倒序，跨天也要正确：不能拿「今天 09:00」「昨天 22:00」
    /// 这种渲染后的文字去排字典序。
    #[test]
    fn recent_records_orders_across_days_by_timestamp() {
        use crate::model::Priority;
        let now = fixed(2026, 10, 20, 12, 0, 0);
        // 触发时间依次变旧：今天 09:00 > 今天 08:00 > 昨天 22:00
        let at = |hours_ago: i64| now_ms(now - Duration::hours(hours_ago));
        let mut items = Vec::new();
        for (title, hours_ago) in [("今天09", 3i64), ("今天08", 4), ("昨天22", 14)] {
            let mut it = sample(
                Schedule::At {
                    fire_at_ms: at(hours_ago),
                },
                true,
                Status::Fired,
            );
            it.title = title.into();
            it.priority = Priority::Normal;
            it.last_fired_at_ms = Some(at(hours_ago));
            items.push(it);
        }
        let titles: Vec<String> = recent_records(&items, now)
            .iter()
            .map(|entry| entry.title.clone())
            .collect();
        assert_eq!(
            titles,
            vec![
                "今天09".to_string(),
                "今天08".to_string(),
                "昨天22".to_string()
            ],
            "最近记录必须由新到旧，不能让「昨天」排到「今天」前面"
        );
    }

    /// 过期却没被清掉的稍后，不能再当「正在稍后」展示：角标不该是「稍后」，
    /// 计划时间也不该显示那个早已过去的时间点。
    #[test]
    fn stale_snooze_is_not_shown_as_snoozing() {
        let now = fixed(2026, 10, 20, 12, 0, 0);
        let mut r = sample(
            Schedule::At {
                fire_at_ms: now_ms(now - Duration::hours(3)),
            },
            true,
            Status::Pending,
        );

        // 还没到点的稍后：确实是「稍后」。
        r.snooze_until_ms = Some(now_ms(now + Duration::minutes(30)));
        assert!(snooze_pending_ms(&r, now_ms(now)).is_some());
        assert_eq!(list_texts(&r, now).badge, "稍后");

        // 已经过点的稍后：字段还在，但不再算「正在稍后」。
        r.snooze_until_ms = Some(now_ms(now - Duration::minutes(30)));
        assert!(
            snooze_pending_ms(&r, now_ms(now)).is_none(),
            "过期的稍后必须当作不存在"
        );
        assert_ne!(
            list_texts(&r, now).badge,
            "稍后",
            "过期的稍后不能继续显示「稍后」角标"
        );
    }

    /// 移入回收站后，调度相关的所有入口都要当它不存在：
    /// 不弹、不提前、不推进跳过点，next_wake 也不能因残留的稍后时间忙转。
    #[test]
    fn deleted_reminders_are_invisible_to_scheduling() {
        let now = fixed(2026, 10, 17, 12, 0, 0);
        let past = now_ms(now - Duration::minutes(1));

        let mut due = sample(Schedule::At { fire_at_ms: past }, true, Status::Pending);
        due.deleted_at_ms = Some(past);
        assert!(due_reminders(std::slice::from_ref(&due), now).is_empty());

        let mut snoozed = sample(Schedule::At { fire_at_ms: past }, true, Status::Pending);
        snoozed.snooze_until_ms = Some(past);
        snoozed.deleted_at_ms = Some(past);
        // 稍后时间已过：不门控的话 due 会弹、next_wake 会立刻唤醒导致忙转。
        assert!(due_reminders(std::slice::from_ref(&snoozed), now).is_empty());
        assert_eq!(next_wake(std::slice::from_ref(&snoozed), now), None);

        let mut early = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        early.early_minutes = 5;
        early.created_at_ms = now_ms(fixed(2026, 10, 17, 8, 0, 0));
        early.last_occurrence_ms = Some(early.created_at_ms);
        early.deleted_at_ms = Some(past);
        assert!(early_reminders(std::slice::from_ref(&early), now).is_empty());

        let mut skipped = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        skipped.created_at_ms = now_ms(fixed(2026, 10, 17, 8, 0, 0));
        skipped.last_occurrence_ms = Some(skipped.created_at_ms);
        skipped.skip_occurrence_ms = Some(past);
        skipped.deleted_at_ms = Some(past);
        assert!(skipped_reminders(std::slice::from_ref(&skipped), now).is_empty());

        let mut waiting = sample(
            Schedule::At {
                fire_at_ms: now_ms(now + Duration::minutes(5)),
            },
            true,
            Status::Pending,
        );
        waiting.deleted_at_ms = Some(past);
        assert_eq!(next_wake(std::slice::from_ref(&waiting), now), None);
        assert_eq!(next_occurrence_ms(&waiting), None);
    }

    #[test]
    fn skip_occurrence_is_not_due_but_gets_advanced() {
        let origin = fixed(2026, 10, 17, 8, 0, 0);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(origin);
        reminder.last_occurrence_ms = Some(now_ms(origin));
        // 用户跳过 9:00 这次。
        reminder.skip_occurrence_ms = Some(now_ms(fixed(2026, 10, 17, 9, 0, 0)));

        // 9:00 到了：不弹，但出现在 skipped_reminders 里。
        let now = fixed(2026, 10, 17, 9, 0, 10);
        assert!(due_reminders(std::slice::from_ref(&reminder), now).is_empty());
        let skips = skipped_reminders(std::slice::from_ref(&reminder), now);
        assert_eq!(skips.len(), 1);
        assert_eq!(skips[0].occurrence_ms, now_ms(fixed(2026, 10, 17, 9, 0, 0)));

        // 推进后 10:00 正常弹。
        crate::validate::apply_skip(&mut reminder, skips[0].occurrence_ms, now);
        assert_eq!(reminder.skip_occurrence_ms, None);
        assert!(skipped_reminders(std::slice::from_ref(&reminder), now).is_empty());
        let hits = due_reminders(
            std::slice::from_ref(&reminder),
            fixed(2026, 10, 17, 10, 0, 10),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].occurrence_ms, now_ms(fixed(2026, 10, 17, 10, 0, 0)));
    }

    #[test]
    fn next_occurrence_hops_over_the_skipped_point() {
        let origin = fixed(2026, 10, 17, 8, 0, 0);
        let mut reminder = sample(
            Schedule::Cron {
                expression: "0 * * * *".into(),
                end_date_ms: None,
                max_occurrences: None,
            },
            true,
            Status::Recurring,
        );
        reminder.created_at_ms = now_ms(origin);
        reminder.last_occurrence_ms = Some(now_ms(origin));
        assert_eq!(
            next_occurrence_ms(&reminder),
            Some(now_ms(fixed(2026, 10, 17, 9, 0, 0)))
        );
        // 跳过 9:00 后，预告的「下一次」变成 10:00。
        reminder.skip_occurrence_ms = Some(now_ms(fixed(2026, 10, 17, 9, 0, 0)));
        assert_eq!(
            next_occurrence_ms(&reminder),
            Some(now_ms(fixed(2026, 10, 17, 10, 0, 0)))
        );
        // 提前提醒也以下一次（10:00）为准，不会在 9:00 前弹。
        reminder.early_minutes = 5;
        let early_window = fixed(2026, 10, 17, 8, 56, 0);
        assert!(early_reminders(std::slice::from_ref(&reminder), early_window).is_empty());
        let hits = early_reminders(
            std::slice::from_ref(&reminder),
            fixed(2026, 10, 17, 9, 56, 0),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].occurrence_ms, now_ms(fixed(2026, 10, 17, 10, 0, 0)));
    }

    #[test]
    fn delay_stores_absolute_time_so_a_timezone_shift_does_not_move_it() {
        let at = fixed(2026, 10, 17, 12, 0, 0);
        let reminder = sample(
            Schedule::Delay {
                minutes: 5,
                fire_at_ms: now_ms(at),
            },
            true,
            Status::Pending,
        );
        // 换时区或夏令时只改本地显示，不改毫秒时间戳，触发点保持不变。
        assert!(
            due_reminders(std::slice::from_ref(&reminder), at - Duration::seconds(1)).is_empty()
        );
        let hits = due_reminders(std::slice::from_ref(&reminder), at);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].occurrence_ms, now_ms(at));
        assert!(!hits[0].late);
    }

    /// 大量提醒时，列表与 Cron 预览的计算量实测（不凭感觉判断）。
    /// 用 `--nocapture` 可以看到具体耗时；线程在 debug 下也用宽松预算兜底。
    #[test]
    fn large_list_compute_stays_within_budget() {
        use std::time::Instant;
        let now = fixed(2026, 10, 17, 12, 0, 0);
        let total = REMINDER_CAP;
        let mut reminders: Vec<Reminder> = Vec::with_capacity(total);
        for i in 0..total {
            // 贴近真实使用：多数是一次性提醒，少量每小时 Cron，极少数每分钟 Cron。
            let mut reminder = match i % 10 {
                0 => sample(
                    Schedule::Cron {
                        expression: "* * * * *".into(),
                        end_date_ms: None,
                        max_occurrences: None,
                    },
                    true,
                    Status::Recurring,
                ),
                1..=3 => sample(
                    Schedule::Cron {
                        expression: "0 * * * *".into(),
                        end_date_ms: None,
                        max_occurrences: None,
                    },
                    true,
                    Status::Recurring,
                ),
                _ => sample(
                    Schedule::Delay {
                        minutes: 30,
                        fire_at_ms: now_ms(now + Duration::minutes((i as i64 % 240) + 1)),
                    },
                    true,
                    Status::Pending,
                ),
            };
            reminder.id = format!("r{i}");
            reminder.created_at_ms = now_ms(now - Duration::days(3));
            reminder.last_occurrence_ms =
                Some(now_ms(now - Duration::minutes((i as i64 % 180) + 1)));
            reminders.push(reminder);
        }

        let started = Instant::now();
        let due = due_reminders(&reminders, now);
        let due_ms = started.elapsed();

        let started = Instant::now();
        let _ = next_wake(&reminders, now);
        let wake_ms = started.elapsed();

        let started = Instant::now();
        let timeline = today_timeline(&reminders, now);
        let timeline_ms = started.elapsed();

        let started = Instant::now();
        for expression in ["* * * * *", "0 */2 * * *", "0 9 * * 1-5"] {
            let times = crate::validate::next_cron_times(expression, now, 10).unwrap();
            assert_eq!(times.len(), 10);
        }
        let preview_ms = started.elapsed();

        eprintln!(
            "{total} 条：due={due_ms:?}（{} 命中）wake={wake_ms:?} timeline={timeline_ms:?}（{} 行）preview×3={preview_ms:?}",
            due.len(),
            timeline.len()
        );

        // 预算按 debug 构建给出的宽松上限，用来兜住 O(n²) 之类的回归；
        // release 构建大约快一个数量级（5000 条这一档 timeline 约几十毫秒）。
        assert!(due_ms.as_millis() < 1_000, "due_reminders 太慢：{due_ms:?}");
        assert!(wake_ms.as_millis() < 100, "next_wake 太慢：{wake_ms:?}");
        assert!(
            timeline_ms.as_millis() < 1_000,
            "today_timeline 太慢：{timeline_ms:?}"
        );
        assert!(
            preview_ms.as_millis() < 100,
            "next_cron_times 太慢：{preview_ms:?}"
        );
    }

    /// 同一批到期：紧急先弹，其次重要，同级仍按到期先后。
    #[test]
    fn due_reminders_put_urgent_first() {
        let now = fixed(2026, 10, 20, 10, 0, 0);
        let mut low = sample(
            Schedule::At {
                fire_at_ms: now.timestamp_millis() - 3_000,
            },
            true,
            Status::Pending,
        );
        low.id = "low".into();
        low.priority = Priority::Low;
        let mut normal = sample(
            Schedule::At {
                fire_at_ms: now.timestamp_millis() - 1_000,
            },
            true,
            Status::Pending,
        );
        normal.id = "normal".into();
        let mut urgent = sample(
            Schedule::At {
                fire_at_ms: now.timestamp_millis() - 2_000,
            },
            true,
            Status::Pending,
        );
        urgent.id = "urgent".into();
        urgent.priority = Priority::Urgent;
        let mut high_early = sample(
            Schedule::At {
                fire_at_ms: now.timestamp_millis() - 5_000,
            },
            true,
            Status::Pending,
        );
        high_early.id = "high-early".into();
        high_early.priority = Priority::High;
        let mut high_late = sample(
            Schedule::At {
                fire_at_ms: now.timestamp_millis() - 500,
            },
            true,
            Status::Pending,
        );
        high_late.id = "high-late".into();
        high_late.priority = Priority::High;

        let reminders = vec![low, normal, urgent, high_early, high_late];
        let hits = due_reminders(&reminders, now);
        let ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["urgent", "high-early", "high-late", "normal", "low"],
            "先按重要度分层；同为非紧急时 normal（-1s）比 low（-3s）晚到期，排得更靠前"
        );
        assert!(has_urgent(&reminders, &hits), "这批里有紧急提醒");
        assert!(
            !has_urgent(&reminders, &hits[1..]),
            "去掉紧急后不应再判为紧急"
        );
    }

    /// 低 / 普通 / 重要都不突破勿扰，只有紧急可以。
    #[test]
    fn only_urgent_breaks_dnd() {
        assert!(Priority::Urgent.breaks_dnd());
        for quiet in [Priority::Low, Priority::Normal, Priority::High] {
            assert!(!quiet.breaks_dnd(), "{quiet:?} 不该突破勿扰");
        }
        assert!(Priority::Low < Priority::Normal);
        assert!(Priority::Normal < Priority::High);
        assert!(Priority::High < Priority::Urgent);
    }

    /// 列表文案带上重要度，界面据此上色。
    #[test]
    fn list_texts_expose_priority() {
        let now = fixed(2026, 10, 20, 10, 0, 0);
        let mut item = sample(
            Schedule::At {
                fire_at_ms: now.timestamp_millis() + 60_000,
            },
            true,
            Status::Pending,
        );
        item.priority = Priority::Urgent;
        let text = list_texts(&item, now);
        assert_eq!(text.priority, "紧急");
        assert_eq!(text.priority_kind, "urgent");
        item.priority = Priority::Normal;
        let text = list_texts(&item, now);
        assert_eq!(text.priority, "普通");
        assert_eq!(text.priority_kind, "normal");
    }
}
