use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::action::ReminderAction;

pub const TITLE_MAX: usize = 80;
/// 标签长度上限。标签是随手打的分类名，长了列表里放不下。
pub const TAG_MAX: usize = 12;
pub const BODY_MAX: usize = 4000;
pub const DELAY_MIN: u32 = 1;
pub const DELAY_MAX: u32 = 525_600;
pub const REMINDER_CAP: usize = 5_000;
/// 附加动作里网址 / 路径的长度上限。
pub const ACTION_MAX: usize = 2_000;
/// 附加动作里命令的长度上限。
pub const COMMAND_MAX: usize = 1_000;
/// 附加动作工作目录的长度上限。
pub const WORKDIR_MAX: usize = 500;

/// 四种触发方式。延迟和指定时间是一次性的，Cron 会一直循环，
/// 待办不触发——它只是一张躺在列表里等勾选的卡。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    Delay {
        minutes: u32,
        fire_at_ms: i64,
    },
    At {
        fire_at_ms: i64,
    },
    Cron {
        expression: String,
        /// 结束日期（毫秒）。到这个日期之后不再触发；None 表示一直循环。
        #[serde(default)]
        end_date_ms: Option<i64>,
        /// 最多触发多少次；到次数后标记为已触发。None 表示不限次数。
        #[serde(default)]
        max_occurrences: Option<u32>,
    },
    /// 待办：不弹窗、不响铃，调度完全跳过。开始与截止都可选，只是用来整理。
    Someday {
        /// 开始日期（本地零点，毫秒）；None 表示随时可以动手。
        #[serde(default)]
        start_at_ms: Option<i64>,
        /// 截止日期（本地零点，毫秒）；None 表示没有期限。
        #[serde(default)]
        due_at_ms: Option<i64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Fired,
    Recurring,
}

/// 重要度。默认 Normal，保证老数据读进来行为不变。
/// 大小顺序有意义：Low < Normal < High < Urgent，排序与「突破勿扰」都靠它。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
    Urgent,
}

impl Priority {
    /// 界面上的短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "低",
            Self::Normal => "普通",
            Self::High => "重要",
            Self::Urgent => "紧急",
        }
    }

    /// 排序权重：数字越大越靠前。
    pub fn rank(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Normal => 1,
            Self::High => 2,
            Self::Urgent => 3,
        }
    }

    /// 设置界面 / 表单向 Slint 传 0/1/2/3。
    pub fn as_index(self) -> i32 {
        i32::from(self.rank())
    }

    /// 越界或老数据一律当普通。
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Low,
            2 => Self::High,
            3 => Self::Urgent,
            _ => Self::Normal,
        }
    }

    /// 只有紧急提醒能穿过勿扰时段：企业提醒产品里这是基本行为。
    pub fn breaks_dnd(self) -> bool {
        self == Self::Urgent
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Delay,
    At,
    Cron,
    /// 待办：不定时间，只记事。
    Someday,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delay => "delay",
            Self::At => "at",
            Self::Cron => "cron",
            Self::Someday => "someday",
        }
    }

    pub fn parse(text: &str) -> Self {
        match text {
            "at" => Self::At,
            "cron" => Self::Cron,
            "someday" => Self::Someday,
            _ => Self::Delay,
        }
    }
}

/// 表单草稿。字符串保持用户原始输入，方便在校验失败时原样留在输入框里。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    pub id: Option<String>,
    pub title: String,
    pub body: String,
    pub kind: Kind,
    pub minutes: String,
    pub date: String,
    pub time: String,
    pub cron: String,
    pub sound_enabled: bool,
    pub sound_path: String,
    pub enabled: bool,
    /// 提前多少分钟先提示一次；0 表示不提前。
    pub early_minutes: i32,
    /// Cron 结束日期（YYYY-MM-DD），空字符串表示不结束。
    pub cron_end: String,
    /// Cron 最多触发次数，空字符串表示不限。
    pub cron_max: String,
    /// 标签：随手写的分类名，留空表示不分类。
    pub tag: String,
    /// 重要度。
    pub priority: Priority,
    /// 最多能稍后提醒几次；空字符串表示不限。
    pub max_snooze: String,
    /// 附加动作：none / url / path / command。
    pub action_kind: String,
    /// 网址、文件路径或命令，取决于 action_kind。
    pub action_value: String,
    /// 命令的工作目录（仅 command 用），空表示当前目录。
    pub action_workdir: String,
    /// 附加动作是否在到期时自动执行；false 表示要在弹窗里点一下才执行。
    pub action_auto: bool,
    /// 待办的开始日期（YYYY-MM-DD），空表示不定。
    pub start_date: String,
    /// 待办的截止日期（YYYY-MM-DD），空表示没有期限。
    pub due_date: String,
}

