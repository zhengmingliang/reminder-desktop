use std::io::Cursor;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use reminder_core::validate::{apply_fire, apply_skip, finish_snooze, mark_early_sent};
use reminder_core::{
    due_reminders, early_reminders, format_point, millis_to_local, next_wake, read_sound,
    skipped_reminders, DueHit, EarlyHit, HistoryKind, Priority, Reminder, Schedule, Store,
};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::logutil::Logger;

#[derive(Clone, Debug)]
pub struct Notice {
    pub id: String,
    pub title: String,
    pub body: String,
    pub when_text: String,
    pub note: String,
    pub sound_enabled: bool,
    pub sound_path: String,
    pub snooze: bool,
    pub snooze_count: u32,
    pub kind_label: String,
    /// 计划时间已过才补发的（睡眠唤醒、改时间、程序没在跑）。
    pub late: bool,
    /// 被合并掉的更早次数。
    pub missed: u32,
    /// 标签文本，弹窗上带一个同色标记；没标签是空串。
    pub tag: String,
    /// 重要度短标签与类别，弹窗据此上色并决定能否穿过勿扰。
    pub priority_label: String,
    pub priority_kind: String,
    pub urgent: bool,
    /// 还能稍后几次：None 表示不限；Some(0) 表示已经用完，弹窗不再给稍后。
    pub snooze_left: Option<u32>,
    /// 到期时可以顺手做的一件事；None 表示弹窗上不出现动作按钮。
    pub action: Option<reminder_core::ReminderAction>,
    /// 这条提醒是否开启了「到期自动执行」。稍后再次提醒、提前提醒不重复自动执行。
    pub action_auto: bool,
    /// 到期自动执行的结果：Some(Ok) 已自动执行成功，Some(Err) 失败；None 未自动执行。
    pub action_auto_result: Option<Result<String, String>>,
    /// 命令行 / MCP 当场弹出的提醒，背后没有一条已保存的提醒。
    /// 稍后提醒会另存一条延迟提醒，而不是去改一条不存在的记录。
    pub instant: bool,
}

/// 播放失败后的重试退避：1 分钟、2 分钟、4 分钟，封顶 5 分钟。
/// 中间的等待用睡眠实现，不占 CPU，也不阻塞别的线程。
const AUDIO_RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(240),
];
/// 一次播放已经重试了三轮（1 + 2 + 4 分钟）才算「彻底没响」。
/// 到这一步就该告诉用户，而不是让他以为提醒根本没触发。
pub const AUDIO_FAIL_WARN_THRESHOLD: u32 = 1;

pub struct Player {
    tx: Option<SyncSender<Vec<u8>>>,
    /// 音频线程回报的播放结果：true 成功、false 失败。收到就更新 failures。
    outcome: Mutex<Receiver<bool>>,
    /// 连续还没响成功的次数。成功一次就清零。
    failures: AtomicU32,
}

