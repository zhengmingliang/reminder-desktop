use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, Offset};
use reminder_core::update::{is_newer, Manifest};
use reminder_core::validate::{arm_snooze, clear_skip, skip_next_occurrence};
use reminder_core::{
    check_sound_file, clamp_backup_interval_minutes, clamp_reminder_cap, clamp_snooze_minutes,
    clamp_trash_keep_days, default_main, default_new, format_point, in_quiet_hours, inspect,
    load_settings, millis_to_local, parse_hotkey, save_settings, settings_path, tag_rgb,
    valid_hhmm, DndMode, Draft, HistoryKind, Hotkey, Kind, PopupScreen, Priority, Reminder, Report,
    Schedule, SortMode, Status, Store, ThemeMode, DEFAULT_REMINDER_CAP, DEFAULT_SNOOZE_MINUTES,
    DEFAULT_TRASH_KEEP_DAYS,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel, Weak};

use crate::hotkey::{self, HotkeyCommand};
use crate::instance::{self, Launch};
use crate::logutil::Logger;
use crate::runtime::{self, BackupClock, Notice, Player, Wake, AUDIO_FAIL_WARN_THRESHOLD};
use crate::session::SessionKind;
use crate::xembed_tray::{self, TrayCommand};

slint::include_modules!();

/// 批量移入回收站后等撤销的一批条目；None 表示当前没有可撤销的批次。
/// 撤销栈只留一层：新的删除会顶掉上一次。
struct PendingUndo {
    ids: Vec<String>,
    /// 这批移入回收站时打的时间戳；恢复时只还原仍是这一批的条目，
    /// 防止期间用户又手动恢复了某条再撤销时把它重新塞回收站。
    deleted_at_ms: i64,
    /// 到点自动收起横幅；横幅被点掉或被新一批替换时随本体一起销毁。
    _timer: slint::Timer,
}

thread_local! {
    static PENDING_UNDO: RefCell<Option<PendingUndo>> = const { RefCell::new(None) };
}

/// 撤销横幅停留多久。
const UNDO_BANNER_MS: u64 = 10_000;

thread_local! {
    /// 「下一个创建出来的窗口是托盘菜单，要按弹出式无框窗口建」。
    ///
    /// 这个标记必须在建完菜单后立刻确认被消费：如果菜单窗口创建失败（比如显示器
    /// 已断开、窗口管理器拒绝），标记会残留，下一个被创建的窗口就会莫名其妙变成
    /// 无边框的小弹窗——在 Mint/Cinnamon 上表现为一个极小窗口，关掉它还会连带退出。
    static TRAY_POPUP: Cell<bool> = const { Cell::new(false) };
}

thread_local! {
    /// 下一个提醒弹窗的初始位置（物理像素）。
    ///
    /// 弹窗默认会先在 (0,0) 露出第一帧，再被挪到目标位置，用户看到的就是
    /// 「左上角闪一下再跳过来」。这里在窗口**创建时**就把位置和「先别显示」一起交给 winit，
    /// 窗口一出生就在正确的地方，第一帧不会出现在别处。
    static PENDING_POPUP_POS: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
}

enum Nav {
    New,
    Select(String),
}

/// 文件浏览器的用途：选铃声，或选要导入的 JSON 文件。
#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserMode {
    Sound,
    Import,
    /// 挑备份目录：确认的是浏览到的目录本身。
    BackupDir,
}

/// 托盘图标最终落在哪条实现上。设置面板要照这个向用户解释现状。
/// 各变体按平台选择性构造（XEmbed / StatusNotifier 只在 Linux 出现，Native 反之）。
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum TrayKind {
    /// 嵌进了 X11 面板的系统托盘（XEmbed）。
    XEmbed,
    /// 注册成了 StatusNotifierItem，由桌面环境的托盘宿主显示。
    StatusNotifier,
    /// 系统原生通知区图标：Windows 的 Shell_NotifyIconW，macOS 的菜单栏状态项。
    Native,
    /// 两条路都没走通：会话里既没有 XEmbed 托盘，也没有 StatusNotifier 宿主。
    None,
}

/// StatusNotifier 注册失败后隔多久重试一次，以及最多重试几次。
/// 20 秒 × 30 次 = 10 分钟：足够覆盖「先进桌面、后启动 waybar / 装 GNOME 扩展」这类情况，
/// 又不会让一个没有托盘宿主的会话被无限期轮询下去。
const TRAY_RETRY_INTERVAL_TICKS: u32 = 100;
const TRAY_RETRY_MAX: u32 = 30;

/// 提醒弹窗的尺寸（逻辑像素），必须和 popup.slint 里的窗口宽高一致，
/// 否则「先算落点再显示」会算到一个错的高度上，弹窗位置偏一截。
/// 推荐时刻下面多了一行「计算依据」，比原来的 584 又高了一点。
const POPUP_WIDTH: u32 = 440;
const POPUP_HEIGHT: u32 = 604;
/// 稍后次数用完后那块收成一行提示，窗口跟着矮一截。
const POPUP_HEIGHT_BLOCKED: u32 = 400;
/// 收件箱模式（同时到期逐条签收）的高度：没有正文框和稍后区块，列表占满剩余空间。
const POPUP_HEIGHT_INBOX: u32 = 520;

/// 两个可自定的组合键分别管什么。
#[derive(Clone, Copy, PartialEq, Eq)]
enum HotkeySlot {
    Main,
    QuickNew,
}

fn slot_name(slot: HotkeySlot) -> &'static str {
    match slot {
        HotkeySlot::Main => "呼出主窗口",
        HotkeySlot::QuickNew => "快速新建",
    }
}

/// 后台更新线程回传的消息。
enum UpdateMsg {
    /// 检查完成：已确认是新版则带上清单。
    Checked {
        manual: bool,
        outcome: Result<Option<Manifest>, String>,
    },
    /// 下载完成：成功给出落盘路径。
    Downloaded(Result<PathBuf, String>),
}

struct PopupSlot {
    id: u64,
    window: PopupWindow,
    _timers: Vec<slint::Timer>,
}

struct Session {
    ui: Weak<MainWindow>,
    tray: RefCell<Option<AppTray>>,
    /// XEmbed 托盘线程的消息发送端：用来切换「有稍后提醒」的角标。
    tray_icon: RefCell<Option<std::sync::mpsc::Sender<xembed_tray::TrayIconMsg>>>,
    /// 托盘当前落在哪条实现上。
    tray_kind: Cell<TrayKind>,
    /// 启动时的会话类型，托盘状态文案里要带上。
    session_kind: Cell<SessionKind>,
    /// StatusNotifier 注册失败后已重试的次数。
    tray_retries: Cell<u32>,
    menu: RefCell<Option<TrayMenu>>,
    /// 托盘菜单的「点外面就关」监听器；Wayland 上拿不到，保持 None。
    menu_watch: RefCell<Option<crate::menu_watch::OutsideClickWatch>>,
    store: Arc<Mutex<Store>>,
    rows: Rc<VecModel<ReminderRow>>,
    dirs: Rc<VecModel<DirEntry>>,
    wake: Wake,
    player: Player,
    log: Arc<Logger>,
    data_dir: PathBuf,
    browser_dir: RefCell<PathBuf>,
    /// 文件浏览器当前是选铃声还是选导入文件。
    browser_mode: Cell<BrowserMode>,
    selected: RefCell<Option<String>>,
    loaded: RefCell<Option<Reminder>>,
    baseline: RefCell<Draft>,
    sound_path: RefCell<String>,
    search: RefCell<String>,
    /// 历史记录页当前的筛选组（all / trigger / handle / manage）。
    history_filter: RefCell<String>,
    applying: Cell<bool>,
    pending: RefCell<Option<Nav>>,
    popups: Rc<RefCell<Vec<PopupSlot>>>,
    popup_seq: Cell<u64>,
    sound_cache: RefCell<(String, String)>,
    reveal_errors: Cell<bool>,
    backups: RefCell<Vec<PathBuf>>,
    pending_restore: RefCell<Option<PathBuf>>,
    /// 主题模式（浅色 / 跟随系统 / 深色），持久化在 settings.json。
    theme_mode: Cell<ThemeMode>,
    /// 弹窗一直没被处理时，每隔多少分钟再响一次；0 表示不再响。持久化在 settings.json。
    repeat_minutes: Cell<u32>,
    /// 弹窗「自定义稍后」的默认分钟数，持久化在 settings.json。
    snooze_minutes: Cell<u32>,
    /// 勿扰时段配置，持久化在 settings.json；运行期缓存，show_notices 每次读。
    dnd_enabled: Cell<bool>,
    dnd_start: RefCell<String>,
    dnd_end: RefCell<String>,
    dnd_mode: Cell<DndMode>,
    /// 点关闭按钮的行为：true 隐藏到托盘后台运行，false 直接退出。持久化在 settings.json。
    close_to_tray: Cell<bool>,
    /// 已确认的新版本清单，等用户点「下载更新」。
    pending_update: RefCell<Option<Manifest>>,
    /// 已下载、等用户点「安装并重启」的更新包路径。
    pending_archive: RefCell<Option<PathBuf>>,
    /// 已下载的新版本号，安装提示里要用。
    update_version: RefCell<String>,
    /// 全局快捷键抓键线程；None 表示关闭或启用失败。
    hotkey: RefCell<Option<hotkey::HotkeyHandle>>,
    /// 给抓键线程发命令的通道（线程 clone 一份往里塞命令）。
    hotkey_tx: mpsc::Sender<HotkeyCommand>,
    /// 后台更新任务的回传通道。
    update_rx: RefCell<mpsc::Receiver<UpdateMsg>>,
    update_tx: mpsc::Sender<UpdateMsg>,
    /// 检查/下载进行中，避免重复触发。
    update_busy: Cell<bool>,
    /// 本次运行里补发过的「错过」提醒，供概览上的「补看」按钮再弹一遍。
    missed_notices: RefCell<Vec<Notice>>,
    /// 多选/回收站里勾选的条目 id；空集合表示当前没有勾选。
    multi_selected: RefCell<HashSet<String>>,
    /// Shift 范围选择的起点在 rows 里的下标；None 表示还没有锚点。
    shift_anchor: Cell<Option<usize>>,
    /// 回收站保留天数（settings.json 的 trash_keep_days）。
    trash_keep_days: Cell<u32>,
    /// 上次跑过回收站自动清理的日期（YYYY-MM-DD），跨天再跑一次。
    last_cleanup_day: RefCell<String>,
    /// 等确认的批量操作名单（移入回收站 / 彻底删除共用）。
    pending_batch_ids: RefCell<Vec<String>>,
    /// 等确认的彻底删除条目 id。
    pending_purge: RefCell<Option<String>>,
    /// 列表排列方式：按状态分组 / 按时间分档。持久化在 settings.json。
    sort_mode: Cell<SortMode>,
    /// 当前标签筛选；None 表示不过滤。
    tag_filter: RefCell<Option<String>>,
    /// 本次运行里已经因为「铃声连续失败」提示过一次，避免反复打扰。
    audio_warned: Cell<bool>,
    /// 后台启动但因为当时没有托盘/快捷键而临时显示了主窗口；
    /// 托盘后来注册成功时，把窗口收回后台。
    hidden_pending_tray: Cell<bool>,
    /// 弹窗优先出现在哪块屏幕。
    popup_screen: Cell<PopupScreen>,
    /// 「记住上次」的锚点（上次弹窗屏幕的左上角坐标）。
    popup_screen_anchor: Cell<Option<(i32, i32)>>,
    /// 定时备份节拍：间隔跟着 settings.json 走，调度线程每个 tick 查一次。
    backup_clock: Arc<BackupClock>,
    /// 提醒数量上限（settings.json 的 reminder_cap）。
    reminder_cap: Cell<u32>,
    /// 「转为提醒」：列表里点转换后，等编辑页加载完再把触发方式切到「延迟」。
    convert_after_load: Cell<bool>,
}

/// 拿实例锁。after_update 时旧进程还在退出，锁可能要过一会儿才释放，先重试几轮。
fn claim_instance(dir: &Path, after_update: bool) -> Result<Launch, String> {
    if !after_update {
        return instance::claim(dir);
    }
    for _ in 0..20 {
        if let Some(lock) = instance::try_primary(dir)? {
            return Ok(Launch::Primary(lock));
        }
        thread::sleep(Duration::from_millis(150));
    }
    // 等了 3 秒还是拿不到，说明真有别的实例在跑，按老规矩请求它显示主窗口。
    let _ = fs::write(dir.join("show.request"), b"1\n");
    Ok(Launch::Secondary)
}

/// after_update：这次是被替换前的旧进程拉起来的。旧进程此刻还没退出、还占着实例锁，
/// 所以要多等一会儿再判断「是不是已经有实例在跑」，否则新进程会把自己当成第二个实例退出。
pub fn run(smoke: bool, after_update: bool, hidden: bool) -> Result<(), String> {
    let data_dir = reminder_core::default_data_dir();
    fs::create_dir_all(&data_dir).map_err(|error| format!("无法创建数据目录：{error}"))?;
    let log = Arc::new(Logger::open(data_dir.join("app.log")));
    log.log(
        "INFO",
        if hidden {
            "启动（后台）"
        } else {
            "启动"
        },
    );

    let lock = match claim_instance(&data_dir, after_update)? {
        Launch::Secondary => {
            println!("桌面提醒已在运行，已请求打开主窗口");
            log.log("INFO", "已有实例在运行，本次退出");
            return Ok(());
        }
        Launch::Primary(lock) => lock,
    };

    let previous = std::panic::take_hook();
    let panic_log = log.clone();
    std::panic::set_hook(Box::new(move |info| {
        panic_log.log("ERROR", &format!("程序异常：{info}"));
        previous(info);
    }));

    select_backend()?;

    let store = Arc::new(Mutex::new(Store::open(data_dir.join("reminders.json"))));
    let ui = MainWindow::new().map_err(|error| format!("无法创建主窗口：{error}"))?;
    let (tray_tx, tray_rx) = mpsc::channel::<TrayCommand>();
    let session_kind = crate::session::kind();
    let (icon_tx, xembed) = if session_kind.xembed_possible() {
        match xembed_tray::spawn(tray_tx) {
            Ok(tx) => {
                log.log("INFO", "XEmbed 托盘图标已停靠到面板");
                (Some(tx), true)
            }
            Err(error) => {
                log.log("WARN", &format!("XEmbed 托盘不可用：{error}"));
                (None, false)
            }
        }
    } else {
        // 纯 Wayland 没有 X 服务器，XEmbed 协议无从谈起，连探测都不必做。
        // Windows / macOS 同样不试 XEmbed：托盘由系统原生接口注册（见 try_sni_tray）。
        if session_kind == SessionKind::Wayland {
            log.log(
                "INFO",
                "纯 Wayland 会话，跳过 XEmbed 托盘，改走 StatusNotifier",
            );
        }
        drop(tray_tx);
        (None, false)
    };
    // StatusNotifier 托盘不在这里建：Slint 会吞掉 ksni 的注册失败，只能建完之后
    // 回查会话总线才知道图标有没有真的挂上去，这一步统一交给 session.try_sni_tray()。
    let tray_kind = if xembed {
        TrayKind::XEmbed
    } else {
        TrayKind::None
    };
    ui.set_ui_font(ui_font().into());
    ui.set_mono_font(mono_font().into());
    ui.set_autostart_on(crate::autostart::is_enabled());
    ui.set_version_text(format!("当前版本 v{}", reminder_core::VERSION).into());

    let settings = load_settings(&settings_path(&data_dir));
    ui.set_theme_mode(settings.theme.as_index());
    ui.set_repeat_minutes(i32::try_from(settings.repeat_minutes).unwrap_or(5));
    ui.set_snooze_default_minutes(i32::try_from(settings.snooze_minutes).unwrap_or(10));
    ui.set_snooze_minutes_text(settings.snooze_minutes.to_string().into());
    ui.set_popup_screen_mode(settings.popup_screen.as_index());
    ui.set_popup_screen_hint(settings.popup_screen.hint().into());
    apply_theme(&ui, settings.theme);

    let rows = Rc::new(VecModel::<ReminderRow>::default());
    let dirs = Rc::new(VecModel::<DirEntry>::default());
    ui.set_rows(rows.clone().into());
    ui.set_dir_entries(dirs.clone().into());

    let (update_tx, update_rx) = mpsc::channel::<UpdateMsg>();
    let (hotkey_tx, hotkey_rx) = mpsc::channel::<hotkey::HotkeyCommand>();

    let session = Rc::new(Session {
        ui: ui.as_weak(),
        tray: RefCell::new(None),
        tray_icon: RefCell::new(icon_tx),
        tray_kind: Cell::new(tray_kind),
        session_kind: Cell::new(session_kind),
        tray_retries: Cell::new(0),
        menu: RefCell::new(None),
        menu_watch: RefCell::new(None),
        store: store.clone(),
        rows,
        dirs,
        wake: runtime::wake_new(),
        player: Player::start(log.clone()),
        log: log.clone(),
        data_dir: data_dir.clone(),
        browser_dir: RefCell::new(home_dir()),
        browser_mode: Cell::new(BrowserMode::Sound),
        selected: RefCell::new(None),
        loaded: RefCell::new(None),
        baseline: RefCell::new(Draft::blank()),
        sound_path: RefCell::new(String::new()),
        search: RefCell::new(String::new()),
        history_filter: RefCell::new("all".to_string()),
        applying: Cell::new(false),
        pending: RefCell::new(None),
        popups: Rc::new(RefCell::new(Vec::new())),
        popup_seq: Cell::new(1),
        sound_cache: RefCell::new((String::new(), String::new())),
        reveal_errors: Cell::new(false),
        backups: RefCell::new(Vec::new()),
        pending_restore: RefCell::new(None),
        theme_mode: Cell::new(settings.theme),
        repeat_minutes: Cell::new(settings.repeat_minutes),
        snooze_minutes: Cell::new(settings.snooze_minutes),
        dnd_enabled: Cell::new(settings.dnd_enabled),
        dnd_start: RefCell::new(settings.dnd_start.clone()),
        dnd_end: RefCell::new(settings.dnd_end.clone()),
        dnd_mode: Cell::new(settings.dnd_mode),
        close_to_tray: Cell::new(settings.close_to_tray),
        pending_update: RefCell::new(None),
        pending_archive: RefCell::new(None),
        update_version: RefCell::new(String::new()),
        hotkey: RefCell::new(None),
        hotkey_tx,
        update_rx: RefCell::new(update_rx),
        update_tx,
        update_busy: Cell::new(false),
        missed_notices: RefCell::new(Vec::new()),
        multi_selected: RefCell::new(HashSet::new()),
        shift_anchor: Cell::new(None),
        trash_keep_days: Cell::new(settings.trash_keep_days),
        last_cleanup_day: RefCell::new(String::new()),
        pending_batch_ids: RefCell::new(Vec::new()),
        pending_purge: RefCell::new(None),
        sort_mode: Cell::new(settings.sort_mode),
        tag_filter: RefCell::new(None),
        audio_warned: Cell::new(false),
        hidden_pending_tray: Cell::new(false),
        popup_screen: Cell::new(settings.popup_screen),
        popup_screen_anchor: Cell::new(settings.popup_screen_anchor),
        backup_clock: Arc::new(BackupClock::default()),
        reminder_cap: Cell::new(clamp_reminder_cap(settings.reminder_cap)),
        convert_after_load: Cell::new(false),
    });

    // 只读模式：数据损坏或版本比程序新。能看、能导出，但保存会被拒绝。
    {
        let guard = lock_store(&store);
        if let Some(reason) = guard.persist_block_reason().map(str::to_string) {
            ui.set_read_only(true);
            ui.set_read_only_text(reason.clone().into());
            log.log("ERROR", &reason);
            session.toast(&reason);
            // 损坏时直接把恢复引导摊开，用户不用先点「处理…」再找入口。
            if matches!(
                guard.block().map(|blocked| &blocked.kind),
                Some(reminder_core::store::BlockKind::Corrupt)
            ) {
                ui.set_recovery_open(true);
            }
        }
    }
    session.refresh_recovery();

    // 全局快捷键：仅 X11。抓不到（Wayland / 被占用）就降级，不影响其它功能。
    ui.set_hotkey_on(settings.hotkey_enabled);
    ui.set_hotkey_main_text(settings.hotkey_main.clone().into());
    ui.set_hotkey_new_text(settings.hotkey_new.clone().into());
    session.sync_hotkey(settings.hotkey_enabled);

    // 勿扰时段：开关、起止时间与模式回显到设置面板。
    ui.set_dnd_on(settings.dnd_enabled);
    ui.set_dnd_start(settings.dnd_start.clone().into());
    ui.set_dnd_end(settings.dnd_end.clone().into());
    ui.set_dnd_mode(settings.dnd_mode.as_index());
    session.sync_dnd_status("");

    // 关闭按钮行为开关：回显到设置面板。
    ui.set_close_to_tray_on(settings.close_to_tray);

    // 列表排列方式：回显到列表顶部的排列切换。
    ui.set_sort_mode(settings.sort_mode.as_index());

    // 回收站保留期：回显到设置面板，并按当天日期先跑一次过期清理。
    ui.set_trash_days(
        i32::try_from(settings.trash_keep_days).unwrap_or(DEFAULT_TRASH_KEEP_DAYS as i32),
    );
    session.cleanup_trash();

    // 备份目录：要在每日快照之前应用，快照才会跟着写进配置的目录。
    // 目录建不出来（权限、路径被文件占用）就退回数据目录，并用日志说明。
    if !settings.backup_dir.trim().is_empty() {
        if let Err(error) =
            lock_store(&store).set_backup_dir(Some(PathBuf::from(settings.backup_dir.trim())))
        {
            log.log("WARN", &format!("备份目录不可用，退回数据目录：{error}"));
        }
    }
    session
        .backup_clock
        .set_interval(clamp_backup_interval_minutes(
            settings.backup_interval_minutes,
        ));
    ui.set_backup_interval(clamp_backup_interval_minutes(settings.backup_interval_minutes) as i32);
    ui.set_reminder_cap(clamp_reminder_cap(settings.reminder_cap) as i32);
    session.update_backup_dir_hint();

    // 主文件坏过、这次是拿备份恢复回来的，要明确告诉用户，别让「数据变少了」变成玄学。
    if lock_store(&store).repaired_from_backup() {
        log.log("WARN", "提醒数据损坏，已用上一份备份恢复");
        session.toast("提醒数据损坏，已用上一份备份恢复，可到「从备份恢复」里挑更早的一份");
    }

    // 每天留一份自动快照，给「从备份恢复」多留一条按天回退的路。
    match lock_store(&store).daily_backup() {
        Ok(Some(path)) => log.log("INFO", &format!("今日自动备份：{}", path.display())),
        Ok(None) => {}
        Err(error) => log.log("WARN", &format!("自动备份失败：{error}")),
    }
    // 启动快照算一次备份点，定时备份从现在起算间隔。
    session.backup_clock.touch();

    wire(&ui, &session);
    // 没有 XEmbed 托盘时试一次 StatusNotifier；注册失败会由定时器接着重试。
    if !xembed {
        session.try_sni_tray();
    }
    session.show_blank();
    session.refresh_list();
    session.refresh_backups();
    session.tick_clock();

    // 视觉走查辅助：可指定初始视图与提醒类型，例如 REMINDER_UI_VIEW=edit REMINDER_UI_KIND=at。
    if let Ok(view) = std::env::var("REMINDER_UI_VIEW") {
        ui.set_main_view(view.into());
    }
    if let Ok(kind) = std::env::var("REMINDER_UI_KIND") {
        ui.set_kind(kind.into());
    }

    // 视觉走查辅助：设置该环境变量时启动即弹出预览弹窗（不落库、不改数据）。
    // 草稿字段在定时器里现填现弹，避免被启动期间的刷新覆盖。
    if std::env::var_os("REMINDER_PREVIEW_POPUP").is_some() {
        let session = session.clone();
        slint::Timer::single_shot(Duration::from_millis(600), move || {
            if let Some(ui) = session.ui.upgrade() {
                ui.set_form_title("晚上记得打电话".into());
                ui.set_form_body("cd reminder-desktop\ncargo test -p reminder-core\ncargo build --release -p reminder-desktop".into());
                ui.set_form_minutes("5".into());
            }
            session.preview_popup();
        });
    }

    let (notice_tx, notice_rx) = mpsc::channel::<Vec<Notice>>();
    let timer = slint::Timer::default();
    let timed = session.clone();
    let notice_rx_timer = Rc::new(RefCell::new(notice_rx));
    let tray_rx = Rc::new(RefCell::new(tray_rx));
    let tray_rx_timer = tray_rx.clone();
    let hotkey_rx = Rc::new(RefCell::new(hotkey_rx));
    let hotkey_rx_timer = hotkey_rx.clone();
    let mut ticks = 0u32;
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(200),
        move || {
            ticks = ticks.wrapping_add(1);
            // 托盘菜单要能「点外面就关」：这个检查得够快，否则手感发木。
            timed.poll_tray_menu_outside();
            // 音频设备可能在任何时刻恢复，提示也随时可能该出现，所以每秒看一眼。
            timed.poll_audio_health();
            if ticks.is_multiple_of(5) {
                timed.tick_clock();
                timed.refresh_list();
                // 内部按日期判断，同一天只真正清理一次。
                timed.cleanup_trash();
            }
            timed.poll_show_request();
            timed.poll_add_requests();
            timed.poll_popup_requests();
            timed.poll_updates();
            if ticks.is_multiple_of(TRAY_RETRY_INTERVAL_TICKS) {
                timed.poll_tray();
            }
            let batch: Vec<Vec<Notice>> = notice_rx_timer.borrow_mut().try_iter().collect();
            for notices in batch {
                timed.show_notices(notices);
            }
            let commands: Vec<TrayCommand> = tray_rx_timer.borrow_mut().try_iter().collect();
            for command in commands {
                match command {
                    TrayCommand::Show => timed.toggle_main(),
                    TrayCommand::Menu(anchor) => timed.open_tray_menu(anchor),
                }
            }
            let hotkeys: Vec<HotkeyCommand> = hotkey_rx_timer.borrow_mut().try_iter().collect();
            for command in hotkeys {
                match command {
                    HotkeyCommand::ToggleMain => timed.toggle_main(),
                    HotkeyCommand::QuickNew => timed.new_reminder_from_tray(),
                }
            }
        },
    );

    // 后台启动还要有个前提：确实存在能唤回窗口的入口（托盘图标，或 X11 下可用的
    // 全局快捷键）。两者都没有时隐藏窗口等于把自己关进盲区——用户既看不到窗口，
    // 也没有任何办法叫出来，只能去杀进程。这种情况下宁可显示窗口。
    // 注意不能写成「没走 XEmbed 就当有托盘」：StatusNotifier 注册是延后的，
    // 会话里可能根本没有宿主（裸 wlroots、没装扩展的 GNOME）。这里只认已经到手的
    // XEmbed 图标；StatusNotifier 的情况交给后面「托盘重试成功时自动把窗口收回去」。
    let has_tray = tray_kind == TrayKind::XEmbed;
    let has_hotkey = cfg!(target_os = "linux") && settings.hotkey_enabled;
    if hidden && !has_tray && !has_hotkey {
        log.log(
            "WARN",
            "后台启动时没有托盘也没有快捷键，改为显示主窗口，避免无法唤回",
        );
        // 记下这笔：托盘晚一点注册成功时再把窗口收回后台，
        // 不然「开机自启」就变成了「开机弹窗」。
        session.hidden_pending_tray.set(true);
    }
    if hidden && (has_tray || has_hotkey) {
        // 后台启动（开机自启）：只留托盘和调度，不弹主窗口。
        //
        // 之前这里无条件 show()，登录时就必然闪出主窗口；若某个窗口又被合成器
        // 缩成小尺寸，看起来就像「后台运行却冒出一个小弹窗」，而关掉它还会连带
        // 退出进程。这里从源头不显示主窗口。
        log.log("INFO", "后台启动：主窗口保持隐藏");
    } else {
        ui.show()
            .map_err(|error| format!("无法显示主窗口：{error}"))?;
        place_main(ui.window());
        // Slint 不会替窗口挑初始焦点项，焦点项为空时按键会被整条丢掉：
        // 不显式要一次的话，↑↓ / Enter / Del 这些快捷键在打开窗口后全是哑的。
        ui.invoke_take_key_focus();
    }
    runtime::spawn_scheduler(
        store,
        session.wake.clone(),
        notice_tx,
        log.clone(),
        session.backup_clock.clone(),
        Arc::new(runtime::Heartbeat::default()),
    );

    let smoke_timer = slint::Timer::default();
    if smoke {
        smoke_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(900),
            || {
                let _ = slint::quit_event_loop();
            },
        );
    }
    let center_timer = slint::Timer::default();
    if !hidden {
        // 后台启动时窗口本来就没显示，不需要也没理由再摆一次位置。
        let center_ui = ui.as_weak();
        center_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(160),
            move || {
                if let Some(ui) = center_ui.upgrade() {
                    place_main(ui.window());
                }
            },
        );
    }

    // 跟随系统时定期重探系统深浅色，切换系统主题后自动跟上。
    let theme_timer = slint::Timer::default();
    let theme_session = session.clone();
    let theme_ui = ui.as_weak();
    theme_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(30),
        move || {
            if theme_session.theme_mode.get() == ThemeMode::System {
                if let Some(ui) = theme_ui.upgrade() {
                    apply_theme(&ui, ThemeMode::System);
                }
            }
        },
    );

    // 更新检查：启动 6 秒后先自动查一次（避开启动高峰），之后每 6 小时查一次。
    let update_first = slint::Timer::default();
    let update_first_session = session.clone();
    update_first.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(6),
        move || {
            update_first_session.check_update(false);
        },
    );
    let update_timer = slint::Timer::default();
    let update_session = session.clone();
    update_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(6 * 3600),
        move || {
            update_session.check_update(false);
        },
    );

    slint::run_event_loop_until_quit().map_err(|error| format!("事件循环退出：{error}"))?;
    log.log("INFO", "退出");
    drop(lock);
    drop(timer);
    drop(smoke_timer);
    drop(center_timer);
    drop(theme_timer);
    drop(update_first);
    drop(update_timer);
    Ok(())
}

