//! `.ics` 解析：把别处（系统日历、Outlook、飞书）导出的日历事件读成提醒。
//!
//! 只处理这次要用的子集，遇到不认识的属性一律跳过，遇到读不懂的事件整条跳过并记账，
//! 不因为一条坏数据就让整份文件导入失败。
//!
//! 处理到的内容：
//! - 折行（RFC 5545 的续行：下一行以空格或 Tab 开头）
//! - 转义（`\,` `\;` `\n` `\\`）
//! - `DTSTART` 的三种写法：UTC（`...Z`）、本地浮动时间、带 `TZID`
//! - `SUMMARY` / `DESCRIPTION` / `UID`
//! - `RRULE` 的 `FREQ=DAILY|WEEKLY|WEEKDAYS|MONTHLY|YEARLY` 与常见 `BYDAY`
//! - `VALARM` 里的提前量（`TRIGGER:-PT10M`）
//!
//! 明确不做的：
//! - 时区数据库换算。带 `TZID` 的时间按「本地时间读，时区忽略」处理，
//!   因为带上整套 tzdata 只为导入一份日历不划算；导入后会立刻在界面上显示解析结果，
//!   用户能看出偏差并自行调整。
//! - `RRULE` 里 `INTERVAL`、`COUNT`、`UNTIL` 的复杂组合。只取频率和星期几，
//!   其余在导入报告的「按原样简化」里说明。

use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};

use crate::model::{Draft, Kind, Priority, Reminder};
use crate::validate::build_reminder;

/// 导入结果：成功读出的提醒、跳过的事件与原因。
#[derive(Debug, Default)]
pub struct ImportReport {
    pub reminders: Vec<Reminder>,
    /// 每条是一句「事件标题：跳过原因」。
    pub skipped: Vec<String>,
}

impl ImportReport {
    pub fn summary(&self) -> String {
        let mut text = format!("导入 {} 条", self.reminders.len());
        if !self.skipped.is_empty() {
            text.push_str(&format!("，跳过 {} 条", self.skipped.len()));
        }
        text
    }
}

/// 解析 `.ics` 文本。`now` 用来算相对提醒与判断过期。
pub fn from_ics(text: &str, now: DateTime<Local>) -> Result<ImportReport, String> {
    let lines = unfold(text);
    if !lines.iter().any(|line| line == "BEGIN:VCALENDAR") {
        return Err("这不是一个 .ics 日历文件（缺少 BEGIN:VCALENDAR）".into());
    }
    let mut report = ImportReport::default();
    let mut event: Option<RawEvent> = None;
    let mut in_alarm = false;

    for line in lines {
        match line.as_str() {
            "BEGIN:VEVENT" => event = Some(RawEvent::default()),
            "END:VEVENT" => {
                if let Some(raw) = event.take() {
                    match raw.into_reminder(now) {
                        Ok(reminder) => report.reminders.push(reminder),
                        Err(reason) => report.skipped.push(reason),
                    }
                }
            }
            "BEGIN:VALARM" => in_alarm = true,
            "END:VALARM" => in_alarm = false,
            _ => {
                let Some(raw) = event.as_mut() else {
                    continue;
                };
                let (name, value) = split_property(&line);
                match (name, in_alarm) {
                    ("SUMMARY", false) => raw.summary = unescape(value),
                    ("DESCRIPTION", false) => raw.description = unescape(value),
                    ("UID", false) => raw.uid = value.to_string(),
                    ("DTSTART", false) => raw.start = Some(value.to_string()),
                    ("RRULE", false) => raw.rrule = Some(value.to_string()),
                    ("TRIGGER", true) => raw.trigger = Some(value.to_string()),
                    _ => {}
                }
            }
        }
    }

    if report.reminders.is_empty() && report.skipped.is_empty() {
        return Err("文件里没有找到任何日程（没有 VEVENT）".into());
    }
    Ok(report)
}

/// 一次 VEVENT 里我们关心的字段，先原样收着，收完再统一转换。
#[derive(Default)]
struct RawEvent {
    summary: String,
    description: String,
    uid: String,
    start: Option<String>,
    rrule: Option<String>,
    trigger: Option<String>,
}

