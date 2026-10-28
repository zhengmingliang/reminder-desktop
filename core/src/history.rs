//! 提醒的历史记录：全生命周期事件的追加日志。
//!
//! 独立于 `reminders.json` 存成同目录的 `history.json`：提醒本体有版本与恢复
//! 引导，历史只是日志，坏了就当没有，绝不连累提醒数据。事件在每次操作时
//! 立即落盘，最多保留 `HISTORY_CAP` 条，超出的从最旧一端丢弃。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::millis_to_local;

/// 历史文件里最多保留的事件条数。约对应几个月的日常使用量。
pub const HISTORY_CAP: usize = 2000;

const VERSION: u32 = 1;

/// 事件类型。界面上的中文徽标见 [`HistoryKind::label`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    /// 新建提醒。
    Created,
    /// 到点弹出提醒弹窗。
    Fired,
    /// 到点前的提前提醒。
    Early,
    /// 用户在弹窗里选了稍后。
    Snoozed,
    /// 用户按了「知道了」。
    Acknowledged,
    /// 用户按了「已完成」。
    Completed,
    /// 待办卡被勾选。
    TodoDone,
    /// 待办卡被取消勾选。
    TodoReopened,
    /// 跳过了下一次触发（含取消跳过，看 detail）。
    Skipped,
    /// 列表上把提醒暂停。
    Paused,
    /// 列表上把提醒重新启用。
    Resumed,
    /// 程序没在跑错过的触发，启动后补发。
    Missed,
    /// 移入回收站。
    Trashed,
    /// 从回收站恢复。
    Restored,
    /// 彻底删除（含清空回收站，看 detail）。
    Deleted,
    /// 导入提醒。
    Imported,
}

impl HistoryKind {
    /// 界面徽标上的中文短标签。
    pub fn label(self) -> &'static str {
        match self {
            HistoryKind::Created => "新建",
            HistoryKind::Fired => "触发",
            HistoryKind::Early => "提前提醒",
            HistoryKind::Snoozed => "稍后",
            HistoryKind::Acknowledged => "已确认",
            HistoryKind::Completed => "已完成",
            HistoryKind::TodoDone => "待办完成",
            HistoryKind::TodoReopened => "待办重开",
            HistoryKind::Skipped => "跳过",
            HistoryKind::Paused => "已停用",
            HistoryKind::Resumed => "已启用",
            HistoryKind::Missed => "补发",
            HistoryKind::Trashed => "回收站",
            HistoryKind::Restored => "恢复",
            HistoryKind::Deleted => "彻底删除",
            HistoryKind::Imported => "导入",
        }
    }

    /// 归入哪个筛选组，界面按组做基础筛选。
    pub fn group(self) -> HistoryGroup {
        match self {
            HistoryKind::Fired | HistoryKind::Early | HistoryKind::Missed => HistoryGroup::Trigger,
            HistoryKind::Snoozed
            | HistoryKind::Acknowledged
            | HistoryKind::Completed
            | HistoryKind::TodoDone
            | HistoryKind::TodoReopened
            | HistoryKind::Skipped => HistoryGroup::Handle,
            HistoryKind::Created
            | HistoryKind::Paused
            | HistoryKind::Resumed
            | HistoryKind::Trashed
            | HistoryKind::Restored
            | HistoryKind::Deleted
            | HistoryKind::Imported => HistoryGroup::Manage,
        }
    }

    /// 从序列化文本还原；认不出的返回 None（老版本数据兼容走这里）。
    pub fn from_str_loose(text: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(text.to_string())).ok()
    }
}

/// 筛选组：「全部 / 触发 / 处理 / 管理」四档。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryGroup {
    All,
    /// 到点相关：触发、提前提醒、补发。
    Trigger,
    /// 用户对弹窗与待办的处理：稍后、确认、完成、待办勾选、跳过。
    Handle,
    /// 提醒本身的变化：新建、启停、回收站、导入、彻底删除。
    Manage,
}