impl Player {
    pub fn start(log: Arc<Logger>) -> Self {
        let (tx, rx) = mpsc::sync_channel(8);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (outcome_tx, outcome_rx) = mpsc::channel::<bool>();
        let thread_log = log.clone();
        let spawned = thread::Builder::new()
            .name("reminder-audio".into())
            .spawn(move || audio_loop(rx, ready_tx, outcome_tx, thread_log))
            .is_ok();
        // 启动时探测一次，只是为了让「一开始就没有声卡」这种情况尽早出现在日志里；
        // 探测失败不再把播放能力钉死——之后每次播放都会重新试。
        let init_error = if spawned {
            match ready_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some("音频设备初始化超时，稍后播放时会重试".into()),
            }
        } else {
            Some("无法启动音频线程".into())
        };
        if let Some(error) = &init_error {
            log.log("WARN", &format!("{error}（每次响铃时会重新探测设备）"));
        }
        Self {
            tx: Some(tx),
            outcome: Mutex::new(outcome_rx),
            failures: AtomicU32::new(0),
        }
    }

    /// 连续失败次数，界面据此判断要不要提示一次。
    /// 先把音频线程回报的结果收干净，再读计数。
    pub fn consecutive_failures(&self) -> u32 {
        let guard = self
            .outcome
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while let Ok(success) = guard.try_recv() {
            if success {
                self.failures.store(0, Ordering::Relaxed);
            } else {
                self.failures.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.failures.load(Ordering::Relaxed)
    }

    pub fn play_bytes(&self, bytes: Vec<u8>) -> Result<(), String> {
        let Some(tx) = &self.tx else {
            return Err("音频播放未就绪".into());
        };
        tx.try_send(bytes)
            .map_err(|_| "铃声正在排队，请稍后再试".to_string())?;
        Ok(())
    }

    pub fn play_reminder(&self, enabled: bool, path: &str) -> Result<(), String> {
        if !enabled {
            return Ok(());
        }
        let bytes = read_sound(&reminder_core::AudioSource::from_path(path))?;
        // 排队失败（音频线程还没起来）只算「这次没排上」，不累计设备失败次数。
        self.play_bytes(bytes)
    }
}

fn audio_loop(
    rx: Receiver<Vec<u8>>,
    ready: SyncSender<Result<(), String>>,
    outcome: mpsc::Sender<bool>,
    log: Arc<Logger>,
) {
    // 启动时探测一次，只为把「一开始就没有声卡」尽早记进日志；探测完立刻释放。
    // 绝不能把这个流留着——常驻的空闲输出流会在 PipeWire 里留下一个一直
    // running、持续刷 xrun 的 playback 节点，还会挡住声卡进入省电。
    let startup = probe();
    let _ = ready.send(match startup {
        Some(_) => Ok(()),
        None => Err("没有可用的音频输出设备".into()),
    });
    drop(startup);

    // 设备按需探测、用完即还：每次响铃现开现关（见循环末尾），中途插耳机、
    // 切换默认声卡、从休眠恢复之后都能自己恢复，不用重启程序。
    let mut output: Option<(OutputStream, OutputStreamHandle)> = None;

    while let Ok(bytes) = rx.recv() {
        let mut attempt = 0usize;
        let played = loop {
            if output.is_none() {
                output = probe();
            }
            let Some((_stream, handle)) = &output else {
                if attempt >= AUDIO_RETRY_BACKOFF.len() {
                    log.log("ERROR", "音频设备连续不可用，这次铃声放弃播放");
                    break false;
                }
                let wait = retry_wait(attempt);
                log.log(
                    "WARN",
                    &format!(
                        "音频设备不可用，{} 秒后重试（第 {} 次）",
                        wait.as_secs(),
                        attempt + 1
                    ),
                );
                thread::sleep(wait);
                attempt += 1;
                continue;
            };
            match play_once(handle, &bytes) {
                Ok(()) => break true,
                Err(error) => {
                    log.log("WARN", &format!("播放铃声失败：{error}，将重新探测设备"));
                    // 设备可能被拔掉或切走了，丢掉这个 stream 下次重新探测。
                    output = None;
                    attempt += 1;
                    if attempt >= AUDIO_RETRY_BACKOFF.len() {
                        log.log("ERROR", "铃声连续播放失败，这次放弃");
                        break false;
                    }
                    thread::sleep(retry_wait(attempt));
                }
            }
        };
        if played && attempt > 0 {
            // 重试之后才响的，要留一条记录：这正是「设备中途恢复」的证据。
            log.log("INFO", &format!("铃声在重试 {attempt} 次后播放成功"));
        }
        let _ = outcome.send(played);
        // 响完了，把输出设备还给系统：空闲时不再占用，PipeWire 里的节点随之消失。
        output = None;
    }
}

/// 第 `attempt` 次重试要等多久。超出表长时用最后一档，不会无限拉长。
fn retry_wait(attempt: usize) -> Duration {
    AUDIO_RETRY_BACKOFF[attempt.min(AUDIO_RETRY_BACKOFF.len() - 1)]
}

fn probe() -> Option<(OutputStream, OutputStreamHandle)> {
    OutputStream::try_default().ok()
}

fn play_once(handle: &OutputStreamHandle, bytes: &[u8]) -> Result<(), String> {
    let source = Decoder::new(Cursor::new(bytes.to_vec()))
        .map_err(|error| format!("无法解码铃声：{error}"))?;
    let sink = Sink::try_new(handle).map_err(|error| format!("无法创建播放通道：{error}"))?;
    sink.append(source);
    // 等这条铃声真正放完再返回，调用方好把输出设备还回去。这里不能用 detach：
    // detach 会让流脱离本函数继续活着，正是它把设备常年占住、空闲时也一直刷错误。
    sink.sleep_until_end();
    Ok(())
}

pub type Wake = Arc<(Mutex<()>, Condvar)>;

pub fn wake_new() -> Wake {
    Arc::new((Mutex::new(()), Condvar::new()))
}

pub fn poke(wake: &Wake) {
    let _guard = wake.0.lock().unwrap_or_else(|error| error.into_inner());
    wake.1.notify_one();
}

/// 定时备份的节拍：间隔由设置面板改（0 表示关），调度线程每个 tick 查一次。
/// 上次备份的时刻由界面与调度线程共同维护——启动快照和手动备份都会重新计时。
pub struct BackupClock {
    interval_minutes: AtomicU32,
    last: Mutex<Option<Instant>>,
}

impl Default for BackupClock {
    fn default() -> Self {
        Self {
            interval_minutes: AtomicU32::new(0),
            last: Mutex::new(None),
        }
    }
}

impl BackupClock {
    pub fn set_interval(&self, minutes: u32) {
        self.interval_minutes.store(minutes, Ordering::Relaxed);
    }

    /// 刚做过一次备份（启动快照、手动或定时），重新计时。
    pub fn touch(&self) {
        let mut last = self.last.lock().unwrap_or_else(|error| error.into_inner());
        *last = Some(Instant::now());
    }

    /// 到点该备份了。间隔为 0 表示关闭；启动后还没备份过也视为到点，
    /// 让第一次定时备份不会因为没人 touch 而被无限推迟。
    pub fn due(&self) -> bool {
        let minutes = self.interval_minutes.load(Ordering::Relaxed);
        if minutes == 0 {
            return false;
        }
        match *self.last.lock().unwrap_or_else(|error| error.into_inner()) {
            Some(at) => at.elapsed() >= Duration::from_secs(u64::from(minutes) * 60),
            None => true,
        }
    }
}

/// 调度线程的心跳：每个 tick 拨一次。看门狗据此判断调度是不是停了。
///
/// 同时带一个「在任世代号」：看门狗补新线程时会把世代号 +1，旧线程醒来后
/// 发现自己的号过期就自行退出。没有这个号的话，卡在 I/O（而非卡在存储锁上）
/// 的旧线程一旦恢复，就会和补上来的新线程同时派发——重复弹窗、重复推进触发点。
#[derive(Default)]
pub struct Heartbeat {
    state: Mutex<HeartbeatState>,
}

#[derive(Default)]
struct HeartbeatState {
    last: Option<Instant>,
    generation: u64,
}

impl Heartbeat {
    pub fn beat(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.last = Some(Instant::now());
    }

    /// 超过 threshold 没有心跳。调度线程空闲时最多 5 秒醒一次，
    /// 触发保存这类重活也远用不了两分钟——到点仍无心跳就是真的停了。
    pub fn stale_for(&self, threshold: Duration) -> bool {
        match self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .last
        {
            Some(at) => at.elapsed() >= threshold,
            None => true,
        }
    }

    /// 补新调度线程：世代号 +1，返回新线程要用的号。
    pub fn advance_generation(&self) -> u64 {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.generation
    }

    /// 当前在任的世代号。
    pub fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .generation
    }

    /// 把上次心跳拨回 ago 之前。只给测试用来模拟停摆，不给生产代码留口子。
    #[cfg(test)]
    fn rewind(&self, ago: Duration) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.last = Some(Instant::now() - ago);
    }
}