fn wire(ui: &MainWindow, session: &Rc<Session>) {
    // 关闭按钮（标题栏 X / Alt+F4 / wmctrl）：按设置隐藏到托盘或退出。
    ui.window().on_close_requested({
        let session = session.clone();
        move || {
            session.handle_window_close();
            slint::CloseRequestResponse::HideWindow
        }
    });
    ui.on_close_requested({
        let session = session.clone();
        move || session.handle_window_close()
    });

    ui.on_draft_edited({
        let session = session.clone();
        move || {
            session.reveal_errors.set(true);
            // 标签色点跟着输入实时变，写完能立刻看到这条会是什么颜色。
            if let Some(ui) = session.ui.upgrade() {
                ui.set_tag_color(tag_color_of(ui.get_form_tag().as_ref()));
            }
            session.refresh_validation();
        }
    });
    ui.on_tag_picked({
        let session = session.clone();
        move |tag| session.toggle_tag_filter(tag.to_string())
    });
    ui.on_save({
        let session = session.clone();
        move || session.save()
    });
    ui.on_new_reminder({
        let session = session.clone();
        move || session.request_nav(Nav::New)
    });
    ui.on_select_reminder({
        let session = session.clone();
        move |id| session.request_nav(Nav::Select(id.to_string()))
    });
    ui.on_delete_request({
        let session = session.clone();
        move || session.ask_delete()
    });
    ui.on_duplicate_request({
        let session = session.clone();
        move || session.duplicate_loaded()
    });
    // 回收站视图开关。
    ui.on_trash_open({
        let session = session.clone();
        move || session.set_trash_mode(true)
    });
    ui.on_trash_close({
        let session = session.clone();
        move || session.set_trash_mode(false)
    });
    // 多选：复选框、行点击（Ctrl/Shift）、批量操作。
    ui.on_check_toggled({
        let session = session.clone();
        move |id| session.multi_toggle(id.as_str())
    });
    ui.on_multi_picked({
        let session = session.clone();
        move |id, ctrl, shift| session.multi_picked(id.as_str(), ctrl, shift)
    });
    ui.on_multi_select_all({
        let session = session.clone();
        move || session.multi_select_all()
    });
    ui.on_multi_cancel({
        let session = session.clone();
        move || {
            session.exit_multi();
            session.refresh_list();
        }
    });
    ui.on_multi_enable({
        let session = session.clone();
        move || session.multi_set_enabled(true)
    });
    ui.on_multi_disable({
        let session = session.clone();
        move || session.multi_set_enabled(false)
    });
    ui.on_multi_delete({
        let session = session.clone();
        move || session.ask_multi_delete()
    });
    // 回收站内操作。
    ui.on_trash_restore({
        let session = session.clone();
        move |id| session.trash_restore(id.as_str())
    });
    ui.on_trash_purge({
        let session = session.clone();
        move |id| session.ask_purge(id.as_str())
    });
    ui.on_trash_restore_selected({
        let session = session.clone();
        move || session.trash_restore_selected()
    });
    ui.on_trash_purge_selected({
        let session = session.clone();
        move || session.ask_purge_selected()
    });
    ui.on_trash_empty({
        let session = session.clone();
        move || session.ask_empty_trash()
    });
    ui.on_trash_days_changed({
        let session = session.clone();
        move |days| session.set_trash_days(days)
    });
    ui.on_sort_mode_changed({
        let session = session.clone();
        move |index| session.set_sort_mode(index)
    });
    ui.on_skip_next({
        let session = session.clone();
        move || session.skip_next()
    });
    ui.on_dialog_confirm({
        let session = session.clone();
        move || session.confirm_dialog()
    });
    ui.on_dialog_cancel({
        let session = session.clone();
        move || session.close_dialog()
    });
    ui.on_close_to_tray_changed({
        let session = session.clone();
        move |on| session.set_close_to_tray(on)
    });
    ui.on_open_settings({
        let session = session.clone();
        move || session.open_settings()
    });
    ui.on_autostart_changed({
        let session = session.clone();
        move |on| session.set_autostart(on)
    });
    ui.on_theme_changed({
        let session = session.clone();
        move |index| session.set_theme_mode(index)
    });
    ui.on_repeat_changed({
        let session = session.clone();
        move |minutes| session.set_repeat_minutes(minutes)
    });
    ui.on_list_move({
        let session = session.clone();
        move |delta| session.list_move(delta)
    });
    ui.on_list_open({
        let session = session.clone();
        move || session.list_open()
    });
    ui.on_list_remove({
        let session = session.clone();
        move || session.list_remove()
    });
    ui.on_list_toggle({
        let session = session.clone();
        move || session.list_toggle()
    });
    ui.on_date_quick({
        let session = session.clone();
        move |index| session.date_quick(index)
    });
    ui.on_date_shift({
        let session = session.clone();
        move |delta| session.date_shift(delta)
    });
    ui.on_popup_screen_changed({
        let session = session.clone();
        move |index| session.set_popup_screen(index)
    });
    ui.on_snooze_minutes_changed({
        let session = session.clone();
        move |text| session.set_snooze_minutes(text.to_string())
    });
    ui.on_hotkey_changed({
        let session = session.clone();
        move |on| session.set_hotkey(on)
    });
    ui.on_hotkey_main_edited({
        let session = session.clone();
        move |text| session.set_hotkey_binding(HotkeySlot::Main, text.to_string())
    });
    ui.on_hotkey_new_edited({
        let session = session.clone();
        move |text| session.set_hotkey_binding(HotkeySlot::QuickNew, text.to_string())
    });
    ui.on_hotkey_reset({
        let session = session.clone();
        move || session.reset_hotkeys()
    });
    ui.on_dnd_changed({
        let session = session.clone();
        move |on| session.set_dnd(on)
    });
    ui.on_dnd_start_edited({
        let session = session.clone();
        move |text| session.set_dnd_time(true, text.to_string())
    });
    ui.on_dnd_end_edited({
        let session = session.clone();
        move |text| session.set_dnd_time(false, text.to_string())
    });
    ui.on_dnd_mode_changed({
        let session = session.clone();
        move |index| session.set_dnd_mode(index)
    });
    ui.on_check_update({
        let session = session.clone();
        move || session.check_update(true)
    });
    ui.on_download_update({
        let session = session.clone();
        move || session.download_update()
    });
    ui.on_install_update({
        let session = session.clone();
        move || session.install_update()
    });
    ui.on_review_missed({
        let session = session.clone();
        move || session.review_missed()
    });
    ui.on_dismiss_missed({
        let session = session.clone();
        move || session.clear_missed()
    });
    ui.on_export_json({
        let session = session.clone();
        move || session.export_json()
    });
    ui.on_export_ics({
        let session = session.clone();
        move || session.export_ics()
    });
    ui.on_import_json({
        let session = session.clone();
        move || session.open_import_browser()
    });
    ui.on_open_data_dir({
        let session = session.clone();
        move || session.open_data_dir()
    });
    ui.on_toggle_log({
        let session = session.clone();
        move || session.toggle_log()
    });
    ui.on_quit({
        let session = session.clone();
        move || {
            session.log.log("INFO", "用户退出");
            let _ = slint::quit_event_loop();
        }
    });
    ui.on_backup({
        let session = session.clone();
        move || session.backup()
    });
    ui.on_backup_interval_changed({
        let session = session.clone();
        move |minutes| session.set_backup_interval(minutes)
    });
    ui.on_reminder_cap_changed({
        let session = session.clone();
        move |cap| session.set_reminder_cap(cap)
    });
    ui.on_undo_trash({
        let session = session.clone();
        move || session.undo_trash()
    });
    ui.on_todo_toggle({
        let session = session.clone();
        move |id| session.todo_toggle(id.as_str())
    });
    ui.on_convert_todo({
        let session = session.clone();
        move |id| session.convert_todo(id.as_str())
    });
    ui.on_show_todos({
        let session = session.clone();
        move || session.show_todos()
    });
    ui.on_open_history({
        let session = session.clone();
        move || {
            session.history_filter.borrow_mut().replace_range(.., "all");
            if let Some(ui) = session.ui.upgrade() {
                ui.set_history_filter("all".into());
                ui.set_main_view("history".into());
            }
            session.refresh_history();
        }
    });
    ui.on_history_filter_changed({
        let session = session.clone();
        move |filter| {
            session
                .history_filter
                .borrow_mut()
                .replace_range(.., filter.as_str());
            session.refresh_history();
        }
    });
    ui.on_quick_add_accepted({
        let session = session.clone();
        move |text| {
            let (title, minutes) = parse_quick_input(text.as_str(), Local::now());
            match minutes {
                Some(minutes) => session.quick_create(title, i32::try_from(minutes).unwrap_or(1)),
                None => session.quick_todo(title),
            }
        }
    });
    ui.on_backup_dir_pick({
        let session = session.clone();
        move || session.open_backup_dir_browser()
    });
    ui.on_backup_dir_reset({
        let session = session.clone();
        move || session.apply_backup_dir(String::new())
    });
    ui.on_recovery_pick({
        let session = session.clone();
        move |index| {
            if let Some(ui) = session.ui.upgrade() {
                ui.set_recovery_picked(index);
            }
        }
    });
    ui.on_recovery_restore({
        let session = session.clone();
        move || session.restore_picked_backup()
    });
    ui.on_recovery_export({
        let session = session.clone();
        move || session.export_for_recovery()
    });
    ui.on_recovery_close({
        let session = session.clone();
        move || {
            if let Some(ui) = session.ui.upgrade() {
                ui.set_recovery_open(false);
            }
        }
    });
    ui.on_restore_backup({
        let session = session.clone();
        move |index| session.ask_restore(index)
    });
    ui.on_preview_sound({
        let session = session.clone();
        move || session.preview_sound()
    });
    ui.on_browse_open({
        let session = session.clone();
        move || session.open_browser()
    });
    ui.on_browse_cancel({
        let session = session.clone();
        move || {
            if let Some(ui) = session.ui.upgrade() {
                ui.set_browser_open(false);
            }
        }
    });
    ui.on_browse_enter({
        let session = session.clone();
        move |path, kind| session.browse_enter(path.to_string(), kind.to_string())
    });
    ui.on_browse_use({
        let session = session.clone();
        move || session.browse_use()
    });
    ui.on_use_default_sound({
        let session = session.clone();
        move || session.use_default_sound()
    });
    ui.on_search_changed({
        let session = session.clone();
        move |text| {
            *session.search.borrow_mut() = text.to_string();
            session.refresh_list();
        }
    });
    ui.on_kind_changed({
        let session = session.clone();
        move |kind| {
            if session.applying.get() {
                return;
            }
            if let Some(ui) = session.ui.upgrade() {
                ui.set_kind(kind);
            }
            session.reveal_errors.set(true);
            session.refresh_validation();
        }
    });
    ui.on_preset({
        let session = session.clone();
        move |expression| {
            if let Some(ui) = session.ui.upgrade() {
                ui.set_kind("cron".into());
                ui.set_form_cron(expression);
            }
            session.reveal_errors.set(true);
            session.refresh_validation();
        }
    });
    ui.on_filter_changed({
        let session = session.clone();
        move |_| session.refresh_list()
    });
    ui.on_minutes_step({
        let session = session.clone();
        move |delta| session.step_minutes(delta)
    });
    ui.on_minutes_preset({
        let session = session.clone();
        move |minutes| session.preset_minutes(minutes)
    });
    ui.on_revert({
        let session = session.clone();
        move || session.revert()
    });
    ui.on_quick_create({
        let session = session.clone();
        move |title, preset| session.quick_create(title.to_string(), preset)
    });
    ui.on_at_preset({
        let session = session.clone();
        move |index| session.at_preset(index)
    });
    ui.on_cron_time_changed({
        let session = session.clone();
        move |text| session.cron_time_changed(text.to_string())
    });
    ui.on_preview_popup({
        let session = session.clone();
        move || session.preview_popup()
    });
    ui.on_minimize_window({
        let session = session.clone();
        move || session.minimize_main()
    });
    ui.on_maximize_window({
        let session = session.clone();
        move || session.maximize_main()
    });

    // 托盘不在这里建：XEmbed 那条路在 run() 里已经定下来，StatusNotifier 那条路
    // 要建完再回查总线确认，统一走 session.try_sni_tray()。
    session.refresh_tray_status();
}

/// 托盘菜单/单击的回调。启动和重试注册走的都是这一套。
fn bind_tray(tray: &AppTray, session: &Rc<Session>) {
    tray.on_show_window({
        let session = session.clone();
        move || session.show_main()
    });
    tray.on_toggle_window({
        let session = session.clone();
        move || session.toggle_main()
    });
    tray.on_new_reminder({
        let session = session.clone();
        move || session.new_reminder_from_tray()
    });
    tray.on_backup({
        let session = session.clone();
        move || session.backup_from_tray()
    });
    tray.on_open_settings({
        let session = session.clone();
        move || session.open_settings()
    });
    tray.on_quit_app({
        let session = session.clone();
        move || session.quit_from_tray()
    });
}

impl Session {
    fn show_blank(&self) {
        *self.loaded.borrow_mut() = None;
        *self.selected.borrow_mut() = None;
        *self.sound_path.borrow_mut() = String::new();
        self.reveal_errors.set(false);
        let blank = Draft::blank();
        *self.baseline.borrow_mut() = blank.clone();
        self.write_draft(&blank);
    }

    fn request_nav(&self, nav: Nav) {
        if self.is_dirty() {
            *self.pending.borrow_mut() = Some(nav);
            self.open_dialog(
                "放弃未保存的修改？",
                "当前编辑还没有保存。离开后，这些修改会被丢掉。",
            );
            if let Some(ui) = self.ui.upgrade() {
                ui.set_dialog("discard".into());
            }
            return;
        }
        self.apply_nav(nav);
    }