impl HistoryGroup {
    /// 筛选 chip 上的文字。
    pub fn label(self) -> &'static str {
        match self {
            HistoryGroup::All => "全部",
            HistoryGroup::Trigger => "触发",
            HistoryGroup::Handle => "处理",
            HistoryGroup::Manage => "管理",
        }
    }

    /// 从界面筛选值还原；未知值一律当作全部。
    pub fn from_filter(text: &str) -> Self {
        match text {
            "trigger" => HistoryGroup::Trigger,
            "handle" => HistoryGroup::Handle,
            "manage" => HistoryGroup::Manage,
            _ => HistoryGroup::All,
        }
    }
}

/// 一条历史事件。`id` 是提醒 id，聚合事件（清空回收站、导入）留空；
/// `detail` 是给用户看的一句补充说明，可以为空。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEvent {
    pub at_ms: i64,
    pub kind: HistoryKind,
    #[serde(default)]
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
}

impl HistoryEvent {
    /// 展示用的本地时间文本，跨天带日期，同天只有时刻。
    pub fn time_text(&self, now: chrono::DateTime<chrono::Local>) -> String {
        let at = millis_to_local(self.at_ms);
        if at.date_naive() == now.date_naive() {
            at.format("%H:%M").to_string()
        } else {
            at.format("%m-%d %H:%M").to_string()
        }
    }
}

#[derive(Serialize, Deserialize)]
struct HistoryFile {
    version: u32,
    events: Vec<HistoryEvent>,
}

/// 追加式历史日志。`events` 按时间正序存放，展示时从尾部倒着取。
pub struct HistoryLog {
    path: PathBuf,
    pub events: Vec<HistoryEvent>,
}