/// 心跳停了多久算「调度停了」。给 2 分钟：正常 tick 间隔 ≤5 秒，留足余量。
const WATCHDOG_THRESHOLD: Duration = Duration::from_secs(120);
/// 看门狗的巡查间隔。
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(30);

pub fn spawn_scheduler(
    store: Arc<Mutex<Store>>,
    wake: Wake,
    tx: mpsc::Sender<Vec<Notice>>,
    log: Arc<Logger>,
    backup_clock: Arc<BackupClock>,
    heartbeat: Arc<Heartbeat>,
) {
    spawn_watchdog(
        store.clone(),
        wake.clone(),
        tx.clone(),
        log.clone(),
        backup_clock.clone(),
        heartbeat.clone(),
    );
    // 首条调度线程就是第 0 任，之后由看门狗接管递增。
    spawn_scheduler_thread(
        store,
        wake,
        tx,
        log,
        backup_clock,
        heartbeat.clone(),
        heartbeat.generation(),
    );
}

fn spawn_scheduler_thread(
    store: Arc<Mutex<Store>>,
    wake: Wake,
    tx: mpsc::Sender<Vec<Notice>>,
    log: Arc<Logger>,
    backup_clock: Arc<BackupClock>,
    heartbeat: Arc<Heartbeat>,
    generation: u64,
) {
    let _ = thread::Builder::new()
        .name("reminder-scheduler".into())
        .spawn(move || scheduler_loop(store, wake, tx, log, backup_clock, heartbeat, generation));
}

