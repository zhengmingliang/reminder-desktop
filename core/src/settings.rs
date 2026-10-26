//! 用户偏好的持久化：目前只有主题模式，落盘到数据目录下的 settings.json。
//! 与提醒数据分开存，读写都走「先写临时文件再改名」，避免写一半崩溃留坏文件。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const SETTINGS_FILE: &str = "settings.json";

/// 主题模式：浅色 / 跟随系统 / 深色。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Light,
    System,
    Dark,
}

impl Default for ThemeMode {
    /// 默认跟随系统。
    fn default() -> Self {
        ThemeMode::System
    }
}

impl ThemeMode {
    /// 设置界面里用 0/1/2 传给 Slint（浅色 / 跟随系统 / 深色）。
    pub fn as_index(self) -> i32 {
        match self {
            ThemeMode::Light => 0,
            ThemeMode::System => 1,
            ThemeMode::Dark => 2,
        }
    }

    pub fn from_index(index: i32) -> ThemeMode {
        match index {
            0 => ThemeMode::Light,
            2 => ThemeMode::Dark,
            _ => ThemeMode::System,
        }
    }
}

/// 弹窗一直没被处理时，默认每隔多少分钟再响一次。
pub const DEFAULT_REPEAT_MINUTES: u32 = 5;

/// 定时备份默认每 6 小时一次；设为 0 表示关闭。
pub const DEFAULT_BACKUP_INTERVAL_MINUTES: u32 = 360;

fn default_repeat_minutes() -> u32 {
    DEFAULT_REPEAT_MINUTES
}

fn default_backup_interval_minutes() -> u32 {
    DEFAULT_BACKUP_INTERVAL_MINUTES
}

/// 定时备份间隔：0 表示关闭，其余夹到 60-1440 分钟（1 小时到 1 天）。
/// 设置面板只提供 0 / 60 / 360 / 1440 四档，这里兜住手改 settings.json 的离谱值。
pub fn clamp_backup_interval_minutes(minutes: u32) -> u32 {
    if minutes == 0 {
        0
    } else {
        minutes.clamp(60, 1440)
    }
}

/// 提醒数量默认上限，与 model::REMINDER_CAP 一致；可在设置里改。
pub const DEFAULT_REMINDER_CAP: u32 = 5_000;

fn default_reminder_cap() -> u32 {
    DEFAULT_REMINDER_CAP
}

/// 提醒数量上限夹到 100-50000：太小挡住正常使用，太大了列表与调度的
/// 计算量没有在这个量级上验证过。
pub fn clamp_reminder_cap(cap: u32) -> u32 {
    cap.clamp(100, 50_000)
}

fn default_hotkey_enabled() -> bool {
    true
}

fn default_hotkey_main() -> String {
    crate::hotkey::default_main().text()
}

fn default_hotkey_new() -> String {
    crate::hotkey::default_new().text()
}

/// 弹窗里「自定义…」留空时用的默认稍后时长（分钟）。只影响界面默认值，不限制用户输入。
pub const DEFAULT_SNOOZE_MINUTES: u32 = 10;
pub const SNOOZE_MINUTES_MIN: u32 = 1;
pub const SNOOZE_MINUTES_MAX: u32 = 525_600;

fn default_snooze_minutes() -> u32 {
    DEFAULT_SNOOZE_MINUTES
}

/// 默认稍后时长夹在合法范围内，设置面板输入非法时用它兜底。
pub fn clamp_snooze_minutes(value: u32) -> u32 {
    value.clamp(SNOOZE_MINUTES_MIN, SNOOZE_MINUTES_MAX)
}

fn default_dnd_start() -> String {
    "22:00".into()
}

fn default_dnd_end() -> String {
    "07:00".into()
}

/// 勿扰模式：静音弹窗 / 只记录。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DndMode {
    /// 弹窗照弹，但不响铃、不发系统通知。
    Silent,
    /// 不弹不响，只记到概览的「补看」列表。
    Record,
}

fn default_close_to_tray() -> bool {
    true
}

/// 回收站保留天数：默认 30 天，范围 1-365。
pub const DEFAULT_TRASH_KEEP_DAYS: u32 = 30;
pub const TRASH_KEEP_DAYS_MIN: u32 = 1;
pub const TRASH_KEEP_DAYS_MAX: u32 = 365;

