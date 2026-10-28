use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::history::{HistoryKind, HistoryLog};
use crate::model::{Reminder, Schedule};

const VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileData {
    version: u32,
    reminders: Vec<Reminder>,
}

/// 数据打不开的原因。决定界面给什么样的引导。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockKind {
    /// 主文件与 `.bak` 都坏了，原文件已隔离成 `.broken`。
    Corrupt,
    /// 数据文件版本比当前程序新：能读不能写。
    NewerVersion { found: u32, supported: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub kind: BlockKind,
    /// 给用户看的一句话。
    pub message: String,
}

pub struct Store {
    path: PathBuf,
    pub reminders: Vec<Reminder>,
    /// 生命周期事件日志，存同目录的 `history.json`，与提醒本体分开。
    pub history: HistoryLog,
    persist_blocked: Option<Blocked>,
    repaired: bool,
    /// 备份与按天快照的落盘目录；None 表示跟数据文件同目录。
    backup_override: Option<PathBuf>,
}

impl Store {
    pub fn open(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let history = HistoryLog::load(
            &path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
        );
        match load_file(&path) {
            Load::Ready {
                reminders,
                repaired,
            } => {
                let store = Self {
                    path,
                    reminders,
                    history,
                    persist_blocked: None,
                    repaired,
                    backup_override: None,
                };
                if repaired {
                    let _ = store.write_all();
                }
                store
            }
            Load::ReadOnly {
                reminders,
                repaired,
                blocked,
            } => Self {
                path,
                reminders,
                history,
                persist_blocked: Some(blocked),
                repaired,
                backup_override: None,
            },
            Load::Blocked(blocked) => Self {
                path,
                reminders: Vec::new(),
                history,
                persist_blocked: Some(blocked),
                repaired: false,
                backup_override: None,
            },
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 主文件损坏、这次是用上一份备份恢复出来的。
    pub fn repaired_from_backup(&self) -> bool {
        self.repaired
    }

    pub fn persist_block_reason(&self) -> Option<&str> {
        self.persist_blocked
            .as_ref()
            .map(|blocked| blocked.message.as_str())
    }

    /// 打不开的具体原因，界面据此决定给哪种恢复引导。
    pub fn block(&self) -> Option<&Blocked> {
        self.persist_blocked.as_ref()
    }

    /// 现在是不是只读模式：能看、能导出，但保存会被拒绝。
    pub fn read_only(&self) -> bool {
        self.persist_blocked.is_some()
    }

    /// 记一条生命周期事件。只读模式下静默跳过（历史也是数据，不该在坏盘上硬写）。
    pub fn record_event(
        &mut self,
        kind: HistoryKind,
        id: &str,
        title: &str,
        detail: impl Into<String>,
        now_ms: i64,
    ) {
        if self.read_only() {
            return;
        }
        self.history.record(kind, id, title, detail, now_ms);
    }

    pub fn upsert(&mut self, reminder: Reminder) -> Result<(), String> {
        self.ensure_writable()?;
        if let Some(index) = self
            .reminders
            .iter()
            .position(|item| item.id == reminder.id)
        {
            self.reminders[index] = reminder;
        } else {
            self.reminders.push(reminder);
        }
        self.write_all()
    }

    /// 移入回收站（软删除）：条目保留在文件里，标记删除时间，不再参与调度与列表。
    pub fn delete(&mut self, id: &str, now_ms: i64) -> Result<(), String> {
        self.ensure_writable()?;
        let Some(index) = self.reminders.iter().position(|item| item.id == id) else {
            return Err("这条提醒已经不存在".into());
        };
        if self.reminders[index].deleted_at_ms.is_none() {
            self.reminders[index].deleted_at_ms = Some(now_ms);
            let title = self.reminders[index].title.clone();
            self.record_event(HistoryKind::Trashed, id, &title, "移入回收站", now_ms);
            self.write_all()?;
        }
        Ok(())
    }

    /// 从回收站恢复：清除删除标记。Cron 项把周期起点挪到现在，
    /// 并清掉稍后/跳过/提前记录，恢复后不会把删除期间错过的周期补报出来。
    pub fn restore_deleted(&mut self, id: &str, now_ms: i64) -> Result<(), String> {
        self.ensure_writable()?;
        let Some(item) = self.reminders.iter_mut().find(|item| item.id == id) else {
            return Err("这条提醒已经不存在".into());
        };
        if item.deleted_at_ms.is_none() {
            return Err("这条提醒不在回收站里".into());
        }
        item.deleted_at_ms = None;
        if matches!(item.schedule, Schedule::Cron { .. }) {
            item.last_occurrence_ms = Some(now_ms);
        }
        item.skip_occurrence_ms = None;
        item.snooze_until_ms = None;
        item.early_notice_sent_ms = None;
        item.updated_at_ms = now_ms;
        let title = item.title.clone();
        self.record_event(HistoryKind::Restored, id, &title, "从回收站恢复", now_ms);
        self.write_all()
    }

    /// 记下用户在弹窗里点过「知道了」。直接关掉弹窗不算，列表据此区分「看过了」和「被关掉」。
    /// 条目已经不存在时静默返回，弹窗可能指向刚被删掉的提醒。
    pub fn acknowledge(&mut self, id: &str, now_ms: i64) -> Result<(), String> {
        self.ensure_writable()?;
        let Some(item) = self.reminders.iter_mut().find(|item| item.id == id) else {
            return Ok(());
        };
        item.acknowledged_at_ms = Some(now_ms);
        let title = item.title.clone();
        self.record_event(HistoryKind::Acknowledged, id, &title, "知道了", now_ms);
        self.write_all()
    }

    /// 弹窗上按下「已完成」：这次触发记为已确认，并落一条完成记录。
    /// 完成次数是生命周期统计，重复提醒每按一次加一；一次性提醒最多也就一次。
    pub fn complete(&mut self, id: &str, now_ms: i64) -> Result<(), String> {
        self.ensure_writable()?;
        let Some(item) = self.reminders.iter_mut().find(|item| item.id == id) else {
            return Ok(());
        };
        if item.acknowledged_at_ms.is_none() {
            item.acknowledged_at_ms = Some(now_ms);
        }
        item.completed_at_ms = Some(now_ms);
        item.completion_count = item.completion_count.saturating_add(1);
        let title = item.title.clone();
        self.record_event(HistoryKind::Completed, id, &title, "已完成", now_ms);
        self.write_all()
    }

    /// 合并导入：id 已经存在的跳过（不动本机已有数据），回收站里的条目不带进来。
    /// 返回 (新增条数, 跳过条数)。
    pub fn merge_import(
        &mut self,
        incoming: Vec<Reminder>,
        now_ms: i64,
    ) -> Result<(usize, usize), String> {
        self.ensure_writable()?;
        let existing: HashSet<String> = self.reminders.iter().map(|item| item.id.clone()).collect();
        let mut added = 0usize;
        let mut skipped = 0usize;
        for mut item in incoming {
            if item.is_deleted() || existing.contains(&item.id) {
                skipped += 1;
                continue;
            }
            // 循环提醒从导入时刻往后排，不把导出之前的周期补报出来；
            // 稍后 / 跳过 / 提前的记录属于原来那台机器，一律清掉。
            if matches!(item.schedule, Schedule::Cron { .. }) {
                item.last_occurrence_ms = Some(now_ms);
            }
            item.skip_occurrence_ms = None;
            item.snooze_until_ms = None;
            item.early_notice_sent_ms = None;
            item.updated_at_ms = now_ms;
            self.reminders.push(item);
            added += 1;
        }
        if added > 0 {
            self.record_event(
                HistoryKind::Imported,
                "",
                "导入",
                format!("导入 {added} 条提醒"),
                now_ms,
            );
            self.write_all()?;
        }
        Ok((added, skipped))
    }

    /// 彻底删除：从文件里真正移除，不可恢复。
    pub fn purge(&mut self, id: &str) -> Result<(), String> {
        self.ensure_writable()?;
        let title = self
            .reminders
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.title.clone());
        let before = self.reminders.len();
        self.reminders.retain(|item| item.id != id);
        if self.reminders.len() == before {
            return Err("这条提醒已经不存在".into());
        }
        if let Some(title) = title {
            self.record_event(
                HistoryKind::Deleted,
                id,
                &title,
                "彻底删除",
                Local::now().timestamp_millis(),
            );
        }
        self.write_all()
    }

    /// 清空回收站，返回清除的条数。
    pub fn empty_trash(&mut self) -> Result<usize, String> {
        self.ensure_writable()?;
        let before = self.reminders.len();
        self.reminders.retain(|item| item.deleted_at_ms.is_none());
        let purged = before - self.reminders.len();
        if purged > 0 {
            self.record_event(
                HistoryKind::Deleted,
                "",
                "回收站",
                format!("清空回收站，共 {purged} 条"),
                Local::now().timestamp_millis(),
            );
            self.write_all()?;
        }
        Ok(purged)
    }

    /// 彻底删除删除时间超过保留期的条目，返回清除的条数。保留期为 0 表示不自动清理。
    pub fn purge_expired(&mut self, now_ms: i64, keep_days: u32) -> Result<usize, String> {
        self.ensure_writable()?;
        if keep_days == 0 {
            return Ok(0);
        }
        let horizon = now_ms - i64::from(keep_days) * 86_400_000;
        let titles: Vec<String> = self
            .reminders
            .iter()
            .filter(|item| {
                item.deleted_at_ms
                    .is_some_and(|deleted_at| deleted_at <= horizon)
            })
            .map(|item| item.title.clone())
            .collect();
        let before = self.reminders.len();
        self.reminders.retain(|item| {
            item.deleted_at_ms
                .is_none_or(|deleted_at| deleted_at > horizon)
        });
        let purged = before - self.reminders.len();
        if purged > 0 {
            self.record_event(
                HistoryKind::Deleted,
                "",
                "回收站",
                format!("保留期到，自动清除 {} 条：{}", purged, titles.join("、")),
                now_ms,
            );
            self.write_all()?;
        }
        Ok(purged)
    }

    /// 正常列表里的条数（不含回收站），新建上限按这个算。
    pub fn active_count(&self) -> usize {
        self.reminders
            .iter()
            .filter(|item| item.deleted_at_ms.is_none())
            .count()
    }

    /// 回收站里的条数。
    pub fn trash_count(&self) -> usize {
        self.reminders.len() - self.active_count()
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.ensure_writable()?;
        self.write_all()
    }

    /// 每天最多留一份自动快照（文件名只带日期）；当天已经有了就跳过。
    /// 万一某次改动写坏了，除了 `.bak` 的一步回退，还能按天往回找。
    pub fn daily_backup(&self) -> Result<Option<PathBuf>, String> {
        let dir = self.backup_dir();
        let path = dir.join(format!(
            "reminders-{}.json",
            chrono::Local::now().format("%Y%m%d")
        ));
        if path.exists() {
            return Ok(None);
        }
        let bytes = encode(&self.reminders)?;
        atomic_write(&path, &bytes)?;
        prune_backups(&dir, KEEP_BACKUPS);
        Ok(Some(path))
    }

    /// 把当前内存里的提醒写成一份带时间戳的副本，不替换正在使用的文件。
    /// 只保留最近 `KEEP_BACKUPS` 份，更早的副本会被删除。
    pub fn backup(&self) -> Result<PathBuf, String> {
        let dir = self.backup_dir();
        let path = fresh_backup_path(&dir);
        let bytes = encode(&self.reminders)?;
        atomic_write(&path, &bytes)?;
        prune_backups(&dir, KEEP_BACKUPS);
        Ok(path)
    }

    /// 已有的备份文件，最新的排在前面。
    pub fn list_backups(&self) -> Vec<PathBuf> {
        list_backup_files(&self.backup_dir())
    }

    /// 恢复失败等情况下重新锁回只读，让界面状态和数据真实情况一致。
    pub fn mark_read_only(&mut self, reason: &str) {
        self.persist_blocked = Some(Blocked {
            kind: BlockKind::Corrupt,
            message: reason.to_string(),
        });
    }

    /// 只读模式下把当前能读到的数据导出成一个 JSON 文件，写到数据目录的 export/。
    /// 这是用户「先备份再升级」那一步的落点：不需要写主数据文件。
    pub fn export_snapshot(&self, data_dir: &Path) -> Result<Vec<PathBuf>, String> {
        let dir = data_dir.join("export");
        fs::create_dir_all(&dir).map_err(|error| format!("无法创建导出目录：{error}"))?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let json_path = dir.join(format!("readonly-{stamp}.json"));
        let text = crate::transfer::to_json(&self.reminders, chrono::Local::now())?;
        fs::write(&json_path, text).map_err(|error| format!("写入导出文件失败：{error}"))?;
        // 顺手导一份 .ics：只读场景下用户往往是想把提醒搬到别处继续用。
        let ics_path = dir.join(format!("readonly-{stamp}.ics"));
        fs::write(
            &ics_path,
            crate::transfer::to_ics(&self.reminders, chrono::Local::now()),
        )
        .map_err(|error| format!("写入日历文件失败：{error}"))?;
        Ok(vec![json_path, ics_path])
    }

    /// 从恢复引导里选了一份备份：这是用户显式许可的一次写入，所以先解除只读。
    /// 只用于「损坏」和「版本过新」两种场景；解除后调用方要刷新界面状态。
    pub fn leave_read_only(&mut self) {
        self.persist_blocked = None;
    }

    /// 用一份备份替换当前提醒。替换前会先备份当前数据，恢复后仍可撤回。
    /// 返回恢复后的提醒条数。
    pub fn restore(&mut self, backup: &Path) -> Result<usize, String> {
        self.ensure_writable()?;
        let data = read_data(backup)?;
        if data.version == 0 || data.version > VERSION {
            return Err(format!(
                "这份备份的版本是 {}，当前程序无法读取",
                data.version
            ));
        }
        self.backup()?;
        self.reminders = data.reminders;
        let count = self.reminders.len();
        self.record_event(
            HistoryKind::Restored,
            "",
            "数据恢复",
            format!("从备份恢复 {count} 条提醒"),
            Local::now().timestamp_millis(),
        );
        self.write_all()?;
        Ok(count)
    }

    /// 指定备份与按天快照的落盘目录；None 退回数据文件同目录。
    /// 目录不存在会尝试创建，创建失败返回错误、原目录保持不变。
    /// 崩溃回退用的 `.bak` 不受影响，始终留在数据文件旁边——它是同目录原子替换的一部分。
    pub fn set_backup_dir(&mut self, dir: Option<PathBuf>) -> Result<(), String> {
        if let Some(path) = &dir {
            fs::create_dir_all(path).map_err(|error| format!("无法创建备份目录：{error}"))?;
        }
        self.backup_override = dir;
        Ok(())
    }

    /// 当前生效的备份目录（含按天快照与「立即备份」的副本）。
    pub fn backup_location(&self) -> PathBuf {
        self.backup_dir()
    }

    fn backup_dir(&self) -> PathBuf {
        if let Some(dir) = &self.backup_override {
            return dir.clone();
        }
        self.path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    }

    fn ensure_writable(&self) -> Result<(), String> {
        if let Some(blocked) = &self.persist_blocked {
            return Err(blocked.message.clone());
        }
        Ok(())
    }

    fn write_all(&self) -> Result<(), String> {
        let bytes = encode(&self.reminders)?;
        atomic_write(&self.path, &bytes)
    }
}

fn encode(reminders: &[Reminder]) -> Result<Vec<u8>, String> {
    let data = FileData {
        version: VERSION,
        reminders: reminders.to_vec(),
    };
    serde_json::to_vec_pretty(&data).map_err(|error| format!("无法序列化提醒数据：{error}"))
}

enum Load {
    Ready {
        reminders: Vec<Reminder>,
        repaired: bool,
    },
    /// 数据能读，但要锁成只读（版本比程序新）。
    ReadOnly {
        reminders: Vec<Reminder>,
        repaired: bool,
        blocked: Blocked,
    },
    Blocked(Blocked),
}

fn load_file(path: &Path) -> Load {
    if !path.exists() {
        return Load::Ready {
            reminders: Vec::new(),
            repaired: false,
        };
    }
    match read_data(path) {
        Ok(data) => accept(path, data, false),
        Err(error) => {
            let bak = backup_path(path);
            if bak.exists() {
                if let Ok(data) = read_data(&bak) {
                    return accept(path, data, true);
                }
            }
            quarantine(path);
            Load::Blocked(Blocked {
                kind: BlockKind::Corrupt,
                message: format!("提醒数据损坏，已保留原文件并进入只读模式，避免覆盖。{error}"),
            })
        }
    }
}

fn accept(path: &Path, data: FileData, repaired: bool) -> Load {
    if data.version == 0 || data.version > VERSION {
        // 版本比程序新：数据本身没问题，是程序旧了。这种要放行查看，只拒绝写入，
        // 用户才能先导出备份、再升级程序，而不是被卡在「能看不能存」又不知道怎么办。
        if data.version > VERSION {
            return Load::ReadOnly {
                reminders: data.reminders,
                repaired,
                blocked: Blocked {
                    kind: BlockKind::NewerVersion {
                        found: data.version,
                        supported: VERSION,
                    },
                    message: format!(
                        "数据文件版本是 {}，当前程序只认识版本 {VERSION}。已进入只读模式：可以查看和导出，但不能保存。请先导出备份再升级程序。文件：{}",
                        data.version,
                        path.display()
                    ),
                },
            };
        }
        Load::Blocked(Blocked {
            kind: BlockKind::NewerVersion {
                found: data.version,
                supported: VERSION,
            },
            message: format!(
                "数据文件版本是 {}，当前程序只认识版本 {VERSION}。为避免覆盖，已暂停保存。文件：{}",
                data.version,
                path.display()
            ),
        })
    } else {
        Load::Ready {
            reminders: data.reminders,
            repaired,
        }
    }
}

fn read_data(path: &Path) -> Result<FileData, String> {
    let mut file =
        File::open(path).map_err(|error| format!("无法读取 {}：{error}", path.display()))?;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("无法读取 {}：{error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("JSON 无法解析：{error}"))
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "reminders.json".into());
    name.push(".bak");
    path.with_file_name(name)
}

fn quarantine(path: &Path) {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "reminders.json".into());
    name.push(".broken");
    let target = path.with_file_name(name);
    let _ = fs::rename(path, target);
}