/// 看门狗：盯调度心跳。Rust 不能强杀线程，卡死的旧调度线程杀不掉——
/// 能做的是把这件事如实记进日志，并补一条新的调度线程；
/// 旧线程若只是卡住（还占着存储锁），新线程会在锁上等，不会双开弹窗。
/// 每次停摆只补一条，等心跳恢复后如果再次停摆才再补，避免无限堆线程。
fn spawn_watchdog(
    store: Arc<Mutex<Store>>,
    wake: Wake,
    tx: mpsc::Sender<Vec<Notice>>,
    log: Arc<Logger>,
    backup_clock: Arc<BackupClock>,
    heartbeat: Arc<Heartbeat>,
) {
    let _ = thread::Builder::new()
        .name("reminder-watchdog".into())
        .spawn(move || {
            let mut replaced = false;
            loop {
                thread::sleep(WATCHDOG_INTERVAL);
                if !heartbeat.stale_for(WATCHDOG_THRESHOLD) {
                    replaced = false;
                    continue;
                }
                if replaced {
                    continue;
                }
                replaced = true;
                // 先升世代号再起线程：旧线程若还活着，醒来会发现自己已不在任并退出。
                let generation = heartbeat.advance_generation();
                log.log(
                    "ERROR",
                    "调度线程超过 2 分钟没有心跳，已补一条新的调度线程；若持续出现请看日志定位卡死原因",
                );
                spawn_scheduler_thread(
                    store.clone(),
                    wake.clone(),
                    tx.clone(),
                    log.clone(),
                    backup_clock.clone(),
                    heartbeat.clone(),
                    generation,
                );
            }
        });
}

