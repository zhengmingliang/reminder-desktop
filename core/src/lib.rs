//! 桌面提醒的纯逻辑层：模型、校验、到期计算、磁盘存储、铃声解码。
//! 界面进程只调用这里，方便单独测试，也避免以后换 UI 时改调度规则。

pub mod action;
pub mod audio;
pub mod cli;
pub mod cmd;
pub mod history;
pub mod hotkey;
pub mod ics;
pub mod instant;
pub mod mcp;
pub mod model;
pub mod schedule;
pub mod settings;
pub mod store;
pub mod transfer;
pub mod update;
pub mod validate;

pub use action::{
    kind_index, kind_name, kind_name_to_index, parse_action, CommandPlan, ReminderAction,
};
pub use audio::{check_sound_file, decode_bytes, read_sound, AudioSource, DEFAULT_CHIME};
pub use cmd::{
    format_detail, format_row, move_selection, parse_command, parse_snooze_arg, resolve_in_all,
    resolve_target, short_id, title_of, visible_reminders, Command,
};
pub use history::{HistoryEvent, HistoryGroup, HistoryKind, HistoryLog, HISTORY_CAP};
pub use hotkey::{default_main, default_new, from_text as hotkey_from_text, parse_hotkey, Hotkey};
pub use ics::{from_ics, ImportReport};
pub use model::{
    millis_to_local, tag_color, tag_rgb, Draft, Kind, Priority, Reminder, Schedule, Status,
    ACTION_MAX, COMMAND_MAX, TAG_COLORS, TAG_MAX, WORKDIR_MAX,
};
pub use schedule::{
    center_on_monitor, due_reminders, early_reminders, format_point, is_todo, list_texts,
    next_occurrence_ms, next_wake, recent_records, skipped_reminders, suggest_next_point,
    time_bucket, today_timeline, DueHit, EarlyHit, ListText, RecordEntry, SkippedHit,
    SnoozeSuggestion, TimelineEntry, WORK_END_HOUR, WORK_START_HOUR,
};
pub use settings::{
    clamp_backup_interval_minutes, clamp_reminder_cap, clamp_snooze_minutes, clamp_trash_keep_days,
    in_quiet_hours, load_settings, pick_monitor, save_settings, settings_path, valid_hhmm, DndMode,
    MonitorBox, PopupScreen, Settings, SortMode, ThemeMode, DEFAULT_REMINDER_CAP,
    DEFAULT_SNOOZE_MINUTES, DEFAULT_TRASH_KEEP_DAYS,
};
pub use store::{default_data_dir, Store};
pub use transfer::{from_json, to_ics, to_json};
pub use validate::{
    build_reminder, build_reminder_with_cap, inspect, next_cron_times, parse_max_snooze,
    FieldError, Report, MAX_SNOOZE_MAX, SNOOZE_MAX, SNOOZE_MIN,
};

/// 程序版本号。界面「当前版本」与更新比较统一取它，不再各处读 `env!("CARGO_PKG_VERSION")`。
/// 值来自 `core/Cargo.toml`；发版时 `app/Cargo.toml` 要一起改，下面的测试会拦住只改一边。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod version_tests {
    /// app 与 core 的版本号必须一致：界面显示走 core::VERSION，安装包名字走 app 的版本。
    #[test]
    fn app_and_core_versions_match() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../app/Cargo.toml");
        let text = std::fs::read_to_string(path).expect("读不到 app/Cargo.toml");
        let app_version = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("version = "))
            .map(|value| value.trim().trim_matches('"').to_string())
            .expect("app/Cargo.toml 里没有 version");
        assert_eq!(app_version, super::VERSION, "app 与 core 的版本号不一致");
    }
}