impl HistoryLog {
    /// 从数据目录读 `history.json`。文件缺失或损坏都当作空日志：
    /// 历史是锦上添花的记录，任何情况下都不能影响提醒本体。
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("history.json");
        let events = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HistoryFile>(&bytes).ok())
            .filter(|file| file.version <= VERSION)
            .map(|file| file.events)
            .unwrap_or_default();
        Self { path, events }
    }

    /// 追加一条事件并立即落盘。返回是否成功写盘（只影响测试与日志，
    /// 写失败不回滚内存里的记录，下次操作会带出去）。
    pub fn record(
        &mut self,
        kind: HistoryKind,
        id: &str,
        title: &str,
        detail: impl Into<String>,
        now_ms: i64,
    ) -> bool {
        self.events.push(HistoryEvent {
            at_ms: now_ms,
            kind,
            id: id.to_string(),
            title: title.to_string(),
            detail: detail.into(),
        });
        if self.events.len() > HISTORY_CAP {
            let excess = self.events.len() - HISTORY_CAP;
            self.events.drain(..excess);
        }
        self.write()
    }

    /// 按筛选组倒序取最近 `limit` 条。
    pub fn recent(&self, group: HistoryGroup, limit: usize) -> Vec<HistoryEvent> {
        self.events
            .iter()
            .rev()
            .filter(|event| group == HistoryGroup::All || event.kind.group() == group)
            .take(limit)
            .cloned()
            .collect()
    }

    /// 当前条数（界面显示用）。
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// 原子写盘：先写临时文件再改名，和提醒本体同一套套路。
    fn write(&self) -> bool {
        let file = HistoryFile {
            version: VERSION,
            events: self.events.clone(),
        };
        let Ok(json) = serde_json::to_vec_pretty(&file) else {
            return false;
        };
        let tmp = self.path.with_extension("json.tmp");
        let write_ok = fs::File::create(&tmp)
            .and_then(|mut file| file.write_all(&json))
            .is_ok();
        if !write_ok {
            return false;
        }
        fs::rename(&tmp, &self.path).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::millis_to_local;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("reminder-history-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn record_appends_persists_and_caps() {
        let dir = temp_dir("cap");
        let mut log = HistoryLog::load(&dir);
        for index in 0..(HISTORY_CAP + 50) {
            log.record(
                HistoryKind::Fired,
                "id",
                "标题",
                "",
                1_000_000 + index as i64,
            );
        }
        assert_eq!(log.events.len(), HISTORY_CAP);
        assert_eq!(log.events[0].at_ms, 1_000_000 + 50);
        assert_eq!(
            log.events.last().unwrap().at_ms,
            1_000_000 + HISTORY_CAP as i64 + 49
        );
        // 重新打开还能读到，且数量仍是上限。
        let reloaded = HistoryLog::load(&dir);
        assert_eq!(reloaded.events.len(), HISTORY_CAP);
        assert_eq!(reloaded.events[0].at_ms, 1_000_000 + 50);
    }

    #[test]
    fn corrupt_file_loads_as_empty() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join("history.json"), b"{ not json").unwrap();
        let log = HistoryLog::load(&dir);
        assert!(log.is_empty());
        // 损坏文件不挡新记录：写一条后文件恢复正常。
        let mut log = log;
        assert!(log.record(HistoryKind::Created, "id", "标题", "", 5));
        assert_eq!(HistoryLog::load(&dir).len(), 1);
    }

    #[test]
    fn newer_file_version_is_ignored() {
        let dir = temp_dir("version");
        let file = HistoryFile {
            version: VERSION + 1,
            events: vec![HistoryEvent {
                at_ms: 1,
                kind: HistoryKind::Fired,
                id: "id".into(),
                title: "未来版本".into(),
                detail: String::new(),
            }],
        };
        fs::write(dir.join("history.json"), serde_json::to_vec(&file).unwrap()).unwrap();
        assert!(HistoryLog::load(&dir).is_empty());
    }

    #[test]
    fn recent_filters_by_group_in_reverse_order() {
        let mut log = HistoryLog {
            path: PathBuf::from("/dev/null"),
            events: Vec::new(),
        };
        log.record(HistoryKind::Fired, "a", "一", "", 100);
        log.record(HistoryKind::Completed, "b", "二", "", 200);
        log.record(HistoryKind::Paused, "c", "三", "", 300);
        let all = log.recent(HistoryGroup::All, 10);
        assert_eq!(
            all.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            ["三", "二", "一"]
        );
        let trigger = log.recent(HistoryGroup::Trigger, 10);
        assert_eq!(trigger.len(), 1);
        assert_eq!(trigger[0].kind, HistoryKind::Fired);
        let handle = log.recent(HistoryGroup::Handle, 10);
        assert_eq!(handle.len(), 1);
        assert_eq!(handle[0].kind, HistoryKind::Completed);
        let limited = log.recent(HistoryGroup::All, 2);
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].title, "三");
    }

    #[test]
    fn time_text_same_day_shows_clock_only() {
        let now = millis_to_local(1_765_000_000_000);
        let event = HistoryEvent {
            at_ms: now.timestamp_millis(),
            kind: HistoryKind::Fired,
            id: String::new(),
            title: "标题".into(),
            detail: String::new(),
        };
        assert_eq!(event.time_text(now).len(), 5, "同一天只有 HH:MM");
        let yesterday = HistoryEvent {
            at_ms: now.timestamp_millis() - 86_400_000,
            kind: HistoryKind::Fired,
            id: String::new(),
            title: "标题".into(),
            detail: String::new(),
        };
        assert_eq!(yesterday.time_text(now).len(), 11, "跨天是 MM-DD HH:MM");
    }

    #[test]
    fn kind_labels_and_groups_are_consistent() {
        // 每个类型都要有非空中文标签，且能从文本还原。
        let kinds = [
            HistoryKind::Created,
            HistoryKind::Fired,
            HistoryKind::Early,
            HistoryKind::Snoozed,
            HistoryKind::Acknowledged,
            HistoryKind::Completed,
            HistoryKind::TodoDone,
            HistoryKind::TodoReopened,
            HistoryKind::Skipped,
            HistoryKind::Paused,
            HistoryKind::Resumed,
            HistoryKind::Missed,
            HistoryKind::Trashed,
            HistoryKind::Restored,
            HistoryKind::Deleted,
            HistoryKind::Imported,
        ];
        for kind in kinds {
            assert!(!kind.label().is_empty());
            assert_eq!(
                HistoryKind::from_str_loose(kind.label()),
                None,
                "标签不是序列化文本"
            );
            let text = serde_json::to_string(&kind).unwrap();
            let parsed: HistoryKind = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed, kind);
        }
    }
}