    fn apply_nav(&self, nav: Nav) {
        match nav {
            Nav::New => {
                self.show_blank();
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_main_view("edit".into());
                }
            }
            Nav::Select(id) => {
                self.load_id(&id);
                if self.convert_after_load.take() {
                    // 「转为提醒」：加载完把触发方式切到「延迟」，时间空着，
                    // 保存校验会指出要填什么。切换即视为有改动。
                    if let Some(ui) = self.ui.upgrade() {
                        ui.set_main_view("edit".into());
                        ui.set_kind("delay".into());
                    }
                }
            }
        }
        self.refresh_list();
    }

    fn load_id(&self, id: &str) {
        let Some(reminder) = lock_store(&self.store)
            .reminders
            .iter()
            .find(|item| item.id == id)
            .cloned()
        else {
            self.toast("这条提醒已经不存在");
            self.show_blank();
            return;
        };
        self.reveal_errors.set(true);
        *self.selected.borrow_mut() = Some(id.to_string());
        *self.sound_path.borrow_mut() = reminder.sound_path.clone().unwrap_or_default();
        let draft = reminder.to_draft();
        *self.baseline.borrow_mut() = draft.clone();
        *self.loaded.borrow_mut() = Some(reminder);
        self.write_draft(&draft);
    }

    fn write_draft(&self, draft: &Draft) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        self.applying.set(true);
        ui.set_kind(draft.kind.as_str().into());
        ui.set_form_start_date(draft.start_date.clone().into());
        ui.set_form_due_date(draft.due_date.clone().into());
        ui.set_form_title(draft.title.clone().into());
        ui.set_form_body(draft.body.clone().into());
        ui.set_form_minutes(draft.minutes.clone().into());
        ui.set_form_date(draft.date.clone().into());
        ui.set_form_time(draft.time.clone().into());
        ui.set_form_cron(draft.cron.clone().into());
        ui.set_form_cron_end(draft.cron_end.clone().into());
        ui.set_form_cron_max(draft.cron_max.clone().into());
        ui.set_form_sound(draft.sound_enabled);
        ui.set_form_enabled(draft.enabled);
        ui.set_form_early(draft.early_minutes);
        ui.set_form_tag(draft.tag.clone().into());
        ui.set_tag_color(tag_color_of(&draft.tag));
        ui.set_form_priority(draft.priority.as_index());
        ui.set_form_max_snooze(draft.max_snooze.clone().into());
        ui.set_form_action_kind(reminder_core::kind_name_to_index(&draft.action_kind));
        ui.set_form_action_value(draft.action_value.clone().into());
        ui.set_form_action_workdir(draft.action_workdir.clone().into());
        ui.set_form_action_auto(draft.action_auto);
        ui.set_sound_label(sound_label(&self.sound_path.borrow()).into());
        ui.set_delete_enabled(self.loaded.borrow().is_some());
        ui.set_editor_heading(
            if self.loaded.borrow().is_some() {
                "编辑提醒"
            } else {
                "新建提醒"
            }
            .into(),
        );
        self.applying.set(false);
        // 每次把草稿写进表单后重算「未保存」标记：加载、撤销、保存回写都走这里，
        // 标记因此始终由 Rust 的基线比对决定，不会停在某个过期的手工值上
        // （以前是界面自己清的，保存失败时也会显示「已保存」）。
        ui.set_dirty(self.is_dirty());
        self.sync_skip_ui();
        self.refresh_validation();
    }

    /// 「跳过下一次」按钮只在编辑已保存的、启用中的循环提醒时出现。
    fn sync_skip_ui(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let loaded = self.loaded.borrow();
        let Some(reminder) = loaded.as_ref() else {
            ui.set_skip_visible(false);
            return;
        };
        let recurring = matches!(reminder.schedule, Schedule::Cron { .. })
            && reminder.enabled
            && reminder.status != Status::Fired;
        if !recurring {
            ui.set_skip_visible(false);
            return;
        }
        ui.set_skip_visible(true);
        let label = match reminder.skip_occurrence_ms {
            Some(ms) => format!("取消跳过（{}）", millis_to_local(ms).format("%m-%d %H:%M")),
            None => "跳过下一次".to_string(),
        };
        ui.set_skip_label(label.into());
    }

    /// 跳过下一次触发；已设置跳过时再点则取消跳过。
    fn skip_next(&self) {
        let Some(id) = self.loaded.borrow().as_ref().map(|item| item.id.clone()) else {
            return;
        };
        let now = Local::now();
        let mut store = lock_store(&self.store);
        let Some(index) = store.reminders.iter().position(|item| item.id == id) else {
            return;
        };
        let reminder = &mut store.reminders[index];
        let title = reminder.title.clone();
        let message = if reminder.skip_occurrence_ms.is_some() {
            clear_skip(reminder, now);
            store.record_event(
                HistoryKind::Skipped,
                &id,
                &title,
                "取消跳过",
                now.timestamp_millis(),
            );
            "已取消跳过".to_string()
        } else {
            match skip_next_occurrence(reminder, now) {
                Ok(ms) => {
                    store.record_event(
                        HistoryKind::Skipped,
                        &id,
                        &title,
                        format!("跳过 {}", millis_to_local(ms).format("%m-%d %H:%M")),
                        now.timestamp_millis(),
                    );
                    format!("已跳过 {} 这次", millis_to_local(ms).format("%m-%d %H:%M"))
                }
                Err(message) => {
                    drop(store);
                    self.toast(&message);
                    return;
                }
            }
        };
        let updated = store.reminders[index].clone();
        if let Err(error) = store.save() {
            drop(store);
            self.toast(&error);
            return;
        }
        drop(store);
        runtime::poke(&self.wake);
        *self.loaded.borrow_mut() = Some(updated);
        self.sync_skip_ui();
        self.refresh_list();
        self.toast(&message);
        self.log.log("INFO", &format!("跳过切换 id={id}"));
    }

    fn read_draft(&self) -> Draft {
        let Some(ui) = self.ui.upgrade() else {
            return Draft::blank();
        };
        Draft {
            id: self.loaded.borrow().as_ref().map(|item| item.id.clone()),
            title: ui.get_form_title().to_string(),
            body: ui.get_form_body().to_string(),
            kind: Kind::parse(ui.get_kind().as_str()),
            start_date: ui.get_form_start_date().to_string(),
            due_date: ui.get_form_due_date().to_string(),
            minutes: ui.get_form_minutes().to_string(),
            date: ui.get_form_date().to_string(),
            time: ui.get_form_time().to_string(),
            cron: ui.get_form_cron().to_string(),
            cron_end: ui.get_form_cron_end().to_string(),
            cron_max: ui.get_form_cron_max().to_string(),
            sound_enabled: ui.get_form_sound(),
            sound_path: self.sound_path.borrow().clone(),
            enabled: ui.get_form_enabled(),
            early_minutes: ui.get_form_early(),
            tag: ui.get_form_tag().to_string(),
            priority: Priority::from_index(ui.get_form_priority()),
            max_snooze: ui.get_form_max_snooze().to_string(),
            action_kind: reminder_core::kind_name(ui.get_form_action_kind()).to_string(),
            action_value: ui.get_form_action_value().to_string(),
            action_workdir: ui.get_form_action_workdir().to_string(),
            action_auto: ui.get_form_action_auto(),
        }
    }

    fn is_dirty(&self) -> bool {
        let mut current = self.read_draft();
        current.id = self.baseline.borrow().id.clone();
        current != *self.baseline.borrow()
    }

    fn refresh_validation(&self) {
        if self.applying.get() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let draft = self.read_draft();
        let mut report = inspect(&draft, Local::now());
        if !self.reveal_errors.get() {
            report.errors.clear();
        }
        let sound_error = self.sound_error(&draft.sound_path);
        if !sound_error.is_empty() {
            report.errors.push(reminder_core::FieldError {
                field: "sound",
                message: sound_error,
            });
        }
        show_report(&ui, &report);
        // 「指定时间」的日期快捷档跟着当前草稿刷新：手填的日期也要能对上高亮。
        self.refresh_at_fields();
        let cron = draft.cron.trim().to_string();
        let head = if draft.kind.as_str() == "cron" && !cron.is_empty() {
            format!("将按 {cron} 重复提醒")
        } else {
            String::new()
        };
        ui.set_preview_head(head.into());
        ui.set_banner(banner_text(self.loaded.borrow().as_ref(), &draft).into());
        ui.set_history_hint(history_text(self.loaded.borrow().as_ref()).into());
        ui.set_title_count(
            format!(
                "{} / {}",
                draft.title.chars().count(),
                reminder_core::model::TITLE_MAX
            )
            .into(),
        );
        ui.set_body_count(
            format!(
                "{} / {}",
                draft.body.chars().count(),
                reminder_core::model::BODY_MAX
            )
            .into(),
        );
    }

    fn step_minutes(&self, delta: i32) {
        let current = self.read_draft().minutes.trim().parse::<i32>().unwrap_or(0);
        let next = (current + delta).clamp(1, reminder_core::model::DELAY_MAX as i32);
        self.set_minutes_value(next);
    }

    fn preset_minutes(&self, minutes: i32) {
        let next = minutes.clamp(1, reminder_core::model::DELAY_MAX as i32);
        self.set_minutes_value(next);
    }

    fn set_minutes_value(&self, minutes: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        ui.set_kind("delay".into());
        ui.set_form_minutes(minutes.to_string().into());
        self.reveal_errors.set(true);
        self.refresh_validation();
    }

    fn revert(&self) {
        let draft = self.baseline.borrow().clone();
        *self.sound_path.borrow_mut() = draft.sound_path.clone();
        self.write_draft(&draft);
    }

    fn sound_error(&self, path: &str) -> String {
        let key = path.trim().to_string();
        let mut cache = self.sound_cache.borrow_mut();
        if cache.0 != key {
            let message = check_sound_file(&key).err().unwrap_or_default();
            *cache = (key, message);
        }
        cache.1.clone()
    }

    fn save(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let draft = self.read_draft();
        let now = Local::now();
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let previous = draft
            .id
            .as_ref()
            .and_then(|id| store.reminders.iter().find(|item| &item.id == id).cloned());
        // 新建上限只数正常列表；回收站里的条目不占额度。
        let count = store.active_count();
        let cap = self.reminder_cap.get() as usize;
        let reminder = match build_reminder_mapped(&draft, previous.as_ref(), now, count, cap) {
            Ok(reminder) => reminder,
            Err(report) => {
                show_report(&ui, &report);
                ui.set_form_error("请先修正标出的内容".into());
                return;
            }
        };
        if let Err(error) = check_sound_file(reminder.sound_path.as_deref().unwrap_or("")) {
            ui.set_sound_error(error.into());
            ui.set_form_error("请先修正标出的内容".into());
            return;
        }
        let id = reminder.id.clone();
        if let Err(error) = store.upsert(reminder.clone()) {
            drop(store);
            self.toast(&error);
            return;
        }
        // 编辑不留痕（太吵），只有新建算一条生命周期事件。
        if previous.is_none() {
            store.record_event(
                HistoryKind::Created,
                &id,
                &reminder.title,
                "新建提醒",
                now.timestamp_millis(),
            );
        }
        drop(store);
        runtime::poke(&self.wake);
        *self.selected.borrow_mut() = Some(id.clone());
        *self.sound_path.borrow_mut() = reminder.sound_path.clone().unwrap_or_default();
        let draft = reminder.to_draft();
        *self.baseline.borrow_mut() = draft.clone();
        *self.loaded.borrow_mut() = Some(reminder);
        self.write_draft(&draft);
        // 写库成功后才清「未保存」：这里用 is_dirty 重新算而不是硬写 false——
        // 保存会把表单回写成 reminder.to_draft()，理论上已与基线一致；
        // 若将来某条回写路径漏了字段，界面会照实显示「有未保存的修改」而不是撒谎。
        ui.set_dirty(self.is_dirty());
        self.refresh_list();
        self.toast("已保存");
        self.log.log("INFO", &format!("保存提醒 id={id}"));
    }

    fn ask_delete(&self) {
        let loaded = self.loaded.borrow();
        let Some(item) = loaded.as_ref() else {
            return;
        };
        let title = item.title.clone();
        drop(loaded);
        let days = self.trash_keep_days.get();
        self.open_dialog(
            "删除这条提醒？",
            &format!("「{title}」将移入回收站，{days} 天后自动清除，期间可随时恢复。"),
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog("delete".into());
        }
    }

    fn confirm_dialog(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let kind = ui.get_dialog().to_string();
        ui.set_dialog("".into());
        if kind == "delete" {
            self.delete_loaded();
            return;
        }
        if kind == "quit" {
            self.quit();
            return;
        }
        if kind == "restore" {
            self.restore_backup();
            return;
        }
        if kind == "discard" {
            if let Some(nav) = self.pending.borrow_mut().take() {
                self.apply_nav(nav);
            }
            return;
        }
        if kind == "multi-delete" {
            let ids = self
                .pending_batch_ids
                .borrow_mut()
                .drain(..)
                .collect::<Vec<_>>();
            self.soft_delete_many(&ids);
            return;
        }
        if kind == "purge" {
            if let Some(id) = self.pending_purge.borrow_mut().take() {
                self.purge_by_id(&id);
            }
            return;
        }
        if kind == "purge-selected" {
            let ids = self
                .pending_batch_ids
                .borrow_mut()
                .drain(..)
                .collect::<Vec<_>>();
            self.purge_many(&ids);
            return;
        }
        if kind == "empty-trash" {
            self.empty_trash_now();
        }
    }

    fn close_dialog(&self) {
        *self.pending.borrow_mut() = None;
        *self.pending_restore.borrow_mut() = None;
        self.pending_batch_ids.borrow_mut().clear();
        *self.pending_purge.borrow_mut() = None;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog("".into());
        }
    }

    /// 列表键盘导航：上下移动选中项。
    ///
    /// 选中的是「当前列表里看得见的那些行」，跟 `list` 命令一样按显示顺序算，
    /// 所以按一下下箭头就是下一个看得见的条目，不会被隐藏的分组带偏。
    fn list_move(&self, delta: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let rows = ui.get_rows();
        let len = rows.row_count();
        let current_id = ui.get_list_selected().to_string();
        let current = if current_id.is_empty() {
            None
        } else {
            (0..len).find(|index| {
                rows.row_data(*index)
                    .is_some_and(|row| row.id.as_str() == current_id)
            })
        };
        let Some(next) = reminder_core::move_selection(len, current, delta) else {
            return;
        };
        let Some(row) = rows.row_data(next) else {
            return;
        };
        ui.set_list_selected(row.id.clone());
        *self.selected.borrow_mut() = Some(row.id.to_string());
        // 键盘选中也要滚动到可见位置：列表长的时候，选中项跑到屏幕外等于没选。
        self.refresh_list();
    }

    /// Enter：打开当前选中项的编辑页。
    fn list_open(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let id = ui.get_list_selected().to_string();
        if id.is_empty() {
            return;
        }
        self.load_id(&id);
        ui.set_main_view("edit".into());
    }

    /// Delete：把当前选中项移入回收站。
    fn list_remove(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let id = ui.get_list_selected().to_string();
        if id.is_empty() {
            return;
        }
        // 复用回收站逻辑：先记下当前行在列表里的位置，删完把选中挪到相邻一条，
        // 这样连续按 Delete 不会「删一条跳回顶部」。
        let rows = ui.get_rows();
        let index = (0..rows.row_count())
            .find(|at| rows.row_data(*at).is_some_and(|row| row.id.as_str() == id));
        self.soft_delete_many(std::slice::from_ref(&id));
        let rows = ui.get_rows();
        let len = rows.row_count();
        let next = match (index, len) {
            (_, 0) => None,
            (Some(at), _) => Some(at.min(len - 1)),
            (None, _) => Some(0),
        };
        match next.and_then(|at| rows.row_data(at)) {
            Some(row) => {
                ui.set_list_selected(row.id.clone());
                *self.selected.borrow_mut() = Some(row.id.to_string());
            }
            None => ui.set_list_selected("".into()),
        }
    }

    /// Space：切换当前选中项的启用状态。用法和「暂停」「重新启用」一致。
    fn list_toggle(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let id = ui.get_list_selected().to_string();
        if id.is_empty() {
            return;
        }
        // 待办的 Space 是「勾选 / 取消勾选」，不是启停。
        let selected_is_todo = {
            let store = lock_store(&self.store);
            store
                .reminders
                .iter()
                .find(|item| item.id == id)
                .map(reminder_core::is_todo)
                .unwrap_or(false)
        };
        if selected_is_todo {
            self.todo_toggle(&id);
            return;
        }
        let enabled = {
            let store = lock_store(&self.store);
            store
                .reminders
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.enabled)
                .unwrap_or(true)
        };
        let mut multi = self.multi_selected.borrow_mut();
        multi.clear();
        multi.insert(id);
        drop(multi);
        self.multi_set_enabled(!enabled);
    }

    /// 勾选 / 取消勾选一条待办。勾选记成确认（与弹窗「知道了」同字段），
    /// 计入概览「今天已完成」。
    fn todo_toggle(&self, id: &str) {
        let now_ms = Local::now().timestamp_millis();
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let Some(item) = store.reminders.iter_mut().find(|item| item.id == id) else {
            return;
        };
        if !reminder_core::is_todo(item) {
            return;
        }
        let done = item.acknowledged_at_ms.is_none();
        let title = item.title.clone();
        item.acknowledged_at_ms = if done { Some(now_ms) } else { None };
        item.updated_at_ms = now_ms;
        store.record_event(
            if done {
                HistoryKind::TodoDone
            } else {
                HistoryKind::TodoReopened
            },
            id,
            &title,
            if done {
                "待办完成"
            } else {
                "待办重新打开"
            },
            now_ms,
        );
        if let Err(error) = store.save() {
            self.toast(&error);
            return;
        }
        drop(store);
        self.log.log(
            "INFO",
            &format!("待办{}：{title}", if done { "已完成" } else { "重新打开" }),
        );
        self.refresh_list();
    }

    /// 悬停操作「转为提醒」：打开编辑页并把触发方式切到「延迟」，时间由用户补。
    fn convert_todo(&self, id: &str) {
        self.convert_after_load.set(true);
        self.request_nav(Nav::Select(id.to_string()));
    }

    /// 概览待办卡上的「去处理」：侧栏筛到「待办」组。
    fn show_todos(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_list_filter("todo".into());
        }
        self.refresh_list();
    }

    /// 快速添加的待办分支：不带时间档的纯文字直接落一张待办卡。
    fn quick_todo(&self, title: String) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let title = title.trim().to_string();
        if title.is_empty() {
            return;
        }
        let now = Local::now();
        let mut draft = Draft::blank();
        draft.title = title.clone();
        draft.kind = Kind::Someday;
        // 待办没有弹窗与铃声，这两项不参与。
        draft.sound_enabled = false;
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let cap = self.reminder_cap.get() as usize;
        let count = store.active_count();
        let reminder = match build_reminder_mapped(&draft, None, now, count, cap) {
            Ok(reminder) => reminder,
            Err(report) => {
                drop(store);
                show_report(&ui, &report);
                self.toast("待办没有创建成功");
                return;
            }
        };
        let id = reminder.id.clone();
        if let Err(error) = store.upsert(reminder) {
            drop(store);
            self.toast(&error);
            return;
        }
        store.record_event(
            HistoryKind::Created,
            &id,
            &title,
            "快速添加待办",
            now.timestamp_millis(),
        );
        drop(store);
        self.log.log("INFO", &format!("新建待办：{title}"));
        self.refresh_list();
        ui.set_quick_text("".into());
        self.toast(&format!("已添加待办：{title}"));
        let _ = id;
    }

    fn delete_loaded(&self) {
        let Some(id) = self.loaded.borrow().as_ref().map(|item| item.id.clone()) else {
            return;
        };
        self.soft_delete_many(std::slice::from_ref(&id));
    }

    /// 批量移入回收站：一次锁内逐条标记，最后统一落盘一次。
    fn soft_delete_many(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let now_ms = Local::now().timestamp_millis();
        let mut deleted = 0usize;
        for id in ids {
            // 先取标题再借可变引用，避免与 record_event 的借用冲突。
            let title = store
                .reminders
                .iter()
                .find(|item| item.id == *id)
                .map(|item| item.title.clone());
            if let Some(item) = store.reminders.iter_mut().find(|item| item.id == *id) {
                if item.deleted_at_ms.is_none() {
                    item.deleted_at_ms = Some(now_ms);
                    deleted += 1;
                }
            }
            if deleted > 0 {
                if let Some(title) = title {
                    store.record_event(HistoryKind::Trashed, id, &title, "移入回收站", now_ms);
                }
            }
        }
        let result = if deleted > 0 { store.save() } else { Ok(()) };
        drop(store);
        if let Err(error) = result {
            self.toast(&error);
            return;
        }
        runtime::poke(&self.wake);
        self.log
            .log("INFO", &format!("移入回收站 {deleted} 条提醒"));
        // 从编辑页删的：清空编辑区；多选删的：退出多选。
        if self
            .loaded
            .borrow()
            .as_ref()
            .is_some_and(|item| ids.contains(&item.id))
        {
            self.show_blank();
        }
        self.exit_multi();
        self.refresh_list();
        self.toast(&format!("已移入回收站（{deleted} 条）"));
        self.show_undo_banner(ids.to_vec(), now_ms, deleted);
    }

    /// 批量移入回收站后给一条可撤销的横幅：点「撤销」整批恢复，
    /// 10 秒不点自动收起。新的删除会顶掉上一次（撤销栈只留一层）。
    /// 横幅是临时的，不持久化；程序退出后这批就只能在回收站里手动恢复。
    fn show_undo_banner(&self, ids: Vec<String>, deleted_at_ms: i64, deleted: usize) {
        if deleted == 0 {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_undo_count(deleted as i32);
        }
        let timer = slint::Timer::default();
        let ui = self.ui.clone();
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(UNDO_BANNER_MS),
            move || {
                // 只清名单不销毁本体：定时器可能正在自己的回调里，不在这里 drop 它。
                PENDING_UNDO.with(|slot| {
                    if let Some(batch) = slot.borrow_mut().as_mut() {
                        batch.ids.clear();
                    }
                });
                if let Some(ui) = ui.upgrade() {
                    ui.set_undo_count(0);
                }
            },
        );
        PENDING_UNDO.with(|slot| {
            *slot.borrow_mut() = Some(PendingUndo {
                ids,
                deleted_at_ms,
                _timer: timer,
            });
        });
    }

    /// 撤销横幅上的「撤销」：把这一批条目从回收站恢复出来。
    fn undo_trash(&self) {
        let Some(batch) = PENDING_UNDO.with(|slot| slot.borrow_mut().take()) else {
            return;
        };
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let restored = restore_deleted_batch(&mut store.reminders, &batch.ids, batch.deleted_at_ms);
        let result = if restored > 0 { store.save() } else { Ok(()) };
        drop(store);
        if let Err(error) = result {
            self.toast(&error);
            return;
        }
        if restored > 0 {
            runtime::poke(&self.wake);
            self.log
                .log("INFO", &format!("撤销移入回收站，恢复 {restored} 条提醒"));
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_undo_count(0);
        }
        self.refresh_list();
        self.toast(&format!("已撤销，恢复 {restored} 条提醒"));
    }

    /// 切换列表排列方式。分组标识跟着变，原来按某个分组筛选的条件先清掉，
    /// 否则「按状态」的 pending 之类的条件在新分组里一条都匹配不上，列表会空着。
    fn set_sort_mode(&self, index: i32) {
        let mode = SortMode::from_index(index);
        self.sort_mode.set(mode);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_sort_mode(mode.as_index());
            ui.set_list_filter("all".into());
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.sort_mode = mode;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("排列方式保存失败：{error}"));
            self.toast("排列方式未能保存");
        } else {
            self.refresh_list();
        }
    }

    /// 回收站保留期：夹到 1-365 后存进 settings.json。
    fn set_trash_days(&self, days: f32) {
        let days = clamp_trash_keep_days(days.round().clamp(1.0, 365.0) as u32);
        self.trash_keep_days.set(days);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_trash_days(i32::try_from(days).unwrap_or(30));
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.trash_keep_days = days;
        if let Err(error) = save_settings(&path, &settings) {
            self.log
                .log("ERROR", &format!("回收站设置保存失败：{error}"));
            self.toast("回收站设置未能保存");
        } else {
            self.toast(&format!("回收站保留 {days} 天"));
            self.refresh_list();
        }
    }

    /// 回收站过期清理：每天最多真正跑一次（按本地日期变化判断）。
    fn cleanup_trash(&self) {
        let today = Local::now().format("%Y-%m-%d").to_string();
        if *self.last_cleanup_day.borrow() == today {
            return;
        }
        *self.last_cleanup_day.borrow_mut() = today;
        let keep = self.trash_keep_days.get();
        let now_ms = Local::now().timestamp_millis();
        let purged = {
            let mut store = lock_store(&self.store);
            store.purge_expired(now_ms, keep)
        };
        match purged {
            Ok(count) if count > 0 => {
                self.log
                    .log("INFO", &format!("回收站自动清理了 {count} 条过期提醒"));
                self.refresh_list();
                self.toast(&format!("回收站清理了 {count} 条过期提醒"));
            }
            Ok(_) => {}
            Err(error) => self
                .log
                .log("ERROR", &format!("回收站自动清理失败：{error}")),
        }
    }

    /// 进入 / 退出回收站视图。切换时清掉勾选，避免跨视图残留。
    /// 点标签筛选：选中就只看该标签，再点一次取消。
    fn toggle_tag_filter(&self, tag: String) {
        let current = self.tag_filter.borrow().clone();
        *self.tag_filter.borrow_mut() = if current.as_deref() == Some(tag.as_str()) {
            None
        } else {
            Some(tag)
        };
        self.refresh_list();
    }

    fn set_trash_mode(&self, on: bool) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        ui.set_trash_mode(on);
        self.exit_multi();
        self.refresh_list();
    }

    /// 清空勾选集合（不改变多选模式开关）。
    fn clear_multi(&self) {
        self.multi_selected.borrow_mut().clear();
        self.shift_anchor.set(None);
    }

    /// 完全退出多选：清勾选 + 关闭多选模式。
    fn exit_multi(&self) {
        self.clear_multi();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_select_mode(false);
            ui.set_selected_count(0);
        }
    }

    fn multi_count(&self) -> usize {
        self.multi_selected.borrow().len()
    }

    /// 复选框勾选/取消：直接翻转集合成员。
    fn multi_toggle(&self, id: &str) {
        {
            let mut selected = self.multi_selected.borrow_mut();
            if !selected.remove(id) {
                selected.insert(id.to_string());
            }
        }
        let ids: Vec<String> = self.rows.iter().map(|row| row.id.to_string()).collect();
        self.shift_anchor
            .set(ids.iter().position(|item| item == id));
        if let Some(ui) = self.ui.upgrade() {
            ui.set_selected_count(self.multi_count() as i32);
        }
        self.refresh_list();
    }

    /// 行点击的多选语义：Ctrl 单独翻转并记锚点；Shift 从锚点连选到当前行。
    fn multi_picked(&self, id: &str, ctrl: bool, shift: bool) {
        let ids: Vec<String> = self.rows.iter().map(|row| row.id.to_string()).collect();
        if shift {
            let current = ids.iter().position(|item| item == id);
            match (current, self.shift_anchor.get()) {
                (Some(current), Some(anchor)) => {
                    let (lo, hi) = if anchor <= current {
                        (anchor, current)
                    } else {
                        (current, anchor)
                    };
                    let mut selected = self.multi_selected.borrow_mut();
                    for item in &ids[lo..=hi] {
                        selected.insert(item.clone());
                    }
                }
                _ => {
                    // 没有锚点时 Shift 退化为单选翻转。
                    let mut selected = self.multi_selected.borrow_mut();
                    if !selected.remove(id) {
                        selected.insert(id.to_string());
                    }
                    self.shift_anchor.set(current);
                }
            }
        } else {
            let mut selected = self.multi_selected.borrow_mut();
            if !selected.remove(id) {
                selected.insert(id.to_string());
            }
            self.shift_anchor
                .set(ids.iter().position(|item| item == id));
        }
        let _ = ctrl;
        let count = self.multi_count();
        if let Some(ui) = self.ui.upgrade() {
            // 普通列表里点选到第一条就自动进入多选模式；回收站本来就显示复选框。
            if !ui.get_trash_mode() && count > 0 {
                ui.set_select_mode(true);
            }
            ui.set_selected_count(count as i32);
        }
        self.refresh_list();
    }

    /// 全选当前可见行。
    fn multi_select_all(&self) {
        {
            let mut selected = self.multi_selected.borrow_mut();
            for row in self.rows.iter() {
                selected.insert(row.id.to_string());
            }
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_selected_count(self.multi_count() as i32);
        }
        self.refresh_list();
    }

    /// 批量移入回收站前确认。
    fn ask_multi_delete(&self) {
        let ids: Vec<String> = self.multi_selected.borrow().iter().cloned().collect();
        if ids.is_empty() {
            return;
        }
        *self.pending_batch_ids.borrow_mut() = ids;
        let count = self.multi_count();
        self.open_dialog(
            "删除选中的提醒？",
            &format!(
                "选中的 {count} 条提醒将移入回收站，{} 天后自动清除，期间可随时恢复。",
                self.trash_keep_days.get()
            ),
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog("multi-delete".into());
        }
    }

    /// 批量启用/停用：走编辑器同一条 build_reminder 校验链，
    /// 启用 Cron 时自动把周期起点挪到现在，不补报停用期间错过的周期。
    fn multi_set_enabled(&self, enabled: bool) {
        let ids: Vec<String> = self.multi_selected.borrow().iter().cloned().collect();
        if ids.is_empty() {
            return;
        }
        let now = Local::now();
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let targets: Vec<Reminder> = store
            .reminders
            .iter()
            .filter(|item| !item.is_deleted() && ids.contains(&item.id) && item.enabled != enabled)
            .cloned()
            .collect();
        let mut updated: Vec<Reminder> = Vec::new();
        let mut failed = 0usize;
        for previous in &targets {
            let mut draft = previous.to_draft();
            draft.enabled = enabled;
            match build_reminder_mapped(
                &draft,
                Some(previous),
                now,
                0,
                self.reminder_cap.get() as usize,
            ) {
                Ok(item) => updated.push(item),
                Err(_) => failed += 1,
            }
        }
        let mut changed = 0usize;
        for item in updated {
            if let Some(index) = store
                .reminders
                .iter()
                .position(|existing| existing.id == item.id)
            {
                store.record_event(
                    if enabled {
                        HistoryKind::Resumed
                    } else {
                        HistoryKind::Paused
                    },
                    &item.id,
                    &item.title,
                    if enabled {
                        "重新启用"
                    } else {
                        "暂停提醒"
                    },
                    now.timestamp_millis(),
                );
                store.reminders[index] = item;
                changed += 1;
            }
        }
        let result = if changed > 0 { store.save() } else { Ok(()) };
        drop(store);
        if let Err(error) = result {
            self.toast(&error);
            return;
        }
        runtime::poke(&self.wake);
        self.refresh_list();
        let action = if enabled { "启用" } else { "停用" };
        let message = if failed > 0 {
            format!("已{action} {changed} 条，{failed} 条无法{action}")
        } else if changed > 0 {
            format!("已{action} {changed} 条提醒")
        } else {
            format!("选中的提醒都已处于{action}状态")
        };
        self.toast(&message);
    }

    /// 恢复一条回收站提醒（Cron 从现在起算，不补报）。
    fn trash_restore(&self, id: &str) {
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let result = store.restore_deleted(id, Local::now().timestamp_millis());
        drop(store);
        match result {
            Ok(()) => {
                runtime::poke(&self.wake);
                self.refresh_list();
                self.toast("已恢复");
            }
            Err(error) => self.toast(&error),
        }
    }

    /// 恢复勾选的全部条目。
    fn trash_restore_selected(&self) {
        let ids: Vec<String> = self.multi_selected.borrow().iter().cloned().collect();
        if ids.is_empty() {
            return;
        }
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let now_ms = Local::now().timestamp_millis();
        let mut restored = 0usize;
        for id in &ids {
            if store.restore_deleted(id, now_ms).is_ok() {
                restored += 1;
            }
        }
        drop(store);
        if restored > 0 {
            runtime::poke(&self.wake);
        }
        self.exit_multi();
        self.refresh_list();
        self.toast(&format!("已恢复 {restored} 条提醒"));
    }

    /// 彻底删除一条（先确认）。
    fn ask_purge(&self, id: &str) {
        let title = lock_store(&self.store)
            .reminders
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.title.clone())
            .unwrap_or_default();
        *self.pending_purge.borrow_mut() = Some(id.to_string());
        self.open_dialog(
            "彻底删除？",
            &format!("「{title}」将从回收站永久删除，不能恢复。"),
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog("purge".into());
        }
    }

    fn purge_by_id(&self, id: &str) {
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let result = store.purge(id);
        drop(store);
        match result {
            Ok(()) => {
                self.refresh_list();
                self.toast("已彻底删除");
            }
            Err(error) => self.toast(&error),
        }
    }

    /// 彻底删除勾选条目（先确认）。
    fn ask_purge_selected(&self) {
        let ids: Vec<String> = self.multi_selected.borrow().iter().cloned().collect();
        if ids.is_empty() {
            return;
        }
        *self.pending_batch_ids.borrow_mut() = ids;
        let count = self.multi_count();
        self.open_dialog(
            "彻底删除选中的提醒？",
            &format!("选中的 {count} 条提醒将从回收站永久删除，不能恢复。"),
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog("purge-selected".into());
        }
    }

    fn purge_many(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let before = store.reminders.len();
        let titles: Vec<String> = store
            .reminders
            .iter()
            .filter(|item| ids.contains(&item.id))
            .map(|item| item.title.clone())
            .collect();
        store.reminders.retain(|item| !ids.contains(&item.id));
        let purged = before - store.reminders.len();
        if purged > 0 {
            store.record_event(
                HistoryKind::Deleted,
                "",
                "回收站",
                format!(
                    "彻底删除 {} 条：{}",
                    purged,
                    titles
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("、")
                ),
                Local::now().timestamp_millis(),
            );
        }
        let result = if purged > 0 { store.save() } else { Ok(()) };
        drop(store);
        if let Err(error) = result {
            self.toast(&error);
            return;
        }
        self.exit_multi();
        self.refresh_list();
        self.toast(&format!("已彻底删除 {purged} 条提醒"));
    }

    /// 清空回收站（先确认）。
    fn ask_empty_trash(&self) {
        let count = lock_store(&self.store).trash_count();
        if count == 0 {
            self.toast("回收站已经是空的");
            return;
        }
        self.open_dialog(
            "清空回收站？",
            &format!("回收站里的 {count} 条提醒将永久删除，不能恢复。"),
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog("empty-trash".into());
        }
    }

    fn empty_trash_now(&self) {
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        let result = store.empty_trash();
        drop(store);
        match result {
            Ok(count) => {
                self.exit_multi();
                self.refresh_list();
                self.toast(&format!("已清空回收站（{count} 条）"));
            }
            Err(error) => self.toast(&error),
        }
    }

    /// 创建副本：把当前编辑的提醒复制成一份未保存的新草稿。
    fn duplicate_loaded(&self) {
        let Some(reminder) = self.loaded.borrow().clone() else {
            return;
        };
        let mut draft = reminder.to_draft();
        draft.id = None;
        let title = draft.title.trim().to_string();
        draft.title = if title.is_empty() {
            "未命名提醒（副本）".into()
        } else {
            format!("{title}（副本）")
        };
        let sound = reminder.sound_path.clone().unwrap_or_default();
        self.show_blank();
        *self.sound_path.borrow_mut() = sound;
        self.write_draft(&draft);
        *self.baseline.borrow_mut() = draft;
        self.reveal_errors.set(false);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_main_view("edit".into());
        }
        self.refresh_list();
        self.toast("已创建副本，保存后生效");
    }

    fn open_dialog(&self, title: &str, message: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog_title(title.into());
            ui.set_dialog_message(message.into());
        }
    }

    fn set_autostart(&self, on: bool) {
        match crate::autostart::set_enabled(on) {
            Ok(()) => {
                // 回读真实状态：写文件/改注册表可能「成功」但没生效，别给用户一个假开关。
                let actual = crate::autostart::is_enabled();
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_autostart_on(actual);
                }
                if actual == on {
                    self.toast(if on {
                        "已开启开机自启动"
                    } else {
                        "已关闭开机自启动"
                    });
                } else {
                    self.log.log("WARN", "开机自启动状态与预期不一致");
                    self.toast(if on {
                        "开机自启动未能生效，请检查自启动目录的权限"
                    } else {
                        "开机自启动文件未能删除，请手动检查"
                    });
                }
            }
            Err(error) => {
                self.log
                    .log("ERROR", &format!("开机自启动设置失败：{error}"));
                self.toast(&error);
            }
        }
    }

    /// 切换主题模式：立即生效，并把选择持久化到 settings.json。
    fn set_theme_mode(&self, index: i32) {
        let mode = ThemeMode::from_index(index);
        self.theme_mode.set(mode);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_theme_mode(mode.as_index());
            apply_theme(&ui, mode);
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.theme = mode;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("主题设置保存失败：{error}"));
            self.toast("主题设置未能保存");
        }
    }

    /// 设置面板里的「默认稍后时长」，只影响弹窗自定义输入框的初值。
    /// 收到的是输入框原文：不是正整数就夹回默认值，不让非法值落盘。
    fn set_snooze_minutes(&self, text: String) {
        let minutes = match text.trim().parse::<u32>() {
            Ok(value) => clamp_snooze_minutes(value),
            Err(_) => DEFAULT_SNOOZE_MINUTES,
        };
        self.snooze_minutes.set(minutes);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_snooze_default_minutes(i32::try_from(minutes).unwrap_or(10));
            // 输入被夹回或解析失败时，把输入框同步成实际生效的值。
            ui.set_snooze_minutes_text(minutes.to_string().into());
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.snooze_minutes = minutes;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("提醒设置保存失败：{error}"));
            self.toast("提醒设置未能保存");
        } else {
            self.toast(&format!("弹窗里默认稍后 {minutes} 分钟"));
        }
    }

    /// 设置弹窗未确认时的再响间隔（分钟，0 = 关闭），并持久化到 settings.json。
    fn set_repeat_minutes(&self, minutes: i32) {
        let minutes = u32::try_from(minutes).unwrap_or(0);
        self.repeat_minutes.set(minutes);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_repeat_minutes(i32::try_from(minutes).unwrap_or(0));
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.repeat_minutes = minutes;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("提醒设置保存失败：{error}"));
            self.toast("提醒设置未能保存");
        } else {
            let message = if minutes == 0 {
                "已关闭未确认再响".to_string()
            } else {
                format!("未确认时每 {minutes} 分钟再响一次")
            };
            self.toast(&message);
        }
    }

    /// 按开关状态启动或停止全局快捷键抓键线程，并把结果写到设置页的文案上。
    fn sync_hotkey(&self, enabled: bool) {
        if let Some(handle) = self.hotkey.borrow_mut().take() {
            handle.stop();
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !enabled {
            ui.set_hotkey_status("已关闭".into());
            return;
        }
        let (main, quick_new) = self.hotkeys();
        match hotkey::spawn(self.hotkey_tx.clone(), self.log.clone(), main, quick_new) {
            Ok(handle) => {
                *self.hotkey.borrow_mut() = Some(handle);
                ui.set_hotkey_status(
                    format!(
                        "已启用：{} 呼出主窗口，{} 快速新建",
                        main.text(),
                        quick_new.text()
                    )
                    .into(),
                );
            }
            Err(message) => {
                ui.set_hotkey_status(format!("启用失败：{message}").into());
            }
        }
    }

    /// 当前生效的两个组合键。设置里的文本解析不出来就退回默认，不让坏配置把快捷键废掉。
    fn hotkeys(&self) -> (Hotkey, Hotkey) {
        let path = settings_path(&self.data_dir);
        let settings = load_settings(&path);
        (
            reminder_core::hotkey_from_text(&settings.hotkey_main, default_main()),
            reminder_core::hotkey_from_text(&settings.hotkey_new, default_new()),
        )
    }

    /// 设置页切换全局快捷键开关：立即生效并持久化到 settings.json。
    fn set_hotkey(&self, on: bool) {
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.hotkey_enabled = on;
        if let Err(error) = save_settings(&path, &settings) {
            self.log
                .log("ERROR", &format!("快捷键设置保存失败：{error}"));
            self.toast("快捷键设置未能保存");
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_hotkey_on(on);
        }
        self.sync_hotkey(on);
        self.log.log("INFO", &format!("全局快捷键开关={on}"));
    }

    /// 改其中一个组合键：解析得出来才落盘并重新抓键，解析不出来只在输入框下提示。
    fn set_hotkey_binding(&self, which: HotkeySlot, text: String) {
        let trimmed = text.trim();
        let parsed = parse_hotkey(trimmed);
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let error = if parsed.is_some() {
            String::new()
        } else {
            "格式不对：修饰键用 Ctrl / Alt / Shift / Win，主键用字母、数字或 F1-F12，例如 Ctrl+Alt+R".to_string()
        };
        match which {
            HotkeySlot::Main => ui.set_hotkey_main_error(error.into()),
            HotkeySlot::QuickNew => ui.set_hotkey_new_error(error.into()),
        }
        let Some(hotkey) = parsed else {
            return;
        };
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        let value = hotkey.text();
        match which {
            HotkeySlot::Main => settings.hotkey_main = value.clone(),
            HotkeySlot::QuickNew => settings.hotkey_new = value.clone(),
        }
        if let Err(error) = save_settings(&path, &settings) {
            self.log
                .log("ERROR", &format!("快捷键设置保存失败：{error}"));
            self.toast("快捷键设置未能保存");
            return;
        }
        // 回显统一成解析后的标准写法（大小写、空格都可能被用户写得不一样）。
        let (main, quick_new) = self.hotkeys();
        ui.set_hotkey_main_text(main.text().into());
        ui.set_hotkey_new_text(quick_new.text().into());
        self.log.log(
            "INFO",
            &format!("组合键改为 {} = {value}", slot_name(which)),
        );
        if ui.get_hotkey_on() {
            self.sync_hotkey(true);
        }
    }

    /// 恢复默认组合键：Ctrl+Alt+R / Ctrl+Alt+N。
    fn reset_hotkeys(&self) {
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.hotkey_main = default_main().text();
        settings.hotkey_new = default_new().text();
        if let Err(error) = save_settings(&path, &settings) {
            self.log
                .log("ERROR", &format!("快捷键设置保存失败：{error}"));
            self.toast("快捷键设置未能保存");
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_hotkey_main_text(default_main().text().into());
            ui.set_hotkey_new_text(default_new().text().into());
            ui.set_hotkey_main_error("".into());
            ui.set_hotkey_new_error("".into());
        }
        self.sync_hotkey(true);
        self.toast("已恢复默认组合键");
    }

    /// 勿扰开关：时段内到期的提醒按所选模式（静音弹窗 / 只记录）处理。
    fn set_dnd(&self, on: bool) {
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.dnd_enabled = on;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("勿扰设置保存失败：{error}"));
            self.toast("勿扰设置未能保存");
            return;
        }
        self.dnd_enabled.set(on);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dnd_on(on);
        }
        self.log.log("INFO", &format!("勿扰时段开关={on}"));
        self.sync_dnd_status("");
    }

    /// 勿扰起止时间：只接受 HH:MM；非法输入不落盘也不进运行期缓存，状态栏给出提示。
    fn set_dnd_time(&self, is_start: bool, text: String) {
        let text = text.trim().to_string();
        if !valid_hhmm(&text) {
            self.sync_dnd_status("时间格式应为 HH:MM，例如 22:00");
            return;
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        if is_start {
            settings.dnd_start = text.clone();
        } else {
            settings.dnd_end = text.clone();
        }
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("勿扰设置保存失败：{error}"));
            self.toast("勿扰设置未能保存");
            return;
        }
        if is_start {
            *self.dnd_start.borrow_mut() = text;
        } else {
            *self.dnd_end.borrow_mut() = text;
        }
        self.sync_dnd_status("");
    }

    /// 勿扰模式：0 = 静音弹窗，1 = 只记录。
    fn set_dnd_mode(&self, index: i32) {
        let mode = DndMode::from_index(index);
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.dnd_mode = mode;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("勿扰设置保存失败：{error}"));
            self.toast("勿扰设置未能保存");
            return;
        }
        self.dnd_mode.set(mode);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dnd_mode(mode.as_index());
        }
        self.log.log("INFO", &format!("勿扰模式={mode:?}"));
        self.sync_dnd_status("");
    }

    /// 设置页勿扰区块的说明文字：非法输入时显示错误，否则显示当前生效配置。
    fn sync_dnd_status(&self, error: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !error.is_empty() {
            ui.set_dnd_status(error.into());
            return;
        }
        if !self.dnd_enabled.get() {
            ui.set_dnd_status("".into());
            return;
        }
        let mode = match self.dnd_mode.get() {
            DndMode::Silent => "静音弹窗",
            DndMode::Record => "只记录",
        };
        ui.set_dnd_status(
            format!(
                "当前生效：{} 至 {} · {}；结束早于开始表示跨午夜",
                self.dnd_start.borrow(),
                self.dnd_end.borrow(),
                mode
            )
            .into(),
        );
    }

    /// 更新清单地址：环境变量 REMINDER_UPDATE_URL 优先，其次 settings.json 的 update_url。
    fn update_url(&self) -> Option<String> {
        if let Ok(url) = std::env::var("REMINDER_UPDATE_URL") {
            let url = url.trim().to_string();
            if !url.is_empty() {
                return Some(url);
            }
        }
        let url = load_settings(&settings_path(&self.data_dir)).update_url;
        let url = url.trim().to_string();
        if url.is_empty() {
            None
        } else {
            Some(url)
        }
    }

    /// 后台检查更新；manual 为真时把结果也提示在状态条上。
    fn check_update(&self, manual: bool) {
        let Some(url) = self.update_url() else {
            if manual {
                self.toast("未配置更新地址，可在 settings.json 里填写 update_url");
            }
            return;
        };
        if self.update_busy.get() {
            if manual {
                self.toast("正在检查更新，请稍候");
            }
            return;
        }
        self.update_busy.set(true);
        if manual {
            self.toast("正在检查更新…");
        }
        let tx = self.update_tx.clone();
        std::thread::spawn(move || {
            let outcome = crate::update::fetch_manifest(&url).map(|manifest| {
                if is_newer(&manifest.version, reminder_core::VERSION) {
                    Some(manifest)
                } else {
                    None
                }
            });
            let _ = tx.send(UpdateMsg::Checked { manual, outcome });
        });
    }

    /// 下载已确认的新版本，并校验 sha256；成功后打开所在目录供手动替换。
    fn download_update(&self) {
        let Some(manifest) = self.pending_update.borrow().clone() else {
            self.toast("没有可下载的更新，请先检查更新");
            return;
        };
        if self.update_busy.get() {
            self.toast("正在下载，请稍候");
            return;
        }
        self.update_busy.set(true);
        self.toast(&format!("正在下载 v{}…", manifest.version));
        let tx = self.update_tx.clone();
        let dir = self.data_dir.clone();
        std::thread::spawn(move || {
            let result = crate::update::download(&manifest, &dir).inspect(|path| {
                if let Some(parent) = path.parent() {
                    let _ = crate::update::open_in_file_manager(parent);
                }
            });
            let _ = tx.send(UpdateMsg::Downloaded(result));
        });
    }

    /// 「安装并重启」：解出包里的新程序，替换当前程序，拉起新进程后自己退出。
    /// 走到 replace_and_restart 就不会返回了（它内部直接 exit）。
    fn install_update(&self) {
        let Some(archive) = self.pending_archive.borrow().clone() else {
            self.toast("没有可安装的更新包，请先下载");
            return;
        };
        let unpack_dir = self.data_dir.join("updates").join("unpacked");
        // 每次都从干净目录开始，避免上一版残留的文件被当成新程序。
        let _ = fs::remove_dir_all(&unpack_dir);
        let binary = match crate::update::unpack_binary(&archive, &unpack_dir) {
            Ok(path) => path,
            Err(error) => {
                self.log.log("ERROR", &format!("解包失败：{error}"));
                self.toast(&format!("更新包解不开：{error}"));
                return;
            }
        };
        self.log.log(
            "INFO",
            &format!(
                "准备安装 v{}：{}",
                self.update_version.borrow(),
                binary.display()
            ),
        );
        if let Err(error) = crate::update::replace_and_restart(&binary) {
            self.log.log("ERROR", &format!("安装更新失败：{error}"));
            self.toast(&format!("安装失败：{error}"));
        }
    }

    /// 主定时器里收取后台更新任务的结果。
    fn poll_updates(&self) {
        let batch: Vec<UpdateMsg> = self.update_rx.borrow_mut().try_iter().collect();
        for message in batch {
            self.apply_update(message);
        }
    }

    fn apply_update(&self, message: UpdateMsg) {
        match message {
            UpdateMsg::Checked { manual, outcome } => {
                self.update_busy.set(false);
                match outcome {
                    Ok(Some(manifest)) => {
                        let notes = manifest.notes.trim();
                        let text = if notes.is_empty() {
                            format!("发现新版本 v{}", manifest.version)
                        } else {
                            format!("发现新版本 v{}：{notes}", manifest.version)
                        };
                        if let Some(ui) = self.ui.upgrade() {
                            ui.set_update_text(text.clone().into());
                            ui.set_update_ready(true);
                        }
                        *self.update_version.borrow_mut() = manifest.version.clone();
                        *self.pending_update.borrow_mut() = Some(manifest);
                        self.toast(&text);
                    }
                    Ok(None) => {
                        if let Some(ui) = self.ui.upgrade() {
                            ui.set_update_text(
                                format!("已是最新版本 v{}", reminder_core::VERSION).into(),
                            );
                            ui.set_update_ready(false);
                        }
                        *self.pending_update.borrow_mut() = None;
                        if manual {
                            self.toast("已是最新版本");
                        }
                    }
                    Err(error) => {
                        self.log.log("WARN", &format!("检查更新失败：{error}"));
                        if manual {
                            self.toast(&format!("检查更新失败：{error}"));
                        }
                    }
                }
            }
            UpdateMsg::Downloaded(result) => {
                self.update_busy.set(false);
                match result {
                    Ok(path) => {
                        *self.pending_archive.borrow_mut() = Some(path.clone());
                        if let Some(ui) = self.ui.upgrade() {
                            ui.set_update_text(
                                format!(
                                    "v{} 已下载，点「安装并重启」替换当前程序",
                                    self.update_version.borrow()
                                )
                                .into(),
                            );
                            ui.set_install_ready(true);
                        }
                        self.toast(&format!("更新包已下载：{}", path.display()));
                    }
                    Err(error) => {
                        self.log.log("WARN", &format!("下载更新失败：{error}"));
                        self.toast(&format!("下载更新失败：{error}"));
                    }
                }
            }
        }
    }

    /// 记下这次补发的「错过」提醒：概览上给出「补看」入口，同一条只保留最新一次。
    fn record_missed(&self, notices: Vec<Notice>) {
        if notices.is_empty() {
            return;
        }
        {
            let mut list = self.missed_notices.borrow_mut();
            for notice in notices {
                if let Some(index) = list.iter().position(|item| item.id == notice.id) {
                    list.remove(index);
                }
                list.push(notice);
            }
            // 只留最近 20 条，长时间运行也不会越积越多。
            let extra = list.len().saturating_sub(20);
            if extra > 0 {
                list.drain(0..extra);
            }
        }
        self.sync_missed_ui();
    }

    fn sync_missed_ui(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_missed_notices_count(self.missed_notices.borrow().len() as i32);
        }
    }

    /// 「补看」：把本次运行里错过的那几条再弹一遍（数据早已标记触发，不会重复入库）。
    fn review_missed(self: &Rc<Self>) {
        let notices: Vec<Notice> = self.missed_notices.borrow().clone();
        if notices.is_empty() {
            self.toast("没有错过的提醒");
            return;
        }
        let count = notices.len();
        for notice in notices {
            self.open_popup(notice, true);
        }
        self.toast(&format!("重新弹出 {count} 条错过的提醒"));
    }

    /// 「知道了」：清掉补看列表。
    fn clear_missed(&self) {
        self.missed_notices.borrow_mut().clear();
        self.sync_missed_ui();
        self.toast("已确认错过的提醒");
    }

    fn backup(&self) {
        // 先释放存储锁，再刷新备份列表（刷新同样需要锁）。
        let result = lock_store(&self.store).backup();
        match result {
            Ok(path) => {
                // 手动备份也算一个备份点，定时备份从现在重新起算。
                self.backup_clock.touch();
                self.refresh_backups();
                self.toast(&format!("已备份到 {}", path.display()));
            }
            Err(error) => self.toast(&error),
        }
    }

    /// 设置面板改定时备份间隔：夹到 0 / 60-1440 后落盘，并同步给调度线程。
    /// 设置面板改提醒数量上限：夹到 100-50000 后落盘并回显。
    fn set_reminder_cap(&self, cap: i32) {
        let cap = clamp_reminder_cap(u32::try_from(cap.max(0)).unwrap_or(DEFAULT_REMINDER_CAP));
        self.reminder_cap.set(cap);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_reminder_cap(cap as i32);
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.reminder_cap = cap;
        if let Err(error) = save_settings(&path, &settings) {
            self.log
                .log("ERROR", &format!("提醒数量上限保存失败：{error}"));
            self.toast("提醒数量上限未能保存");
            return;
        }
        self.toast(&format!("提醒数量上限改为 {cap}"));
        self.log.log("INFO", &format!("提醒数量上限改为 {cap}"));
    }

    fn set_backup_interval(&self, minutes: i32) {
        let minutes = clamp_backup_interval_minutes(u32::try_from(minutes.max(0)).unwrap_or(0));
        self.backup_clock.set_interval(minutes);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_backup_interval(minutes as i32);
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.backup_interval_minutes = minutes;
        if let Err(error) = save_settings(&path, &settings) {
            self.log
                .log("ERROR", &format!("定时备份设置保存失败：{error}"));
            self.toast("定时备份设置未能保存");
            return;
        }
        let text = match minutes {
            0 => "定时备份已关闭".to_string(),
            _ => format!("每 {} 分钟自动备份一次", minutes),
        };
        self.toast(&text);
        self.log.log("INFO", &text);
    }

    /// 设置面板改备份目录：空串退回数据目录。目录建不出来时提示并保持原值。
    fn apply_backup_dir(&self, raw: String) {
        let trimmed = raw.trim().to_string();
        let option = if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(&trimmed))
        };
        if let Err(error) = lock_store(&self.store).set_backup_dir(option) {
            self.toast(&error);
            return;
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.backup_dir = trimmed;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("备份目录保存失败：{error}"));
            self.toast("备份目录未能保存");
            return;
        }
        // 「从备份恢复」的列表跟着换到新目录；旧目录里的备份原地保留。
        self.refresh_backups();
        self.update_backup_dir_hint();
        self.toast("备份目录已更新");
        self.log.log(
            "INFO",
            &format!(
                "备份目录改为 {}",
                lock_store(&self.store).backup_location().display()
            ),
        );
    }

    /// 设置面板里备份目录那一行的当前值说明。
    fn update_backup_dir_hint(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let location = lock_store(&self.store).backup_location();
        ui.set_backup_dir_hint(format!("当前：{}", location.display()).into());
    }

    /// 打开目录浏览器挑备份目录；确认的是浏览到的目录本身，不是里面某个文件。
    fn open_backup_dir_browser(&self) {
        self.browser_mode.set(BrowserMode::BackupDir);
        let start = lock_store(&self.store).backup_location();
        *self.browser_dir.borrow_mut() = start.clone();
        self.fill_dir(&start);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_browser_path(start.display().to_string().into());
            ui.set_browser_picked("".into());
            ui.set_browser_open(true);
            ui.set_browser_title("选择备份目录".into());
            ui.set_browser_action("使用此目录".into());
            ui.set_browser_pick_sound(false);
        }
    }

    /// 记下这次弹窗落在哪块屏幕，供「记住上次」策略使用。
    /// 只存左上角坐标：显示器编号在重启后会变，坐标比编号稳。
    fn remember_popup_screen(&self, window: &slint::Window) {
        if self.popup_screen.get() != PopupScreen::Remember {
            return;
        }
        let anchor = with_winit(window, |winit_window| {
            let pos = winit_window.outer_position().ok()?;
            winit_window
                .available_monitors()
                .find(|monitor| {
                    let origin = monitor.position();
                    let size = monitor.size();
                    pos.x >= origin.x
                        && pos.x < origin.x + size.width as i32
                        && pos.y >= origin.y
                        && pos.y < origin.y + size.height as i32
                })
                .map(|monitor| {
                    let origin = monitor.position();
                    (origin.x, origin.y)
                })
        })
        .flatten();
        let Some(anchor) = anchor else {
            return;
        };
        if self.popup_screen_anchor.get() == Some(anchor) {
            return;
        }
        self.popup_screen_anchor.set(Some(anchor));
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.popup_screen_anchor = Some(anchor);
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("WARN", &format!("记住弹窗屏幕失败：{error}"));
        }
    }

    /// 设置面板里换弹窗屏幕策略。
    fn set_popup_screen(&self, index: i32) {
        let mode = PopupScreen::from_index(index);
        self.popup_screen.set(mode);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_popup_screen_mode(mode.as_index());
            ui.set_popup_screen_hint(mode.hint().into());
        }
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.popup_screen = mode;
        if let Err(error) = save_settings(&path, &settings) {
            self.log.log("ERROR", &format!("提醒设置保存失败：{error}"));
            self.toast("提醒设置未能保存");
            return;
        }
        self.toast(match mode {
            PopupScreen::Cursor => "弹窗将出现在光标所在的屏幕",
            PopupScreen::Primary => "弹窗固定在主屏",
            PopupScreen::Remember => "弹窗沿用上一次的屏幕",
        });
    }

    /// 恢复引导里点了「恢复选中的备份」：用户显式许可，先解除只读再恢复。
    fn restore_picked_backup(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let index = ui.get_recovery_picked();
        if index < 0 {
            self.toast("先在列表里选一份备份");
            return;
        }
        let path = {
            let backups = lock_store(&self.store).list_backups();
            match backups.get(index as usize).cloned() {
                Some(path) => path,
                None => {
                    self.toast("这份备份不在了，刷新一下再试");
                    self.refresh_recovery();
                    return;
                }
            }
        };
        let outcome = {
            let mut store = lock_store(&self.store);
            // 损坏或版本过新时 store 处于只读，这里由用户显式操作解锁一次。
            store.leave_read_only();
            let result = store.restore(&path);
            if result.is_err() {
                // 恢复失败就退回只读，别让界面出现「说不能写、其实能写」的错觉。
                store.mark_read_only("恢复失败，数据仍处于只读模式，请检查备份文件");
            }
            result
        };
        match outcome {
            Ok(count) => {
                ui.set_read_only(false);
                ui.set_read_only_text("".into());
                ui.set_recovery_open(false);
                runtime::poke(&self.wake);
                self.log.log(
                    "INFO",
                    &format!("从恢复引导恢复 {count} 条提醒，来源 {}", path.display()),
                );
                self.show_blank();
                self.refresh_list();
                self.refresh_backups();
                self.toast(&format!("已恢复 {count} 条提醒，恢复前的数据已另存为备份"));
            }
            Err(error) => {
                self.log.log("ERROR", &format!("从备份恢复失败：{error}"));
                self.toast(&error);
            }
        }
    }

    /// 恢复引导里点了「导出当前数据」：只读时唯一能主动做的保底动作。
    fn export_for_recovery(&self) {
        match lock_store(&self.store).export_snapshot(&self.data_dir) {
            Ok(paths) => {
                self.log.log(
                    "INFO",
                    &format!(
                        "只读导出：{}",
                        paths
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join("、")
                    ),
                );
                self.toast(&format!(
                    "已导出到 {}",
                    paths
                        .first()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default()
                ));
                if let Err(error) =
                    crate::update::open_in_file_manager(&self.data_dir.join("export"))
                {
                    self.log.log("WARN", &format!("打开导出目录失败：{error}"));
                }
            }
            Err(error) => self.toast(&error),
        }
    }

    /// 恢复引导面板：备份列表 + 当前阻塞原因。只读模式下每次打开都刷新一次。
    fn refresh_recovery(&self) {
        let (names, title, message) = {
            let guard = lock_store(&self.store);
            let names: Vec<slint::SharedString> = guard
                .list_backups()
                .iter()
                .map(|path| backup_label(path).into())
                .collect();
            let title = match guard.block().map(|blocked| &blocked.kind) {
                Some(reminder_core::store::BlockKind::Corrupt) => "提醒数据损坏，先恢复一份备份",
                Some(reminder_core::store::BlockKind::NewerVersion { .. }) => {
                    "数据来自更新的版本，当前为只读"
                }
                None => "数据恢复",
            };
            let message = guard
                .persist_block_reason()
                .unwrap_or("数据目前可以正常读写，不需要恢复。")
                .to_string();
            (names, title, message)
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_recovery_names(ModelRc::new(VecModel::from(names)));
            ui.set_recovery_title(title.into());
            ui.set_recovery_message(message.into());
            ui.set_recovery_picked(-1);
        }
    }

    fn refresh_backups(&self) {
        let files = lock_store(&self.store).list_backups();
        let labels: Vec<slint::SharedString> = files
            .iter()
            .take(BACKUP_MENU_LIMIT)
            .map(|path| backup_label(path).into())
            .collect();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_backup_names(ModelRc::new(VecModel::from(labels)));
        }
        *self.backups.borrow_mut() = files;
    }

    /// 弹窗里点了「知道了」：记下确认时间，列表据此区分「看过了」和「被关掉」。
    fn acknowledge(&self, id: &str) {
        let now = Local::now().timestamp_millis();
        if let Err(error) = lock_store(&self.store).acknowledge(id, now) {
            self.log.log("WARN", &format!("记录确认状态失败：{error}"));
            return;
        }
        self.refresh_list();
    }

    /// 弹窗上按下「已完成」：确认这次触发，并落一条完成记录。
    /// 即时弹窗没有落库的提醒（id 为空），直接忽略。
    fn complete_reminder(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        let now = Local::now().timestamp_millis();
        if let Err(error) = lock_store(&self.store).complete(id, now) {
            self.log.log("WARN", &format!("记录完成状态失败：{error}"));
            return;
        }
        self.log.log("INFO", &format!("标记完成 id={id}"));
        self.refresh_list();
    }

    /// 用系统文件管理器打开数据目录，方便用户自己取备份或看日志。
    fn open_data_dir(&self) {
        match crate::update::open_in_file_manager(&self.data_dir) {
            Ok(()) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_data_dir_status("".into());
                }
            }
            Err(error) => {
                self.log.log("WARN", &format!("打开数据目录失败：{error}"));
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_data_dir_status(
                        format!("打不开：{error}；目录是 {}", self.data_dir.display()).into(),
                    );
                }
            }
        }
    }

    /// 导出全部提醒为 JSON，落在数据目录的 export/ 下，然后打开目录让用户自己拿走。
    fn export_json(&self) {
        let result = {
            let store = lock_store(&self.store);
            reminder_core::to_json(&store.reminders, Local::now())
        }
        .and_then(|text| self.write_export("json", &text));
        self.finish_export(result, "JSON");
    }

    /// 导出为 .ics，供系统日历导入。只导出还会响的条目。
    fn export_ics(&self) {
        let result = {
            let store = lock_store(&self.store);
            Ok(reminder_core::to_ics(&store.reminders, Local::now()))
        }
        .and_then(|text| self.write_export("ics", &text));
        self.finish_export(result, "日历文件");
    }

    fn finish_export(&self, result: Result<PathBuf, String>, what: &str) {
        match result {
            Ok(path) => {
                self.log
                    .log("INFO", &format!("导出{what}：{}", path.display()));
                // 打开目录方便用户把文件拖走；打不开也不算失败，路径已经写在提示里。
                if let Some(dir) = path.parent() {
                    let _ = crate::update::open_in_file_manager(dir);
                }
                self.set_transfer_status(format!("{what}已导出：{}", path.display()));
                self.toast(&format!("{what}已导出到 {}", path.display()));
            }
            Err(error) => {
                self.log.log("ERROR", &format!("导出{what}失败：{error}"));
                self.set_transfer_status(error.clone());
                self.toast(&error);
            }
        }
    }

    /// 导出文件统一放在数据目录的 export/ 下，文件名带时间戳，不覆盖上一次的。
    fn write_export(&self, extension: &str, content: &str) -> Result<PathBuf, String> {
        let dir = self.data_dir.join("export");
        fs::create_dir_all(&dir).map_err(|error| format!("无法创建导出目录：{error}"))?;
        let name = format!(
            "reminders-{}.{extension}",
            Local::now().format("%Y%m%d-%H%M%S")
        );
        let path = dir.join(&name);
        fs::write(&path, content).map_err(|error| format!("写入 {name} 失败：{error}"))?;
        Ok(path)
    }

    /// 打开文件浏览器挑一个 JSON 文件导入。默认从 export/ 起步，没有就从家目录。
    fn open_import_browser(&self) {
        self.browser_mode.set(BrowserMode::Import);
        let start = self.data_dir.join("export");
        let start = if start.is_dir() { start } else { home_dir() };
        *self.browser_dir.borrow_mut() = start.clone();
        self.fill_dir(&start);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_browser_title("选择要导入的 JSON 文件".into());
            ui.set_browser_action("导入此文件".into());
            ui.set_browser_pick_sound(false);
            ui.set_browser_path(start.display().to_string().into());
            ui.set_browser_picked("".into());
            ui.set_browser_open(true);
        }
    }

    /// 把选中的 JSON 合并进本机数据：id 已存在的跳过，不覆盖现有提醒。
    fn import_from_file(&self, path: &Path) {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                self.set_transfer_status(format!("读取文件失败：{error}"));
                self.toast("读取文件失败，确认它是文本 JSON 文件");
                return;
            }
        };
        // 按扩展名和内容判断是 JSON 导出还是日历文件；两者都读不出来才报错。
        let looks_like_ics = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ics"))
            || text.contains("BEGIN:VCALENDAR");
        let (incoming, skipped_note) = if looks_like_ics {
            match reminder_core::from_ics(&text, Local::now()) {
                Ok(report) => {
                    let note = if report.skipped.is_empty() {
                        String::new()
                    } else {
                        // 跳过的原因写进日志，界面上只说数量，避免一屏都是细节。
                        self.log.log(
                            "INFO",
                            &format!("日历导入跳过：{}", report.skipped.join("；")),
                        );
                        format!("，跳过 {} 条无法导入的日程", report.skipped.len())
                    };
                    (report.reminders, note)
                }
                Err(error) => {
                    self.set_transfer_status(error.clone());
                    self.toast(&error);
                    return;
                }
            }
        } else {
            match reminder_core::from_json(&text) {
                Ok(items) => (items, String::new()),
                Err(error) => {
                    self.set_transfer_status(error.clone());
                    self.toast(&error);
                    return;
                }
            }
        };
        let now_ms = Local::now().timestamp_millis();
        match lock_store(&self.store).merge_import(incoming, now_ms) {
            Ok((added, skipped)) => {
                runtime::poke(&self.wake);
                self.refresh_list();
                self.log.log(
                    "INFO",
                    &format!(
                        "导入 {added} 条、跳过 {skipped} 条，来源 {}",
                        path.display()
                    ),
                );
                let message = if skipped > 0 {
                    format!(
                        "已导入 {added} 条，跳过 {skipped} 条（已存在或在回收站）{skipped_note}"
                    )
                } else {
                    format!("已导入 {added} 条提醒{skipped_note}")
                };
                self.set_transfer_status(message.clone());
                self.toast(&message);
            }
            Err(error) => {
                self.set_transfer_status(error.clone());
                self.toast(&error);
            }
        }
    }

    fn set_transfer_status(&self, text: String) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_transfer_status(text.into());
        }
    }

    /// 展开就重读一次日志尾部，收起就把内容清掉。
    fn toggle_log(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if ui.get_log_open() {
            ui.set_log_open(false);
            ui.set_log_text("".into());
            return;
        }
        let text = read_log_tail(&self.data_dir.join("app.log"));
        ui.set_log_text(text.into());
        ui.set_log_open(true);
    }

    fn ask_restore(&self, index: i32) {
        let Some(path) = usize::try_from(index)
            .ok()
            .and_then(|index| self.backups.borrow().get(index).cloned())
        else {
            return;
        };
        let label = backup_label(&path);
        *self.pending_restore.borrow_mut() = Some(path);
        self.open_dialog(
            "从这份备份恢复？",
            &format!("「{label}」会替换当前全部提醒。替换前会先自动备份当前数据。"),
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_settings_open(false);
            ui.set_dialog("restore".into());
        }
    }

    fn restore_backup(&self) {
        let Some(path) = self.pending_restore.borrow_mut().take() else {
            return;
        };
        let result = lock_store(&self.store).restore(&path);
        match result {
            Ok(count) => {
                runtime::poke(&self.wake);
                self.log.log(
                    "INFO",
                    &format!("从备份恢复 {count} 条提醒，来源 {}", path.display()),
                );
                self.show_blank();
                self.refresh_list();
                self.refresh_backups();
                self.toast(&format!("已恢复 {count} 条提醒，恢复前的数据已另存为备份"));
            }
            Err(error) => self.toast(&error),
        }
    }

    fn preview_sound(&self) {
        let path = self.sound_path.borrow().clone();
        if let Err(error) = check_sound_file(&path) {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_sound_error(error.into());
            }
            return;
        }
        match self.player.play_reminder(true, &path) {
            // 排队成功只说明请求发出去了；设备真不可用时由连续失败计数兜底并提示。
            Ok(()) => self.toast("正在试听（没声音的话会提示音频设备不可用）"),
            Err(error) => self.toast(&error),
        }
    }

    fn use_default_sound(&self) {
        *self.sound_path.borrow_mut() = String::new();
        *self.sound_cache.borrow_mut() = (String::new(), String::new());
        if let Some(ui) = self.ui.upgrade() {
            ui.set_sound_label(sound_label("").into());
            ui.set_sound_error("".into());
        }
        self.refresh_validation();
    }

    fn open_browser(&self) {
        self.browser_mode.set(BrowserMode::Sound);
        let current = self.sound_path.borrow().clone();
        let start = PathBuf::from(&current)
            .parent()
            .filter(|path| path.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(home_dir);
        *self.browser_dir.borrow_mut() = start.clone();
        self.fill_dir(&start);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_browser_path(if current.trim().is_empty() {
                start.display().to_string().into()
            } else {
                current.into()
            });
            ui.set_browser_picked("".into());
            ui.set_browser_open(true);
            ui.set_browser_title("选择提示音".into());
            ui.set_browser_action("使用此文件".into());
            ui.set_browser_pick_sound(true);
        }
    }

    fn browse_enter(&self, path: String, kind: String) {
        let file = PathBuf::from(&path);
        if kind == "dir" || file.is_dir() {
            *self.browser_dir.borrow_mut() = file.clone();
            self.fill_dir(&file);
            if let Some(ui) = self.ui.upgrade() {
                ui.set_browser_path(path.into());
                ui.set_browser_picked("".into());
            }
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_browser_picked(path.clone().into());
            ui.set_browser_path(path.into());
        }
    }

    fn browse_use(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let path = ui.get_browser_path().to_string();
        let file = PathBuf::from(path.trim());
        // 目录模式：路径本身就是要确认的东西。填的是文件时取它所在的目录。
        if self.browser_mode.get() == BrowserMode::BackupDir {
            let dir = if file.is_dir() {
                file
            } else {
                match file.parent().map(Path::to_path_buf) {
                    Some(parent) if parent.is_dir() => parent,
                    _ => {
                        self.toast("这个路径不是目录");
                        return;
                    }
                }
            };
            ui.set_browser_open(false);
            self.apply_backup_dir(dir.display().to_string());
            return;
        }
        if file.is_dir() {
            self.browse_enter(file.display().to_string(), "dir".into());
            return;
        }
        if self.browser_mode.get() == BrowserMode::Import {
            ui.set_browser_open(false);
            self.import_from_file(&file);
            return;
        }
        if let Err(error) = check_sound_file(path.trim()) {
            self.toast(&error);
            return;
        }
        *self.sound_path.borrow_mut() = path.trim().to_string();
        *self.sound_cache.borrow_mut() = (String::new(), String::new());
        ui.set_sound_label(sound_label(path.trim()).into());
        ui.set_browser_open(false);
        self.refresh_validation();
    }

    fn fill_dir(&self, dir: &Path) {
        let mut entries = Vec::new();
        if let Some(parent) = dir.parent() {
            if parent != dir {
                entries.push(DirEntry {
                    label: "↑ 上一级".into(),
                    path: parent.display().to_string().into(),
                    kind: "dir".into(),
                });
            }
        }
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        // 按用途挑能列出来的文件：挑铃声只看音频，导入只看能导入的格式。
        // 这里以前一律走 is_audio，导入模式下列不出任何 .json / .ics，
        // 于是「选择要导入的 JSON 文件」这个浏览器永远是空的。
        let mode = self.browser_mode.get();
        if let Ok(read) = fs::read_dir(dir) {
            for item in read.flatten() {
                let name = item.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let path = item.path();
                if path.is_dir() {
                    dirs.push((name, path));
                } else if match mode {
                    BrowserMode::Sound => is_audio(&path),
                    BrowserMode::Import => is_importable(&path),
                    // 挑备份目录时确认的是目录本身，文件不需要列出来。
                    BrowserMode::BackupDir => false,
                } {
                    files.push((name, path));
                }
            }
        }
        dirs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        for (name, path) in dirs {
            entries.push(DirEntry {
                label: format!("[目录] {name}").into(),
                path: path.display().to_string().into(),
                kind: "dir".into(),
            });
        }
        for (name, path) in files {
            entries.push(DirEntry {
                label: name.into(),
                path: path.display().to_string().into(),
                kind: "file".into(),
            });
        }
        self.dirs.set_vec(entries);
    }

    /// 事件类型到徽标语义色的映射：出错/丢失用危险色，完成类用正常色，其余警告或中性。
    fn history_badge_kind(kind: reminder_core::HistoryKind) -> &'static str {
        match kind {
            reminder_core::HistoryKind::Missed | reminder_core::HistoryKind::Deleted => "danger",
            reminder_core::HistoryKind::Completed
            | reminder_core::HistoryKind::TodoDone
            | reminder_core::HistoryKind::Restored => "ok",
            reminder_core::HistoryKind::Snoozed
            | reminder_core::HistoryKind::Skipped
            | reminder_core::HistoryKind::Trashed => "warn",
            _ => "neutral",
        }
    }

    /// 组计数（页头 chip 与总数显示用）。
    fn history_group_count(
        store: &reminder_core::Store,
        group: reminder_core::HistoryGroup,
    ) -> usize {
        store
            .history
            .events
            .iter()
            .filter(|event| event.kind.group() == group)
            .count()
    }

    /// 刷新历史记录页的行模型与计数；筛选状态从 history_filter 读。
    fn refresh_history(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Local::now();
        let store = lock_store(&self.store);
        let filter = reminder_core::HistoryGroup::from_filter(&self.history_filter.borrow());
        let events = store.history.recent(filter, 400);
        let rows: Vec<HistoryRow> = events
            .iter()
            .map(|event| HistoryRow {
                time_text: event.time_text(now).into(),
                kind_text: event.kind.label().into(),
                badge_kind: Self::history_badge_kind(event.kind).into(),
                title: event.title.clone().into(),
                detail: event.detail.clone().into(),
            })
            .collect();
        ui.set_history_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_history_count(store.history.len().to_string().into());
        ui.set_history_trigger_count(
            Self::history_group_count(&store, reminder_core::HistoryGroup::Trigger)
                .to_string()
                .into(),
        );
        ui.set_history_handle_count(
            Self::history_group_count(&store, reminder_core::HistoryGroup::Handle)
                .to_string()
                .into(),
        );
        ui.set_history_manage_count(
            Self::history_group_count(&store, reminder_core::HistoryGroup::Manage)
                .to_string()
                .into(),
        );
    }

    fn refresh_list(&self) {
        self.update_tip();
        // 历史计数随列表刷新一起走：任何一次增删改都会在这里体现，
        // 行模型本身很轻（上限 400 行），直接重建即可。
        self.refresh_history();
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Local::now();
        let now_ms = now.timestamp_millis();
        let search_raw = self.search.borrow().clone();
        let search = search_raw.to_lowercase();
        let filter = ui.get_list_filter().to_string();
        let trash_mode = ui.get_trash_mode();
        // 排列方式决定分组键，列表和空态说明都要用。
        let by_time = self.sort_mode.get() == SortMode::Time;
        let store = lock_store(&self.store);
        // 回收站里的条目不参与任何计数、概览与调度展示。
        let active: Vec<Reminder> = store
            .reminders
            .iter()
            .filter(|item| !item.is_deleted())
            .cloned()
            .collect();
        // 标签筛选：选中的标签如果已经没有条目了（都被删掉），筛选条件一起清掉，
        // 否则列表会一直空着且看不出原因。
        let mut tag_names: Vec<String> =
            active.iter().filter_map(|item| item.tag.clone()).collect();
        tag_names.sort();
        tag_names.dedup();
        if self
            .tag_filter
            .borrow()
            .as_deref()
            .is_some_and(|tag| !tag_names.iter().any(|name| name == tag))
        {
            *self.tag_filter.borrow_mut() = None;
        }
        let tag_filter: Option<String> = self.tag_filter.borrow().clone();
        let tag_chips: Vec<TagChip> = tag_names
            .iter()
            .map(|name| TagChip {
                label: name.clone().into(),
                color: tag_color_of(name),
                active: tag_filter.as_deref() == Some(name.as_str()),
            })
            .collect();
        ui.set_tag_chips(ModelRc::new(VecModel::from(tag_chips)));
        ui.set_tag_filter(tag_filter.clone().unwrap_or_default().into());

        let pending = active
            .iter()
            .filter(|item| bucket(item) == "pending")
            .count();
        let paused = active
            .iter()
            .filter(|item| bucket(item) == "paused")
            .count();
        // 待触发按重要度拆四档，概览上单独列一小块。
        let pending_by_priority = |priority: Priority| {
            active
                .iter()
                .filter(|item| bucket(item) == "pending" && item.priority == priority)
                .count()
                .to_string()
        };
        ui.set_priority_urgent_count(pending_by_priority(Priority::Urgent).into());
        ui.set_priority_high_count(pending_by_priority(Priority::High).into());
        ui.set_priority_normal_count(pending_by_priority(Priority::Normal).into());
        ui.set_priority_low_count(pending_by_priority(Priority::Low).into());
        let total = active.len();
        let trash_total = store.reminders.len() - total;
        let today = now.date_naive();
        // 「今天已触发」只数触发了还没确认的，点过「知道了」的归到「今天已完成」，
        // 两边加起来就是今天真正弹过的条数。
        let today_fired = active
            .iter()
            .filter(|item| {
                bucket(item) == "fired"
                    && item
                        .last_fired_at_ms
                        .is_some_and(|ms| millis_to_local(ms).date_naive() == today)
            })
            .count();
        let today_done = active
            .iter()
            .filter(|item| item.acknowledged_on(now))
            .count();
        let due_today = active
            .iter()
            .filter(|item| bucket(item) == "pending")
            .filter(|item| {
                reminder_core::next_wake(std::slice::from_ref(*item), now)
                    .is_some_and(|time| time.date_naive() == today)
            })
            .count();
        let todo_open = active
            .iter()
            .filter(|item| reminder_core::is_todo(item) && item.acknowledged_at_ms.is_none())
            .count();
        let todo_done_today = active
            .iter()
            .filter(|item| reminder_core::is_todo(item) && item.acknowledged_on(now))
            .count();
        ui.set_todo_open_count(todo_open.to_string().into());
        ui.set_todo_done_count(todo_done_today.to_string().into());
        ui.set_trash_count(trash_total.to_string().into());
        ui.set_tab_all(total.to_string().into());
        ui.set_tab_pending(pending.to_string().into());
        ui.set_tab_today(due_today.to_string().into());
        ui.set_tab_fired(today_fired.to_string().into());
        ui.set_tab_done(today_done.to_string().into());
        ui.set_tab_paused(paused.to_string().into());
        ui.set_footer_text(format!("共 {total} 条提醒 · 待触发 {pending} 条").into());
        let multi = self.multi_selected.borrow().clone();
        ui.set_selected_count(multi.len() as i32);
        let rows: Vec<ReminderRow> = if trash_mode {
            // 回收站：按删除时间倒序，右侧显示保留期剩余天数。
            let keep_days = i64::from(self.trash_keep_days.get());
            let mut items: Vec<&Reminder> = store
                .reminders
                .iter()
                .filter(|item| item.is_deleted())
                .filter(|item| search.is_empty() || contains_query(item, &search))
                .collect();
            items.sort_by(|left, right| {
                right
                    .deleted_at_ms
                    .unwrap_or(0)
                    .cmp(&left.deleted_at_ms.unwrap_or(0))
                    .then(left.title.cmp(&right.title))
            });
            items
                .iter()
                .map(|item| {
                    let deleted_at = item.deleted_at_ms.unwrap_or(now_ms);
                    let remain_days = keep_days - (now_ms - deleted_at).max(0) / 86_400_000;
                    let deleted_at_text = if remain_days <= 0 {
                        "今天内自动清除".to_string()
                    } else {
                        format!("{} 天后自动清除", remain_days)
                    };
                    let text = reminder_core::list_texts(item, now);
                    let summary = if text.summary.is_empty() {
                        deleted_at_text.clone()
                    } else {
                        format!("{} · {}", text.summary, deleted_at_text)
                    };
                    ReminderRow {
                        id: item.id.clone().into(),
                        title: item.title.clone().into(),
                        summary: summary.into(),
                        when_text: String::new().into(),
                        fired_at_text: String::new().into(),
                        scheduled_text: String::new().into(),
                        distance_text: String::new().into(),
                        badge: "已删除".into(),
                        badge_kind: "trash".into(),
                        selected: false,
                        checked: multi.contains(&item.id),
                        sound_on: false,
                        is_last_in_group: true,
                        deleted_at_text: deleted_at_text.into(),
                        todo: reminder_core::is_todo(item),
                        todo_done: item.acknowledged_at_ms.is_some(),
                        // 回收站不分组，行里不带分组标题。
                        group: String::new().into(),
                        group_label: String::new().into(),
                        group_count: String::new().into(),
                        group_first: false,
                        tag: item.tag_text().into(),
                        tag_color: tag_color_of(item.tag_text()),
                        priority_text: text.priority.clone().into(),
                        priority_kind: text.priority_kind.clone().into(),
                    }
                })
                .collect()
        } else {
            let mut items: Vec<&Reminder> = active
                .iter()
                .filter(|item| filter == "all" || group_key(item, by_time, now) == filter)
                .filter(|item| {
                    tag_filter
                        .as_deref()
                        .is_none_or(|tag| item.tag.as_deref() == Some(tag))
                })
                .filter(|item| search.is_empty() || contains_query(item, &search))
                .collect();
            items.sort_by(|left, right| {
                group_rank(group_key(left, by_time, now), by_time)
                    .cmp(&group_rank(group_key(right, by_time, now), by_time))
                    .then(order_within(left, right, now))
                    .then(left.title.cmp(&right.title))
            });
            // 分组标题与计数按当前排列方式现算：每组条数是真实行数，不会和标题上的数字对不上。
            let keys: Vec<&'static str> = items
                .iter()
                .map(|item| group_key(item, by_time, now))
                .collect();
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for key in &keys {
                *counts.entry(key).or_default() += 1;
            }
            let mut seen: HashSet<&str> = HashSet::new();
            let selected = self.selected.borrow().clone();
            items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let text = reminder_core::list_texts(item, now);
                    ReminderRow {
                        id: item.id.clone().into(),
                        title: item.title.clone().into(),
                        summary: text.summary.into(),
                        when_text: text.when_text.into(),
                        fired_at_text: text.fired_at_text.into(),
                        scheduled_text: text.scheduled_text.into(),
                        distance_text: text.distance_text.into(),
                        badge: text.badge.into(),
                        badge_kind: text.badge_kind.into(),
                        selected: selected.as_deref() == Some(item.id.as_str()),
                        checked: multi.contains(&item.id),
                        sound_on: item.sound_enabled,
                        is_last_in_group: items
                            .get(index + 1)
                            .map(|next| group_key(next, by_time, now) != keys[index])
                            .unwrap_or(true),
                        deleted_at_text: String::new().into(),
                        todo: reminder_core::is_todo(item),
                        todo_done: item.acknowledged_at_ms.is_some(),
                        group: keys[index].into(),
                        group_label: group_label(keys[index], by_time).into(),
                        group_count: counts
                            .get(keys[index])
                            .map(|count| count.to_string())
                            .unwrap_or_default()
                            .into(),
                        group_first: seen.insert(keys[index]),
                        tag: item.tag_text().into(),
                        tag_color: tag_color_of(item.tag_text()),
                        priority_text: text.priority.clone().into(),
                        priority_kind: text.priority_kind.clone().into(),
                    }
                })
                .collect()
        };
        let visible = rows.len();
        // 键盘选中的 id 要跟着列表刷新：条目被删掉、被筛掉之后不能还悬着。
        let selected_id = self.selected.borrow().clone();
        let still_present = selected_id
            .as_ref()
            .is_some_and(|id| rows.iter().any(|row| row.id.as_str() == id.as_str()));
        let keep = if still_present {
            selected_id.unwrap_or_default()
        } else {
            *self.selected.borrow_mut() = None;
            String::new()
        };
        ui.set_list_selected(keep.clone().into());
        // 顶栏「下一次」胶囊不能在回收站里指向已删除条目。
        ui.set_has_next(!trash_mode && visible > 0);
        // 概览的「今天时间线」「最近记录」也用真实数据（不含回收站）。
        let timeline = reminder_core::today_timeline(&active, now);
        let timeline_rows: Vec<TimelineRow> = timeline
            .iter()
            .map(|entry| TimelineRow {
                time_text: entry.time_text.clone().into(),
                title: entry.title.clone().into(),
                status: entry.status.clone().into(),
                kind: entry.kind.clone().into(),
                is_next: entry.is_next,
            })
            .collect();
        // 概览「最近记录」优先取历史日志（覆盖全生命周期）；
        // 老用户还没有 history.json 时退回旧算法，用最近触发时间凑几条。
        let history_recent = store.history.recent(reminder_core::HistoryGroup::All, 4);
        let record_list: Vec<RecordRow> = if history_recent.is_empty() {
            reminder_core::recent_records(&active, now)
                .iter()
                .map(|entry| RecordRow {
                    time_text: entry.time_text.clone().into(),
                    title: entry.title.clone().into(),
                    badge_text: entry.status.clone().into(),
                    badge_kind: entry.kind.clone().into(),
                })
                .collect()
        } else {
            history_recent
                .iter()
                .map(|event| RecordRow {
                    time_text: event.time_text(now).into(),
                    title: event.title.clone().into(),
                    badge_text: event.kind.label().into(),
                    badge_kind: Self::history_badge_kind(event.kind).into(),
                })
                .collect()
        };
        drop(store);
        // 选中行的纵向偏移要跟着最终列表走：条目增删、筛选变化都会让它挪位。
        let selected_offset = if keep.is_empty() {
            -1.0
        } else {
            rows.iter()
                .position(|row| row.id.as_str() == keep.as_str())
                .map_or(-1.0, |index| selected_row_offset(&rows, index))
        };
        sync_rows(&self.rows, rows);
        ui.set_list_scroll_target(selected_offset);
        ui.set_timeline(ModelRc::new(VecModel::from(timeline_rows)));
        let missed = timeline
            .iter()
            .filter(|entry| entry.kind == "missed")
            .count();
        ui.set_missed_count(missed.to_string().into());
        ui.set_records(ModelRc::new(VecModel::from(record_list)));
        ui.set_list_empty(visible == 0);
        ui.set_empty_text(
            empty_list_text(
                trash_mode,
                trash_total,
                total,
                &search_raw,
                tag_filter.as_deref(),
                &filter,
                by_time,
            )
            .into(),
        );
        ui.set_count_text(visible.to_string().into());
    }

    fn show_notices(self: &Rc<Self>, mut notices: Vec<Notice>) {
        if notices.is_empty() {
            return;
        }
        // 勿扰时段：只记录模式直接进补看列表，不弹不响；静音弹窗模式照弹但去掉铃声与系统通知。
        let quiet = in_quiet_hours(
            Local::now(),
            self.dnd_enabled.get(),
            &self.dnd_start.borrow(),
            &self.dnd_end.borrow(),
        );
        // 紧急提醒穿过勿扰：无论「静音弹窗」还是「只记录」，都照常弹窗并保留铃声。
        let urgent_count = notices.iter().filter(|notice| notice.urgent).count();
        if quiet && urgent_count > 0 {
            self.log
                .log("INFO", &format!("勿扰时段放行紧急提醒 {urgent_count} 条"));
        }
        if quiet && self.dnd_mode.get() == DndMode::Record {
            let (urgent, recorded) = split_record_mode(notices);
            for notice in &recorded {
                self.log.log(
                    "INFO",
                    &format!("勿扰时段只记录 id={} title={}", notice.id, notice.title),
                );
            }
            self.record_missed(recorded);
            if urgent.is_empty() {
                self.refresh_list();
                return;
            }
            notices = urgent;
        }
        if quiet {
            // 静音模式下只有非紧急提醒去掉铃声。
            for notice in &mut notices {
                if !notice.urgent {
                    notice.sound_enabled = false;
                }
            }
        }
        // 到期自动执行：只对真正要弹出的这批通知执行一次。勿扰时段的非紧急提醒
        // 不自动执行（静音弹窗虽然照弹，但开浏览器/跑命令的动静会直接带进深夜），
        // 保留按钮让用户手动点；只记录模式、预览、提前提醒、稍后再次提醒都不走这里。
        for notice in &mut notices {
            if !notice.action_auto || notice.action_auto_result.is_some() {
                continue;
            }
            let Some(action) = notice.action.as_ref() else {
                continue;
            };
            if quiet && !notice.urgent {
                notice.action_auto = false;
                let extra = "勿扰时段，附加动作没有自动执行；需要的话点一下按钮。";
                if notice.note.is_empty() {
                    notice.note = extra.to_string();
                } else {
                    notice.note.push('\n');
                    notice.note.push_str(extra);
                }
                self.log.log(
                    "INFO",
                    &format!("勿扰时段跳过自动执行附加动作 id={}", notice.id),
                );
                continue;
            }
            let result = crate::action::run(action, &self.log);
            match &result {
                Ok(message) => self.log.log(
                    "INFO",
                    &format!("到期自动执行附加动作 id={}：{message}", notice.id),
                ),
                Err(error) => self.log.log(
                    "WARN",
                    &format!("到期自动执行附加动作失败 id={}：{error}", notice.id),
                ),
            }
            notice.action_auto_result = Some(result);
        }
        // 先记下补发过的「错过」提醒，概览上给一个「补看」入口。
        let missed: Vec<Notice> = notices
            .iter()
            .filter(|item| item.late || item.missed > 0)
            .cloned()
            .collect();
        self.record_missed(missed);
        // 超过 5 条同时到期：前 5 条照常整弹（弹窗栈错开 28px），剩下的进收件箱
        // 逐条签收——以前是合成一条只读摘要，谁被处理过一眼看不出来。
        // 系统通知兜底仍发一条汇总，让通知中心里有完整名单。
        let overflow = if notices.len() > 5 {
            Some(notices.split_off(5))
        } else {
            None
        };
        let fired_ids: Vec<String> = notices.iter().map(|item| item.id.clone()).collect();
        for notice in notices {
            self.open_popup(notice, !quiet);
        }
        if let Some(rest) = overflow {
            // 系统通知兜底由收件箱弹窗延迟安排：签收完就不再有通知，
            // 带着未签收的行关掉时立刻补一条剩余名单。
            self.open_inbox_popup(rest, !quiet);
        }
        self.refresh_list();
        let loaded_id = self.loaded.borrow().as_ref().map(|item| item.id.clone());
        if let Some(id) = loaded_id {
            if fired_ids.iter().any(|fired| fired == &id) && !self.is_dirty() {
                self.load_id(&id);
            } else if fired_ids.iter().any(|fired| fired == &id) {
                self.toast("这条提醒刚刚触发，当前编辑还没保存");
            }
        }
    }

    /// 到期提醒交给消息通知模块扇出；没有模块时仍发一条系统通知兜底。
    fn send_fallback_notification(&self, notice: &Notice) {
        let body = if notice.body.trim().is_empty() {
            notice.when_text.clone()
        } else {
            notice.body.clone()
        };
        match crate::notify::dispatch(&notice.title, &body) {
            Ok(crate::notify::Dispatch::Routed) => self
                .log
                .log("INFO", &format!("已路由到消息通知模块 id={}", notice.id)),
            Ok(crate::notify::Dispatch::Local) => self
                .log
                .log("INFO", &format!("已发送系统通知兜底 id={}", notice.id)),
            Ok(crate::notify::Dispatch::Skipped) => {}
            Err(error) => self.log.log("WARN", &format!("通知未送达：{error}")),
        }
    }

    fn open_popup(self: &Rc<Self>, notice: Notice, allow_fallback: bool) {
        // 弹窗尺寸（逻辑像素）：popup.slint 里的窗口宽高，稍后次数用完时会矮一截。
        let (logical_w, logical_h) = if notice.snooze_left == Some(0) {
            (440u32, POPUP_HEIGHT_BLOCKED)
        } else {
            (440u32, POPUP_HEIGHT)
        };
        let screen_mode = self.popup_screen.get();
        let remembered = self.popup_screen_anchor.get();
        let index = self.popups.borrow().len() as u32;
        // 先用主窗口当参照算落点：此时弹窗还没建，只能在它出现之前把位置备好，
        // 否则它会先在 (0,0) 露一帧再被挪走。
        let prepared = self.ui.upgrade().and_then(|ui| {
            compute_popup_placement(
                ui.window(),
                index,
                logical_w,
                logical_h,
                true,
                screen_mode,
                remembered,
            )
        });
        if let Some((x, y, _, _, _)) = prepared {
            PENDING_POPUP_POS.with(|slot| slot.set(Some((x, y))));
        }
        let popup = match PopupWindow::new() {
            Ok(popup) => popup,
            Err(error) => {
                PENDING_POPUP_POS.with(|slot| slot.set(None));
                self.log.log("ERROR", &format!("无法创建提醒弹窗：{error}"));
                return;
            }
        };
        // 立即弹窗没有对应的已存提醒。稍后提醒要靠标题和正文另存一条，
        // 回调里用的是这份拷贝，不依赖 notice 后面还在不在。
        let instant = notice.instant;
        let instant_title = notice.title.clone();
        let instant_body = notice.body.clone();
        let id = self.popup_seq.get();
        self.popup_seq.set(id + 1);
        let index = self.popups.borrow().len() as u32;
        // 右上角「还有 N 条」：当前弹窗栈里还叠着几条。
        let stack = i32::try_from(self.popups.borrow().len()).unwrap_or(0) + 1;
        let repeat_minutes = self.repeat_minutes.get();
        apply_notice_fields(
            &popup,
            &notice,
            self.snooze_minutes.get(),
            repeat_minutes,
            stack,
        );
        for slot in self.popups.borrow().iter() {
            slot.window.set_stack_count(stack);
        }

        // 「知道了」才算确认；点窗口关闭按钮走的是 close_requested，不写确认时间。
        let session_for_ack = self.clone();
        let ack_id = notice.id.clone();
        let dismiss_popups = self.popups.clone();
        popup.on_dismiss(move || {
            session_for_ack.acknowledge(&ack_id);
            dismiss_popup(&dismiss_popups, id, true);
        });
        // 「已完成」：确认这次触发并落一条完成记录，弹窗收起。
        let session_for_complete = self.clone();
        let complete_id = notice.id.clone();
        let dismiss_for_complete = self.popups.clone();
        popup.on_complete(move || {
            session_for_complete.complete_reminder(&complete_id);
            dismiss_popup(&dismiss_for_complete, id, true);
        });
        let popups = self.popups.clone();
        let session_for_snooze = self.clone();
        let reminder_id = notice.id.clone();
        popup.on_snooze({
            let session = session_for_snooze.clone();
            let popups = popups.clone();
            let reminder_id = reminder_id.clone();
            let instant_title = instant_title.clone();
            let instant_body = instant_body.clone();
            move |minutes| {
                session.deliver_snooze(
                    &reminder_id,
                    instant,
                    &instant_title,
                    &instant_body,
                    u32::try_from(minutes).unwrap_or(0),
                );
                dismiss_popup(&popups, id, true);
            }
        });
        // 附加动作：手动点按钮执行时写入日志，并原地更新按钮旁的状态。
        // 「到期自动执行」在 show_notices 里已经先跑过了，这里备一个手动重试入口。
        popup.on_run_action({
            let action = notice.action.clone();
            let log = self.log.clone();
            let popup_weak = popup.as_weak();
            move || {
                let Some(action) = action.as_ref() else {
                    return;
                };
                match crate::action::run(action, &log) {
                    Ok(message) => {
                        if let Some(popup) = popup_weak.upgrade() {
                            popup.set_action_text(message.into());
                        }
                    }
                    Err(error) => {
                        log.log("WARN", &format!("附加动作失败：{error}"));
                        if let Some(popup) = popup_weak.upgrade() {
                            popup.set_action_text(format!("执行失败：{error}").into());
                        }
                    }
                }
            }
        });
        popup.on_snooze_custom({
            let session = session_for_snooze.clone();
            let popups = popups.clone();
            let reminder_id = reminder_id.clone();
            let popup_weak = popup.as_weak();
            let instant_title = instant_title.clone();
            let instant_body = instant_body.clone();
            move |text| {
                match reminder_core::cli::parse_duration_minutes(text.as_str()) {
                    Ok(minutes) => {
                        session.deliver_snooze(
                            &reminder_id,
                            instant,
                            &instant_title,
                            &instant_body,
                            minutes,
                        );
                        dismiss_popup(&popups, id, true);
                    }
                    Err(error) => {
                        // 解析不出来就原地提示，弹窗不关，让用户改完再提交。
                        if let Some(popup) = popup_weak.upgrade() {
                            popup.set_custom_error(error.into());
                        }
                    }
                }
            }
        });
        // 「下次再提醒」：按点击那一刻的当前时间重算推荐值，
        // 不再用「到今天 9 点还有几分钟 + 一天」那种写法——那个算法在 23:06 点下去
        // 得到的是明天 09:07，比标签上写的 9:00 晚了 7 分钟。
        popup.on_snooze_suggested({
            let session = session_for_snooze.clone();
            let popups = popups.clone();
            let reminder_id = reminder_id.clone();
            let instant_title = instant_title.clone();
            let instant_body = instant_body.clone();
            move || {
                let minutes = reminder_core::suggest_next_point(Local::now()).minutes;
                session.deliver_snooze(
                    &reminder_id,
                    instant,
                    &instant_title,
                    &instant_body,
                    minutes,
                );
                dismiss_popup(&popups, id, true);
            }
        });
        popup.on_show_next({
            let popups = popups.clone();
            move || {
                let slots = popups.borrow();
                let mut ordered: Vec<&PopupSlot> =
                    slots.iter().filter(|slot| slot.id != id).collect();
                ordered.sort_by_key(|slot| slot.id);
                if let Some(next) = ordered.first() {
                    let _ = next.window.show();
                    focus_window(next.window.window());
                }
            }
        });
        let popups = self.popups.clone();
        popup.window().on_close_requested(move || {
            dismiss_popup(&popups, id, false);
            slint::CloseRequestResponse::HideWindow
        });
        let session = self.clone();
        let target = notice.id.clone();
        popup.on_open_main(move || session.open_reminder(&target));

        // 窗口是带着正确位置、以隐藏状态建出来的（见 tray_popup_attributes）。
        // 这里直接显示：隐藏窗口的尺寸还没经过布局，先算位置会算到默认尺寸上，
        // 显示后又要挪一次，于是用户看到「跳一下」。
        if let Err(error) = popup.show() {
            self.log.log("ERROR", &format!("无法显示提醒弹窗：{error}"));
            return;
        }
        // 显示之后再对齐一次：此时尺寸是真的，个别窗口管理器改过的位置也一并纠回来。
        // 这一下几乎不可见——窗口已经在目标位置附近，只是把误差收干净。
        place_window(
            popup.window(),
            Placement {
                stack: index,
                logical_w,
                logical_h,
                on_top: true,
                prefer_cursor: true,
                screen_mode,
                remembered,
            },
        );
        self.remember_popup_screen(popup.window());
        pin_popup(popup.window());
        let weak = popup.as_weak();
        let mut timers = Vec::new();
        for delay in [80u64, 280] {
            let timer = slint::Timer::default();
            let weak = weak.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(delay),
                move || {
                    if let Some(popup) = weak.upgrade() {
                        place_window(
                            popup.window(),
                            Placement {
                                stack: index,
                                // 用真实高度，别写死旧设计稿的 540：
                                // 高度变了会让垂直居中的结果偏一截。
                                logical_w,
                                logical_h,
                                on_top: true,
                                prefer_cursor: true,
                                screen_mode,
                                remembered,
                            },
                        );
                        pin_popup(popup.window());
                    }
                },
            );
            timers.push(timer);
        }
        // 未确认再响：弹窗一直没被处理时，每隔 repeat_minutes 分钟再响一次并重新置顶。
        // 用户一旦「知道了」或选了稍后提醒，弹窗从 popups 里移除，这个定时器随槽位一起 drop。
        if repeat_minutes > 0 {
            let weak_popup = popup.as_weak();
            let weak_session = Rc::downgrade(self);
            let title = notice.title.clone();
            let sound_enabled = notice.sound_enabled;
            let sound_path = notice.sound_path.clone();
            let timer = slint::Timer::default();
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_secs(u64::from(repeat_minutes) * 60),
                move || {
                    let Some(popup) = weak_popup.upgrade() else {
                        return;
                    };
                    let Some(session) = weak_session.upgrade() else {
                        return;
                    };
                    session
                        .log
                        .log("INFO", &format!("提醒未确认，再次响铃：{title}"));
                    session.play_notice_sound(sound_enabled, &sound_path);
                    focus_window(popup.window());
                    pin_popup(popup.window());
                },
            );
            timers.push(timer);
        }
        // 推荐值定时重算：弹窗挂久了，旧的「现在几点」和推荐时刻都会失效。
        let weak_suggestion = popup.as_weak();
        let suggestion_timer = slint::Timer::default();
        suggestion_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(SUGGESTION_REFRESH_SECS),
            move || {
                if let Some(popup) = weak_suggestion.upgrade() {
                    apply_suggestion(&popup);
                }
            },
        );
        timers.push(suggestion_timer);
        // 系统通知兜底是「延迟保险」：弹窗先弹，超时仍未处理才补发一条系统通知，
        // 不再和弹窗同时出现。弹窗被确认、稍后或关掉时槽位从 popups 移除，
        // 定时器随槽位一起销毁，兜底自动取消。
        if let Some(delay) = crate::notify::fallback_delay(allow_fallback, false) {
            let timer = slint::Timer::default();
            let weak_session = Rc::downgrade(self);
            let fallback_notice = notice.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(delay),
                move || {
                    if let Some(session) = weak_session.upgrade() {
                        session.send_fallback_notification(&fallback_notice);
                    }
                },
            );
            timers.push(timer);
        }
        self.play_notice_sound(notice.sound_enabled, &notice.sound_path);
        self.popups.borrow_mut().push(PopupSlot {
            id,
            window: popup,
            _timers: timers,
        });
    }

    /// 同时到期的第 6 条起进收件箱弹窗：逐条签收，签一条少一条，签完自动收起。
    /// 收件箱不做稍后提醒——这些条目已被记为「已触发」，要重新安排时间去主窗口编辑。
    fn open_inbox_popup(self: &Rc<Self>, rest: Vec<Notice>, allow_fallback: bool) {
        if rest.is_empty() {
            return;
        }
        let rows: Vec<InboxRow> = rest
            .iter()
            .map(|notice| InboxRow {
                id: notice.id.clone().into(),
                title: notice.title.clone().into(),
                when_text: notice.when_text.clone().into(),
                tag_color: tag_color_of(&notice.tag),
                urgent: notice.urgent,
            })
            .collect();
        let model = Rc::new(VecModel::from(rows));
        let (logical_w, logical_h) = (POPUP_WIDTH, POPUP_HEIGHT_INBOX);
        let screen_mode = self.popup_screen.get();
        let remembered = self.popup_screen_anchor.get();
        let index = self.popups.borrow().len() as u32;
        let prepared = self.ui.upgrade().and_then(|ui| {
            compute_popup_placement(
                ui.window(),
                index,
                logical_w,
                logical_h,
                true,
                screen_mode,
                remembered,
            )
        });
        if let Some((x, y, _, _, _)) = prepared {
            PENDING_POPUP_POS.with(|slot| slot.set(Some((x, y))));
        }
        let popup = match PopupWindow::new() {
            Ok(popup) => popup,
            Err(error) => {
                PENDING_POPUP_POS.with(|slot| slot.set(None));
                self.log
                    .log("ERROR", &format!("无法创建收件箱弹窗：{error}"));
                return;
            }
        };
        let id = self.popup_seq.get();
        self.popup_seq.set(id + 1);
        let index = self.popups.borrow().len() as u32;
        let stack = i32::try_from(self.popups.borrow().len()).unwrap_or(0) + 1;
        popup.set_ui_font(ui_font().into());
        popup.set_window_title("同时到期".into());
        popup.set_kicker("同时到期".into());
        popup.set_when_text("这些提醒已记为已触发".into());
        popup.set_heading(format!("还有 {} 条提醒同时到期", rest.len()).into());
        popup.set_priority_kind("normal".into());
        popup.set_stack_count(stack);
        popup.set_inbox_rows(ModelRc::from(model.clone()));
        for slot in self.popups.borrow().iter() {
            slot.window.set_stack_count(stack);
        }

        // 标题栏的 × ：不签收直接收起（这些条目保持「已触发」状态，和普通弹窗一致）。
        // 收起时若还有没签的行，立刻把剩余名单补成一条系统通知，别让它们无声消失。
        let popups = self.popups.clone();
        let model_for_close = model.clone();
        let session_for_close = self.clone();
        let close_fallback = allow_fallback;
        popup.on_dismiss({
            let popups = popups.clone();
            move || {
                if close_fallback {
                    if let Some(summary) = inbox_summary_notice(&model_for_close) {
                        session_for_close.send_fallback_notification(&summary);
                    }
                }
                dismiss_popup(&popups, id, true);
            }
        });
        // 逐条签收：空 id 是没有落库的立即弹窗，只从列表移除不写确认状态。
        let session_for_ack = self.clone();
        let model_for_ack = model.clone();
        let popups_for_ack = popups.clone();
        popup.on_inbox_ack(move |row_id| {
            let row_id = row_id.to_string();
            if !row_id.is_empty() {
                session_for_ack.acknowledge(&row_id);
            }
            let position = (0..model_for_ack.row_count()).find(|index| {
                model_for_ack
                    .row_data(*index)
                    .is_some_and(|row| row.id == row_id)
            });
            if let Some(position) = position {
                model_for_ack.remove(position);
            }
            if model_for_ack.row_count() == 0 {
                dismiss_popup(&popups_for_ack, id, true);
            }
        });
        // 全部签收：Enter / Esc / 底栏主按钮都走这里。
        let session_for_all = self.clone();
        let model_for_all = model.clone();
        let popups_for_all = popups.clone();
        popup.on_inbox_ack_all(move || {
            for index in 0..model_for_all.row_count() {
                if let Some(row) = model_for_all.row_data(index) {
                    if !row.id.is_empty() {
                        session_for_all.acknowledge(&row.id);
                    }
                }
            }
            model_for_all.set_vec(Vec::new());
            dismiss_popup(&popups_for_all, id, true);
        });
        let session = self.clone();
        popup.on_open_main(move || session.open_reminder(""));
        popup.window().on_close_requested({
            let popups = popups.clone();
            let model_for_close = model.clone();
            let session_for_close = self.clone();
            move || {
                if close_fallback {
                    if let Some(summary) = inbox_summary_notice(&model_for_close) {
                        session_for_close.send_fallback_notification(&summary);
                    }
                }
                dismiss_popup(&popups, id, false);
                slint::CloseRequestResponse::HideWindow
            }
        });

        if let Err(error) = popup.show() {
            self.log
                .log("ERROR", &format!("无法显示收件箱弹窗：{error}"));
            return;
        }
        // 延迟兜底：收件箱挂着没签完时，超时把剩余名单发成一条系统通知。
        let mut timers = Vec::new();
        if let Some(delay) = crate::notify::fallback_delay(allow_fallback, false) {
            let timer = slint::Timer::default();
            let weak_session = Rc::downgrade(self);
            let model_for_timer = model.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(delay),
                move || {
                    if let Some(session) = weak_session.upgrade() {
                        if let Some(summary) = inbox_summary_notice(&model_for_timer) {
                            session.send_fallback_notification(&summary);
                        }
                    }
                },
            );
            timers.push(timer);
        }
        place_window(
            popup.window(),
            Placement {
                stack: index,
                logical_w,
                logical_h,
                on_top: true,
                prefer_cursor: true,
                screen_mode,
                remembered,
            },
        );
        self.remember_popup_screen(popup.window());
        pin_popup(popup.window());
        let weak = popup.as_weak();
        // 别在这里重新声明 timers：上面那个 Vec 装着延迟兜底定时器，同名遮蔽会让它
        // 在函数结束时被丢弃，而 slint::Timer 的 Drop 会注销回调——兜底会在武装的
        // 瞬间失效。重定位定时器必须追加进同一个 Vec，随槽位一起存活。
        for delay in [80u64, 280] {
            let timer = slint::Timer::default();
            let weak = weak.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(delay),
                move || {
                    if let Some(popup) = weak.upgrade() {
                        place_window(
                            popup.window(),
                            Placement {
                                stack: index,
                                logical_w,
                                logical_h,
                                on_top: true,
                                prefer_cursor: true,
                                screen_mode,
                                remembered,
                            },
                        );
                        pin_popup(popup.window());
                    }
                },
            );
            timers.push(timer);
        }
        self.log
            .log("INFO", &format!("同时到期 {} 条进入收件箱弹窗", rest.len()));
        self.popups.borrow_mut().push(PopupSlot {
            id,
            window: popup,
            _timers: timers,
        });
    }

    /// 播一次铃声，并在「连续多次都没响」时提示一次。
    ///
    /// 音频设备改成按需探测之后，插耳机、切默认声卡、从休眠恢复都能自己恢复，
    /// 但极短的空窗期仍可能漏掉一次。这里不假装成功：连续失败到阈值就在状态栏说清楚，
    /// 让用户知道「提醒本身触发了，只是没响」，而不是以为提醒没来。
    fn play_notice_sound(&self, enabled: bool, path: &str) {
        if let Err(error) = self.player.play_reminder(enabled, path) {
            // 排队失败不算设备失败；真正的播放结果由音频线程回报。
            self.log.log("WARN", &format!("铃声未播放：{error}"));
        }
        // 音频线程的重试要跑好几分钟，所以这里只做一次即时检查，
        // 剩下的交给每秒一次的 poll_audio_health 去盯。
        self.poll_audio_health();
    }

    /// 每秒看一次音频线程的回报：一次播放彻底失败（重试三轮都没响）就提示一次。
    /// 用户需要知道「提醒触发了，但没响」，而不是以为提醒根本没来。
    fn poll_audio_health(&self) {
        let failures = self.player.consecutive_failures();
        if failures < AUDIO_FAIL_WARN_THRESHOLD || self.audio_warned.get() {
            return;
        }
        self.audio_warned.set(true);
        self.log.log(
            "WARN",
            &format!("铃声连续 {failures} 次没响，可能是音频设备不可用"),
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_status_text(
                format!("提醒已触发，但铃声 {failures} 次没响，请检查音频设备").into(),
            );
        }
        self.toast("铃声没响：音频设备不可用，提醒本身已触发");
    }

    fn hide_main(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let _ = ui.hide();
        }
        self.update_tip();
    }

    /// 点关闭按钮（或收到窗口关闭请求）：按设置隐藏到托盘或完全退出。
    fn handle_window_close(&self) {
        if self.close_to_tray.get() {
            self.log.log("INFO", "主窗口关闭，转入后台");
            self.hide_main();
        } else {
            self.log.log("INFO", "主窗口关闭，按设置退出程序");
            let _ = slint::quit_event_loop();
        }
    }

    /// 设置关闭按钮行为（true = 隐藏到托盘，false = 退出）并持久化。
    fn set_close_to_tray(&self, on: bool) {
        let path = settings_path(&self.data_dir);
        let mut settings = load_settings(&path);
        settings.close_to_tray = on;
        if let Err(error) = save_settings(&path, &settings) {
            self.log
                .log("ERROR", &format!("关闭行为设置保存失败：{error}"));
            self.toast("关闭行为设置未能保存");
            return;
        }
        self.close_to_tray.set(on);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_close_to_tray_on(on);
        }
        self.log.log(
            "INFO",
            &format!(
                "关闭按钮行为：{}",
                if on {
                    "隐藏到托盘"
                } else {
                    "退出程序"
                }
            ),
        );
        self.toast(if on {
            "关闭窗口时将隐藏到托盘"
        } else {
            "关闭窗口时将退出程序"
        });
    }

    /// 托盘左键：窗口可见则隐藏，否则显示并置前。
    fn toggle_main(&self) {
        let visible = self.ui.upgrade().is_some_and(|ui| ui.window().is_visible());
        if visible {
            self.hide_main();
        } else {
            self.show_main();
        }
    }

    /// 显示并置前主窗口；已显示时只置前。
    fn show_main(&self) {
        self.reveal_main();
        self.close_tray_menu();
    }

    fn reveal_main(&self) {
        if let Some(ui) = self.ui.upgrade() {
            // 最小化时 `show()` 不会把它恢复出来，先取消最小化再聚焦。
            let _ = with_winit(ui.window(), |winit_window| {
                if winit_window.is_minimized() == Some(true) {
                    winit_window.set_minimized(false);
                }
            });
            let _ = ui.show();
            focus_window(ui.window());
            // 窗口被唤出（托盘、快捷键、别处点开）时把键盘焦点交回列表，
            // 否则唤出之后第一下按键仍然没有着落。
            ui.invoke_take_key_focus();
            self.refresh_list();
        }
    }

    /// 弹窗里的「打开主窗口」：显示主窗口并定位到这条提醒。
    fn open_reminder(&self, id: &str) {
        self.reveal_main();
        if !id.is_empty() {
            self.request_nav(Nav::Select(id.to_string()));
        }
    }

    fn new_reminder_from_tray(&self) {
        self.reveal_main();
        self.request_nav(Nav::New);
    }

    fn backup_from_tray(&self) {
        self.reveal_main();
        self.backup();
    }

    /// 托盘「退出」与顶栏一致：有待触发提醒时先二次确认。
    fn quit_from_tray(&self) {
        let pending = lock_store(&self.store)
            .reminders
            .iter()
            .any(|item| bucket(item) == "pending");
        if !pending {
            self.quit();
            return;
        }
        self.reveal_main();
        self.open_dialog(
            "退出桌面提醒？",
            "还有待触发的提醒，退出后将不会再按时提醒。",
        );
        if let Some(ui) = self.ui.upgrade() {
            ui.set_dialog("quit".into());
        }
    }

    fn quit(&self) {
        self.log.log("INFO", "用户退出");
        let _ = slint::quit_event_loop();
    }

    /// 托盘提示：有稍后提醒时显示下次再提醒的时间，否则显示后台运行状态。
    fn update_tip(&self) {
        let has_snooze = self.snooze_pending();
        if let Some(tray) = self.tray.borrow().as_ref() {
            tray.set_tip(self.tip_text().into());
        }
        if let Some(tx) = self.tray_icon.borrow().as_ref() {
            let _ = tx.send(xembed_tray::TrayIconMsg::Badge(has_snooze));
            let _ = tx.send(xembed_tray::TrayIconMsg::Tooltip(self.tip_text()));
        }
    }

    /// 托盘一直没注册上时定期重试：waybar、GNOME 的 AppIndicator 扩展都是登录之后
    /// 才把 `org.kde.StatusNotifierWatcher` 挂上会话总线的，晚一步注册也该补上图标。
    /// 定时器回调本来就在事件循环线程上，可以直接建托盘实例。
    fn poll_tray(self: &Rc<Self>) {
        if self.tray_kind.get() != TrayKind::None || self.tray.borrow().is_some() {
            return;
        }
        if self.tray_retries.get() >= TRAY_RETRY_MAX {
            return;
        }
        self.try_sni_tray();
    }

    /// 试注册一次系统托盘。Linux 走 StatusNotifier（ksni），注册是延后的，建完要
    /// 回查会话总线才知道成没成；Windows / macOS 是同步的原生注册，创建成功即图标
    /// 已挂上。创建直接失败时计入重试次数，交给 poll_tray 按节奏再试。
    fn try_sni_tray(self: &Rc<Self>) {
        if self.tray_kind.get() != TrayKind::None || self.tray.borrow().is_some() {
            return;
        }
        match AppTray::new() {
            Ok(tray) => {
                let _ = tray.show();
                bind_tray(&tray, self);
                *self.tray.borrow_mut() = Some(tray);
                self.confirm_tray_registration();
            }
            Err(error) => {
                self.tray_retries.set(self.tray_retries.get() + 1);
                self.log.log("WARN", &format!("系统托盘创建失败：{error}"));
                self.refresh_tray_status();
            }
        }
    }

    /// 托盘起来了、而这次是后台启动（曾因为没有托盘临时显示过窗口）：
    /// 把主窗口藏回托盘，回到用户期望的「登录后只在托盘里待着」。
    fn settle_hidden_after_tray(&self) {
        if !self.hidden_pending_tray.get() {
            return;
        }
        self.hidden_pending_tray.set(false);
        if let Some(ui) = self.ui.upgrade() {
            let _ = ui.hide();
        }
        self.log.log("INFO", "托盘已就绪，主窗口收回到后台");
    }

    /// Linux：ksni 的注册是延后的，要等事件循环转起来才发生，所以建完先放着，
    /// 稍后再回查会话总线确认图标有没有真的挂上去。
    #[cfg(target_os = "linux")]
    fn confirm_tray_registration(self: &Rc<Self>) {
        let session = self.clone();
        slint::Timer::single_shot(Duration::from_millis(800), move || {
            session.confirm_sni_tray();
        });
    }

    /// Windows / macOS：原生后端创建时同步完成注册（Windows 的 NIM_ADD 失败会
    /// 直接让 AppTray::new() 返回 Err），能走到这里就说明图标已经挂上了。
    /// 绝不能套用 Linux 那套 D-Bus 回查——那两个系统没有会话总线，回查永远
    /// 失败，会把刚注册的图标又删掉。
    #[cfg(not(target_os = "linux"))]
    fn confirm_tray_registration(self: &Rc<Self>) {
        self.tray_kind.set(TrayKind::Native);
        self.log.log("INFO", "已注册系统托盘图标");
        self.update_tip();
        self.refresh_tray_status();
        self.settle_hidden_after_tray();
    }

    /// 回查总线：本进程的 StatusNotifierItem 名字还活着，说明宿主收下了图标；
    /// 名字没了说明这一轮注册失败（多半是会话里没有托盘宿主），丢掉实例等下一轮。
    /// 仅 Linux：Windows / macOS 没有会话总线，这套判断不成立（见 confirm_tray_registration）。
    #[cfg(target_os = "linux")]
    fn confirm_sni_tray(self: &Rc<Self>) {
        if self.tray_kind.get() != TrayKind::None {
            return;
        }
        if crate::sni::registered() {
            self.tray_kind.set(TrayKind::StatusNotifier);
            self.log.log("INFO", "已注册 StatusNotifier 托盘图标");
            self.settle_hidden_after_tray();
            self.update_tip();
        } else {
            *self.tray.borrow_mut() = None;
            self.tray_retries.set(self.tray_retries.get() + 1);
            let retries = self.tray_retries.get();
            if retries == 1 {
                self.log.log(
                    "WARN",
                    "StatusNotifier 托盘注册失败：会话里没有托盘宿主，先每 20 秒重试",
                );
            } else if retries >= TRAY_RETRY_MAX {
                // 试了十分钟都没挂上，这个会话大概真的没有托盘宿主，不再轮询。
                self.log
                    .log("WARN", "会话内始终没有托盘宿主，托盘图标不可用");
            }
        }
        self.refresh_tray_status();
    }

    /// 设置面板里那行托盘现状：说清走的哪条路；没有托盘时告诉用户怎么唤回主窗口。
    fn refresh_tray_status(&self) {
        let kind = self.session_kind.get().label();
        let text = match self.tray_kind.get() {
            TrayKind::XEmbed => format!("当前会话：{kind} · 托盘图标已嵌入系统托盘"),
            TrayKind::StatusNotifier => {
                format!("当前会话：{kind} · 已注册 StatusNotifier 托盘图标")
            }
            TrayKind::Native => format!("当前会话：{kind} · 已注册系统托盘图标"),
            TrayKind::None => {
                // 没有托盘时窗口藏起来就没人能叫回来了，好在单实例唤回仍然有效。
                let tail = "关闭窗口后再次运行本程序即可唤回主窗口";
                if self.tray_retries.get() < TRAY_RETRY_MAX {
                    format!("当前会话：{kind} · 还没找到托盘宿主，后台每 20 秒重试一次；{tail}")
                } else {
                    format!("当前会话：{kind} · 会话内没有托盘宿主，托盘图标不可用；{tail}")
                }
            }
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_tray_status(text.into());
        }
    }

    fn snooze_pending(&self) -> bool {
        let now = Local::now().timestamp_millis();
        let store = lock_store(&self.store);
        store
            .reminders
            .iter()
            .filter(|item| !item.is_deleted())
            .any(|item| item.snooze_until_ms.map(|ms| ms > now).unwrap_or(false))
    }

    fn tip_text(&self) -> String {
        let now = Local::now().timestamp_millis();
        let store = lock_store(&self.store);
        let next_snooze = store
            .reminders
            .iter()
            .filter(|item| !item.is_deleted())
            .filter_map(|item| item.snooze_until_ms)
            .filter(|ms| *ms > now)
            .min();
        match next_snooze {
            Some(ms) => format!(
                "稍后提醒将于 {} 再次提醒",
                millis_to_local(ms).format("%H:%M")
            ),
            None => "桌面提醒 · 后台运行中".to_string(),
        }
    }

    /// 托盘菜单的两行状态：待触发数量，以及下一条提醒。
    fn tray_status(&self) -> (String, String) {
        let now = Local::now();
        let store = lock_store(&self.store);
        let pending = store
            .reminders
            .iter()
            .filter(|item| !item.is_deleted())
            .filter(|item| bucket(item) == "pending")
            .count();
        let status = if pending == 0 {
            "后台运行中 · 暂无待触发".to_string()
        } else {
            format!("后台运行中 · {pending} 条待触发")
        };
        let next: Option<(String, DateTime<Local>)> = store
            .reminders
            .iter()
            .filter(|item| !item.is_deleted())
            .filter(|item| bucket(item) == "pending")
            .filter_map(|item| {
                reminder_core::next_wake(std::slice::from_ref(item), now)
                    .map(|time| (item.title.clone(), time))
            })
            .min_by_key(|(_, time)| *time);
        let next_text = match next {
            Some((title, time)) => format!("下次：{title} · {}", time.format("%H:%M")),
            None => "下次：暂无提醒".to_string(),
        };
        (status, next_text)
    }

    /// 设置入口：托盘菜单里的「设置…」。先叫回主窗口再展开设置浮层。
    fn open_settings(&self) {
        self.reveal_main();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_settings_open(true);
        }
    }

    /// 普通提醒改原记录；立即弹窗背后没有记录，另存一条到点再响的延迟提醒。
    fn deliver_snooze(&self, id: &str, instant: bool, title: &str, body: &str, minutes: u32) {
        if instant {
            self.schedule_instant_followup(title, body, minutes);
        } else {
            self.apply_snooze(id, minutes);
        }
    }

    /// 稍后提醒：改写触发时间并落盘，成功后刷新列表并提示。
    fn apply_snooze(&self, reminder_id: &str, minutes: u32) {
        let mut store = lock_store(&self.store);
        let outcome = store
            .reminders
            .iter_mut()
            .find(|item| item.id == reminder_id)
            .map(|reminder| arm_snooze(reminder, minutes, Local::now()));
        match outcome {
            Some(Ok(())) => {
                let title = store
                    .reminders
                    .iter()
                    .find(|item| item.id == reminder_id)
                    .map(|item| item.title.clone())
                    .unwrap_or_default();
                store.record_event(
                    HistoryKind::Snoozed,
                    reminder_id,
                    &title,
                    format!("稍后 {minutes} 分钟后再次提醒"),
                    Local::now().timestamp_millis(),
                );
                if let Err(error) = store.save() {
                    self.log.log("ERROR", &format!("稍后提醒保存失败：{error}"));
                }
                drop(store);
                runtime::poke(&self.wake);
                self.log.log(
                    "INFO",
                    &format!("稍后提醒 id={reminder_id} minutes={minutes}"),
                );
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_status_text(format!("将在 {minutes} 分钟后再次提醒").into());
                }
                self.refresh_list();
            }
            Some(Err(error)) => self.log.log("WARN", &error),
            None => self.log.log("WARN", "稍后提醒时找不到这条提醒"),
        }
    }

    /// 立即弹窗的「稍后」：写成一条新的延迟提醒，交给正在跑的调度去响。
    fn schedule_instant_followup(&self, title: &str, body: &str, minutes: u32) {
        let minutes = minutes.max(1);
        let mut draft = Draft::blank();
        draft.title = title.to_string();
        draft.body = body.to_string();
        draft.kind = Kind::Delay;
        draft.minutes = minutes.to_string();
        let mut store = lock_store(&self.store);
        let cap = self.reminder_cap.get() as usize;
        if store.active_count() >= cap {
            drop(store);
            self.toast("提醒数量已达上限，这次稍后没有排上");
            return;
        }
        let now = Local::now();
        let count = store.reminders.len();
        match build_reminder_mapped(&draft, None, now, count, cap) {
            Ok(reminder) => {
                let title = reminder.title.clone();
                if let Err(error) = store.upsert(reminder) {
                    drop(store);
                    self.log
                        .log("ERROR", &format!("立即弹窗稍后保存失败：{error}"));
                    self.toast("稍后提醒没有排上");
                    return;
                }
                store.record_event(
                    HistoryKind::Created,
                    "",
                    &title,
                    format!("立即弹窗 · 稍后 {minutes} 分钟"),
                    now.timestamp_millis(),
                );
                drop(store);
                runtime::poke(&self.wake);
                self.refresh_list();
                self.log
                    .log("INFO", &format!("立即弹窗稍后提醒 minutes={minutes}"));
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_status_text(format!("将在 {minutes} 分钟后再次提醒").into());
                }
            }
            Err(report) => {
                drop(store);
                let message = report
                    .errors
                    .into_iter()
                    .map(|error| error.message)
                    .collect::<Vec<_>>()
                    .join("；");
                self.log
                    .log("WARN", &format!("立即弹窗稍后被拒：{message}"));
                self.toast(&message);
            }
        }
    }

    /// 最小化按钮：有托盘图标时最小化到托盘——窗口隐藏、图标保留，左键或菜单
    /// 「打开主窗口」都能唤回。托盘不可用（没注册上）时退回任务栏最小化，
    /// 保证窗口始终有地方叫回来，不会藏进一个没人能唤回的状态。
    fn minimize_main(&self) {
        if self.tray_kind.get() != TrayKind::None {
            self.log.log("INFO", "主窗口最小化到托盘");
            self.hide_main();
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            let _ = with_winit(ui.window(), |winit_window| {
                winit_window.set_minimized(true);
            });
        }
    }

    fn maximize_main(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let _ = with_winit(ui.window(), |winit_window| {
                let maximized = winit_window.is_maximized();
                winit_window.set_maximized(!maximized);
            });
        }
    }

    /// 侧栏快速添加：点选时间即创建，标题留空时给个默认名。
    fn quick_create(&self, title: String, preset: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Local::now();
        let title = {
            let trimmed = title.trim();
            if trimmed.is_empty() {
                "快速提醒".to_string()
            } else {
                trimmed.to_string()
            }
        };
        // 「今晚 20:00」这类档位在 20 点之后点会算成 1 分钟后，等于立刻响；
        // 改成取下一个同钟点，过了今天就顺延到明天。
        let minutes = match preset {
            2000 => minutes_until_next(now, 20, 0),
            900 => minutes_until_next(now, 9, 0),
            other => i64::from(other),
        }
        .max(1);
        let mut draft = Draft::blank();
        draft.title = title.clone();
        draft.kind = Kind::Delay;
        draft.minutes = minutes.to_string();
        let mut store = lock_store(&self.store);
        if let Some(reason) = store.persist_block_reason().map(str::to_string) {
            drop(store);
            self.toast(&reason);
            return;
        }
        // 快速创建同样只数正常列表。
        let count = store.active_count();
        let cap = self.reminder_cap.get() as usize;
        let reminder = match build_reminder_mapped(&draft, None, now, count, cap) {
            Ok(reminder) => reminder,
            Err(report) => {
                drop(store);
                show_report(&ui, &report);
                self.toast("快速创建没有成功，请检查表单");
                return;
            }
        };
        if let Err(error) = store.upsert(reminder.clone()) {
            drop(store);
            self.toast(&error);
            return;
        }
        store.record_event(
            HistoryKind::Created,
            &reminder.id,
            &reminder.title,
            "快速创建",
            now.timestamp_millis(),
        );
        drop(store);
        runtime::poke(&self.wake);
        self.refresh_list();
        self.log.log(
            "INFO",
            &format!("快速创建 id={} minutes={minutes}", reminder.id),
        );
    }

    /// 指定时间页的时间快捷档：0=20:00，1=21:00，2=09:00，3=下周一 09:00。
    /// 今天的这个点已经过去时顺延到明天，标签交给 `at_chips()` 同步生成，
    /// 于是「今晚 20:00」在 21 点打开时会自动变成「明晚 20:00」，不会再给出过期时间。
    fn at_preset(&self, index: i32) {
        let now = Local::now();
        let (date, time) = match index {
            0 => (next_clock_date(now, 20, 0), "20:00".to_string()),
            1 => (next_clock_date(now, 21, 0), "21:00".to_string()),
            2 => (next_clock_date(now, 9, 0), "09:00".to_string()),
            _ => (next_monday_date(now), "09:00".to_string()),
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_kind("at".into());
            ui.set_form_date(date.into());
            ui.set_form_time(time.into());
        }
        self.reveal_errors.set(true);
        self.refresh_validation();
    }

    /// 日期快捷档：0 今天 / 1 明天 / 2 后天。
    fn date_quick(&self, index: i32) {
        let now = Local::now();
        let offset = index.clamp(0, 2);
        self.set_date_value(now.date_naive() + chrono::Duration::days(i64::from(offset)));
    }

    /// 左右箭头按天微调；日期还没填时从今天起算，且不让它退到今天之前——
    /// 过去的时间保存时一定报错，不如在这里就挡住。
    fn date_shift(&self, delta: i32) {
        if delta == 0 {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Local::now();
        let base = parse_form_date(ui.get_form_date().as_str()).unwrap_or_else(|| now.date_naive());
        let mut next = base + chrono::Duration::days(i64::from(delta));
        let today = now.date_naive();
        if next < today {
            next = today;
        }
        self.set_date_value(next);
    }

    fn set_date_value(&self, day: chrono::NaiveDate) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Local::now();
        ui.set_kind("at".into());
        ui.set_form_date(day.format("%Y-%m-%d").to_string().into());
        // 只点了日期还没填时间时补一个默认值：今天用推荐钟点，其它日子用早上 9 点。
        if ui.get_form_time().trim().is_empty() {
            let suggested = if day == now.date_naive() {
                let minutes = i64::from(reminder_core::suggest_next_point(now).minutes);
                (now + chrono::Duration::minutes(minutes))
                    .format("%H:%M")
                    .to_string()
            } else {
                "09:00".to_string()
            };
            ui.set_form_time(suggested.into());
        }
        self.reveal_errors.set(true);
        self.refresh_validation();
    }

    /// 「指定时间」页那几排快捷档的文案与状态，跟着系统时间刷新。
    fn refresh_at_fields(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Local::now();
        ui.set_date_chips(ModelRc::new(VecModel::from(
            date_chips(now)
                .into_iter()
                .map(|item| item.into())
                .collect::<Vec<slint::SharedString>>(),
        )));
        ui.set_at_chips(ModelRc::new(VecModel::from(
            at_chips(now)
                .into_iter()
                .map(|item| item.into())
                .collect::<Vec<slint::SharedString>>(),
        )));
        let text = ui.get_form_date().to_string();
        let (index, hint, warn) = date_status(&text, now);
        ui.set_date_quick_index(index);
        ui.set_date_hint(hint.into());
        ui.set_date_warn(warn);
    }

    /// 「每次提醒的时间」改了以后重算 Cron 前两段，日/月/周保持原样。
    fn cron_time_changed(&self, text: String) {
        let trimmed = text.trim().to_string();
        let parsed = trimmed.split_once(':').and_then(|(hour, minute)| {
            let hour: u32 = hour.trim().parse().ok()?;
            let minute: u32 = minute.trim().parse().ok()?;
            if hour > 23 || minute > 59 {
                return None;
            }
            Some((hour, minute))
        });
        let Some((hour, minute)) = parsed else {
            self.toast("时间要用 HH:MM 的格式，例如 09:00");
            return;
        };
        let current = self.read_draft().cron.trim().to_string();
        let mut parts: Vec<String> = if current.is_empty() {
            vec!["0".into(), "9".into(), "*".into(), "*".into(), "*".into()]
        } else {
            current.split_whitespace().map(str::to_string).collect()
        };
        while parts.len() < 5 {
            parts.push("*".into());
        }
        parts[0] = minute.to_string();
        parts[1] = hour.to_string();
        let expression = parts.join(" ");
        if let Some(ui) = self.ui.upgrade() {
            ui.set_kind("cron".into());
            ui.set_form_cron(expression.clone().into());
            ui.set_form_time(format!("{hour:02}:{minute:02}").into());
        }
        self.reveal_errors.set(true);
        self.refresh_validation();
        self.log
            .log("INFO", &format!("Cron 时间调整为 {expression}"));
    }

    /// 「预览弹窗」：用当前草稿拼一条提醒，直接弹一次看效果。
    fn preview_popup(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let draft = self.read_draft();
        let now = Local::now();
        let reminder =
            match build_reminder_mapped(&draft, None, now, 0, self.reminder_cap.get() as usize) {
                Ok(reminder) => reminder,
                Err(_) => {
                    self.toast("表单还有错误，先修正后再预览");
                    return;
                }
            };
        let texts = reminder_core::list_texts(&reminder, now);
        let when = match reminder.schedule {
            reminder_core::Schedule::Delay { .. } | reminder_core::Schedule::At { .. } => {
                reminder_core::next_wake(std::slice::from_ref(&reminder), now)
                    .map(|time| reminder_core::format_point(time, now, true))
                    .unwrap_or_else(|| texts.when_text.clone())
            }
            reminder_core::Schedule::Cron { .. } => texts.when_text.clone(),
            reminder_core::Schedule::Someday { .. } => texts.when_text.clone(),
        };
        self.open_popup(
            Notice {
                id: reminder.id.clone(),
                title: reminder.title.clone(),
                body: if reminder.body.trim().is_empty() {
                    "（没有正文）".to_string()
                } else {
                    reminder.body.clone()
                },
                when_text: when,
                note: "这是预览，不会改动已保存的提醒。".to_string(),
                kind_label: texts.badge.clone(),
                snooze: false,
                snooze_count: 0,
                sound_enabled: false,
                sound_path: String::new(),
                late: false,
                missed: 0,
                tag: reminder.tag_text().to_string(),
                priority_label: reminder.priority.label().to_string(),
                priority_kind: texts.priority_kind.clone(),
                urgent: reminder.priority.breaks_dnd(),
                snooze_left: reminder.snooze_remaining(),
                action: reminder.action.clone(),
                // 预览只展示效果，绝不自动执行；按钮仍可手动点一下看结果。
                action_auto: reminder.action_auto,
                action_auto_result: None,
                instant: false,
            },
            // 预览弹窗不是真提醒：绝不安排系统通知兜底。
            false,
        );
        ui.set_status_text("预览弹窗".into());
    }

    fn open_tray_menu(self: &Rc<Self>, anchor: xembed_tray::TrayMenuAnchor) {
        self.close_tray_menu();
        TRAY_POPUP.with(|flag| flag.set(true));
        let menu = match TrayMenu::new() {
            Ok(menu) => menu,
            Err(error) => {
                clear_stray_popup_flag("创建失败");
                self.log.log("ERROR", &format!("无法打开托盘菜单：{error}"));
                self.show_main();
                return;
            }
        };
        // 正常路径下 hook 已经消费了标记；这里再确认一次，杜绝残留。
        clear_stray_popup_flag("创建成功");
        menu.set_ui_font(ui_font().into());
        let (status, next) = self.tray_status();
        menu.set_status_text(status.into());
        menu.set_next_text(next.into());
        let session = self.clone();
        menu.on_show_main({
            let session = session.clone();
            move || session.reveal_main()
        });
        menu.on_new_reminder({
            let session = session.clone();
            move || session.new_reminder_from_tray()
        });
        menu.on_backup({
            let session = session.clone();
            move || session.backup_from_tray()
        });
        menu.on_open_settings({
            let session = session.clone();
            move || session.open_settings()
        });
        menu.on_quit_app({
            let session = session.clone();
            move || session.quit_from_tray()
        });
        let weak = menu.as_weak();
        menu.on_dismiss(move || {
            if let Some(menu) = weak.upgrade() {
                let _ = menu.hide();
            }
        });
        // Root coordinates and the tray anchor are physical pixels. Ask winit for
        // the scale factor of the actual anchor monitor; the main window may be on
        // a different display with a different DPI. RandR's physical-DPI estimate
        // remains a fallback if winit cannot match the monitor.
        let fallback_scale = anchor.monitor_scale_milli.max(1000) as f64 / 1000.0;
        let scale = self
            .ui
            .upgrade()
            .and_then(|ui| {
                with_winit(ui.window(), |window| {
                    let icon_x = anchor.icon_x.saturating_add(anchor.icon_w / 2);
                    let icon_y = anchor.icon_y.saturating_add(anchor.icon_h / 2);
                    window.available_monitors().find_map(|monitor| {
                        let origin = monitor.position();
                        let size = monitor.size();
                        let right = i64::from(origin.x) + i64::from(size.width);
                        let bottom = i64::from(origin.y) + i64::from(size.height);
                        (i64::from(icon_x) >= i64::from(origin.x)
                            && i64::from(icon_x) < right
                            && i64::from(icon_y) >= i64::from(origin.y)
                            && i64::from(icon_y) < bottom)
                            .then(|| monitor.scale_factor())
                    })
                })
            })
            .flatten()
            .unwrap_or(fallback_scale)
            .max(1.0) as f32;
        let menu_w = (xembed_tray::MENU_W as f32 * scale).round() as i32;
        let menu_h = (xembed_tray::MENU_H as f32 * scale).round() as i32;
        // 高度按内容自适应：先给一个估算值供下面算落点，显示之后再回读真实高度，
        // 免得外部点击判定用的矩形比可见菜单大一圈。
        menu.window()
            .set_size(slint::PhysicalSize::new(menu_w as u32, menu_h as u32));
        let (x, y) = xembed_tray::tray_menu_origin(&anchor, menu_w, menu_h);
        let position = slint::PhysicalPosition::new(x, y);
        menu.window().set_position(position);
        if menu.show().is_err() {
            return;
        }
        // 菜单高度是自适应的，上面用的 menu_h 只是估算。等第一帧布局完成再回读真实尺寸：
        // 位置要按真实高度重算（底边贴边时尤其明显），外部点击判定也要用真实矩形，
        // 否则点菜单下方那一截空白不会关菜单。
        let placed = menu.as_weak();
        let session = self.clone();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            let Some(menu) = placed.upgrade() else {
                return;
            };
            let actual = menu.window().size();
            let actual_w = (actual.width as i32).max(1);
            let actual_h = (actual.height as i32).max(1);
            // 用真实高度重算落点：贴到屏幕底边时菜单会向上翻。
            let (x, y) = xembed_tray::tray_menu_origin(&anchor, actual_w, actual_h);
            menu.window()
                .set_position(slint::PhysicalPosition::new(x, y));
            // 抓指针要按真实矩形来，跟上面的重算保持同一组坐标。
            *session.menu_watch.borrow_mut() =
                crate::menu_watch::watch(crate::menu_watch::MenuRect {
                    x,
                    y,
                    width: actual_w,
                    height: actual_h,
                });
        });
        *self.menu.borrow_mut() = Some(menu);
    }

    fn close_tray_menu(&self) {
        // 先停掉点击监听，避免菜单关掉后监听线程还在运行。
        if let Some(watch) = self.menu_watch.borrow_mut().take() {
            watch.stop();
        }
        if let Some(menu) = self.menu.borrow_mut().take() {
            let _ = menu.hide();
        }
    }

    /// 轮询菜单外点击；XI2 不可用或运行期故障时退回焦点软路径。
    fn poll_tray_menu_outside(&self) {
        if self.menu.borrow().is_none() {
            return;
        }
        let status = self
            .menu_watch
            .borrow()
            .as_ref()
            .map(crate::menu_watch::OutsideClickWatch::poll)
            .unwrap_or(crate::menu_watch::WatchStatus::Unavailable);
        match status {
            crate::menu_watch::WatchStatus::OutsideClick => {
                self.close_tray_menu();
                return;
            }
            crate::menu_watch::WatchStatus::Unavailable => {
                if let Some(watch) = self.menu_watch.borrow_mut().take() {
                    watch.stop();
                }
            }
            crate::menu_watch::WatchStatus::Pending => {}
        }
        if self.menu_watch.borrow().is_none() && !main_window_focused(self) {
            self.close_tray_menu();
        }
    }

    fn poll_show_request(&self) {
        let flag = self.data_dir.join("show.request");
        if flag.exists() {
            let _ = fs::remove_file(&flag);
            self.show_main();
            self.log.log("INFO", "收到再次打开主窗口的请求");
        }
    }

    /// 收取命令行子进程写下的「添加提醒」请求，并入库并刷新列表。
    fn poll_add_requests(&self) {
        let path = self.data_dir.join(reminder_core::cli::ADD_REQUEST_FILE);
        let reminders = reminder_core::cli::take_add_requests(&path);
        if reminders.is_empty() {
            return;
        }
        let mut added = 0usize;
        {
            let mut store = lock_store(&self.store);
            let cap = self.reminder_cap.get() as usize;
            let now_ms = Local::now().timestamp_millis();
            for reminder in reminders {
                if store.active_count() >= cap {
                    self.log.log("WARN", "命令行添加被拒：提醒数量已达上限");
                    self.toast("提醒数量已达上限，命令行添加失败");
                    break;
                }
                let id = reminder.id.clone();
                let title = reminder.title.clone();
                match store.upsert(reminder) {
                    Ok(()) => {
                        store.record_event(HistoryKind::Created, &id, &title, "命令行添加", now_ms);
                        added += 1;
                    }
                    Err(error) => self
                        .log
                        .log("WARN", &format!("命令行提醒保存失败：{error}")),
                }
            }
        }
        if added > 0 {
            runtime::poke(&self.wake);
            self.refresh_list();
            self.toast(&format!("已从命令行添加 {added} 条提醒"));
        }
    }

    /// 收取 `--popup` 写下的立即弹窗请求，用和到期提醒同一套窗口显示。
    fn poll_popup_requests(self: &Rc<Self>) {
        let path = self
            .data_dir
            .join(reminder_core::instant::POPUP_REQUEST_FILE);
        let requests = reminder_core::instant::take_popup_requests(&path);
        for request in requests {
            self.open_instant(&request.title, &request.body);
        }
    }

    /// 命令行或外部工具要求马上弹一次。不写入提醒列表，关掉就结束。
    fn open_instant(self: &Rc<Self>, title: &str, body: &str) {
        let notice = instant_notice(title, body, false, 0);
        self.log.log("INFO", &format!("立即弹窗：{title}"));
        self.open_popup(notice, true);
    }

    fn tick_clock(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Local::now();
        ui.set_clock_text(now.format("%H:%M").to_string().into());
        ui.set_date_text(design_date_text(now).into());
        let offset = now.offset().fix().local_minus_utc();
        let sign = if offset >= 0 { '+' } else { '-' };
        let offset = offset.abs();
        ui.set_zone_text(
            format!("UTC{sign}{:02}:{:02}", offset / 3600, (offset % 3600) / 60).into(),
        );
        // 跨过零点后「今天 / 明天 / 后天」要跟着换，正停在指定时间页时才刷。
        if ui.get_kind().as_str() == "at" {
            self.refresh_at_fields();
        }
        // 快速添加里两个「到点」档也要跟着翻：过了 20:00 就得写「明晚」。
        let (evening, morning) = quick_clock_labels(now);
        ui.set_quick_evening(evening.into());
        ui.set_quick_morning(morning.into());
    }

    fn toast(&self, message: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_status_text(message.into());
        }
        self.log.log("INFO", message);
    }
}