impl Draft {
    pub fn blank() -> Self {
        Self {
            id: None,
            title: String::new(),
            body: String::new(),
            kind: Kind::Delay,
            // 新建时就是 1 分钟，和输入框里看到的数字一致，避免空着却像已经填了 1。
            minutes: "1".into(),
            date: String::new(),
            time: String::new(),
            cron: String::new(),
            sound_enabled: true,
            sound_path: String::new(),
            enabled: true,
            early_minutes: 0,
            cron_end: String::new(),
            cron_max: String::new(),
            tag: String::new(),
            priority: Priority::Normal,
            max_snooze: String::new(),
            // 必须和表单回读的写法一致（kind_name(0) 也是 "none"），否则空白表单
            // 会被当成「改过」：一打开程序就标记未保存，点任何一条都弹放弃提示。
            action_kind: "none".into(),
            action_value: String::new(),
            action_workdir: String::new(),
            action_auto: false,
            start_date: String::new(),
            due_date: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    pub id: String,
    pub title: String,
    pub body: String,
    pub schedule: Schedule,
    pub sound_enabled: bool,
    pub sound_path: Option<String>,
    pub enabled: bool,
    pub status: Status,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub last_fired_at_ms: Option<i64>,
    /// Cron 最近一次已经处理过的发生点。保存或重新启用时设为“现在”，避免把创建前的周期补报出来。
    pub last_occurrence_ms: Option<i64>,
    /// 用户在弹窗里选择了稍后提醒。到点前压住原来的计划，到点后单独再响一次。
    #[serde(default)]
    pub snooze_until_ms: Option<i64>,
    /// 已经按过几次稍后提醒。再次弹出时用来显示「第 N 次」。
    #[serde(default)]
    pub snooze_count: u32,
    /// 到点前多少分钟先弹一次提示；0 表示不提前。
    #[serde(default)]
    pub early_minutes: u32,
    /// 已经对哪个触发点（毫秒）发过提前提醒，避免同一个点重复弹。
    #[serde(default)]
    pub early_notice_sent_ms: Option<i64>,
    /// Cron 已经触发的次数（用于 max_occurrences 判断）。
    #[serde(default)]
    pub occurrence_count: u32,
    /// 要跳过的触发点（毫秒）。到点时不弹窗，只把计划推进过这一点。
    #[serde(default)]
    pub skip_occurrence_ms: Option<i64>,
    /// 最近一次在弹窗里点「知道了」的时间（毫秒）。用来区分「看过了」和「被关掉」。
    #[serde(default)]
    pub acknowledged_at_ms: Option<i64>,
    /// 最近一次在弹窗里按下「已完成」的时间（毫秒）。确认只代表看到，
    /// 完成代表这件事真的做完了；晚于最近触发时间即是本次完成。
    #[serde(default)]
    pub completed_at_ms: Option<i64>,
    /// 累计完成次数：重复提醒每按一次「已完成」加一，是这一条的生命周期统计。
    #[serde(default)]
    pub completion_count: u32,
    /// 移入回收站的时间（毫秒）。None 表示还在正常列表里；回收站保留期到后彻底清除。
    #[serde(default)]
    pub deleted_at_ms: Option<i64>,
    /// 标签：列表色条、弹窗色标与筛选都用它；None 表示不分类。
    #[serde(default)]
    pub tag: Option<String>,
    /// 重要度：列表组内排序、弹窗置顶与勿扰突破都看它。老数据没有这个字段，按普通处理。
    #[serde(default)]
    pub priority: Priority,
    /// 最多能稍后提醒几次。None 表示不限；到上限后弹窗只留「知道了」。
    #[serde(default)]
    pub max_snooze: Option<u32>,
    /// 到期时可以在弹窗上顺手做的一件事（打开网址 / 文件 / 跑命令）。None 表示什么都不做。
    #[serde(default)]
    pub action: Option<ReminderAction>,
    /// 附加动作是否在到期时自动执行（无需在弹窗里点一下）。老数据默认手动点击。
    #[serde(default)]
    pub action_auto: bool,
}

impl Reminder {
    /// 是否已移入回收站。调度、列表、统计都要跳过这类条目。
    pub fn is_deleted(&self) -> bool {
        self.deleted_at_ms.is_some()
    }

    /// 是否在某一天被确认过。「今日已完成」用它挑当天处理掉的条目。
    pub fn acknowledged_on(&self, day: DateTime<Local>) -> bool {
        self.acknowledged_at_ms
            .is_some_and(|ms| millis_to_local(ms).date_naive() == day.date_naive())
    }

    pub fn to_draft(&self) -> Draft {
        let (kind, minutes, date, time, cron) = match &self.schedule {
            Schedule::Delay { minutes, .. } => (
                Kind::Delay,
                minutes.to_string(),
                String::new(),
                String::new(),
                String::new(),
            ),
            Schedule::At { fire_at_ms } => {
                let dt = millis_to_local(*fire_at_ms);
                (
                    Kind::At,
                    String::new(),
                    dt.format("%Y-%m-%d").to_string(),
                    dt.format("%H:%M").to_string(),
                    String::new(),
                )
            }
            Schedule::Cron { expression, .. } => (
                Kind::Cron,
                String::new(),
                String::new(),
                String::new(),
                expression.clone(),
            ),
            Schedule::Someday { .. } => (
                Kind::Someday,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ),
        };
        let (cron_end, cron_max) = match &self.schedule {
            Schedule::Cron {
                end_date_ms,
                max_occurrences,
                ..
            } => (
                end_date_ms
                    .map(|ms| millis_to_local(ms).format("%Y-%m-%d").to_string())
                    .unwrap_or_default(),
                max_occurrences.map(|n| n.to_string()).unwrap_or_default(),
            ),
            _ => (String::new(), String::new()),
        };
        let (start_date, due_date) = match &self.schedule {
            Schedule::Someday {
                start_at_ms,
                due_at_ms,
            } => (
                start_at_ms
                    .map(|ms| millis_to_local(ms).format("%Y-%m-%d").to_string())
                    .unwrap_or_default(),
                due_at_ms
                    .map(|ms| millis_to_local(ms).format("%Y-%m-%d").to_string())
                    .unwrap_or_default(),
            ),
            _ => (String::new(), String::new()),
        };
        Draft {
            id: Some(self.id.clone()),
            title: self.title.clone(),
            body: self.body.clone(),
            kind,
            minutes,
            date,
            time,
            cron,
            sound_enabled: self.sound_enabled,
            sound_path: self.sound_path.clone().unwrap_or_default(),
            // 已触发的一次性提醒打开后默认勾选启用，直接保存就会重新开始。
            enabled: self.enabled || self.status == Status::Fired,
            early_minutes: i32::try_from(self.early_minutes).unwrap_or(0),
            cron_end,
            cron_max,
            tag: self.tag.clone().unwrap_or_default(),
            priority: self.priority,
            max_snooze: self.max_snooze.map(|n| n.to_string()).unwrap_or_default(),
            action_kind: crate::action::kind_name(crate::action::kind_index(self.action.as_ref()))
                .to_string(),
            action_value: self.action.as_ref().map(action_value).unwrap_or_default(),
            action_workdir: match &self.action {
                Some(ReminderAction::RunCommand { workdir, .. }) => {
                    workdir.clone().unwrap_or_default()
                }
                _ => String::new(),
            },
            action_auto: self.action_auto && self.action.is_some(),
            start_date,
            due_date,
        }
    }

    /// 标签文本；没有标签是空串，界面据此决定要不要画色条。
    pub fn tag_text(&self) -> &str {
        self.tag.as_deref().unwrap_or("")
    }

    /// 还能稍后提醒几次。None 表示不限；Some(0) 表示已经拖到头，弹窗不再给稍后。
    pub fn snooze_remaining(&self) -> Option<u32> {
        self.max_snooze
            .map(|max| max.saturating_sub(self.snooze_count))
    }

    /// 这条提醒现在还能不能再拖一次。
    pub fn can_snooze(&self) -> bool {
        self.snooze_remaining().is_none_or(|left| left > 0)
    }
}

/// 动作里「值」那一栏的文字（网址 / 路径 / 命令），表单回填用。
fn action_value(action: &ReminderAction) -> String {
    match action {
        ReminderAction::OpenUrl { url } => url.clone(),
        ReminderAction::OpenPath { path } => path.clone(),
        ReminderAction::RunCommand { command, .. } => command.clone(),
    }
}

/// 标签配色：颜色跟着标签文本走，同样的文本永远得到同一个颜色，不用单独挑色。
pub const TAG_COLORS: [&str; 6] = [
    "#2E7D74", "#B4701F", "#6B4FA0", "#B42318", "#067647", "#175CD3",
];

/// 取标签颜色；没有标签（空文本）返回空串，界面据此决定要不要画色条。
pub fn tag_color(tag: &str) -> &'static str {
    if tag.trim().is_empty() {
        return "";
    }
    let sum: usize = tag
        .chars()
        .map(|character| u32::from(character) as usize)
        .sum();
    TAG_COLORS[sum % TAG_COLORS.len()]
}

/// 标签颜色的 RGB 分量，界面直接拿来画色条；没有标签时返回 None。
pub fn tag_rgb(tag: &str) -> Option<(u8, u8, u8)> {
    let hex = tag_color(tag);
    if hex.is_empty() {
        return None;
    }
    let value = u32::from_str_radix(hex.trim_start_matches('#'), 16).ok()?;
    Some(((value >> 16) as u8, (value >> 8) as u8, value as u8))
}

pub fn millis_to_local(ms: i64) -> DateTime<Local> {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(|| std::time::UNIX_EPOCH.into())
        .with_timezone(&Local)
}

pub fn now_ms(now: DateTime<Local>) -> i64 {
    now.timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空白草稿的每个字段都必须和界面表单回读的值一致，否则刚打开程序或
    /// 刚切到新建页就会被判成「有未保存的修改」，点列表条目就弹放弃提示。
    #[test]
    fn blank_draft_matches_form_defaults() {
        let blank = Draft::blank();
        assert_eq!(blank.action_kind, "none");
        assert_eq!(blank.kind, Kind::Delay);
        assert_eq!(blank.minutes, "1");
        assert_eq!(blank.priority, Priority::Normal);
        assert!(blank.sound_enabled);
        assert!(blank.enabled);
        assert!(!blank.action_auto);
        assert_eq!(blank.id, None);
    }

    /// 标签取色：同样文本永远得到同一个颜色，没有标签就不给颜色。
    #[test]
    fn tag_color_is_stable_and_absent_when_empty() {
        assert_eq!(tag_color("工作"), tag_color("工作"));
        assert_eq!(tag_color(""), "");
        assert_eq!(tag_color("   "), "");
        assert!(tag_rgb("").is_none());
        let rgb = tag_rgb("工作").expect("有标签就该有颜色");
        assert_eq!(tag_rgb("工作"), Some(rgb), "同一个标签颜色必须稳定");
        assert!(
            TAG_COLORS.contains(&tag_color("工作")),
            "颜色要取自预设配色"
        );
    }

    /// 老版本 reminders.json 没有 priority 字段，读进来应是「普通」，界面行为不变。
    #[test]
    fn older_reminder_without_priority_defaults_to_normal() {
        let raw = serde_json::json!({
            "id": "d",
            "title": "交周报",
            "body": "",
            "schedule": {"kind": "at", "fire_at_ms": 1_800_000_000_000i64},
            "sound_enabled": true,
            "sound_path": null,
            "enabled": true,
            "status": "pending",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "last_fired_at_ms": null,
            "last_occurrence_ms": null
        });
        let reminder: Reminder = serde_json::from_value(raw).unwrap();
        assert_eq!(reminder.priority, Priority::Normal);
        assert_eq!(reminder.to_draft().priority, Priority::Normal);
        assert_eq!(Priority::from_index(99), Priority::Normal, "越界值回到普通");
    }

    /// 老版本 reminders.json 没有完成字段，读进来应是无完成记录。
    #[test]
    fn older_reminder_without_completion_fields_defaults_to_none() {
        let raw = serde_json::json!({
            "id": "f",
            "title": "交周报",
            "body": "",
            "schedule": {"kind": "at", "fire_at_ms": 1_800_000_000_000i64},
            "sound_enabled": true,
            "sound_path": null,
            "enabled": true,
            "status": "pending",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "last_fired_at_ms": null,
            "last_occurrence_ms": null
        });
        let reminder: Reminder = serde_json::from_value(raw).unwrap();
        assert_eq!(reminder.completed_at_ms, None);
        assert_eq!(reminder.completion_count, 0);
    }

    /// 老版本 reminders.json 没有 action 字段，读进来应是不做任何动作。
    #[test]
    fn older_reminder_without_action_defaults_to_none() {
        let raw = serde_json::json!({
            "id": "e",
            "title": "交周报",
            "body": "",
            "schedule": {"kind": "at", "fire_at_ms": 1_800_000_000_000i64},
            "sound_enabled": true,
            "sound_path": null,
            "enabled": true,
            "status": "pending",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "last_fired_at_ms": null,
            "last_occurrence_ms": null
        });
        let reminder: Reminder = serde_json::from_value(raw).unwrap();
        assert_eq!(reminder.action, None);
        assert!(!reminder.action_auto);
        let draft = reminder.to_draft();
        assert_eq!(draft.action_kind, "none");
        assert_eq!(draft.action_value, "");
        assert_eq!(draft.action_workdir, "");
        assert!(!draft.action_auto);
    }

    /// 动作在 draft 与 reminder 之间来回转换时不丢信息。
    #[test]
    fn action_roundtrips_between_draft_and_reminder() {
        let now = Local::now();
        let mut draft = Draft::blank();
        draft.title = "跑日报".into();
        // 用「多久之后」，避免测试受具体日期影响。
        draft.kind = Kind::Delay;
        draft.minutes = "30".into();
        draft.action_kind = "command".into();
        draft.action_value = "./scripts/daily.sh".into();
        draft.action_workdir = "/srv/app".into();
        draft.action_auto = true;
        // 工作目录要真实存在才通过校验。
        draft.action_workdir = std::env::temp_dir().to_string_lossy().to_string();
        let reminder = crate::build_reminder(&draft, None, now, 0).unwrap();
        assert_eq!(
            reminder.action,
            Some(crate::ReminderAction::RunCommand {
                command: "./scripts/daily.sh".into(),
                workdir: Some(draft.action_workdir.clone()),
            })
        );
        assert!(reminder.action_auto);
        let back = reminder.to_draft();
        assert_eq!(back.action_kind, "command");
        assert_eq!(back.action_value, "./scripts/daily.sh");
        assert_eq!(back.action_workdir, draft.action_workdir);
        assert!(back.action_auto);
    }

    /// 老版本 reminders.json 没有 tag 字段，读进来应是不分类。
    #[test]
    fn older_reminder_without_tag_defaults_to_no_tag() {
        let raw = serde_json::json!({
            "id": "c",
            "title": "喝水",
            "body": "",
            "schedule": {"kind": "delay", "minutes": 5, "fire_at_ms": 1_800_000_000_000i64},
            "sound_enabled": true,
            "sound_path": null,
            "enabled": true,
            "status": "pending",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "last_fired_at_ms": null,
            "last_occurrence_ms": null
        });
        let reminder: Reminder = serde_json::from_value(raw).unwrap();
        assert_eq!(reminder.tag, None);
        assert_eq!(reminder.tag_text(), "");
        assert_eq!(reminder.to_draft().tag, "");
    }

    /// 老版本 reminders.json 没有 early_minutes / early_notice_sent_ms，读进来应是不提前。
    #[test]
    fn older_reminder_without_early_fields_defaults_to_no_early_notice() {
        let raw = serde_json::json!({
            "id": "a",
            "title": "喝水",
            "body": "",
            "schedule": {"kind": "at", "fire_at_ms": 1_800_000_000_000i64},
            "sound_enabled": true,
            "sound_path": null,
            "enabled": true,
            "status": "pending",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "last_fired_at_ms": null,
            "last_occurrence_ms": null
        });
        let reminder: Reminder = serde_json::from_value(raw).unwrap();
        assert_eq!(reminder.early_minutes, 0);
        assert_eq!(reminder.early_notice_sent_ms, None);
        assert_eq!(reminder.skip_occurrence_ms, None);
        assert_eq!(reminder.to_draft().early_minutes, 0);
    }

    /// 老版本 Cron 没有 end_date_ms / max_occurrences / occurrence_count，读进来应是不限。
    #[test]
    fn older_cron_without_end_fields_defaults_to_unlimited() {
        let raw = serde_json::json!({
            "id": "b",
            "title": "站会",
            "body": "",
            "schedule": {"kind": "cron", "expression": "0 9 * * 1-5"},
            "sound_enabled": true,
            "sound_path": null,
            "enabled": true,
            "status": "recurring",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "last_fired_at_ms": null,
            "last_occurrence_ms": null
        });
        let reminder: Reminder = serde_json::from_value(raw).unwrap();
        match &reminder.schedule {
            Schedule::Cron {
                end_date_ms,
                max_occurrences,
                ..
            } => {
                assert_eq!(*end_date_ms, None);
                assert_eq!(*max_occurrences, None);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(reminder.occurrence_count, 0);
        assert_eq!(reminder.to_draft().cron_end, "");
        assert_eq!(reminder.to_draft().cron_max, "");
    }
}