fn default_trash_keep_days() -> u32 {
    DEFAULT_TRASH_KEEP_DAYS
}

/// 保留期输入夹在合法范围内，供设置面板校验用。
pub fn clamp_trash_keep_days(value: u32) -> u32 {
    value.clamp(TRASH_KEEP_DAYS_MIN, TRASH_KEEP_DAYS_MAX)
}

impl Default for DndMode {
    /// 默认只记录：勿扰时段最不打断人的做法。
    fn default() -> Self {
        DndMode::Record
    }
}

impl DndMode {
    /// 设置界面里用 0/1 传给 Slint（静音弹窗 / 只记录）。
    pub fn as_index(self) -> i32 {
        match self {
            DndMode::Silent => 0,
            DndMode::Record => 1,
        }
    }

    pub fn from_index(index: i32) -> DndMode {
        match index {
            0 => DndMode::Silent,
            _ => DndMode::Record,
        }
    }
}

/// 弹窗出现在哪块屏幕上。
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PopupScreen {
    /// 光标所在屏幕（默认）。纯 Wayland 拿不到全局光标，会自动退回主屏。
    #[default]
    Cursor,
    /// 系统主屏。
    Primary,
    /// 记住上一次弹窗所在的屏幕。
    Remember,
}

impl PopupScreen {
    pub fn as_index(self) -> i32 {
        match self {
            PopupScreen::Cursor => 0,
            PopupScreen::Primary => 1,
            PopupScreen::Remember => 2,
        }
    }

    pub fn from_index(index: i32) -> PopupScreen {
        match index {
            1 => PopupScreen::Primary,
            2 => PopupScreen::Remember,
            _ => PopupScreen::Cursor,
        }
    }

    /// 设置面板里的说明文字。
    pub fn hint(self) -> &'static str {
        match self {
            PopupScreen::Cursor => "跟随光标：弹窗出现在鼠标所在的那块屏幕",
            PopupScreen::Primary => "主屏：无论光标在哪都弹在主屏，适合固定工位",
            PopupScreen::Remember => "记住上次：沿用上一次弹窗出现过的屏幕",
        }
    }
}

/// 列表排列方式：按状态分组（默认），或按下次触发时间分档（今天 / 明天 / 本周 / 更远）。
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortMode {
    /// 默认按状态分组。
    #[default]
    Status,
    Time,
}

impl SortMode {
    pub fn as_index(self) -> i32 {
        match self {
            SortMode::Status => 0,
            SortMode::Time => 1,
        }
    }

    pub fn from_index(index: i32) -> SortMode {
        match index {
            1 => SortMode::Time,
            _ => SortMode::Status,
        }
    }
}

/// 一块显示器的位置与尺寸（物理像素）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorBox {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl MonitorBox {
    pub fn contains(&self, point: (i32, i32)) -> bool {
        point.0 >= self.x
            && point.0 < self.x + self.width as i32
            && point.1 >= self.y
            && point.1 < self.y + self.height as i32
    }

    pub fn anchor(&self) -> (i32, i32) {
        (self.x, self.y)
    }
}

/// 按策略挑一块屏幕。`primary` / `cursor_on` / `remembered` 都可能为 None
/// （纯 Wayland 没有全局光标、系统没报主屏、第一次用「记住上次」），
/// 逐个回退，最后兜底到列表里第一块。
pub fn pick_monitor<'a>(
    mode: PopupScreen,
    monitors: &'a [MonitorBox],
    primary: Option<&'a MonitorBox>,
    cursor_on: Option<&'a MonitorBox>,
    remembered: Option<(i32, i32)>,
) -> Option<&'a MonitorBox> {
    if monitors.is_empty() {
        return None;
    }
    let first = || monitors.first();
    match mode {
        // 跟随光标：光标不在任何屏幕上（Wayland）就退回主屏。
        PopupScreen::Cursor => cursor_on.or(primary).or_else(first),
        PopupScreen::Primary => primary.or_else(first),
        PopupScreen::Remember => remembered
            .and_then(|anchor| monitors.iter().find(|monitor| monitor.anchor() == anchor))
            // 上次那块屏幕不在了（拔掉外接屏），退回光标所在屏，再退回主屏。
            .or(cursor_on)
            .or(primary)
            .or_else(first),
    }
}