/// 主窗口当前是不是活动窗口。托盘菜单拿不到指针抓取时，用它近似判断「点到了别处」。
fn main_window_focused(session: &Session) -> bool {
    session
        .ui
        .upgrade()
        .and_then(|ui| with_winit(ui.window(), |window| window.has_focus()))
        .unwrap_or(false)
}

/// 收件箱当前剩余行拼成的一条汇总通知。全部签完返回 None（没什么要兜底的）。
fn inbox_summary_notice(model: &VecModel<InboxRow>) -> Option<Notice> {
    let mut titles = Vec::new();
    for index in 0..model.row_count() {
        if let Some(row) = model.row_data(index) {
            titles.push(format!("· {}", row.title));
        }
    }
    if titles.is_empty() {
        return None;
    }
    Some(Notice {
        id: String::new(),
        title: format!("还有 {} 条提醒同时到期", titles.len()),
        body: titles.join("\n"),
        when_text: "这些提醒已记为已触发，可在主窗口里处理".into(),
        note: String::new(),
        sound_enabled: false,
        sound_path: String::new(),
        snooze: false,
        snooze_count: 0,
        kind_label: "同时到期".into(),
        late: false,
        missed: 0,
        tag: String::new(),
        priority_label: String::new(),
        priority_kind: "normal".into(),
        urgent: false,
        snooze_left: None,
        action: None,
        action_auto: false,
        action_auto_result: None,
        instant: false,
    })
}