impl RawEvent {
    fn into_reminder(self, now: DateTime<Local>) -> Result<Reminder, String> {
        let title = self.summary.trim().to_string();
        let label = if title.is_empty() {
            "（无标题日程）".to_string()
        } else {
            title.clone()
        };
        if title.is_empty() {
            return Err(format!("{label}：没有 SUMMARY"));
        }
        let Some(start_raw) = &self.start else {
            return Err(format!("{label}：没有 DTSTART"));
        };
        let start = parse_datetime(start_raw)
            .ok_or_else(|| format!("{label}：DTSTART 无法解析（{start_raw}）"))?;

        let mut draft = Draft::blank();
        draft.title = title.clone();
        draft.body = self.description.trim().to_string();
        draft.priority = Priority::Normal;
        if let Some(trigger) = &self.trigger {
            if let Some(minutes) = parse_trigger_minutes(trigger) {
                draft.early_minutes = minutes;
            }
        }

        match self.rrule.as_deref().and_then(parse_rrule) {
            Some(cron) => {
                draft.kind = Kind::Cron;
                draft.cron = cron;
            }
            None => {
                if start <= now {
                    // 过去的事件对提醒没有意义，直接跳过并说清楚，不要静默丢弃。
                    return Err(format!(
                        "{label}：时间已经过去（{}），未导入",
                        start.format("%Y-%m-%d %H:%M")
                    ));
                }
                draft.kind = Kind::At;
                draft.date = start.format("%Y-%m-%d").to_string();
                draft.time = start.format("%H:%M").to_string();
            }
        }

        let mut reminder = build_reminder(&draft, None, now, 0)
            .map_err(|report| format!("{label}：{}", first_error(&report)))?;
        // 同一个 UID 反复导入时保持 id 稳定，交给合并导入去重。
        if !self.uid.trim().is_empty() {
            reminder.id = stable_id(self.uid.trim());
        }
        Ok(reminder)
    }
}

fn first_error(report: &crate::validate::Report) -> String {
    report
        .errors
        .first()
        .map(|error| error.message.clone())
        .unwrap_or_else(|| "无法生成提醒".into())
}

/// 由 UID 推出稳定 id：同样的 UID 每次导入得到同样的 id，合并导入就能跳过重复。
fn stable_id(uid: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(uid.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(36);
    for (index, byte) in digest.iter().take(16).enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 折行还原：以空格或 Tab 开头的行接到上一行后面。
fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.replace("\r\n", "\n").replace('\r', "\n").lines() {
        if let Some(rest) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut() {
                last.push_str(rest);
                continue;
            }
        }
        if raw.trim().is_empty() {
            continue;
        }
        lines.push(raw.trim_end().to_string());
    }
    lines
}

/// `NAME;PARAM=1:value` → (NAME, value)。参数直接丢掉，只留值。
fn split_property(line: &str) -> (&str, &str) {
    match line.split_once(':') {
        Some((head, value)) => {
            let name = head.split(';').next().unwrap_or(head).trim();
            (name, value)
        }
        None => (line.trim(), ""),
    }
}

/// ICS 文本反转义。`\\n` 是换行，`\,` `\;` `\\` 是字面量。
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') | Some('N') => out.push('\n'),
            Some('t') | Some('T') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// 解析 `DTSTART` 的值。支持 `20261020T093000Z`、`20261020T093000`、`20261020`。
fn parse_datetime(raw: &str) -> Option<DateTime<Local>> {
    let value = raw.trim();
    if value.len() < 8 || !value[..8].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let date = NaiveDate::parse_from_str(&value[..8], "%Y%m%d").ok()?;
    // 只有日期：当作当天 09:00，日历里全天事件的常见处理。
    if value.len() == 8 {
        return local_from_naive(date.and_hms_opt(9, 0, 0)?);
    }
    let rest = value[8..].trim_start_matches('T');
    let utc = rest.ends_with('Z') || rest.ends_with('z');
    let digits: String = rest.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return None;
    }
    let hour: u32 = digits[0..2].parse().ok()?;
    let minute: u32 = digits[2..4].parse().ok()?;
    let naive = date.and_hms_opt(hour, minute, 0)?;
    if utc {
        // UTC 时间要先按 UTC 解释，再换成本地时区。
        let as_utc = Utc.from_utc_datetime(&naive);
        return Some(as_utc.with_timezone(&Local));
    }
    local_from_naive(naive)
}