/// 解析 "HH:MM" 为当天分钟数（0..=1439），非法返回 None。
fn parse_hhmm(text: &str) -> Option<u32> {
    let (hour, minute) = text.trim().split_once(':')?;
    let hour: u32 = hour.trim().parse().ok()?;
    let minute: u32 = minute.trim().parse().ok()?;
    if hour < 24 && minute < 60 {
        Some(hour * 60 + minute)
    } else {
        None
    }
}

/// 文本是否是合法的 "HH:MM" 时间。设置面板输入校验用。
pub fn valid_hhmm(text: &str) -> bool {
    parse_hhmm(text).is_some()
}

/// 此刻是否落在勿扰时段内。支持跨午夜（如 22:00-07:00）；含开始、不含结束。
/// 未启用、起止非法或起止相同，都视为不在勿扰。
pub fn in_quiet_hours(
    now: chrono::DateTime<chrono::Local>,
    enabled: bool,
    start: &str,
    end: &str,
) -> bool {
    use chrono::Timelike;
    if !enabled {
        return false;
    }
    let Some(start) = parse_hhmm(start) else {
        return false;
    };
    let Some(end) = parse_hhmm(end) else {
        return false;
    };
    if start == end {
        return false;
    }
    let minute = now.hour() * 60 + now.minute();
    if start < end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub theme: ThemeMode,
    /// 更新清单地址；留空表示不做更新检查。
    #[serde(default)]
    pub update_url: String,
    /// 弹窗一直没被处理时，每隔多少分钟再响一次；0 表示不再响。
    #[serde(default = "default_repeat_minutes")]
    pub repeat_minutes: u32,
    /// 是否注册全局快捷键。仅 X11 会话生效。
    #[serde(default = "default_hotkey_enabled")]
    pub hotkey_enabled: bool,
    /// 呼出/隐藏主窗口的组合键文本，如 "Ctrl+Alt+R"。解析不出来时退回默认值。
    #[serde(default = "default_hotkey_main")]
    pub hotkey_main: String,
    /// 快速新建的组合键文本，如 "Ctrl+Alt+N"。
    #[serde(default = "default_hotkey_new")]
    pub hotkey_new: String,
    /// 勿扰时段开关：时段内到期的提醒按 dnd_mode 处理。
    #[serde(default)]
    pub dnd_enabled: bool,
    /// 勿扰开始时间 "HH:MM"（含）。
    #[serde(default = "default_dnd_start")]
    pub dnd_start: String,
    /// 勿扰结束时间 "HH:MM"（不含）；早于开始时间视为跨午夜。
    #[serde(default = "default_dnd_end")]
    pub dnd_end: String,
    /// 勿扰模式：静音弹窗 / 只记录。
    #[serde(default)]
    pub dnd_mode: DndMode,
    /// 点关闭按钮时的行为：true 隐藏到托盘后台继续提醒，false 直接退出。
    #[serde(default = "default_close_to_tray")]
    pub close_to_tray: bool,
    /// 回收站保留天数，超过后自动彻底删除；1-365。
    #[serde(default = "default_trash_keep_days")]
    pub trash_keep_days: u32,
    /// 列表排列方式：按状态分组 / 按时间分档。
    #[serde(default)]
    pub sort_mode: SortMode,
    /// 弹窗里「自定义…」的默认稍后时长（分钟）。
    #[serde(default = "default_snooze_minutes")]
    pub snooze_minutes: u32,
    /// 弹窗优先出现在哪块屏幕。
    #[serde(default)]
    pub popup_screen: PopupScreen,
    /// 「记住上次」用的锚点：上次弹窗所在屏幕的左上角坐标（物理像素）。
    /// 只存坐标不存索引，因为显示器顺序在重启后可能变化。
    #[serde(default)]
    pub popup_screen_anchor: Option<(i32, i32)>,
    /// 定时备份间隔（分钟）；0 表示关闭。到点把全部提醒写成一份带时间戳的副本。
    #[serde(default = "default_backup_interval_minutes")]
    pub backup_interval_minutes: u32,
    /// 备份目录；空表示用数据目录。崩溃回退用的 `.bak` 始终留在数据文件旁边。
    #[serde(default)]
    pub backup_dir: String,
    /// 提醒数量上限：新建到上限后会被拒绝；100-50000。
    #[serde(default = "default_reminder_cap")]
    pub reminder_cap: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            update_url: String::new(),
            repeat_minutes: DEFAULT_REPEAT_MINUTES,
            hotkey_enabled: true,
            hotkey_main: default_hotkey_main(),
            hotkey_new: default_hotkey_new(),
            dnd_enabled: false,
            dnd_start: default_dnd_start(),
            dnd_end: default_dnd_end(),
            dnd_mode: DndMode::default(),
            close_to_tray: true,
            trash_keep_days: DEFAULT_TRASH_KEEP_DAYS,
            sort_mode: SortMode::Status,
            snooze_minutes: DEFAULT_SNOOZE_MINUTES,
            popup_screen: PopupScreen::default(),
            popup_screen_anchor: None,
            backup_interval_minutes: DEFAULT_BACKUP_INTERVAL_MINUTES,
            backup_dir: String::new(),
            reminder_cap: DEFAULT_REMINDER_CAP,
        }
    }
}

pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SETTINGS_FILE)
}

/// 读取设置；文件不存在或内容损坏时回退到默认值（跟随系统）。
pub fn load_settings(path: &Path) -> Settings {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_settings(path: &Path, settings: &Settings) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(settings).unwrap_or_else(|_| b"{}".to_vec());
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_corrupt_file_falls_back_to_follow_system() {
        let dir = std::env::temp_dir().join(format!("rd-settings-{}", std::process::id()));
        let path = settings_path(&dir);
        assert_eq!(load_settings(&path).theme, ThemeMode::System);
        assert_eq!(load_settings(&path).repeat_minutes, DEFAULT_REPEAT_MINUTES);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(load_settings(&path).theme, ThemeMode::System);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 老版本写出来的 settings.json 没有 repeat_minutes，读回来应拿到默认 5 分钟。
    #[test]
    fn older_settings_without_repeat_field_get_the_default() {
        let dir = std::env::temp_dir().join(format!("rd-settings-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = settings_path(&dir);
        std::fs::write(&path, br#"{"theme":"dark","update_url":""}"#).unwrap();
        let loaded = load_settings(&path);
        assert_eq!(loaded.theme, ThemeMode::Dark);
        assert_eq!(loaded.repeat_minutes, DEFAULT_REPEAT_MINUTES);
        assert_eq!(
            loaded.sort_mode,
            SortMode::Status,
            "老设置里没有排列方式，应按状态分组"
        );
        assert!(loaded.hotkey_enabled, "老设置里没有快捷键开关，应默认开启");
        assert_eq!(
            loaded.hotkey_main, "Ctrl+Alt+R",
            "老设置里没有组合键，应回到默认"
        );
        assert_eq!(loaded.hotkey_new, "Ctrl+Alt+N");
        assert!(!loaded.dnd_enabled, "老设置里没有勿扰配置，应默认关闭");
        assert_eq!(loaded.dnd_start, "22:00");
        assert_eq!(loaded.dnd_end, "07:00");
        assert_eq!(loaded.dnd_mode, DndMode::Record);
        assert!(
            loaded.close_to_tray,
            "老设置里没有关闭行为开关，应默认隐藏到托盘"
        );
        assert_eq!(
            loaded.trash_keep_days, DEFAULT_TRASH_KEEP_DAYS,
            "老设置里没有回收站保留期，应默认 30 天"
        );
        assert_eq!(
            loaded.snooze_minutes, DEFAULT_SNOOZE_MINUTES,
            "老设置里没有默认稍后时长，应回到 10 分钟"
        );
        assert_eq!(
            loaded.popup_screen,
            PopupScreen::Cursor,
            "老设置里没有屏幕策略，应默认跟随光标"
        );
        assert_eq!(loaded.popup_screen_anchor, None);
        assert_eq!(
            loaded.backup_interval_minutes, DEFAULT_BACKUP_INTERVAL_MINUTES,
            "老设置里没有定时备份，应默认每 6 小时"
        );
        assert_eq!(
            loaded.backup_dir, "",
            "老设置里没有备份目录，应默认用数据目录"
        );
        assert_eq!(
            loaded.reminder_cap, DEFAULT_REMINDER_CAP,
            "老设置里没有数量上限，应默认 5000"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 提醒数量上限夹到 100-50000。
    #[test]
    fn reminder_cap_clamps_to_usable_range() {
        assert_eq!(clamp_reminder_cap(50), 100);
        assert_eq!(clamp_reminder_cap(5_000), 5_000);
        assert_eq!(clamp_reminder_cap(500_000), 50_000);
    }

    /// 定时备份间隔只认 0（关）与 60-1440 分钟，其余值收进范围。
    #[test]
    fn backup_interval_clamps_to_known_range() {
        assert_eq!(clamp_backup_interval_minutes(0), 0);
        assert_eq!(clamp_backup_interval_minutes(30), 60);
        assert_eq!(clamp_backup_interval_minutes(360), 360);
        assert_eq!(clamp_backup_interval_minutes(10_080), 1440);
    }

    #[test]
    fn theme_choice_roundtrips_and_uses_temp_rename() {
        let dir = std::env::temp_dir().join(format!("rd-settings-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = settings_path(&dir);
        save_settings(
            &path,
            &Settings {
                theme: ThemeMode::Dark,
                update_url: "https://example.com/latest.json".into(),
                repeat_minutes: 0,
                hotkey_enabled: false,
                hotkey_main: "Ctrl+Alt+M".into(),
                hotkey_new: "Ctrl+Shift+N".into(),
                dnd_enabled: true,
                dnd_start: "23:30".into(),
                dnd_end: "06:45".into(),
                dnd_mode: DndMode::Silent,
                close_to_tray: false,
                trash_keep_days: 7,
                sort_mode: SortMode::Time,
                snooze_minutes: 20,
                popup_screen: PopupScreen::Remember,
                popup_screen_anchor: Some((1920, 0)),
                backup_interval_minutes: 1440,
                backup_dir: "/srv/reminder-backups".into(),
                reminder_cap: 20_000,
            },
        )
        .unwrap();
        let loaded = load_settings(&path);
        assert_eq!(loaded.theme, ThemeMode::Dark);
        assert_eq!(loaded.update_url, "https://example.com/latest.json");
        // 关掉（0）也要如实存回来，不能被默认值顶掉。
        assert_eq!(loaded.repeat_minutes, 0);
        assert!(!loaded.hotkey_enabled);
        assert_eq!(loaded.hotkey_main, "Ctrl+Alt+M");
        assert_eq!(loaded.hotkey_new, "Ctrl+Shift+N");
        assert!(loaded.dnd_enabled);
        assert_eq!(loaded.dnd_start, "23:30");
        assert_eq!(loaded.dnd_end, "06:45");
        assert_eq!(loaded.dnd_mode, DndMode::Silent);
        assert!(!loaded.close_to_tray);
        assert_eq!(loaded.trash_keep_days, 7);
        assert_eq!(loaded.sort_mode, SortMode::Time);
        assert_eq!(loaded.snooze_minutes, 20, "默认稍后时长要如实存回来");
        assert_eq!(loaded.popup_screen, PopupScreen::Remember);
        assert_eq!(loaded.popup_screen_anchor, Some((1920, 0)));
        assert_eq!(
            loaded.backup_interval_minutes, 1440,
            "定时备份间隔要如实存回来"
        );
        assert_eq!(loaded.backup_dir, "/srv/reminder-backups");
        assert_eq!(loaded.reminder_cap, 20_000, "数量上限要如实存回来");
        assert_eq!(
            clamp_snooze_minutes(0),
            SNOOZE_MINUTES_MIN,
            "低于下限要夹回 1"
        );
        assert_eq!(clamp_snooze_minutes(u32::MAX), SNOOZE_MINUTES_MAX);
        assert_eq!(clamp_trash_keep_days(0), 1, "低于下限要夹回 1");
        assert_eq!(
            clamp_trash_keep_days(999),
            TRASH_KEEP_DAYS_MAX,
            "高于上限要夹回 365"
        );
        assert_eq!(clamp_trash_keep_days(30), 30);
        // 临时文件不应残留。
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(ThemeMode::from_index(2), ThemeMode::Dark);
        assert_eq!(ThemeMode::from_index(0).as_index(), 0);
        assert_eq!(DndMode::from_index(0), DndMode::Silent);
        assert_eq!(DndMode::from_index(7).as_index(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn at(hour: u32, minute: u32) -> chrono::DateTime<chrono::Local> {
        use chrono::TimeZone;
        chrono::Local
            .with_ymd_and_hms(2026, 10, 19, hour, minute, 0)
            .single()
            .unwrap()
    }

    /// 三种屏幕策略的取舍，以及各种「拿不到」时的回退顺序。
    #[test]
    fn pick_monitor_honours_each_strategy_with_fallbacks() {
        let primary = MonitorBox {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let second = MonitorBox {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let monitors = vec![primary, second];

        // 跟随光标：光标在副屏就选副屏。
        assert_eq!(
            pick_monitor(
                PopupScreen::Cursor,
                &monitors,
                Some(&primary),
                Some(&second),
                None
            ),
            Some(&second)
        );
        // 跟随光标但拿不到光标（纯 Wayland）→ 主屏。
        assert_eq!(
            pick_monitor(PopupScreen::Cursor, &monitors, Some(&primary), None, None),
            Some(&primary)
        );

        // 主屏：光标在副屏也不动。
        assert_eq!(
            pick_monitor(
                PopupScreen::Primary,
                &monitors,
                Some(&primary),
                Some(&second),
                None
            ),
            Some(&primary)
        );

        // 记住上次：锚点命中副屏。
        assert_eq!(
            pick_monitor(
                PopupScreen::Remember,
                &monitors,
                Some(&primary),
                Some(&second),
                Some((1920, 0))
            ),
            Some(&second)
        );
        // 记住上次但副屏被拔了 → 退回光标所在屏。
        assert_eq!(
            pick_monitor(
                PopupScreen::Remember,
                &monitors,
                Some(&primary),
                Some(&second),
                Some((3840, 0))
            ),
            Some(&second)
        );
        // 什么都没有时兜底到第一块，绝不返回 None。
        assert_eq!(
            pick_monitor(PopupScreen::Remember, &monitors, None, None, None),
            Some(&primary)
        );
        assert!(pick_monitor(PopupScreen::Cursor, &[], None, None, None).is_none());
    }

    #[test]
    fn quiet_hours_disabled_or_invalid_never_matches() {
        assert!(!in_quiet_hours(at(23, 0), false, "22:00", "07:00"));
        assert!(!in_quiet_hours(at(23, 0), true, "22:00", "22:00"));
        assert!(!in_quiet_hours(at(23, 0), true, "25:00", "07:00"));
        assert!(!in_quiet_hours(at(23, 0), true, "22:00", "7:60"));
        assert!(!in_quiet_hours(at(23, 0), true, "", "07:00"));
        assert!(!in_quiet_hours(at(23, 0), true, "22-00", "07:00"));
    }

    #[test]
    fn quiet_hours_same_day_range() {
        // 09:00-12:00：含开始、不含结束。
        assert!(in_quiet_hours(at(9, 0), true, "09:00", "12:00"));
        assert!(in_quiet_hours(at(10, 30), true, "09:00", "12:00"));
        assert!(!in_quiet_hours(at(8, 59), true, "09:00", "12:00"));
        assert!(!in_quiet_hours(at(12, 0), true, "09:00", "12:00"));
        assert!(!in_quiet_hours(at(23, 0), true, "09:00", "12:00"));
    }

    #[test]
    fn quiet_hours_overnight_range() {
        // 22:00-07:00 跨午夜。
        assert!(in_quiet_hours(at(22, 0), true, "22:00", "07:00"));
        assert!(in_quiet_hours(at(23, 59), true, "22:00", "07:00"));
        assert!(in_quiet_hours(at(0, 0), true, "22:00", "07:00"));
        assert!(in_quiet_hours(at(6, 59), true, "22:00", "07:00"));
        assert!(!in_quiet_hours(at(7, 0), true, "22:00", "07:00"));
        assert!(!in_quiet_hours(at(21, 59), true, "22:00", "07:00"));
        assert!(!in_quiet_hours(at(12, 0), true, "22:00", "07:00"));
    }
}