/// 从回收站还原一批条目：只动「删除时间戳仍是这一批」的条目，
/// 期间被手动恢复过的不动。返回实际恢复的条数。
fn restore_deleted_batch(reminders: &mut [Reminder], ids: &[String], deleted_at_ms: i64) -> usize {
    let mut restored = 0usize;
    for id in ids {
        if let Some(item) = reminders.iter_mut().find(|item| &item.id == id) {
            if item.deleted_at_ms == Some(deleted_at_ms) {
                item.deleted_at_ms = None;
                restored += 1;
            }
        }
    }
    restored
}

/// 快速添加分流：结尾带时间档（5m / 1h / 2d / 45 / 30分钟 / 21:30）的归提醒，
/// 纯文字的归待办。返回 (去掉时间档的标题, 分钟数)；分钟数 None 表示按待办处理。
fn parse_quick_input(text: &str, now: chrono::DateTime<Local>) -> (String, Option<i64>) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    let Some((title, token)) = split_trailing_token(trimmed) else {
        return (trimmed.to_string(), None);
    };
    if let Some((hour, minute)) = parse_hhmm_token(&token) {
        return (title, Some(minutes_until_next(now, hour, minute)));
    }
    if let Some(minutes) = parse_duration_token(&token) {
        return (title, Some(minutes));
    }
    (trimmed.to_string(), None)
}