fn scheduler_loop(
    store: Arc<Mutex<Store>>,
    wake: Wake,
    tx: mpsc::Sender<Vec<Notice>>,
    log: Arc<Logger>,
    backup_clock: Arc<BackupClock>,
    heartbeat: Arc<Heartbeat>,
    generation: u64,
) {
    loop {
        // 自己已不在任（看门狗补过新的）：立刻退出，避免两个线程同时派发。
        if heartbeat.generation() != generation {
            log.log("WARN", "调度线程发现已有新线程接任，自己退出，避免重复弹窗");
            return;
        }
        let tick_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch_due(&store, &tx, &log);
        }));
        if tick_result.is_err() {
            log.log("ERROR", "调度线程发生异常，已恢复并继续");
        }
        let backup_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            maybe_backup(&store, &backup_clock, &log);
        }));
        if backup_result.is_err() {
            log.log("ERROR", "定时备份发生异常，已恢复并继续");
        }
        heartbeat.beat();
        let wait = wait_for(&store);
        let guard = wake.0.lock().unwrap_or_else(|error| error.into_inner());
        let _ = wake.1.wait_timeout(guard, wait);
    }
}

/// 到点就备份一次。先记时再动手：备份失败也有一个间隔的退避，
/// 不会在调度循环里每几秒重试一次把日志刷满。
fn maybe_backup(store: &Mutex<Store>, clock: &BackupClock, log: &Logger) {
    if !clock.due() {
        return;
    }
    clock.touch();
    let result = {
        let guard = store.lock().unwrap_or_else(|error| error.into_inner());
        guard.backup()
    };
    match result {
        Ok(path) => log.log("INFO", &format!("定时备份完成：{}", path.display())),
        Err(error) => log.log("ERROR", &format!("定时备份失败：{error}")),
    }
}

fn dispatch_due(store: &Mutex<Store>, tx: &mpsc::Sender<Vec<Notice>>, log: &Logger) {
    let now = Local::now();
    let mut guard = store.lock().unwrap_or_else(|error| error.into_inner());
    // 被跳过的触发点先推进，不弹窗也不计数；推进后这一轮再算该弹的。
    let skip_hits = skipped_reminders(&guard.reminders, now);
    let mut skipped_any = false;
    for hit in skip_hits {
        let Some(index) = guard.reminders.iter().position(|item| item.id == hit.id) else {
            continue;
        };
        log.log(
            "INFO",
            &format!("跳过触发 id={} occurrence={}", hit.id, hit.occurrence_ms),
        );
        apply_skip(&mut guard.reminders[index], hit.occurrence_ms, now);
        skipped_any = true;
    }
    let hits = due_reminders(&guard.reminders, now);
    let early_hits = early_reminders(&guard.reminders, now);
    if hits.is_empty() && early_hits.is_empty() {
        if skipped_any {
            if let Err(error) = guard.save() {
                log.log("ERROR", &format!("跳过推进后保存失败：{error}"));
            }
        }
        return;
    }
    let mut notices = Vec::with_capacity(hits.len() + early_hits.len());
    for hit in early_hits {
        let Some(index) = guard.reminders.iter().position(|item| item.id == hit.id) else {
            continue;
        };
        let notice = early_notice_from(&guard.reminders[index], &hit, now);
        log.log(
            "INFO",
            &format!(
                "提前提醒 id={} title={} early={}分",
                notice.id, notice.title, hit.early_minutes
            ),
        );
        mark_early_sent(&mut guard.reminders[index], hit.occurrence_ms, now);
        guard.record_event(
            HistoryKind::Early,
            &notice.id,
            &notice.title,
            format!("到点前 {} 分钟的提前提醒", hit.early_minutes),
            now.timestamp_millis(),
        );
        notices.push(notice);
    }
    for hit in hits {
        let Some(index) = guard.reminders.iter().position(|item| item.id == hit.id) else {
            continue;
        };
        let notice = notice_from(&guard.reminders[index], &hit, now);
        log.log(
            "INFO",
            &format!(
                "触发提醒 id={} title={} missed={}",
                notice.id, notice.title, hit.missed
            ),
        );
        if hit.snooze {
            finish_snooze(&mut guard.reminders[index], now);
        } else {
            apply_fire(&mut guard.reminders[index], hit.occurrence_ms, now);
        }
        // 触发入账：错过 N 次的补发单独记，稍后到点与正常到点区分开。
        let detail = if hit.snooze {
            "稍后到点，再次提醒".to_string()
        } else if hit.missed > 0 {
            format!("未运行期间错过 {} 次，补发最近一次", hit.missed)
        } else {
            "到点弹出提醒".to_string()
        };
        guard.record_event(
            if hit.missed > 0 && !hit.snooze {
                HistoryKind::Missed
            } else {
                HistoryKind::Fired
            },
            &notice.id,
            &notice.title,
            detail,
            now.timestamp_millis(),
        );
        notices.push(notice);
    }
    if let Err(error) = guard.save() {
        log.log("ERROR", &format!("触发后保存失败：{error}"));
    }
    drop(guard);
    if tx.send(notices).is_err() {
        log.log("ERROR", "界面已经退出，丢弃本次提醒弹窗");
    }
}