const KEEP_BACKUPS: usize = 10;

/// 备份文件名按毫秒递增，同一毫秒内的重复备份会顺延，避免覆盖已有副本。
fn fresh_backup_path(dir: &Path) -> PathBuf {
    let mut at = chrono::Local::now();
    loop {
        let name = format!("reminders-{}.json", at.format("%Y%m%d-%H%M%S%3f"));
        let path = dir.join(name);
        if !path.exists() {
            return path;
        }
        at += chrono::Duration::milliseconds(1);
    }
}

fn is_backup_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("reminders-") && name.ends_with(".json"))
}

/// 文件名里带时间戳，字典序就是时间顺序；返回结果最新的在前。
fn list_backup_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| is_backup_name(path))
        .collect();
    files.sort();
    files.reverse();
    files
}

fn prune_backups(dir: &Path, keep: usize) {
    for old in list_backup_files(dir).into_iter().skip(keep) {
        let _ = fs::remove_file(old);
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("无法创建目录：{error}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|error| format!("无法写入临时文件：{error}"))?;
        file.write_all(bytes)
            .map_err(|error| format!("无法写入临时文件：{error}"))?;
        file.sync_all()
            .map_err(|error| format!("无法刷盘：{error}"))?;
    }
    // 只把还能解析的旧文件留作备份，避免修复损坏文件时把坏内容写进 .bak。
    if path.exists() && read_data(path).is_ok() {
        let bak = backup_path(path);
        let _ = fs::copy(path, bak);
    }
    fs::rename(&tmp, path).map_err(|error| format!("无法替换数据文件：{error}"))?;
    Ok(())
}

pub fn default_data_dir() -> PathBuf {
    if let Some(dirs) = directories_fallback() {
        return dirs;
    }
    PathBuf::from("reminder-desktop-data")
}

fn directories_fallback() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("APPDATA")?;
        return Some(PathBuf::from(base).join("ReminderDesktop"));
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        return Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("ReminderDesktop"),
        );
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return Some(PathBuf::from(xdg).join("reminder-desktop"));
        }
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("reminder-desktop"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Draft, Schedule};
    use crate::validate::build_reminder;
    use chrono::Local;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("reminder-desktop-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir.join("reminders.json")
    }

    fn one() -> Reminder {
        let mut draft = Draft::blank();
        draft.title = "测试".into();
        draft.minutes = "5".into();
        build_reminder(&draft, None, Local::now(), 0).unwrap()
    }

    /// 用一份手写的旧版数据文件验证：没有 deleted_at_ms 字段也能读（向后兼容），
    /// 带 deleted_at_ms 的条目读进来后在回收站里，启动清理会按保留期处理。
    #[test]
    fn legacy_file_without_deleted_at_still_loads_and_purges_expired() {
        let text = r#"{
  "version": 1,
  "reminders": [
    {
      "id": "legacy-active",
      "title": "正常提醒",
      "body": "",
      "schedule": { "kind": "delay", "minutes": 30, "fire_at_ms": 9999999999999 },
      "enabled": true,
      "status": "pending",
      "sound_enabled": false,
      "sound_path": null,
      "created_at_ms": 1760000000000,
      "updated_at_ms": 1760000000000,
      "last_fired_at_ms": null,
      "snooze_until_ms": null,
      "early_minutes": 0,
      "early_notice_sent_ms": null,
      "occurrence_count": 0,
      "skip_occurrence_ms": null
    },
    {
      "id": "legacy-deleted",
      "title": "很久前删除的提醒",
      "body": "",
      "schedule": { "kind": "cron", "expression": "0 9 * * 1-5" },
      "enabled": true,
      "status": "recurring",
      "sound_enabled": false,
      "sound_path": null,
      "created_at_ms": 1760000000000,
      "updated_at_ms": 1760000000000,
      "last_fired_at_ms": null,
      "snooze_until_ms": null,
      "early_minutes": 0,
      "early_notice_sent_ms": null,
      "occurrence_count": 0,
      "skip_occurrence_ms": null,
      "deleted_at_ms": 946684800000
    }
  ]
}"#;
        let path = temp_path("legacy");
        fs::write(&path, text).unwrap();
        let mut store = Store::open(path.clone());
        assert_eq!(store.reminders.len(), 2, "旧数据要能原样读进来");
        assert!(
            store.reminders[0].deleted_at_ms.is_none(),
            "老数据没有删除标记"
        );
        assert!(store.reminders[1].is_deleted());
        assert_eq!(store.active_count(), 1);

        // 启动清理：删除标记超过保留期的应被彻底删除并落盘。
        let now = 1_800_000_000_000i64;
        assert_eq!(store.purge_expired(now, 30).unwrap(), 1);
        let reloaded = Store::open(path);
        assert_eq!(reloaded.reminders.len(), 1);
        assert_eq!(reloaded.reminders[0].id, "legacy-active");
    }

    #[test]
    fn roundtrip_and_backup_survive_reload() {
        let path = temp_path("round");
        let mut store = Store::open(path.clone());
        let reminder = one();
        let id = reminder.id.clone();
        store.upsert(reminder.clone()).unwrap();
        store.upsert(reminder).unwrap();
        assert!(backup_path(&path).exists(), "第二次保存应留下上一份备份");
        let loaded = Store::open(path.clone());
        assert_eq!(loaded.reminders.len(), 1);
        assert_eq!(loaded.reminders[0].id, id);
        let copy = loaded.backup().unwrap();
        assert!(copy.exists());
        store.delete(&id, 1_000).unwrap();
        // 软删除：条目留在文件里，带删除标记；重开也能看到。
        assert_eq!(store.active_count(), 0);
        assert_eq!(store.trash_count(), 1);
        let reloaded = Store::open(path);
        assert_eq!(reloaded.reminders.len(), 1);
        assert_eq!(reloaded.reminders[0].deleted_at_ms, Some(1_000));
    }

    #[test]
    fn corrupt_main_file_falls_back_to_bak_and_blocks_when_both_bad() {
        let path = temp_path("corrupt");
        let mut store = Store::open(path.clone());
        store.upsert(one()).unwrap();
        store.upsert(one()).unwrap();
        fs::write(&path, b"{ this is not json").unwrap();
        let recovered = Store::open(path.clone());
        assert_eq!(recovered.reminders.len(), 1);
        assert!(recovered.persist_block_reason().is_none());
        assert!(
            recovered.repaired_from_backup(),
            "从备份恢复出来时要能被调用方发现"
        );
        assert!(read_data(&path).is_ok(), "损坏的主文件应从备份恢复");
        assert!(
            !Store::open(path.clone()).repaired_from_backup(),
            "文件正常时不算修复"
        );

        fs::write(&path, b"not-json").unwrap();
        fs::write(backup_path(&path), b"also-not").unwrap();
        let blocked = Store::open(path.clone());
        assert!(blocked.reminders.is_empty());
        assert!(blocked.persist_block_reason().unwrap().contains("损坏"));
        assert_eq!(
            blocked.block().map(|reason| reason.kind.clone()),
            Some(BlockKind::Corrupt),
            "两份都坏时原因应是「损坏」，界面要给恢复引导"
        );
        let error = {
            let mut blocked = blocked;
            blocked.upsert(one())
        };
        assert!(error.is_err());
        assert!(path.with_file_name("reminders.json.broken").exists() || !path.exists());
    }

    /// 数据版本比程序新：能读能看，但保存必须被拒绝，并给出「先导出再升级」的提示。
    #[test]
    fn newer_version_is_read_only_but_still_visible() {
        let path = temp_path("newer");
        let mut store = Store::open(path.clone());
        store.upsert(one()).unwrap();
        let mut data = read_data(&path).unwrap();
        data.version = VERSION + 1;
        fs::write(&path, serde_json::to_vec_pretty(&data).unwrap()).unwrap();
        // 主文件坏了才不会走备份分支，这里把 .bak 写坏避免它顶上来。
        fs::write(backup_path(&path), b"broken").unwrap();

        let mut opened = Store::open(path.clone());
        assert_eq!(opened.reminders.len(), 1, "只读模式下仍要看得到数据");
        assert!(opened.read_only());
        match opened.block().map(|blocked| &blocked.kind) {
            Some(BlockKind::NewerVersion { found, supported }) => {
                assert_eq!(*found, VERSION + 1);
                assert_eq!(*supported, VERSION);
            }
            other => panic!("expected newer-version block, got {other:?}"),
        }
        let message = opened.persist_block_reason().unwrap().to_string();
        assert!(message.contains("只读"), "{message}");
        assert!(message.contains("导出"), "要引导用户先备份：{message}");

        // 任何写入都必须被拒绝，且文件不能被改掉。
        let before = fs::read(&path).unwrap();
        assert!(opened.upsert(one()).is_err());
        assert!(opened.save().is_err());
        assert_eq!(fs::read(&path).unwrap(), before, "只读模式不能改数据文件");
    }

    #[test]
    fn newer_version_is_not_overwritten() {
        let path = temp_path("version");
        fs::write(&path, br#"{"version":9,"reminders":[]}"#).unwrap();
        let mut store = Store::open(path.clone());
        assert!(store.persist_block_reason().unwrap().contains("版本"));
        assert!(store.upsert(one()).is_err());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 9") || text.contains("\"version\":9"));
    }

    #[test]
    fn schedule_field_roundtrips() {
        let path = temp_path("cron");
        let mut draft = Draft::blank();
        draft.title = "日报".into();
        draft.kind = crate::model::Kind::Cron;
        draft.cron = "0 18 * * 1-5".into();
        let reminder = build_reminder(&draft, None, Local::now(), 0).unwrap();
        let mut store = Store::open(path.clone());
        store.upsert(reminder).unwrap();
        let loaded = Store::open(path);
        match &loaded.reminders[0].schedule {
            Schedule::Cron { expression, .. } => assert_eq!(expression, "0 18 * * 1-5"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn backups_are_pruned_to_the_newest_ones() {
        let path = temp_path("prune");
        let dir = path.parent().unwrap().to_path_buf();
        for i in 0..KEEP_BACKUPS + 3 {
            fs::write(dir.join(format!("reminders-20260101-{i:06}.json")), b"{}").unwrap();
        }
        prune_backups(&dir, KEEP_BACKUPS);
        let left = list_backup_files(&dir);
        assert_eq!(left.len(), KEEP_BACKUPS);
        assert!(left[0].ends_with("reminders-20260101-000012.json"));
        assert!(left[KEEP_BACKUPS - 1].ends_with("reminders-20260101-000003.json"));
    }

    #[test]
    fn daily_backup_is_written_once_per_day_and_can_be_listed() {
        let path = temp_path("daily");
        let mut store = Store::open(path.clone());
        store.upsert(one()).unwrap();
        let first = store.daily_backup().unwrap().expect("首日应生成快照");
        assert_eq!(
            first.file_name().unwrap().to_string_lossy(),
            format!("reminders-{}.json", Local::now().format("%Y%m%d"))
        );
        assert_eq!(read_data(&first).unwrap().reminders.len(), 1);
        assert!(store.daily_backup().unwrap().is_none(), "同一天只留一份");
        assert!(store.list_backups().contains(&first));
    }

    #[test]
    fn restore_replaces_reminders_and_keeps_a_pre_restore_backup() {
        let path = temp_path("restore");
        let mut store = Store::open(path.clone());
        let reminder = one();
        let id = reminder.id.clone();
        store.upsert(reminder).unwrap();
        let saved = store.backup().unwrap();
        store.purge(&id).unwrap();
        assert!(store.reminders.is_empty());
        let count = store.restore(&saved).unwrap();
        assert_eq!(count, 1);
        assert_eq!(Store::open(path).reminders.len(), 1);
        assert!(saved.exists(), "恢复不能删除被恢复的备份");
        let backups = store.list_backups();
        assert_eq!(backups.len(), 2);
        assert_ne!(backups[0], saved);
        assert!(read_data(&backups[0]).unwrap().reminders.is_empty());
    }

    /// 弹窗「已完成」：确认这次触发并累计次数；再按一次继续加。
    #[test]
    fn complete_marks_acknowledged_and_counts() {
        let path = temp_path("complete");
        let mut store = Store::open(path);
        store.upsert(one()).unwrap();
        let id = store.reminders[0].id.clone();

        store.complete(&id, 1_000).unwrap();
        let item = &store.reminders[0];
        assert_eq!(item.acknowledged_at_ms, Some(1_000), "完成必然包含确认");
        assert_eq!(item.completed_at_ms, Some(1_000));
        assert_eq!(item.completion_count, 1);

        // 先点「知道了」再完成：确认时间保持更早的那次。
        store.acknowledge(&id, 2_000).unwrap();
        store.complete(&id, 3_000).unwrap();
        let item = &store.reminders[0];
        assert_eq!(item.acknowledged_at_ms, Some(2_000));
        assert_eq!(item.completed_at_ms, Some(3_000));
        assert_eq!(item.completion_count, 2, "重复提醒每按一次加一");

        let reloaded = Store::open(temp_path("complete-again"));
        assert_eq!(reloaded.reminders.len(), 0, "占位：换路径重开是新库");
        let _ = reloaded;
    }

    /// 指定了备份目录后，备份与按天快照都写到那里；`.bak` 仍留在数据文件旁边，
    /// 目录建不出来时报错并保留原目录。
    #[test]
    fn backups_follow_the_configured_directory() {
        let path = temp_path("backupdir");
        let data_dir = path.parent().unwrap().to_path_buf();
        let backup_dir = data_dir.parent().unwrap().join("backup-spot");
        let mut store = Store::open(path.clone());
        store.upsert(one()).unwrap();

        store.set_backup_dir(Some(backup_dir.clone())).unwrap();
        assert_eq!(store.backup_location(), backup_dir);
        assert!(backup_dir.is_dir(), "目录不存在时应顺手创建");

        let copy = store.backup().unwrap();
        assert!(copy.starts_with(&backup_dir), "立即备份应落在新目录");
        let snap = store.daily_backup().unwrap().expect("快照应写进新目录");
        assert!(snap.starts_with(&backup_dir));
        assert!(
            store.list_backups().contains(&copy),
            "「从备份恢复」的列表应来自新目录"
        );

        store.upsert(one()).unwrap();
        assert!(
            backup_path(&path).exists(),
            ".bak 是崩溃回退的一部分，必须留在数据文件旁边"
        );

        // 数据文件自己的路径不能当目录用：创建失败且原目录保持不变。
        let error = store.set_backup_dir(Some(path.clone()));
        assert!(error.is_err(), "把文件当目录应报错");
        assert_eq!(store.backup_location(), backup_dir, "失败后应保留原目录");

        // 退回 None：备份回到数据目录。
        store.set_backup_dir(None).unwrap();
        assert_eq!(store.backup_location(), data_dir);

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&backup_dir);
    }

    /// 合并导入：新 id 进来，已有 id 原样保留，回收站里的不带。
    #[test]
    fn merge_import_adds_new_and_skips_known_or_deleted() {
        let path = temp_path("import");
        let mut store = Store::open(path);
        let existing = one();
        let existing_id = existing.id.clone();
        store.upsert(existing).unwrap();

        let mut fresh = one();
        fresh.title = "导入的新提醒".into();
        let mut trashed = one();
        trashed.deleted_at_ms = Some(1);
        let mut duplicate = one();
        duplicate.id = existing_id.clone();
        duplicate.title = "想覆盖的".into();

        let now = 1_800_000_000_000i64;
        let (added, skipped) = store
            .merge_import(vec![fresh, trashed, duplicate], now)
            .unwrap();
        assert_eq!((added, skipped), (1, 2));
        assert_eq!(store.active_count(), 2);
        let kept = store
            .reminders
            .iter()
            .find(|item| item.id == existing_id)
            .expect("原来的那条还在");
        assert_ne!(kept.title, "想覆盖的", "同 id 不该覆盖已有数据");
    }

    /// 点过「知道了」的确认时间要落盘，重开程序还在；条目不存在时静默返回。
    #[test]
    fn acknowledge_persists_and_survives_reload() {
        let path = temp_path("ack");
        let mut store = Store::open(path.clone());
        let item = one();
        let id = item.id.clone();
        store.upsert(item).unwrap();
        assert!(store.reminders[0].acknowledged_at_ms.is_none());

        let at = 1_800_000_000_000i64;
        store.acknowledge(&id, at).unwrap();
        assert_eq!(store.reminders[0].acknowledged_at_ms, Some(at));

        let mut reloaded = Store::open(path);
        assert_eq!(reloaded.reminders[0].acknowledged_at_ms, Some(at));
        // 弹窗可能指向刚被删掉的提醒，这种情况不该报错。
        assert!(reloaded.acknowledge("not-there", at).is_ok());
    }

    /// 回收站闭环：软删 → 恢复（Cron 不补报）→ 彻底删除 → 过期清理 → 清空。
    #[test]
    fn trash_roundtrip_restore_purge_and_expiry() {
        let path = temp_path("trash");
        let mut store = Store::open(path.clone());
        let now = 1_800_000_000_000i64;

        // Cron 项：恢复后周期起点必须挪到现在，残留的稍后/跳过记录清掉。
        let mut draft = Draft::blank();
        draft.title = "日报".into();
        draft.kind = crate::model::Kind::Cron;
        draft.cron = "0 9 * * 1-5".into();
        let mut cron = build_reminder(&draft, None, Local::now(), 0).unwrap();
        cron.created_at_ms = now - 3_600_000;
        cron.last_occurrence_ms = Some(now - 3_600_000);
        cron.snooze_until_ms = Some(now - 60_000);
        cron.skip_occurrence_ms = Some(now + 86_400_000);
        let cron_id = cron.id.clone();
        store.upsert(cron).unwrap();

        let plain = one();
        let plain_id = plain.id.clone();
        store.upsert(plain).unwrap();

        store.delete(&cron_id, now).unwrap();
        store.delete(&plain_id, now).unwrap();
        assert_eq!(store.trash_count(), 2);
        assert_eq!(store.active_count(), 0);
        assert!(
            store.delete(&cron_id, now).is_ok(),
            "重复删除同一回收站条目应当作无事发生"
        );

        // 恢复 Cron：删除标记清掉，last_occurrence_ms 重置为 now，周期从现在起算。
        store.restore_deleted(&cron_id, now + 60_000).unwrap();
        let restored = store
            .reminders
            .iter()
            .find(|item| item.id == cron_id)
            .unwrap();
        assert!(restored.deleted_at_ms.is_none());
        assert_eq!(restored.last_occurrence_ms, Some(now + 60_000));
        assert_eq!(restored.snooze_until_ms, None);
        assert_eq!(restored.skip_occurrence_ms, None);

        // 彻底删除。
        store.purge(&plain_id).unwrap();
        assert_eq!(store.reminders.len(), 1);
        assert!(store.purge(&plain_id).is_err(), "再删不存在的条目要报错");

        // 过期清理：删除 31 天前的被清，29 天前的保留；保留期 0 表示不清理。
        store.delete(&cron_id, now - 29 * 86_400_000).unwrap();
        let mut old = one();
        old.deleted_at_ms = Some(now - 31 * 86_400_000 - 1);
        store.upsert(old).unwrap();
        assert_eq!(store.purge_expired(now, 0).unwrap(), 0, "保留期 0 不清理");
        assert_eq!(store.purge_expired(now, 30).unwrap(), 1);
        assert_eq!(store.trash_count(), 1, "29 天前删除的还在保留期内");

        // 清空回收站。
        assert_eq!(store.empty_trash().unwrap(), 1);
        assert_eq!(store.empty_trash().unwrap(), 0);
        assert!(store.reminders.is_empty());
    }

    /// 生命周期操作都会在 history 里留下对应事件；只读模式一条也不记。
    #[test]
    fn mutations_leave_history_events() {
        let path = temp_path("history-events");
        let mut store = Store::open(path.clone());
        let now = 1_800_000_000_000;

        let mut item = one();
        item.id = "aaaaaaaa-1111-2222-3333-444444444444".into();
        let id = item.id.clone();
        let title = item.title.clone();
        store.upsert(item).unwrap();
        store.record_event(HistoryKind::Created, &id, &title, "新建", now);
        store.acknowledge(&id, now).unwrap();
        store.complete(&id, now).unwrap();
        store.delete(&id, now).unwrap();
        store.restore_deleted(&id, now).unwrap();
        store.purge(&id).unwrap();

        let kinds: Vec<HistoryKind> = store.history.events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                HistoryKind::Created,
                HistoryKind::Acknowledged,
                HistoryKind::Completed,
                HistoryKind::Trashed,
                HistoryKind::Restored,
                HistoryKind::Deleted,
            ],
            "按时间正序，事件类型与操作一一对应"
        );
        assert_eq!(store.history.events[0].title, title);
        assert!(store.history.events.iter().all(|e| !e.detail.is_empty()));

        // 事件随 history.json 落盘，重新打开还能读到。
        let reloaded = Store::open(path);
        assert_eq!(reloaded.history.len(), 6);
        assert_eq!(
            reloaded
                .history
                .recent(crate::history::HistoryGroup::Handle, 10)
                .len(),
            2
        );
        assert_eq!(
            reloaded
                .history
                .recent(crate::history::HistoryGroup::Manage, 10)
                .len(),
            4
        );
    }

    /// 只读模式下不写 history：任何变更入口都被 ensure_writable 拦住，
    /// 但 record_event 本身也要保证不落盘。
    #[test]
    fn read_only_store_skips_history() {
        let path = temp_path("history-readonly");
        let mut store = Store::open(path.clone());
        store.mark_read_only("测试只读");
        store.record_event(HistoryKind::Created, "id", "标题", "", 1);
        assert!(store.history.is_empty());
        assert!(!path.parent().unwrap().join("history.json").exists());
    }
}