/// 把结尾的一个空白分隔的词拆出来；整串只有一个词时返回 None（那是标题本身）。
fn split_trailing_token(text: &str) -> Option<(String, String)> {
    let index = text.rfind(char::is_whitespace)?;
    let title = text[..index].trim();
    let token = text[index..].trim();
    if title.is_empty() || token.is_empty() {
        return None;
    }
    Some((title.to_string(), token.to_string()))
}

/// 「21:30」这样的钟点档。
fn parse_hhmm_token(token: &str) -> Option<(u32, u32)> {
    let (hour, minute) = token.split_once(':')?;
    if hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// 「45」「5m」「1h」「2d」「30分钟」「1小时」「2天」这样的时长档。
fn parse_duration_token(token: &str) -> Option<i64> {
    let token = token.trim().to_lowercase();
    let (digits, unit): (String, String) = {
        let chars: Vec<char> = token.chars().collect();
        let split = chars
            .iter()
            .position(|c| !c.is_ascii_digit())
            .unwrap_or(chars.len());
        (
            chars[..split].iter().collect(),
            chars[split..].iter().collect(),
        )
    };
    let value: i64 = digits.parse().ok()?;
    let multiplier = match unit.as_str() {
        "" => 1,
        "m" | "min" | "分钟" => 1,
        "h" | "小时" => 60,
        "d" | "天" => 60 * 24,
        _ => return None,
    };
    let minutes = value.checked_mul(multiplier)?;
    if (1..=DELAY_MAX_MINUTES).contains(&minutes) {
        Some(minutes)
    } else {
        None
    }
}

/// 与 validate::DELAY_MAX 对齐的快速添加时长上限（分钟）。
const DELAY_MAX_MINUTES: i64 = 525_600;

fn dismiss_popup(popups: &Rc<RefCell<Vec<PopupSlot>>>, id: u64, hide: bool) {
    let weak = {
        let slots = popups.borrow();
        slots
            .iter()
            .find(|slot| slot.id == id)
            .map(|slot| slot.window.as_weak())
    };
    let popups = popups.clone();
    slint::Timer::single_shot(Duration::from_millis(0), move || {
        if hide {
            if let Some(popup) = weak.and_then(|window| window.upgrade()) {
                let _ = popup.hide();
            }
        }
        popups.borrow_mut().retain(|slot| slot.id != id);
    });
}

fn show_report(ui: &MainWindow, report: &Report) {
    ui.set_title_error(field(report, "title").into());
    ui.set_body_error(field(report, "body").into());
    ui.set_delay_error(field(report, "delay").into());
    ui.set_date_error(field(report, "date").into());
    ui.set_time_error(field(report, "time").into());
    ui.set_cron_error(field(report, "cron").into());
    ui.set_cron_end_error(field(report, "cron_end").into());
    ui.set_cron_max_error(field(report, "cron_max").into());
    ui.set_sound_error(field(report, "sound").into());
    ui.set_tag_error(field(report, "tag").into());
    ui.set_max_snooze_error(field(report, "max_snooze").into());
    // 三条动作错误合并成一栏显示：用户一次只填一个字段，不必分三处找。
    let action_error = [
        "action-url",
        "action-path",
        "action-command",
        "action-workdir",
        "action-kind",
    ]
    .iter()
    .map(|name| field(report, name))
    .find(|text| !text.is_empty())
    .unwrap_or_default();
    ui.set_action_error(action_error.into());
    ui.set_form_error(field(report, "form").into());
    ui.set_delay_hint(report.delay_hint.clone().into());
    ui.set_at_hint(report.at_hint.clone().into());
    let lines: Vec<PreviewLine> = report
        .preview
        .iter()
        .map(|text| PreviewLine {
            text: text.clone().into(),
        })
        .collect();
    ui.set_preview_lines(ModelRc::from(Rc::new(VecModel::from(lines))));
    // 单句摘要只留第一次，具体那几次交给界面上的列表（preview-lines）。
    // 以前把前 4 次挤在一行里用「·」连起来，窄一点的卡片会折成乱七八糟的三四行。
    let next = report
        .preview
        .first()
        .map(|first| format!("下次：{first}"))
        .unwrap_or_default();
    ui.set_preview_next(next.into());
}

fn field(report: &Report, name: &str) -> String {
    report
        .errors
        .iter()
        .find(|error| error.field == name)
        .map(|error| error.message.clone())
        .unwrap_or_default()
}

fn banner_text(loaded: Option<&Reminder>, draft: &Draft) -> String {
    if loaded.map(|item| item.status) == Some(Status::Fired) {
        if draft.enabled {
            "这条提醒已经触发过。保存后会按下方设置重新启用。".into()
        } else {
            "这条提醒已经触发过。当前未勾选启用，保存后只更新内容，不会开始计时。".into()
        }
    } else if !draft.enabled && loaded.is_some() {
        match draft.kind {
            Kind::Delay => "已暂停。重新勾选并保存后，会从当前时间重新计时。".into(),
            Kind::At => "已暂停。重新勾选并保存后，会按指定时间触发。".into(),
            Kind::Cron => "已暂停。重新勾选并保存后，从下一周期继续。".into(),
            Kind::Someday => "已暂停。重新勾选并保存后，待办照常等你勾选。".into(),
        }
    } else {
        String::new()
    }
}

fn history_text(loaded: Option<&Reminder>) -> String {
    let Some(item) = loaded else {
        return String::new();
    };
    // 完成次数是这条提醒的生命周期统计，比「上次触发」更值得先说。
    if item.completion_count > 0 {
        let recent = item
            .completed_at_ms
            .map(|ms| format_point(millis_to_local(ms), Local::now(), true))
            .unwrap_or_else(|| "—".into());
        let suffix = item
            .last_fired_at_ms
            .map(|ms| {
                format!(
                    "，上次触发：{}",
                    format_point(millis_to_local(ms), Local::now(), true)
                )
            })
            .unwrap_or_default();
        return format!(
            "已完成 {} 次，最近 {}{}",
            item.completion_count, recent, suffix
        );
    }
    let Some(ms) = item.last_fired_at_ms else {
        return String::new();
    };
    format!(
        "上次触发：{}",
        format_point(millis_to_local(ms), Local::now(), true)
    )
}

fn build_reminder_mapped(
    draft: &Draft,
    previous: Option<&Reminder>,
    now: chrono::DateTime<Local>,
    count: usize,
    cap: usize,
) -> Result<Reminder, Report> {
    reminder_core::build_reminder_with_cap(draft, previous, now, count, cap)
}

const BACKUP_MENU_LIMIT: usize = 5;

/// 设置面板里「查看日志」最多显示的行数与字符数，避免拉出一整份日志。
const LOG_TAIL_LINES: usize = 40;
const LOG_TAIL_CHARS: usize = 3000;

/// 标签文本转界面用的颜色；没有标签给一个全透明色，行里就不画色条。
fn tag_color_of(tag: &str) -> slint::Color {
    match tag_rgb(tag) {
        Some((r, g, b)) => slint::Color::from_rgb_u8(r, g, b),
        None => slint::Color::from_argb_u8(0, 0, 0, 0),
    }
}

/// 读日志文件尾部。面板里看最近几十行就够定位问题，读全量没意义。
fn read_log_tail(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else {
        return "（暂无日志）".into();
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(LOG_TAIL_LINES);
    let tail: String = lines[start..].join("\n");
    let count = tail.chars().count();
    if count > LOG_TAIL_CHARS {
        tail.chars().skip(count - LOG_TAIL_CHARS).collect()
    } else {
        tail
    }
}

/// 备份文件名形如 reminders-20260101-120000123.json，显示时转成可读时间。
fn backup_label(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let stamp = name
        .trim_start_matches("reminders-")
        .trim_end_matches(".json");
    let parsed = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S%3f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S"));
    match parsed {
        Ok(at) => at.format("%Y-%m-%d %H:%M:%S").to_string(),
        Err(_) => name.to_string(),
    }
}

fn lock_store(store: &Mutex<Store>) -> std::sync::MutexGuard<'_, Store> {
    store.lock().unwrap_or_else(|error| error.into_inner())
}

/// 选中行在列表内容里的纵向偏移（逻辑像素）。
///
/// 行高与分组标题高度在 main-window.slint 里是写死的：行 56，分组标题首组 35、其余 39，
/// 列表内容顶部还有 4px 边距。这里按同样的规则累加，两边必须一起改，
/// 否则滚动定位会差出大半行。
fn selected_row_offset(rows: &[ReminderRow], index: usize) -> f32 {
    let index = index.min(rows.len().saturating_sub(1));
    let mut offset = 4.0;
    for (at, row) in rows.iter().enumerate() {
        if at >= index {
            break;
        }
        if row.group_first {
            offset += if at == 0 { 35.0 } else { 39.0 };
        }
        offset += 56.0;
    }
    offset
}

fn sync_rows(model: &VecModel<ReminderRow>, rows: Vec<ReminderRow>) {
    let same = model.row_count() == rows.len()
        && model
            .iter()
            .zip(rows.iter())
            .all(|(left, right)| left.id == right.id);
    if same {
        for (index, row) in rows.into_iter().enumerate() {
            model.set_row_data(index, row);
        }
    } else {
        model.set_vec(rows);
    }
}

fn contains_query(reminder: &Reminder, query: &str) -> bool {
    reminder.title.to_lowercase().contains(query)
        || reminder.body.to_lowercase().contains(query)
        || reminder.tag_text().to_lowercase().contains(query)
        || match &reminder.schedule {
            reminder_core::Schedule::Cron { expression, .. } => {
                expression.to_lowercase().contains(query)
            }
            _ => false,
        }
}

/// 待办的截止日期（毫秒）；不是待办或没填截止返回 None。
fn todo_due_ms(reminder: &Reminder) -> Option<i64> {
    match &reminder.schedule {
        Schedule::Someday { due_at_ms, .. } => *due_at_ms,
        _ => None,
    }
}

fn bucket(reminder: &Reminder) -> &'static str {
    // 待办不进提醒的状态组：没勾的在「待办」，勾掉的进「待办 · 已完成」。
    if reminder_core::is_todo(reminder) {
        return if reminder.acknowledged_at_ms.is_some() {
            "todo-done"
        } else {
            "todo"
        };
    }
    if reminder.status == Status::Fired {
        // 点过「知道了」的单独算一组，和触发了但没处理的分开。
        if reminder.acknowledged_at_ms.is_some() {
            "done"
        } else {
            "fired"
        }
    } else if !reminder.enabled {
        "paused"
    } else {
        "pending"
    }
}