fn notice_from(reminder: &Reminder, hit: &DueHit, now: chrono::DateTime<Local>) -> Notice {
    let when = format_point(millis_to_local(hit.occurrence_ms), now, true);
    let note = if hit.snooze {
        "这是稍后提醒。".to_string()
    } else if hit.missed >= 100 {
        "未运行期间错过很多次，这次只显示最近的一次。".to_string()
    } else if hit.missed > 0 {
        format!("未运行期间错过 {} 次，这次只显示最近的一次。", hit.missed)
    } else if hit.late {
        "计划时间已过，这是补发的提醒。".to_string()
    } else {
        String::new()
    };
    Notice {
        id: reminder.id.clone(),
        title: reminder.title.clone(),
        body: reminder.body.clone(),
        // 前缀由界面加（「计划时间 {when-text}」），这里只给时间本身，避免重复。
        when_text: when,
        note,
        sound_enabled: reminder.sound_enabled,
        sound_path: reminder.sound_path.clone().unwrap_or_default(),
        snooze: hit.snooze,
        snooze_count: reminder.snooze_count,
        kind_label: match &reminder.schedule {
            Schedule::Delay { .. } => "延迟提醒",
            Schedule::At { .. } => "指定时间",
            Schedule::Cron { .. } => "Cron",
            // 待办永远不弹窗，这里只是让 match 完整。
            Schedule::Someday { .. } => "待办",
        }
        .to_string(),
        late: hit.late,
        missed: hit.missed,
        tag: reminder.tag_text().to_string(),
        priority_label: reminder.priority.label().to_string(),
        priority_kind: priority_kind(reminder.priority),
        urgent: reminder.priority.breaks_dnd(),
        snooze_left: reminder.snooze_remaining(),
        action: reminder.action.clone(),
        // 稍后到点只是同一次触发的再次提醒：动作已在首次到期处理过，不重复自动执行。
        action_auto: reminder.action_auto && !hit.snooze,
        action_auto_result: None,
        instant: false,
    }
}

fn early_notice_from(reminder: &Reminder, hit: &EarlyHit, now: chrono::DateTime<Local>) -> Notice {
    let when = format_point(millis_to_local(hit.occurrence_ms), now, true);
    Notice {
        id: reminder.id.clone(),
        title: reminder.title.clone(),
        body: reminder.body.clone(),
        when_text: when,
        note: format!(
            "这是提前提醒，到点（约 {} 分钟后）还会再响一次。",
            hit.early_minutes
        ),
        sound_enabled: reminder.sound_enabled,
        sound_path: reminder.sound_path.clone().unwrap_or_default(),
        snooze: false,
        snooze_count: reminder.snooze_count,
        kind_label: "提前提醒".to_string(),
        late: false,
        missed: 0,
        tag: reminder.tag_text().to_string(),
        priority_label: reminder.priority.label().to_string(),
        priority_kind: priority_kind(reminder.priority),
        urgent: reminder.priority.breaks_dnd(),
        snooze_left: reminder.snooze_remaining(),
        action: reminder.action.clone(),
        // 提前提醒不是真正的到期：只给手动按钮，不自动执行。
        action_auto: false,
        action_auto_result: None,
        instant: false,
    }
}