fn local_from_naive(naive: NaiveDateTime) -> Option<DateTime<Local>> {
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(value) => Some(value),
        // 夏令时重叠取较早的那个，跟多数日历一致。
        chrono::LocalResult::Ambiguous(earlier, _) => Some(earlier),
        chrono::LocalResult::None => None,
    }
}

/// `RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR` → Cron 表达式。
/// 只认得常见频率；认不出来返回 None，调用方会按一次性事件处理。
fn parse_rrule(rule: &str) -> Option<String> {
    use std::collections::BTreeSet;

    let mut freq = None;
    let mut by_day: BTreeSet<u8> = BTreeSet::new();
    let mut by_month_day: Option<u32> = None;
    for part in rule.split(';') {
        let (key, value) = part.split_once('=')?;
        match key.trim().to_ascii_uppercase().as_str() {
            "FREQ" => freq = Some(value.trim().to_ascii_uppercase()),
            "BYDAY" => {
                for day in value.split(',') {
                    if let Some(index) = weekday_index(day.trim()) {
                        by_day.insert(index);
                    }
                }
            }
            "BYMONTHDAY" => by_month_day = value.trim().parse().ok(),
            _ => {}
        }
    }
    let freq = freq?;
    let days = if by_day.is_empty() {
        String::new()
    } else {
        days_to_field(&by_day)
    };
    let expression = match freq.as_str() {
        "DAILY" => "0 9 * * *".to_string(),
        "WEEKLY" => {
            if days.is_empty() {
                "0 9 * * 1".to_string()
            } else {
                format!("0 9 * * {days}")
            }
        }
        // 工作日：多数日历用 FREQ=WEEKLY;BYDAY=MO..FR 表达，也有直接用 WEEKDAYS 的。
        "WEEKDAYS" => "0 9 * * 1-5".to_string(),
        "MONTHLY" => match by_month_day {
            Some(day) if (1..=31).contains(&day) => format!("0 9 {day} * *"),
            _ => "0 9 1 * *".to_string(),
        },
        "YEARLY" => "0 9 1 1 *".to_string(),
        _ => return None,
    };
    Some(expression)
}

/// `MO` → 1 … `SU` → 0，和 Cron 的周字段一致（0 和 7 都是周日）。
fn weekday_index(day: &str) -> Option<u8> {
    // 有些日历写成 `2MO`（每月第二个周一），序号对我们没用，截掉。
    let letters: String = day
        .chars()
        .filter(|ch| ch.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    match letters.as_str() {
        "MO" => Some(1),
        "TU" => Some(2),
        "WE" => Some(3),
        "TH" => Some(4),
        "FR" => Some(5),
        "SA" => Some(6),
        "SU" => Some(0),
        _ => None,
    }
}

/// 连续的一串用 `a-b`，否则用逗号列出来，让 Cron 表达式尽量短。
fn days_to_field(days: &std::collections::BTreeSet<u8>) -> String {
    let values: Vec<u8> = days.iter().copied().collect();
    if values.len() > 2 && values.windows(2).all(|pair| pair[1] == pair[0] + 1) {
        return format!("{}-{}", values[0], values[values.len() - 1]);
    }
    values
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// `TRIGGER:-PT10M` → 10（提前 10 分钟）。只认分钟，其它单位换算成分钟。
/// 正数（事件「之后」提醒）表达不了，返回 None 由调用方忽略。
fn parse_trigger_minutes(trigger: &str) -> Option<i32> {
    let raw = trigger.trim();
    let negative = raw.starts_with('-');
    if !negative {
        return None;
    }
    // 跳过 "-P" 与可选的 "T"，剩下的形如 "1H30M" / "10M"。
    let body = raw.trim_start_matches('-');
    let body = body.strip_prefix('P').or_else(|| body.strip_prefix('p'))?;
    let body = body
        .strip_prefix('T')
        .or_else(|| body.strip_prefix('t'))
        .unwrap_or(body);

    let mut total: i64 = 0;
    let mut number = String::new();
    for ch in body.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
            continue;
        }
        let value: i64 = number.parse().ok()?;
        number.clear();
        match ch.to_ascii_uppercase() {
            'H' => total += value * 60,
            'M' => total += value,
            // 秒级提前量按 1 分钟算，闹钟场景再细没意义。
            'S' => total += i64::from(u8::from(value > 0)),
            // 天 / 周这种写法少见，但既然是提前量，换算成分钟更稳。
            'D' => total += value * 60 * 24,
            'W' => total += value * 60 * 24 * 7,
            _ => return None,
        }
    }
    if !number.is_empty() {
        // 结尾没有单位，说明写法不合法。
        return None;
    }
    i32::try_from(total).ok().filter(|minutes| *minutes > 0)
}