/// 当前排列方式下这一条属于哪个分组。分档规则在 core 里，那边有单元测试。
fn group_key(reminder: &Reminder, by_time: bool, now: chrono::DateTime<Local>) -> &'static str {
    if by_time {
        reminder_core::time_bucket(reminder, now)
    } else {
        bucket(reminder)
    }
}

fn group_label(key: &str, by_time: bool) -> &'static str {
    if by_time {
        match key {
            "todo" => "待办",
            "todo-done" => "待办 · 已完成",
            "fired" => "待处理",
            "today" => "今天",
            "tomorrow" => "明天",
            "week" => "本周",
            "later" => "更远",
            "paused" => "已停用",
            "done" => "已完成",
            _ => "",
        }
    } else {
        match key {
            "todo" => "待办",
            "todo-done" => "待办 · 已完成",
            "pending" => "即将触发",
            "fired" => "今天已触发",
            "done" => "今天已完成",
            "paused" => "已停用",
            _ => "",
        }
    }
}

/// 分组在列表里的先后。两套排列方式共用一套标识，顺序各算各的。
fn group_rank(key: &str, by_time: bool) -> u8 {
    if by_time {
        match key {
            // 待办压在最上面：没做完的事比将要响的铃更需要看见。
            "todo" => 0,
            "fired" => 1,
            "today" => 2,
            "tomorrow" => 3,
            "week" => 4,
            "later" => 5,
            "paused" => 6,
            "done" => 7,
            "todo-done" => 8,
            _ => 9,
        }
    } else {
        match key {
            "todo" => 0,
            "pending" => 1,
            "fired" => 2,
            "done" => 3,
            "paused" => 4,
            "todo-done" => 5,
            _ => 6,
        }
    }
}

/// 同一分组内的先后：已经触发过的按触发时间倒序（最近的在前），其余按下次触发时间正序。
fn order_within(
    left: &Reminder,
    right: &Reminder,
    now: chrono::DateTime<Local>,
) -> std::cmp::Ordering {
    // 组内先按重要度分层：紧急 / 重要永远压在普通条目上面，
    // 同一层里再按原来的规则（已触发的按时间倒序，其余按下次触发时间正序）。
    let by_priority = right.priority.cmp(&left.priority);
    if by_priority != std::cmp::Ordering::Equal {
        return by_priority;
    }
    // 待办组内：有截止日期的按日期升序（逾期的自然最前），没截止的按创建时间倒序；
    // 已勾选的按完成时间倒序。
    if reminder_core::is_todo(left) && reminder_core::is_todo(right) {
        if let (Some(left_done), Some(right_done)) =
            (left.acknowledged_at_ms, right.acknowledged_at_ms)
        {
            return right_done.cmp(&left_done);
        }
        return match (todo_due_ms(left), todo_due_ms(right)) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => right.created_at_ms.cmp(&left.created_at_ms),
        };
    }
    if left.status == Status::Fired && right.status == Status::Fired {
        right
            .last_fired_at_ms
            .unwrap_or(0)
            .cmp(&left.last_fired_at_ms.unwrap_or(0))
    } else {
        next_millis(left, now).cmp(&next_millis(right, now))
    }
}

fn next_millis(reminder: &Reminder, now: chrono::DateTime<Local>) -> i64 {
    reminder_core::next_wake(std::slice::from_ref(reminder), now)
        .map(|time| time.timestamp_millis())
        .unwrap_or(i64::MAX)
}

/// 现在到「今天 + days 天」的 h:m 还有多少分钟。
/// 返回值可以是负数：表示那个钟点已经过去了。调用方据此决定要不要顺延一天，
/// 以前在这里直接 `.max(1)`，把「已经过去」伪装成「1 分钟后」，
/// 于是晚上点「明早 9:00」得到的是明天 09:07 而不是 09:00。
fn minutes_until(now: DateTime<Local>, days: i64, hour: u32, minute: u32) -> i64 {
    use chrono::TimeZone as _;
    let naive = match (now.date_naive() + chrono::Duration::days(days)).and_hms_opt(hour, minute, 0)
    {
        Some(naive) => naive,
        None => return -1,
    };
    let target = match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(value) | chrono::LocalResult::Ambiguous(value, _) => value,
        // 夏令时把这个钟点跳过了：往后挪一小时再试。
        chrono::LocalResult::None => {
            match Local.from_local_datetime(&(naive + chrono::Duration::hours(1))) {
                chrono::LocalResult::Single(value) | chrono::LocalResult::Ambiguous(value, _) => {
                    value
                }
                chrono::LocalResult::None => return -1,
            }
        }
    };
    (target - now).num_minutes()
}

/// 到下一个 h:m 还有多少分钟：今天的点过了就顺延到明天，结果恒为正。
fn minutes_until_next(now: DateTime<Local>, hour: u32, minute: u32) -> i64 {
    let today = minutes_until(now, 0, hour, minute);
    if today > 0 {
        return today;
    }
    // 按「明天的日期」重算一次，跨夏令时也不会整整差一小时。
    minutes_until(now, 1, hour, minute).max(1)
}

/// 今天这个钟点还没过就用今天，否则用明天。
fn next_clock_date(now: DateTime<Local>, hour: u32, minute: u32) -> String {
    if minutes_until(now, 0, hour, minute) > 0 {
        today_date(now)
    } else {
        tomorrow_date(now)
    }
}

/// 时间快捷档的文案，跟着 `next_clock_date` 的顺延规则走，标签不会自相矛盾。
fn at_chips(now: DateTime<Local>) -> Vec<String> {
    let label = |hour: u32, minute: u32, name: &str| {
        let day = if minutes_until(now, 0, hour, minute) > 0 {
            "今"
        } else {
            "明"
        };
        format!("{day}{name} {hour:02}:{minute:02}")
    };
    vec![
        label(20, 0, "晚"),
        label(21, 0, "晚"),
        label(9, 0, "早"),
        "下周一 09:00".to_string(),
    ]
}

/// 日期快捷档：今天 / 明天 / 后天，各带月日，跟着系统日期走。
fn date_chips(now: DateTime<Local>) -> Vec<String> {
    (0..3)
        .map(|offset| {
            let day = now + chrono::Duration::days(offset);
            let name = match offset {
                0 => "今天",
                1 => "明天",
                _ => "后天",
            };
            format!("{name} {}", day.format("%m-%d"))
        })
        .collect()
}

/// 快速添加里「今晚 20:00」「明早 9:00」两档的文案，
/// 跟 `quick_create` 的顺延规则保持一致：今天的点过了就写成「明晚 / 明早」。
fn quick_clock_labels(now: DateTime<Local>) -> (String, String) {
    let label = |hour: u32, name: &str| {
        let day = if minutes_until(now, 0, hour, 0) > 0 {
            "今"
        } else {
            "明"
        };
        format!("{day}{name} {hour}:00")
    };
    (label(20, "晚"), label(9, "早"))
}

/// 手填日期也能落回「今天 / 明天 / 后天」某一档时给出下标，否则 -1。
fn parse_form_date(text: &str) -> Option<chrono::NaiveDate> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").ok()
}

/// 当前填的日期对应哪一档快捷档，以及右侧那句说明。
fn date_status(text: &str, now: DateTime<Local>) -> (i32, String, bool) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (-1, String::new(), false);
    }
    let Some(day) = parse_form_date(trimmed) else {
        return (
            -1,
            format!("用 YYYY-MM-DD，例如 {}", now.format("%Y-%m-%d")),
            true,
        );
    };
    let weekday = match day.weekday().num_days_from_monday() {
        0 => "周一",
        1 => "周二",
        2 => "周三",
        3 => "周四",
        4 => "周五",
        5 => "周六",
        _ => "周日",
    };
    let offset = (day - now.date_naive()).num_days();
    let name = match offset {
        0 => "今天",
        1 => "明天",
        2 => "后天",
        n if n > 2 => return (-1, format!("{n} 天后 · {weekday}"), false),
        _ => return (-1, format!("已过去 · {weekday}"), true),
    };
    (
        (offset as i32).clamp(0, 2),
        format!("{name} · {weekday}"),
        false,
    )
}

fn design_date_text(now: DateTime<Local>) -> String {
    let weekday = match now.weekday().num_days_from_monday() {
        0 => "周一",
        1 => "周二",
        2 => "周三",
        3 => "周四",
        4 => "周五",
        5 => "周六",
        _ => "周日",
    };
    format!("{} 月 {} 日 · {weekday}", now.month(), now.day())
}

fn today_date(now: DateTime<Local>) -> String {
    now.format("%Y-%m-%d").to_string()
}

fn tomorrow_date(now: DateTime<Local>) -> String {
    (now + chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string()
}

fn next_monday_date(now: DateTime<Local>) -> String {
    use chrono::Datelike as _;
    let mut day = now + chrono::Duration::days(1);
    while day.weekday().num_days_from_monday() != 0 {
        day += chrono::Duration::days(1);
    }
    day.format("%Y-%m-%d").to_string()
}

fn sound_label(path: &str) -> String {
    if path.trim().is_empty() {
        "默认铃声（内置）".into()
    } else {
        path.trim().to_string()
    }
}

fn is_audio(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("wav" | "mp3" | "ogg" | "flac")
    )
}

/// 能被导入的文件格式：导出的 JSON，或日历 .ics。
fn is_importable(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("json" | "ics")
    )
}

/// 「只记录」模式下把一批通知分成「照常弹」和「只记录」两堆。
///
/// 关键是**两条分支都要返回 recorded**：以前只有整批都不紧急时才记录，于是同批次里
/// 只要掺了一条紧急的，其余非紧急提醒就被丢弃——不弹窗、不进补看、不写日志，
/// 用户无从知道它们响过，而这类丢通知恰好发生在深夜，最不可观测。
/// 这里不碰弹窗与列表，纯粹做分类，方便单测钉住这个不变量。
fn split_record_mode(notices: Vec<Notice>) -> (Vec<Notice>, Vec<Notice>) {
    let (urgent, mut recorded): (Vec<Notice>, Vec<Notice>) =
        notices.into_iter().partition(|notice| notice.urgent);
    for notice in &mut recorded {
        notice.note = "勿扰时段，只记录未弹出；点「补看」可重新弹出".into();
        notice.late = true;
    }
    (urgent, recorded)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn ui_font() -> &'static str {
    if cfg!(windows) {
        "Microsoft YaHei UI"
    } else if cfg!(target_os = "macos") {
        "PingFang SC"
    } else {
        "Noto Sans CJK SC"
    }
}

fn mono_font() -> &'static str {
    // 设计稿：数字与 Cron 用 JetBrains Mono，回退 DejaVu Sans Mono。
    if cfg!(windows) {
        "Consolas"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "JetBrains Mono"
    }
}

fn focus_window(window: &slint::Window) {
    let _ = with_winit(window, |winit_window| {
        winit_window.focus_window();
    });
}

#[allow(clippy::too_many_arguments)]
/// 算出一块屏幕上的落点与缩放比，供「创建前定位」和「显示后校正」共用。
///
/// `logical_w/h` 是 Slint 里的逻辑尺寸；窗口已经建好时用它的实际外框，
/// 还没建好（创建前定位）时按逻辑尺寸 × 缩放比估一个，足够把第一帧摆正。
fn compute_popup_placement(
    window: &slint::Window,
    stack: u32,
    logical_w: u32,
    logical_h: u32,
    prefer_cursor: bool,
    screen_mode: PopupScreen,
    remembered: Option<(i32, i32)>,
) -> Option<(i32, i32, u32, u32, f64)> {
    with_winit(window, |winit_window| {
        // 提醒弹窗优先放到光标所在的显示器；Wayland 没有全局光标坐标（cursor_point 返回 None），
        // 主窗口本身则固定跟随系统主屏，不受光标移动影响。
        let monitors: Vec<_> = winit_window
            .available_monitors()
            .map(|monitor| (monitor.position(), monitor.size(), monitor.scale_factor()))
            .collect();
        let cursor = if prefer_cursor { cursor_point() } else { None };
        let boxes: Vec<reminder_core::MonitorBox> = monitors
            .iter()
            .map(|(origin, size, _)| reminder_core::MonitorBox {
                x: origin.x,
                y: origin.y,
                width: size.width,
                height: size.height,
            })
            .collect();
        let primary_box = winit_window.primary_monitor().and_then(|monitor| {
            let origin = monitor.position();
            boxes
                .iter()
                .copied()
                .find(|item| item.x == origin.x && item.y == origin.y)
        });
        let cursor_box =
            cursor.and_then(|point| boxes.iter().copied().find(|item| item.contains(point)));
        // 有些会话（裸 X、部分合成器）winit 报不出任何显示器，这时整块信息都是空的，
        // 窗口就会留在 (0,0)。X11 下直接问 X 服务器要一份兜底数据。
        let fallback_boxes;
        let boxes = if boxes.is_empty() {
            fallback_boxes = x11_screen_boxes();
            if fallback_boxes.is_empty() {
                return None;
            }
            fallback_boxes.as_slice()
        } else {
            boxes.as_slice()
        };
        let primary_box = primary_box.or_else(|| boxes.first().copied());
        let cursor_box = cursor
            .and_then(|point| boxes.iter().copied().find(|item| item.contains(point)))
            .or(cursor_box);
        let chosen = reminder_core::pick_monitor(
            screen_mode,
            boxes,
            primary_box.as_ref(),
            cursor_box.as_ref(),
            remembered,
        )?;
        // 缩放比取命中那块屏的；winit 一个都没报时按 1.0（X11 兜底数据本身就是物理像素）。
        let scale = monitors
            .iter()
            .find(|(origin, size, _)| {
                origin.x == chosen.x
                    && origin.y == chosen.y
                    && size.width == chosen.width
                    && size.height == chosen.height
            })
            .map(|(_, _, scale)| *scale)
            .unwrap_or(1.0);
        let origin = (chosen.x, chosen.y);
        let size = (chosen.width, chosen.height);
        let outer = winit_window.outer_size();
        let (win_w, win_h) = if outer.width > 80 && outer.height > 80 {
            (outer.width, outer.height)
        } else {
            (
                (logical_w as f64 * scale) as u32 + 16,
                (logical_h as f64 * scale) as u32 + 48,
            )
        };
        let (x, y) = reminder_core::center_on_monitor(
            origin.0, origin.1, size.0, size.1, win_w, win_h, stack,
        );
        Some((x, y, size.0, size.1, scale))
    })
    .flatten()
}

/// 一次摆位的全部参数。参数多，收成结构体比一串 bool 更好读，也避免传错顺序。
#[derive(Clone, Copy)]
struct Placement {
    stack: u32,
    logical_w: u32,
    logical_h: u32,
    on_top: bool,
    prefer_cursor: bool,
    screen_mode: PopupScreen,
    remembered: Option<(i32, i32)>,
}

fn place_window(window: &slint::Window, placement: Placement) {
    let Placement {
        stack,
        logical_w,
        logical_h,
        on_top,
        prefer_cursor,
        screen_mode,
        remembered,
    } = placement;
    let _ = with_winit(window, |winit_window| {
        winit_window.set_window_level(if on_top {
            winit::window::WindowLevel::AlwaysOnTop
        } else {
            winit::window::WindowLevel::Normal
        });
    });
    if let Some((x, y, _, _, _)) = compute_popup_placement(
        window,
        stack,
        logical_w,
        logical_h,
        prefer_cursor,
        screen_mode,
        remembered,
    ) {
        let _ = with_winit(window, |winit_window| {
            if on_top {
                winit_window
                    .request_user_attention(Some(winit::window::UserAttentionType::Critical));
            }
            winit_window.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
        });
    }
}

/// 直接问 X 服务器要屏幕几何（物理像素）。winit 在某些裸 X / 合成器会话里
/// `available_monitors()` 返回空，这时用它兜底，避免弹窗留在 (0,0)。
#[cfg(all(unix, not(target_os = "macos")))]
fn x11_screen_boxes() -> Vec<reminder_core::MonitorBox> {
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;
    let Ok((connection, screen_num)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let Some(screen) = connection.setup().roots.get(screen_num) else {
        return Vec::new();
    };
    let mut boxes = vec![reminder_core::MonitorBox {
        x: 0,
        y: 0,
        width: u32::from(screen.width_in_pixels),
        height: u32::from(screen.height_in_pixels),
    }];
    // RandR 能报多屏时用它的分割结果，替掉上面那个整块屏幕。
    if let Ok(cookie) = connection.randr_get_monitors(screen.root, true) {
        if let Ok(reply) = cookie.reply() {
            let mut real: Vec<reminder_core::MonitorBox> = reply
                .monitors
                .iter()
                .map(|monitor| reminder_core::MonitorBox {
                    x: i32::from(monitor.x),
                    y: i32::from(monitor.y),
                    width: u32::from(monitor.width),
                    height: u32::from(monitor.height),
                })
                .collect();
            if !real.is_empty() {
                real.sort_by_key(|item| (item.x, item.y));
                boxes = real;
            }
        }
    }
    boxes
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn x11_screen_boxes() -> Vec<reminder_core::MonitorBox> {
    Vec::new()
}

/// 纯 X11 会话下向 X 服务器查询全局光标位置（物理像素）。
/// 纯 Wayland 会话拿不到全局光标坐标，返回 None，由调用方回退到主显示器。
#[cfg(all(unix, not(target_os = "macos")))]
fn cursor_point() -> Option<(i32, i32)> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return None;
    }
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    let (connection, screen_num) = x11rb::connect(None).ok()?;
    let screen = connection.setup().roots.get(screen_num)?;
    let reply = connection.query_pointer(screen.root).ok()?.reply().ok()?;
    Some((reply.root_x as i32, reply.root_y as i32))
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn cursor_point() -> Option<(i32, i32)> {
    None
}

fn with_winit<T>(window: &slint::Window, f: impl FnOnce(&winit::window::Window) -> T) -> Option<T> {
    use i_slint_backend_winit::WinitWindowAccessor;
    window.with_winit_window(f)
}

fn place_main(window: &slint::Window) {
    // 主窗口固定跟随主屏，与「弹窗屏幕」设置无关。
    place_window(
        window,
        Placement {
            stack: 0,
            logical_w: 1100,
            logical_h: 740,
            on_top: false,
            prefer_cursor: false,
            screen_mode: PopupScreen::Primary,
            remembered: None,
        },
    );
}

/// X11 专用：把提醒弹窗钉在所有工作区的最上层，并主动要求激活。
/// 只靠 winit 的 AlwaysOnTop 还不够：全屏应用、其它工作区，或「焦点跟随鼠标」
/// 这类窗口管理器都可能把弹窗埋掉，这里直接把 _NET_WM_STATE / _NET_WM_DESKTOP /
/// _NET_ACTIVE_WINDOW 发给窗口管理器。纯 Wayland 会话没有这些 EWMH 协议，走系统通知兜底。
#[cfg(all(unix, not(target_os = "macos")))]
fn pin_popup(window: &slint::Window) {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return;
    }
    let Some(id) = with_winit(window, |winit_window| {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match winit_window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(handle) => Some(handle.window as u32),
            RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
            _ => None,
        }
    })
    .flatten() else {
        return;
    };
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, PropMode,
    };
    use x11rb::wrapper::ConnectionExt as _;
    let Ok((connection, screen_num)) = x11rb::connect(None) else {
        return;
    };
    let Some(screen) = connection.setup().roots.get(screen_num) else {
        return;
    };
    let root = screen.root;
    let intern = |name: &str| {
        connection
            .intern_atom(false, name.as_bytes())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom)
    };
    let to_wm = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    // 1) 追加 ABOVE + STICKY：置顶，并且切换工作区也看得见。
    if let (Some(state), Some(above), Some(sticky)) = (
        intern("_NET_WM_STATE"),
        intern("_NET_WM_STATE_ABOVE"),
        intern("_NET_WM_STATE_STICKY"),
    ) {
        let event = ClientMessageEvent::new(32, id, state, [1, above, sticky, 1, 0]);
        let _ = connection.send_event(false, root, to_wm, event);
    }
    // 2) 部分窗口管理器只认 _NET_WM_DESKTOP=0xFFFFFFFF 这种「所有工作区」写法。
    if let Some(desktop) = intern("_NET_WM_DESKTOP") {
        let _ = connection.change_property32(
            PropMode::REPLACE,
            id,
            desktop,
            AtomEnum::CARDINAL,
            &[0xFFFF_FFFF],
        );
    }
    // 3) 以 pager 身份要求激活（source=2）；「焦点跟随鼠标」的 WM 默认会忽略普通请求。
    if let Some(active) = intern("_NET_ACTIVE_WINDOW") {
        let event = ClientMessageEvent::new(32, id, active, [2, x11rb::CURRENT_TIME, 0, 0, 0]);
        let _ = connection.send_event(false, root, to_wm, event);
    }
    let _ = connection.flush();
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn pin_popup(_window: &slint::Window) {}

/// 把主题模式落到实际深浅色：浅色/深色直接生效，跟随系统则实时探测。
fn apply_theme(ui: &MainWindow, mode: ThemeMode) {
    let dark = match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => crate::system_theme::detect_dark(),
    };
    Theme::get(ui).set_dark(dark);
}

fn select_backend() -> Result<(), String> {
    let backend = i_slint_backend_winit::Backend::builder()
        .with_renderer_name("renderer-software")
        .with_window_attributes_hook(tray_popup_attributes)
        .build()
        .map_err(|error| format!("无法初始化窗口：{error}"))?;
    slint::platform::set_platform(Box::new(backend))
        .map_err(|error| format!("无法初始化窗口：{error}"))
}

fn tray_popup_attributes(
    attributes: winit::window::WindowAttributes,
) -> winit::window::WindowAttributes {
    // 提醒弹窗：创建即定位、且先不显示，等 Rust 侧摆好再 show()。
    if let Some((x, y)) = PENDING_POPUP_POS.with(Cell::take) {
        // 关键是 with_visible(false)：窗口先不可见地建出来，等位置设好再显示，
        // 中间不会有任何一帧露在 (0,0)。只加 with_position 是不够的，
        // 部分窗口管理器/X 服务器会先把窗口映射到默认位置再处理位置请求。
        return popup_window(attributes)
            .with_position(winit::dpi::PhysicalPosition::new(x, y))
            .with_visible(false);
    }
    if !TRAY_POPUP.with(Cell::get) {
        return attributes;
    }
    TRAY_POPUP.with(|flag| flag.set(false));
    popup_window(attributes)
}

/// 托盘菜单创建完之后清掉残留标记。
///
/// 这个 hook 是「下一个窗口」式的全局标记，只要有一次窗口没建出来（创建失败、
/// 或走到了不建窗口的分支），标记就会留到下一次别处创建窗口时被误用。
/// 菜单收尾时统一清一次，保证「后台不再冒出多余的小窗口」。
fn clear_stray_popup_flag(stage: &str) {
    if TRAY_POPUP.with(Cell::get) {
        TRAY_POPUP.with(|flag| flag.set(false));
        eprintln!("托盘菜单标记未被消费，已在{stage}清掉");
    }
}

fn popup_window(
    // X11 分支会重新赋值；其它平台原样返回，这里不需要 mut。
    #[allow(unused_mut)] mut attributes: winit::window::WindowAttributes,
) -> winit::window::WindowAttributes {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use winit::platform::x11::{WindowAttributesExtX11, WindowType};
        attributes = attributes
            .with_override_redirect(true)
            .with_x11_window_type(vec![WindowType::PopupMenu])
            .with_decorations(false);
    }
    attributes
}

/// 列表为空时给一句说得清原因的提示。
///
/// 以前只有「没有匹配的提醒」——用户不知道是搜索、标签还是分组在筛，
/// 只能挨个试。这里把正在生效的条件列出来，并给出对应的解除办法。
fn empty_list_text(
    trash_mode: bool,
    trash_total: usize,
    total: usize,
    search: &str,
    tag_filter: Option<&str>,
    filter: &str,
    by_time: bool,
) -> String {
    if trash_mode {
        return if trash_total == 0 {
            "回收站是空的。删除的提醒会先放在这里，可随时恢复。".to_string()
        } else {
            "回收站里没有匹配的提醒，换个关键字试试。".to_string()
        };
    }
    if total == 0 {
        return "还没有提醒。点击「新建提醒」创建第一条。".to_string();
    }
    let mut reasons: Vec<String> = Vec::new();
    let trimmed = search.trim();
    if !trimmed.is_empty() {
        reasons.push(format!("搜索“{trimmed}”"));
    }
    if let Some(tag) = tag_filter {
        reasons.push(format!("标签“{tag}”"));
    }
    if filter != "all" {
        reasons.push(format!("分组“{}”", group_label(filter, by_time)));
    }
    if reasons.is_empty() {
        return "没有匹配的提醒".to_string();
    }
    let mut hints: Vec<&str> = Vec::new();
    if !trimmed.is_empty() {
        hints.push("按 Esc 或点「清空」");
    }
    if tag_filter.is_some() {
        hints.push("点标签名取消筛选");
    }
    if filter != "all" {
        hints.push("点分组标题恢复全部");
    }
    format!(
        "没有匹配的提醒：{}。{}",
        reasons.join("、"),
        hints.join("，")
    )
}

/// 把一条提醒的可见字段写进弹窗。到期弹窗和命令行立即弹窗走这里，避免两套文案。
fn apply_notice_fields(
    popup: &PopupWindow,
    notice: &Notice,
    custom_minutes: u32,
    repeat_minutes: u32,
    stack: i32,
) {
    popup.set_ui_font(ui_font().into());
    popup.set_window_title(format!("提醒 — {}", notice.title).into());
    popup.set_heading(notice.title.clone().into());
    popup.set_body(notice.body.clone().into());
    popup.set_when_text(notice.when_text.clone().into());
    popup.set_note(notice.note.clone().into());
    popup.set_is_snooze(notice.snooze);
    popup.set_kind_label(notice.kind_label.clone().into());
    popup.set_tag_text(notice.tag.clone().into());
    popup.set_tag_color(tag_color_of(&notice.tag));
    popup.set_priority_kind(notice.priority_kind.clone().into());
    popup.set_priority_text(notice.priority_label.clone().into());
    // 稍后次数：有上限才显示剩余，用完则整块收起、只留「知道了」。
    popup.set_snooze_blocked(notice.snooze_left == Some(0));
    popup.set_snooze_left(
        match notice.snooze_left {
            Some(left) => format!("还能稍后 {left} 次"),
            None => String::new(),
        }
        .into(),
    );
    popup.set_custom_minutes(custom_minutes.to_string().into());
    popup.set_custom_error("".into());
    // 立即弹窗背后没有已存的提醒，没有可完成的对象。
    popup.set_can_complete(!notice.instant);
    if let Some(action) = &notice.action {
        match &notice.action_auto_result {
            // 自动执行成功：按钮收起来，直接显示结果，避免再点一次重复执行。
            Some(Ok(message)) => {
                popup.set_action_label("".into());
                popup.set_action_text(format!("已自动执行：{message}").into());
            }
            // 自动执行失败：保留按钮让用户手动重试，并把失败原因写清楚。
            Some(Err(error)) => {
                popup.set_action_label(action.button_label().into());
                popup.set_action_text(format!("自动执行失败：{error}").into());
            }
            None => {
                popup.set_action_label(action.button_label().into());
                let text = if notice.action_auto {
                    format!(
                        "已开启到期自动执行；也可点一下{}：{}",
                        action.button_label(),
                        action.summary()
                    )
                } else {
                    format!("点一下会{}：{}", action.button_label(), action.summary())
                };
                popup.set_action_text(text.into());
            }
        }
    } else {
        popup.set_action_label("".into());
        popup.set_action_text("".into());
    }
    popup.set_kicker(
        if notice.snooze {
            format!("稍后提醒 · 第 {} 次", notice.snooze_count.saturating_add(1))
        } else {
            "提醒".into()
        }
        .into(),
    );
    popup.set_stack_count(stack);
    popup.set_repeat_minutes(i32::try_from(repeat_minutes).unwrap_or(0));
    apply_suggestion(popup);
}