/// 重要度转界面用的类别串。
fn priority_kind(priority: Priority) -> String {
    match priority {
        Priority::Low => "low",
        Priority::Normal => "normal",
        Priority::High => "high",
        Priority::Urgent => "urgent",
    }
    .to_string()
}

fn wait_for(store: &Mutex<Store>) -> Duration {
    let now = Local::now();
    let guard = store.lock().unwrap_or_else(|error| error.into_inner());
    let Some(next) = next_wake(&guard.reminders, now) else {
        return Duration::from_secs(5);
    };
    drop(guard);
    if next <= now {
        return Duration::from_millis(80);
    }
    let Ok(distance) = (next - now).to_std() else {
        return Duration::from_secs(5);
    };
    if distance < Duration::from_secs(2) {
        Duration::from_millis(100)
    } else {
        (distance - Duration::from_secs(1)).min(Duration::from_secs(5))
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    /// 退避序列是 1 → 2 → 4 分钟，之后一直封顶在最后一档，不会无限拉长。
    #[test]
    fn retry_backoff_grows_then_caps() {
        assert_eq!(retry_wait(0), Duration::from_secs(60));
        assert_eq!(retry_wait(1), Duration::from_secs(120));
        assert_eq!(retry_wait(2), Duration::from_secs(240));
        assert_eq!(retry_wait(9), Duration::from_secs(240), "超出表长要封顶");
        assert!(AUDIO_RETRY_BACKOFF.iter().all(|wait| !wait.is_zero()));
    }

    /// 播放结果计数：彻底失败累加，成功立即清零。阈值用于「一次彻底失败就提示」。
    #[test]
    fn failure_counter_resets_on_success() {
        let (tx, rx) = mpsc::channel::<bool>();
        let player = Player {
            tx: None,
            outcome: Mutex::new(rx),
            failures: AtomicU32::new(0),
        };
        assert_eq!(player.consecutive_failures(), 0);
        for _ in 0..AUDIO_FAIL_WARN_THRESHOLD {
            tx.send(false).unwrap();
        }
        assert_eq!(player.consecutive_failures(), AUDIO_FAIL_WARN_THRESHOLD);
        // 再收也不会重复消费。
        assert_eq!(player.consecutive_failures(), AUDIO_FAIL_WARN_THRESHOLD);
        tx.send(true).unwrap();
        assert_eq!(player.consecutive_failures(), 0, "成功一次就要清零");
    }

    /// 没有音频线程时，播放请求要给出明确错误而不是 panic。
    #[test]
    fn play_without_channel_reports_error() {
        let (_tx, rx) = mpsc::channel::<bool>();
        let player = Player {
            tx: None,
            outcome: Mutex::new(rx),
            failures: AtomicU32::new(0),
        };
        let error = player.play_bytes(vec![0u8; 4]).unwrap_err();
        assert!(error.contains("未就绪"), "{error}");
    }

    /// 备份节拍：间隔 0 永远不到点；从没备份过视为到点；刚备份完不再到点。
    #[test]
    fn backup_clock_fires_only_when_due() {
        let clock = BackupClock::default();
        assert!(!clock.due(), "默认间隔 0 表示关闭");
        clock.set_interval(60);
        assert!(clock.due(), "启动后还没备份过应视为到点");
        clock.touch();
        assert!(!clock.due(), "刚备份完不应立刻又到点");
        clock.set_interval(0);
        assert!(!clock.due(), "间隔改回 0 后应关闭");
    }

    /// 心跳：拨过就不算停摆，拨过的时间拨回阈值之前才算停摆。
    #[test]
    fn heartbeat_stale_only_after_threshold() {
        let heartbeat = Heartbeat::default();
        assert!(heartbeat.stale_for(WATCHDOG_THRESHOLD), "从没跳过即停摆");
        heartbeat.beat();
        assert!(!heartbeat.stale_for(WATCHDOG_THRESHOLD));
        // 把上次心跳拨回 3 分钟前：超过 2 分钟阈值。
        heartbeat.rewind(Duration::from_secs(180));
        assert!(heartbeat.stale_for(WATCHDOG_THRESHOLD));
        assert!(
            !heartbeat.stale_for(Duration::from_secs(300)),
            "阈值放宽到 5 分钟就不算停摆"
        );
    }

    /// 看门狗补线程时会升世代号：旧线程据此发现自己已不在任并退出，
    /// 否则卡在 I/O 的旧线程一旦恢复就会和新线程同时派发，弹窗翻倍。
    #[test]
    fn scheduler_generation_retires_the_previous_thread() {
        let heartbeat = Heartbeat::default();
        let first = heartbeat.generation();
        assert_eq!(first, 0, "首条调度线程是第 0 任");

        let second = heartbeat.advance_generation();
        assert_ne!(second, first, "补线程后旧号必须失效");
        assert_eq!(heartbeat.generation(), second);

        // 旧线程在循环顶部看到的就是这个不等：它会自行退出而不是继续派发。
        assert!(
            heartbeat.generation() != first,
            "拿旧号的线程必须能判断出自己已不在任"
        );
    }

    /// 到点时 maybe_backup 真的会写一份备份并重新计时；没到点时不动。
    #[test]
    fn scheduler_backup_writes_when_due_and_resets() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rd-runtime-backup-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Mutex::new(Store::open(dir.join("reminders.json"))));
        let log = Arc::new(Logger::open(dir.join("app.log")));
        let clock = Arc::new(BackupClock::default());
        clock.set_interval(60);
        clock.touch();

        maybe_backup(&store, &clock, &log);
        assert!(
            store.lock().unwrap().list_backups().is_empty(),
            "刚 touch 过不该备份"
        );

        // 没法等 60 分钟，直接把上次备份的时刻拨回去，模拟间隔已过。
        *clock.last.lock().unwrap() = Some(Instant::now() - Duration::from_secs(3600));
        maybe_backup(&store, &clock, &log);
        assert_eq!(
            store.lock().unwrap().list_backups().len(),
            1,
            "到点应写出一份备份"
        );
        assert!(!clock.due(), "备份完应重新计时");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 「到期自动执行」只在这条提醒真正到期时生效：稍后到点再次弹出和提前提醒都不重复跑。
    #[test]
    fn auto_action_only_applies_to_real_due_notice() {
        let now = Local::now();
        let mut draft = reminder_core::Draft::blank();
        draft.title = "自动备份".into();
        draft.minutes = "5".into();
        draft.action_kind = "url".into();
        draft.action_value = "https://example.com".into();
        draft.action_auto = true;
        let reminder = reminder_core::build_reminder(&draft, None, now, 0).unwrap();
        let due = DueHit {
            id: reminder.id.clone(),
            occurrence_ms: now.timestamp_millis(),
            missed: 0,
            late: false,
            snooze: false,
        };
        let notice = notice_from(&reminder, &due, now);
        assert!(notice.action_auto);
        assert!(notice.action_auto_result.is_none());

        let snooze = DueHit {
            snooze: true,
            ..due.clone()
        };
        assert!(
            !notice_from(&reminder, &snooze, now).action_auto,
            "稍后到点只是再次提醒，不应重复自动执行"
        );
        let early = EarlyHit {
            id: reminder.id.clone(),
            occurrence_ms: now.timestamp_millis(),
            early_minutes: 5,
        };
        assert!(
            !early_notice_from(&reminder, &early, now).action_auto,
            "提前提醒还没到点，不应自动执行"
        );
    }
}