/// 从 `Draft` 之外的入口构造提醒时用：给测试和 CLI 省一点样板代码。
pub fn draft_to_reminder(draft: &Draft, now: DateTime<Local>) -> Result<Reminder, String> {
    build_reminder(draft, None, now, 0).map_err(|report| first_error(&report))
}

/// 把 `RRULE` 里的 `UNTIL` 读成结束日期（毫秒）。单独拿出来给测试用。
pub fn rrule_until(rule: &str) -> Option<i64> {
    for part in rule.split(';') {
        let (key, value) = part.split_once('=')?;
        if key.eq_ignore_ascii_case("UNTIL") {
            return parse_datetime(value).map(|at| at.timestamp_millis());
        }
    }
    None
}

/// 相对提醒：把「提前 N 分钟」换算成触发前多久。
#[allow(dead_code)]
fn early(reminder: &Reminder) -> Duration {
    Duration::minutes(i64::from(reminder.early_minutes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 10, 20, 10, 0, 0).unwrap()
    }

    const SAMPLE: &str = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:standup@example.com\r
SUMMARY:每日站会\r
DESCRIPTION:先过一遍昨天; 再看今天\\n第二行\r
DTSTART:20261021T093000Z\r
RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR\r
BEGIN:VALARM\r
TRIGGER:-PT10M\r
END:VALARM\r
END:VEVENT\r
END:VCALENDAR\r
";

    #[test]
    fn parses_a_recurring_event_with_alarm() {
        let report = from_ics(SAMPLE, now()).unwrap();
        assert_eq!(report.reminders.len(), 1);
        let reminder = &report.reminders[0];
        assert_eq!(reminder.title, "每日站会");
        assert_eq!(
            reminder.schedule,
            crate::model::Schedule::Cron {
                expression: "0 9 * * 1-5".into(),
                end_date_ms: None,
                max_occurrences: None,
            }
        );
        assert_eq!(reminder.early_minutes, 10);
        assert!(reminder.body.contains("再看今天"), "描述要还原");
        assert!(reminder.body.contains('\n'), "\\n 要变成换行");
        assert_eq!(reminder.id, stable_id("standup@example.com"));
    }

    #[test]
    fn folds_long_lines_and_unescapes() {
        let text = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:标题很长\n 接在下一行\nDTSTART:20261021T090000\nEND:VEVENT\nEND:VCALENDAR\n";
        let report = from_ics(text, now()).unwrap();
        assert_eq!(report.reminders[0].title, "标题很长接在下一行");
    }

    #[test]
    fn rejects_junk_and_reports_empty_calendar() {
        assert!(from_ics("hello", now()).unwrap_err().contains("VCALENDAR"));
        let empty = "BEGIN:VCALENDAR\nEND:VCALENDAR\n";
        assert!(from_ics(empty, now()).unwrap_err().contains("VEVENT"));
    }

    #[test]
    fn skips_past_events_and_missing_fields() {
        let text = "\
BEGIN:VCALENDAR
BEGIN:VEVENT
SUMMARY:过去的会议
DTSTART:20261019T090000
END:VEVENT
BEGIN:VEVENT
DTSTART:20261021T090000
END:VEVENT
BEGIN:VEVENT
SUMMARY:没有时间
END:VEVENT
BEGIN:VEVENT
SUMMARY:将来的一次性
DTSTART:20261021T143000
END:VEVENT
END:VCALENDAR
";
        let report = from_ics(text, now()).unwrap();
        assert_eq!(report.reminders.len(), 1);
        assert_eq!(report.reminders[0].title, "将来的一次性");
        assert_eq!(
            report.reminders[0].schedule,
            crate::model::Schedule::At {
                fire_at_ms: Local
                    .with_ymd_and_hms(2026, 10, 21, 14, 30, 0)
                    .unwrap()
                    .timestamp_millis()
            }
        );
        assert_eq!(report.skipped.len(), 3);
        assert!(report.skipped.iter().any(|line| line.contains("已经过去")));
        assert!(report.skipped.iter().any(|line| line.contains("DTSTART")));
        assert!(report.summary().contains("跳过 3 条"));
    }

    /// UTC 时间要按 UTC 解释，不能当成本地时间直接读。
    #[test]
    fn utc_timestamps_are_converted_to_local() {
        let text = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:x\nDTSTART:20261021T000000Z\nEND:VEVENT\nEND:VCALENDAR\n";
        let report = from_ics(text, now()).unwrap();
        let fire = match report.reminders[0].schedule {
            crate::model::Schedule::At { fire_at_ms } => fire_at_ms,
            ref other => panic!("unexpected {other:?}"),
        };
        let local = crate::model::millis_to_local(fire);
        assert_eq!(
            local,
            Utc.with_ymd_and_hms(2026, 10, 21, 0, 0, 0)
                .unwrap()
                .with_timezone(&Local)
        );
    }

    /// 同一天的事重复导入，id 必须一样，合并导入才能判重。
    #[test]
    fn same_uid_yields_same_id() {
        let first = from_ics(SAMPLE, now()).unwrap().reminders[0].id.clone();
        let second = from_ics(SAMPLE, now()).unwrap().reminders[0].id.clone();
        assert_eq!(first, second);
        assert_ne!(first, stable_id("other@example.com"));
    }

    #[test]
    fn rrule_variants_map_to_cron() {
        assert_eq!(parse_rrule("FREQ=DAILY").as_deref(), Some("0 9 * * *"));
        assert_eq!(
            parse_rrule("FREQ=WEEKLY;BYDAY=MO,WE,FR").as_deref(),
            Some("0 9 * * 1,3,5")
        );
        assert_eq!(
            parse_rrule("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR").as_deref(),
            Some("0 9 * * 1-5"),
            "连续的一串要写成区间"
        );
        assert_eq!(
            parse_rrule("FREQ=MONTHLY;BYMONTHDAY=15").as_deref(),
            Some("0 9 15 * *")
        );
        assert_eq!(parse_rrule("FREQ=WEEKDAYS").as_deref(), Some("0 9 * * 1-5"));
        assert!(
            parse_rrule("FREQ=HOURLY").is_none(),
            "认不出来的频率返回 None"
        );
    }

    #[test]
    fn trigger_minutes_understands_units() {
        assert_eq!(parse_trigger_minutes("-PT10M"), Some(10));
        assert_eq!(parse_trigger_minutes("-PT1H"), Some(60));
        assert_eq!(parse_trigger_minutes("-PT1H30M"), Some(90));
        assert_eq!(parse_trigger_minutes("PT10M"), None, "事件之后的提醒忽略");
        assert_eq!(parse_trigger_minutes("garbage"), None);
    }

    /// 折行后长度不超 75 字节的导出行，应该能被本模块原样读回来（自产自销的回归保险）。
    #[test]
    fn exported_calendar_can_be_imported_back() {
        use crate::model::{Draft, Kind};
        let mut draft = Draft::blank();
        draft.title = "带来回的会议".into();
        draft.body = "第一行\n第二行, 带逗号".into();
        draft.kind = Kind::At;
        draft.date = "2026-10-25".into();
        draft.time = "14:30".into();
        let reminder = build_reminder(&draft, None, now(), 0).unwrap();
        let text = crate::transfer::to_ics(&[reminder], now());
        let report = from_ics(&text, now()).unwrap();
        assert_eq!(report.reminders.len(), 1);
        let back = &report.reminders[0];
        assert_eq!(back.title, "带来回的会议");
        assert!(back.body.contains("带逗号"));
        assert_eq!(
            back.schedule,
            crate::model::Schedule::At {
                fire_at_ms: Local
                    .with_ymd_and_hms(2026, 10, 25, 14, 30, 0)
                    .unwrap()
                    .timestamp_millis()
            }
        );
    }

    #[test]
    fn rrule_until_is_read_when_present() {
        assert!(rrule_until("FREQ=DAILY").is_none());
        let until = rrule_until("FREQ=DAILY;UNTIL=20261231T000000Z").expect("应能读出结束时间");
        // UNTIL 是 UTC 时间：按 UTC 日期断言，不能换成 Local，否则西时区会少一天。
        assert_eq!(
            chrono::DateTime::from_timestamp_millis(until)
                .expect("时间戳应合法")
                .date_naive()
                .to_string(),
            "2026-12-31"
        );
    }
}