/// 刷新弹窗里「下次再提醒」的推荐值与计算依据。
///
/// 光在创建时算一次是不够的：弹窗可能挂在屏幕上几十分钟（未确认还会再响），
/// 期间「现在几点」在变，推荐出来的钟点也会跟着过期——比如 23:50 推荐「明天 09:00」，
/// 等到 00:10 再看，那个 09:00 已经是过去了。所以创建时和之后每隔一段时间都要重算。
fn apply_suggestion(popup: &PopupWindow) {
    let suggestion = reminder_core::suggest_next_point(Local::now());
    popup.set_next_time_label(suggestion.label.into());
    popup.set_next_time_basis(suggestion.basis.into());
}

/// 推荐值多久重算一次。30 秒足够跟上「刚刚跨过整点」这类变化，又不会频繁触发界面刷新。
const SUGGESTION_REFRESH_SECS: u64 = 30;

/// 一条不落库的立即弹窗。`snooze_count` 沿用到期弹窗的算法：再次出现时显示「第 N 次」。
fn instant_notice(title: &str, body: &str, snooze: bool, snooze_count: u32) -> Notice {
    let now = Local::now();
    Notice {
        id: String::new(),
        title: title.to_string(),
        body: body.to_string(),
        when_text: format_point(now, now, false),
        note: String::new(),
        sound_enabled: true,
        sound_path: String::new(),
        snooze,
        snooze_count,
        kind_label: "立即".into(),
        late: false,
        missed: 0,
        tag: String::new(),
        priority_label: String::new(),
        priority_kind: "normal".into(),
        urgent: false,
        snooze_left: None,
        action: None,
        action_auto: false,
        action_auto_result: None,
        instant: true,
    }
}

struct InstantLive {
    round: u32,
    timers: Vec<slint::Timer>,
    player: Player,
    repeat_minutes: u32,
    custom_minutes: u32,
    placement: Placement,
    title: String,
    body: String,
    log: Arc<Logger>,
}

/// 没有界面在跑时，由 `--popup-run` 直接打开同一个弹窗组件，直到用户关掉。
///
/// 窗口、稍后提醒和铃声都挂在本函数的局部变量上。返回前清掉定时器再丢掉窗口，
/// 进程退出后不会留下还在响的定时器或没关的窗口。
pub fn run_instant_popup(title: &str, body: &str) -> Result<(), String> {
    let result = run_instant_popup_inner(title, body);
    match &result {
        Ok(()) => mark_popup_done("ok"),
        Err(error) => mark_popup_done(&format!("error: {error}")),
    }
    result
}

fn run_instant_popup_inner(title: &str, body: &str) -> Result<(), String> {
    let data_dir = reminder_core::default_data_dir();
    let _ = fs::create_dir_all(&data_dir);
    let settings = load_settings(&settings_path(&data_dir));
    let log = Arc::new(Logger::open(data_dir.join("app.log")));
    log.log("INFO", &format!("立即弹窗：{title}"));

    select_backend()?;
    // (0,0) 只是为了让窗口以隐藏状态创建，显示前会挪到目标屏幕。
    PENDING_POPUP_POS.with(|slot| slot.set(Some((0, 0))));
    let popup = match PopupWindow::new() {
        Ok(popup) => popup,
        Err(error) => {
            PENDING_POPUP_POS.with(|slot| slot.set(None));
            return Err(format!("无法创建提醒弹窗：{error}"));
        }
    };
    let notice = instant_notice(title, body, false, 0);
    apply_instant_theme(&popup, settings.theme);
    let placement = Placement {
        stack: 0,
        logical_w: POPUP_WIDTH,
        logical_h: POPUP_HEIGHT,
        on_top: true,
        prefer_cursor: true,
        screen_mode: settings.popup_screen,
        remembered: settings.popup_screen_anchor,
    };
    apply_notice_fields(
        &popup,
        &notice,
        settings.snooze_minutes,
        settings.repeat_minutes,
        1,
    );
    place_window(popup.window(), placement);
    popup
        .show()
        .map_err(|error| format!("无法显示提醒弹窗：{error}"))?;
    place_window(popup.window(), placement);
    pin_popup(popup.window());
    focus_window(popup.window());
    mark_popup_ready();
    notify_instant(title, body, notice.when_text.as_str());

    let player = Player::start(log.clone());
    if let Err(error) = player.play_reminder(true, "") {
        log.log("WARN", &format!("立即弹窗铃声未播放：{error}"));
    }
    let live = Rc::new(RefCell::new(InstantLive {
        round: 0,
        timers: Vec::new(),
        player,
        repeat_minutes: settings.repeat_minutes,
        custom_minutes: settings.snooze_minutes,
        placement,
        title: title.to_string(),
        body: body.to_string(),
        log: log.clone(),
    }));
    let weak = popup.as_weak();
    popup.on_dismiss({
        let live = live.clone();
        let weak = weak.clone();
        move || shutdown_instant(&live, &weak)
    });
    popup.window().on_close_requested({
        let live = live.clone();
        let weak = weak.clone();
        move || {
            shutdown_instant(&live, &weak);
            slint::CloseRequestResponse::HideWindow
        }
    });
    popup.on_snooze({
        let live = live.clone();
        let weak = weak.clone();
        move |minutes| {
            let minutes = u32::try_from(minutes).unwrap_or(0).max(1);
            arm_instant_snooze(&live, &weak, minutes);
        }
    });
    popup.on_snooze_custom({
        let live = live.clone();
        let weak = weak.clone();
        let popup_weak = popup.as_weak();
        move |text| match reminder_core::cli::parse_duration_minutes(text.as_str()) {
            Ok(minutes) => arm_instant_snooze(&live, &weak, minutes.max(1)),
            Err(error) => {
                if let Some(popup) = popup_weak.upgrade() {
                    popup.set_custom_error(error.into());
                }
            }
        }
    });
    popup.on_snooze_suggested({
        let live = live.clone();
        let weak = weak.clone();
        move || {
            let minutes = reminder_core::suggest_next_point(Local::now()).minutes;
            arm_instant_snooze(&live, &weak, minutes);
        }
    });
    popup.on_open_main({
        let log = log.clone();
        move || {
            if let Err(error) = crate::popup_cmd::focus_or_launch_main() {
                log.log("WARN", &format!("打开主窗口失败：{error}"));
            }
        }
    });
    arm_instant_repeat(&live, &weak);
    arm_instant_reposition(weak.clone(), placement);
    // 立即弹窗也会挂在屏幕上等着，推荐值定时重算，免得显示一个已经过去的时刻。
    arm_suggestion_refresh(&live, &weak);
    if let Some(ms) = autoclose_ms() {
        let live = live.clone();
        let weak = weak.clone();
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            shutdown_instant(&live, &weak);
        });
    }

    slint::run_event_loop().map_err(|error| format!("弹窗事件循环退出：{error}"))?;
    live.borrow_mut().timers.clear();
    drop(popup);
    drop(live);
    Ok(())
}

fn shutdown_instant(live: &Rc<RefCell<InstantLive>>, weak: &Weak<PopupWindow>) {
    live.borrow_mut().timers.clear();
    if let Some(popup) = weak.upgrade() {
        let _ = popup.hide();
    }
    let _ = slint::quit_event_loop();
}

fn arm_instant_snooze(live: &Rc<RefCell<InstantLive>>, weak: &Weak<PopupWindow>, minutes: u32) {
    {
        let mut guard = live.borrow_mut();
        guard.timers.clear();
        guard.round = guard.round.saturating_add(1);
        guard
            .log
            .log("INFO", &format!("立即弹窗稍后 {minutes} 分钟"));
    }
    if let Some(popup) = weak.upgrade() {
        let _ = popup.hide();
    }
    let live = live.clone();
    let weak = weak.clone();
    slint::Timer::single_shot(
        Duration::from_secs(u64::from(minutes.max(1)) * 60),
        move || {
            let (round, custom, repeat, placement, title, body) = {
                let guard = live.borrow();
                (
                    guard.round,
                    guard.custom_minutes,
                    guard.repeat_minutes,
                    guard.placement,
                    guard.title.clone(),
                    guard.body.clone(),
                )
            };
            let Some(popup) = weak.upgrade() else {
                return;
            };
            // snooze_count 比轮次少 1，套用到期弹窗「第 count+1 次」的文案。
            let notice = instant_notice(&title, &body, true, round.saturating_sub(1));
            apply_notice_fields(&popup, &notice, custom, repeat, 1);
            place_window(popup.window(), placement);
            if popup.show().is_err() {
                return;
            }
            place_window(popup.window(), placement);
            pin_popup(popup.window());
            focus_window(popup.window());
            let _ = live.borrow().player.play_reminder(true, "");
            notify_instant(&title, &body, notice.when_text.as_str());
            arm_instant_repeat(&live, &weak);
            arm_instant_reposition(weak, placement);
        },
    );
}

/// 给弹窗挂一个定时重算推荐值的定时器，跟其它定时器一起随槽位 drop。
///
/// 只刷新界面上那一行文案，不动提醒本身：推荐值只是「点下去时会用多少分钟」，
/// 真正的分钟数在点下去时按当时时间现算。
fn arm_suggestion_refresh(live: &Rc<RefCell<InstantLive>>, weak: &Weak<PopupWindow>) {
    let weak = weak.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(SUGGESTION_REFRESH_SECS),
        move || {
            if let Some(popup) = weak.upgrade() {
                apply_suggestion(&popup);
            }
        },
    );
    live.borrow_mut().timers.push(timer);
}

fn arm_instant_repeat(live: &Rc<RefCell<InstantLive>>, weak: &Weak<PopupWindow>) {
    let minutes = live.borrow().repeat_minutes;
    if minutes == 0 {
        return;
    }
    let timer = slint::Timer::default();
    let live_timer = live.clone();
    let weak = weak.clone();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(u64::from(minutes) * 60),
        move || {
            if let Some(popup) = weak.upgrade() {
                focus_window(popup.window());
                pin_popup(popup.window());
            }
            let guard = live_timer.borrow();
            guard.log.log("INFO", "立即弹窗未关闭，再次响铃");
            let _ = guard.player.play_reminder(true, "");
        },
    );
    live.borrow_mut().timers.push(timer);
}

fn arm_instant_reposition(weak: Weak<PopupWindow>, placement: Placement) {
    for delay in [80u64, 280] {
        let weak = weak.clone();
        slint::Timer::single_shot(Duration::from_millis(delay), move || {
            if let Some(popup) = weak.upgrade() {
                place_window(popup.window(), placement);
                pin_popup(popup.window());
            }
        });
    }
}

fn apply_instant_theme(popup: &PopupWindow, mode: ThemeMode) {
    let dark = match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => crate::system_theme::detect_dark(),
    };
    Theme::get(popup).set_dark(dark);
}

fn notify_instant(title: &str, body: &str, when_text: &str) {
    let title = title.to_string();
    let body = if body.trim().is_empty() {
        when_text.to_string()
    } else {
        body.to_string()
    };
    let _ = thread::Builder::new()
        .name("popup-notify".into())
        .spawn(move || {
            if let Err(error) = crate::notify::dispatch(&title, &body) {
                eprintln!("通知未送达：{error}");
            }
        });
}

fn autoclose_ms() -> Option<u64> {
    let text = std::env::var("REMINDER_POPUP_AUTOCLOSE_MS").ok()?;
    let ms = text.parse::<u64>().ok()?;
    (ms > 0).then_some(ms)
}

fn mark_popup_ready() {
    let Ok(path) = std::env::var("REMINDER_POPUP_READY_FILE") else {
        return;
    };
    let _ = fs::write(path, std::process::id().to_string());
}

fn mark_popup_done(text: &str) {
    let Ok(path) = std::env::var("REMINDER_POPUP_DONE_FILE") else {
        return;
    };
    let _ = fs::write(path, text);
}

#[cfg(test)]
mod instant_popup_fields {
    use super::*;

    /// 选中行的纵向偏移必须和 main-window.slint 的行高保持一致：
    /// 分组标题首组 35、其余 39，行 56，内容顶边距 4。
    /// 两边一旦不同步，键盘导航的滚动定位就会差出大半行。
    #[test]
    fn selected_row_offset_matches_the_layout_constants() {
        let row = |first: bool| ReminderRow {
            group_first: first,
            ..row_template()
        };
        // 全是普通行：每行 56。
        let rows: Vec<ReminderRow> = (0..3).map(|_| row(false)).collect();
        assert_eq!(selected_row_offset(&rows, 0), 4.0);
        assert_eq!(selected_row_offset(&rows, 1), 60.0);
        assert_eq!(selected_row_offset(&rows, 2), 116.0);

        // 第二行起是新分组：标题高度也算进偏移。
        let rows: Vec<ReminderRow> = vec![row(true), row(false), row(true), row(false)];
        assert_eq!(
            selected_row_offset(&rows, 1),
            95.0,
            "顶距 4 + 首组标题 35 + 第一行 56"
        );
        assert_eq!(
            selected_row_offset(&rows, 3),
            246.0,
            "再 + 第二行 56 + 第二个标题 39 + 第三行 56"
        );

        // 越界下标夹回最后一行。
        let rows: Vec<ReminderRow> = (0..2).map(|_| row(false)).collect();
        assert_eq!(selected_row_offset(&rows, 99), 60.0);
    }

    fn row_template() -> ReminderRow {
        ReminderRow {
            id: "a".into(),
            title: "t".into(),
            summary: String::new().into(),
            when_text: String::new().into(),
            fired_at_text: String::new().into(),
            scheduled_text: String::new().into(),
            distance_text: String::new().into(),
            badge: String::new().into(),
            badge_kind: String::new().into(),
            selected: false,
            checked: false,
            todo: false,
            todo_done: false,
            sound_on: false,
            is_last_in_group: true,
            deleted_at_text: String::new().into(),
            group: String::new().into(),
            group_label: String::new().into(),
            group_count: String::new().into(),
            group_first: false,
            tag: String::new().into(),
            tag_color: slint::Color::from_argb_u8(0, 0, 0, 0),
            priority_text: String::new().into(),
            priority_kind: String::new().into(),
        }
    }

    /// 空态提示要说出是谁在筛，并给出对应的解除办法。
    #[test]
    fn empty_list_text_explains_what_is_filtering() {
        // 回收站：空与不空两种说法。
        assert!(empty_list_text(true, 0, 0, "", None, "all", false).starts_with("回收站是空的"));
        assert!(empty_list_text(true, 3, 0, "", None, "all", false).contains("没有匹配"));

        // 一条都没有：引导去新建，不谈筛选。
        assert!(empty_list_text(false, 0, 0, "", None, "all", false).contains("新建提醒"));

        // 只有搜索：说出关键字，并提示 Esc / 清空。
        let text = empty_list_text(false, 0, 5, "报表", None, "all", false);
        assert!(text.contains("搜索“报表”"), "{text}");
        assert!(text.contains("Esc"), "{text}");

        // 只有标签筛选：说标签，提示点标签取消。
        let text = empty_list_text(false, 0, 5, "", Some("工作"), "all", false);
        assert!(text.contains("标签“工作”"), "{text}");
        assert!(text.contains("点标签名"), "{text}");

        // 只有分组筛选：分组名要按当前排列方式翻译成人话。
        let text = empty_list_text(false, 0, 5, "", None, "pending", false);
        assert!(text.contains("分组“即将触发”"), "{text}");
        let text = empty_list_text(false, 0, 5, "", None, "tomorrow", true);
        assert!(text.contains("分组“明天”"), "{text}");

        // 三样一起生效：全列出来，提示也齐。
        let text = empty_list_text(false, 0, 5, " 报表 ", Some("工作"), "pending", false);
        assert!(text.contains("搜索“报表”"), "{text}");
        assert!(text.contains("标签“工作”"), "{text}");
        assert!(text.contains("分组“即将触发”"), "{text}");
        assert!(text.contains("Esc"), "{text}");
        assert!(text.contains("点分组标题"), "{text}");

        // 什么都没筛：保持原来的那句话。
        assert_eq!(
            empty_list_text(false, 0, 5, "", None, "all", false),
            "没有匹配的提醒"
        );
    }

    #[test]
    fn instant_notice_fills_the_same_popup_fields() {
        i_slint_backend_testing::init_no_event_loop();
        let popup = PopupWindow::new().expect("弹窗应能构造");
        let notice = instant_notice("构建完成", "流水线已通过", false, 0);
        apply_notice_fields(&popup, &notice, 10, 5, 1);
        assert_eq!(popup.get_heading().as_str(), "构建完成");
        assert_eq!(popup.get_body().as_str(), "流水线已通过");
        assert_eq!(popup.get_window_title().as_str(), "提醒 — 构建完成");
        assert_eq!(popup.get_kicker().as_str(), "提醒");
        assert!(popup.get_when_text().starts_with("今天 "));
        assert!(!popup.get_snooze_blocked());
        assert_eq!(popup.get_custom_minutes().as_str(), "10");
        assert_eq!(popup.get_repeat_minutes(), 5);
        assert_eq!(popup.get_stack_count(), 1);
        assert!(notice.instant);
        assert!(
            !popup.get_can_complete(),
            "立即弹窗背后没有已存的提醒，不该出现「已完成」按钮"
        );

        // 真实到期弹窗（背后有落库的提醒）：按钮出现。
        let mut due_notice = instant_notice("构建完成", "流水线已通过", false, 0);
        due_notice.instant = false;
        due_notice.id = "real-id".into();
        apply_notice_fields(&popup, &due_notice, 10, 5, 1);
        assert!(popup.get_can_complete(), "到期弹窗应有「已完成」按钮");

        let again = instant_notice("构建完成", "流水线已通过", true, 0);
        apply_notice_fields(&popup, &again, 10, 5, 1);
        assert_eq!(popup.get_kicker().as_str(), "稍后提醒 · 第 1 次");
        assert!(popup.get_is_snooze());

        // 「下次再提醒」的推荐值必须真的写进弹窗，否则那一行会退回成默认文案。
        assert!(
            popup.get_next_time_label().contains(':'),
            "推荐时刻要带具体钟点：{}",
            popup.get_next_time_label()
        );
        assert!(
            popup.get_next_time_basis().starts_with("依据："),
            "要写清计算依据：{}",
            popup.get_next_time_basis()
        );
    }

    /// 到期自动执行在弹窗上的三种显示：成功收起按钮、失败保留按钮可重试、未执行显示提示。
    #[test]
    fn popup_reflects_auto_action_states() {
        i_slint_backend_testing::init_no_event_loop();
        let popup = PopupWindow::new().expect("弹窗应能构造");
        let mut notice = instant_notice("跑日报", "", false, 0);
        notice.action = Some(reminder_core::ReminderAction::OpenUrl {
            url: "https://example.com".into(),
        });
        notice.action_auto = true;

        notice.action_auto_result = Some(Ok("已在浏览器里打开".into()));
        apply_notice_fields(&popup, &notice, 10, 5, 1);
        assert_eq!(
            popup.get_action_label().as_str(),
            "",
            "已自动执行就不该再给按钮"
        );
        assert!(popup.get_action_text().contains("已自动执行"));
        assert!(popup.get_action_text().contains("浏览器"));

        notice.action_auto_result = Some(Err("无法启动 xdg-open".into()));
        apply_notice_fields(&popup, &notice, 10, 5, 1);
        assert_eq!(popup.get_action_label().as_str(), "打开网址");
        assert!(popup.get_action_text().contains("自动执行失败"));
        assert!(popup.get_action_text().contains("xdg-open"));

        notice.action_auto_result = None;
        apply_notice_fields(&popup, &notice, 10, 5, 1);
        assert_eq!(popup.get_action_label().as_str(), "打开网址");
        assert!(popup.get_action_text().contains("到期自动执行"));
        assert!(popup.get_action_text().contains("https://example.com"));
    }

    /// 快速添加分流：带时间档走提醒，纯文字走待办；标题里的时间档要被剥掉。
    #[test]
    fn quick_input_routes_by_trailing_token() {
        use chrono::TimeZone as _;
        let now = Local
            .with_ymd_and_hms(2026, 10, 27, 12, 0, 0)
            .single()
            .unwrap();
        let (title, minutes) = parse_quick_input("喂猫 5m", now);
        assert_eq!(title, "喂猫");
        assert_eq!(minutes, Some(5));
        let (title, minutes) = parse_quick_input("整理文档 1h", now);
        assert_eq!(title, "整理文档");
        assert_eq!(minutes, Some(60));
        let (title, minutes) = parse_quick_input("交表 2d", now);
        assert_eq!(minutes, Some(60 * 24 * 2));
        assert_eq!(title, "交表");
        // 纯数字按分钟算。
        let (_, minutes) = parse_quick_input("起身活动 45", now);
        assert_eq!(minutes, Some(45));
        // 钟点档按到点的分钟差算（内部走 minutes_until_next，过了点顺延明天）。
        let (_, minutes) = parse_quick_input("开会 21:30", now);
        assert_eq!(minutes, Some(9 * 60 + 30));
        // 没有档位：整句是待办标题。
        let (title, minutes) = parse_quick_input("买猫粮", now);
        assert_eq!(title, "买猫粮");
        assert_eq!(minutes, None);
        // 只有一个词、结尾是数字：那是标题，不是时长。
        let (title, minutes) = parse_quick_input("买2瓶水", now);
        assert_eq!(title, "买2瓶水");
        assert_eq!(minutes, None);
    }

    /// 撤销恢复：只还原删除时间戳仍匹配的条目，手动恢复过的不动。
    #[test]
    fn restore_deleted_batch_only_touches_matching_entries() {
        let mut reminders = vec![
            one_reminder_for_undo("a", Some(111)),
            one_reminder_for_undo("b", Some(111)),
            one_reminder_for_undo("c", None),
        ];
        let restored = restore_deleted_batch(
            &mut reminders,
            &["a".into(), "b".into(), "c".into(), "missing".into()],
            111,
        );
        assert_eq!(restored, 2, "a、b 是这一批应恢复，c 本来就不在回收站");
        assert_eq!(reminders[0].deleted_at_ms, None);
        assert_eq!(reminders[1].deleted_at_ms, None);
        assert_eq!(reminders[2].deleted_at_ms, None);
        let touched = restore_deleted_batch(&mut reminders, &["a".into()], 111);
        assert_eq!(touched, 0, "已经恢复过的条目不该再被改");
    }

    fn one_reminder_for_undo(id: &str, deleted_at_ms: Option<i64>) -> Reminder {
        let mut draft = Draft::blank();
        draft.title = "撤销测试".into();
        draft.minutes = "5".into();
        let mut reminder =
            reminder_core::build_reminder(&draft, None, Local::now(), 0).expect("测试提醒应能构造");
        reminder.id = id.to_string();
        reminder.deleted_at_ms = deleted_at_ms;
        reminder
    }

    /// 收件箱模型：签一条少一条、签完清空，紧急与标签色要原样带到行上。
    #[test]
    fn inbox_rows_shrink_as_each_is_acknowledged() {
        i_slint_backend_testing::init_no_event_loop();
        let popup = PopupWindow::new().expect("弹窗应能构造");
        let model = Rc::new(VecModel::from(vec![
            InboxRow {
                id: "a".into(),
                title: "第一个".into(),
                when_text: "今天 09:00".into(),
                tag_color: slint::Color::from_rgb_u8(0x17, 0x5C, 0xD3),
                urgent: false,
            },
            InboxRow {
                id: "b".into(),
                title: "第二个".into(),
                when_text: "今天 09:05".into(),
                tag_color: slint::Color::from_argb_u8(0, 0, 0, 0),
                urgent: true,
            },
        ]));
        popup.set_inbox_rows(ModelRc::from(model.clone()));
        assert_eq!(popup.get_inbox_rows().row_count(), 2);

        model.remove(0);
        assert_eq!(popup.get_inbox_rows().row_count(), 1, "签掉一条应少一条");
        let left = popup
            .get_inbox_rows()
            .row_data(0)
            .expect("签完一条后应还有一行");
        assert_eq!(left.id, "b");
        assert!(left.urgent, "紧急标记要带到行上");
        assert_eq!(
            left.tag_color,
            slint::Color::from_argb_u8(0, 0, 0, 0),
            "没有标签的行给透明色，界面不画色条"
        );

        model.set_vec(Vec::new());
        assert_eq!(popup.get_inbox_rows().row_count(), 0, "全部签完应清空");
    }

    /// 弹窗高度常量必须和 popup.slint 里的窗口高度一致：
    /// 弹窗是在显示之前就按这些常量算好位置的，差一点就会落在错的地方。
    #[test]
    fn popup_size_constants_match_the_slint_file() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/ui/popup.slint");
        let text = std::fs::read_to_string(path).expect("读不到 ui/popup.slint");
        for (value, label) in [
            (POPUP_HEIGHT, "正常高度"),
            (POPUP_HEIGHT_BLOCKED, "次数用完的高度"),
            (POPUP_HEIGHT_INBOX, "收件箱高度"),
        ] {
            assert!(
                text.contains(&format!("{value}px")),
                "popup.slint 里找不到 {label} {value}px"
            );
        }
    }

    /// 日期快捷档：今天 / 明天 / 后天三档，跨过零点也跟着走，「已过去」要报警。
    #[test]
    fn date_helpers_cover_today_tomorrow_and_past() {
        use chrono::TimeZone as _;
        let now = Local
            .with_ymd_and_hms(2026, 10, 23, 23, 6, 0)
            .single()
            .unwrap();
        let chips = date_chips(now);
        assert_eq!(chips.len(), 3);
        assert!(chips[0].starts_with("今天 10-23"), "{:?}", chips);
        assert!(chips[1].starts_with("明天 10-24"), "{:?}", chips);
        assert!(chips[2].starts_with("后天 10-25"), "{:?}", chips);

        let (index, hint, warn) = date_status("2026-10-24", now);
        assert_eq!(index, 1);
        assert!(hint.starts_with("明天"), "{hint}");
        assert!(!warn);

        let (index, hint, warn) = date_status("2026-10-20", now);
        assert_eq!(index, -1);
        assert!(hint.starts_with("已过去"), "{hint}");
        assert!(warn, "过去的日期要标成警示色");

        let (index, hint, warn) = date_status("2026/10/24", now);
        assert_eq!(index, -1);
        assert!(hint.contains("YYYY-MM-DD"), "{hint}");
        assert!(warn);
    }

    /// 时间快捷档：过了点的自动翻到「明晚 / 明早」，不再给出已经过去的时间。
    #[test]
    fn at_chips_roll_past_times_to_tomorrow() {
        use chrono::TimeZone as _;
        // 早上 8 点：09:00 还没到，三档全落在今天。
        let morning = Local
            .with_ymd_and_hms(2026, 10, 23, 8, 0, 0)
            .single()
            .unwrap();
        let chips = at_chips(morning);
        assert_eq!(chips[0], "今晚 20:00", "{chips:?}");
        assert_eq!(chips[1], "今晚 21:00", "{chips:?}");
        assert_eq!(chips[2], "今早 09:00", "{chips:?}");

        // 上午 9 点半：09:00 已过 → 那一档自动翻到明早。
        let late = Local
            .with_ymd_and_hms(2026, 10, 23, 9, 30, 0)
            .single()
            .unwrap();
        assert_eq!(at_chips(late)[2], "明早 09:00");
        assert_eq!(next_clock_date(late, 9, 0), "2026-10-24");

        // 晚上 10 点半：20:00 / 21:00 都过了 → 明晚。
        let night = Local
            .with_ymd_and_hms(2026, 10, 23, 22, 30, 0)
            .single()
            .unwrap();
        let chips = at_chips(night);
        assert_eq!(chips[0], "明晚 20:00", "{chips:?}");
        assert_eq!(chips[1], "明晚 21:00", "{chips:?}");
        assert_eq!(next_clock_date(night, 20, 0), "2026-10-24");

        // 快速添加那两档同样要翻：「今晚 20:00」过了 20 点就是「明晚 20:00」。
        let (evening, morning) = quick_clock_labels(night);
        assert_eq!(evening, "明晚 20:00");
        assert_eq!(morning, "明早 9:00");
        // 上午十点：两档都还在今天。
        let daytime = Local
            .with_ymd_and_hms(2026, 10, 23, 10, 0, 0)
            .single()
            .unwrap();
        let (evening, morning) = quick_clock_labels(daytime);
        assert_eq!(evening, "今晚 20:00");
        assert_eq!(morning, "明早 9:00");
    }

    /// 导入浏览器要能列出可导入的文件：以前一律按音频过滤，.json / .ics 永远列不出来，
    /// 「选择要导入的 JSON 文件」这个入口因此是空的。
    #[test]
    fn importable_files_are_json_and_ics_only() {
        assert!(is_importable(Path::new("/tmp/reminders.json")));
        assert!(is_importable(Path::new("/tmp/cal.ICS")));
        assert!(!is_importable(Path::new("/tmp/chime.wav")));
        assert!(!is_importable(Path::new("/tmp/notes.txt")));
        assert!(!is_importable(Path::new("/tmp/noext")));

        // 铃声模式仍只看音频，两种用途不能混。
        assert!(is_audio(Path::new("/tmp/chime.wav")));
        assert!(!is_audio(Path::new("/tmp/reminders.json")));
    }

    /// 只记录模式下，掺了紧急提醒的那批里，非紧急的也必须被记下来而不是丢掉。
    #[test]
    fn record_mode_keeps_non_urgent_notices_even_when_one_is_urgent() {
        let notice = |id: &str, urgent: bool| Notice {
            id: id.into(),
            title: format!("提醒{id}"),
            body: String::new(),
            when_text: String::new(),
            note: String::new(),
            sound_enabled: false,
            sound_path: String::new(),
            snooze: false,
            snooze_count: 0,
            kind_label: String::new(),
            late: false,
            missed: 0,
            tag: String::new(),
            priority_label: String::new(),
            priority_kind: String::new(),
            urgent,
            snooze_left: None,
            action: None,
            action_auto: false,
            action_auto_result: None,
            instant: false,
        };
        // 一条紧急 + 两条非紧急：两条非紧急的必须进 recorded。
        let (urgent, recorded) = split_record_mode(vec![
            notice("1", false),
            notice("2", true),
            notice("3", false),
        ]);
        assert_eq!(urgent.len(), 1);
        assert_eq!(urgent[0].id, "2");
        assert_eq!(
            recorded.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec!["1", "3"],
            "非紧急的不能被紧急的挤掉"
        );
        assert!(recorded.iter().all(|n| n.late && !n.note.is_empty()));

        // 全都不紧急：仍然全部记录，一条不弹。
        let (urgent, recorded) = split_record_mode(vec![notice("1", false), notice("2", false)]);
        assert!(urgent.is_empty());
        assert_eq!(recorded.len(), 2);

        // 全都是紧急：照常全弹，不记录。
        let (urgent, recorded) = split_record_mode(vec![notice("1", true)]);
        assert_eq!(urgent.len(), 1);
        assert!(recorded.is_empty());
    }

    /// 「今晚 20:00」这类快速档在 20 点之后不能再算成 1 分钟后。
    #[test]
    fn minutes_until_next_rolls_over_instead_of_clamping_to_one() {
        use chrono::TimeZone as _;
        let night = Local
            .with_ymd_and_hms(2026, 10, 23, 23, 6, 0)
            .single()
            .unwrap();
        // 旧算法：到今天 9 点已是负数被夹成 1，再硬加一天 → 1441 分钟（明天 09:07）。
        assert_eq!(
            minutes_until(night, 0, 9, 0),
            -14 * 60 - 6,
            "今天 09:00 已过去"
        );
        assert_eq!(
            minutes_until_next(night, 9, 0),
            9 * 60 + 54,
            "23:06 到明天 09:00 应是 594 分钟"
        );
        let morning = Local
            .with_ymd_and_hms(2026, 10, 23, 7, 0, 0)
            .single()
            .unwrap();
        assert_eq!(minutes_until_next(morning, 20, 0), 13 * 60);
    }
}
