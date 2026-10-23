//! `--popup`：马上弹出一条提醒，命令本身不等待用户关掉窗口。
//!
//! 界面已经在跑时，把请求写进 `popup.request`，由那个进程用同一套弹窗显示。
//! 没有界面时，拉起一个脱离本进程的 `--popup-run`，本进程打印一行后退出。
//! 这样脚本和 MCP 客户端都不会被弹窗堵住。

use std::fs;
use std::io::IsTerminal;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use reminder_core::default_data_dir;
use reminder_core::instant::{self, InstantPopup};

use crate::instance;

static REAPER_STARTED: AtomicBool = AtomicBool::new(false);
static REAPER: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// 执行 `--popup` / `popup` / `--popup-run`。`args` 是原始参数（含模式旗标）。
pub fn run(args: &[String]) -> Result<(), String> {
    let parsed = instant::parse_popup_args(args)?;
    if parsed.foreground {
        if dry_run() {
            println!("已弹出提醒：{}", parsed.title);
            return Ok(());
        }
        // 先把这一行打出来，窗口还在时调用方也能从终端确认参数已被接受。
        println!("已弹出提醒：{}", parsed.title);
        return crate::glue::run_instant_popup(&parsed.title, &parsed.body);
    }
    let message = launch(&parsed.title, &parsed.body)?;
    println!("{message}");
    Ok(())
}

/// 弹出一条提醒并返回给调用方看的那一行说明。不进入窗口事件循环。
pub fn launch(title: &str, body: &str) -> Result<String, String> {
    instant::check_text(title, body)?;
    if dry_run() {
        return Ok(format!("已弹出提醒：{title}"));
    }
    let data_dir = default_data_dir();
    fs::create_dir_all(&data_dir).map_err(|error| format!("无法创建数据目录：{error}"))?;
    match instance::try_primary(&data_dir)? {
        // 已经有界面：交给它，避免再开一个窗口进程跟它抢屏幕。
        None => {
            let popup = InstantPopup {
                title: title.to_string(),
                body: body.to_string(),
            };
            instant::append_popup_request(&data_dir.join(instant::POPUP_REQUEST_FILE), &popup)
                .map_err(|error| format!("无法把弹窗交给正在运行的实例：{error}"))?;
            Ok(format!("已弹出提醒：{title}（交由正在运行的实例显示）"))
        }
        Some(lock) => {
            // 锁只用来探测。拿到说明当前没人在跑，马上放开，别挡住随后启动的界面。
            drop(lock);
            spawn_detached(&[
                "--popup-run".to_string(),
                "--title".to_string(),
                title.to_string(),
                "--body".to_string(),
                body.to_string(),
            ])?;
            Ok(format!("已弹出提醒：{title}"))
        }
    }
}

/// 弹窗上的「打开主窗口」：界面在跑就让它现身，否则另起一个。
pub(crate) fn focus_or_launch_main() -> Result<(), String> {
    let data_dir = default_data_dir();
    fs::create_dir_all(&data_dir).map_err(|error| format!("无法创建数据目录：{error}"))?;
    match instance::try_primary(&data_dir)? {
        None => {
            fs::write(data_dir.join("show.request"), b"1\n")
                .map_err(|error| format!("无法请求打开主窗口：{error}"))?;
            Ok(())
        }
        Some(lock) => {
            drop(lock);
            spawn_detached(&[])
        }
    }
}

/// `REMINDER_POPUP_DRY_RUN=1` 时只走参数与输出，不创建窗口。给没有显示器的自测用。
pub(crate) fn dry_run() -> bool {
    std::env::var("REMINDER_POPUP_DRY_RUN")
        .ok()
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// 启动一个不占用本进程标准输入输出的子进程。
///
/// 标准输出一律断开：父进程若被管道接走（脚本、MCP），子进程继承管道会让
/// 父进程退出后读取端一直等。标准错误只在真正的终端上继承，方便人眼看到失败原因。
fn spawn_detached(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| format!("找不到程序自身：{error}"))?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if !std::io::stderr().is_terminal() {
        command.stderr(Stdio::null());
    }
    // 脱离当前进程组，父进程退出不会把弹窗一起带走。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let child = command
        .spawn()
        .map_err(|error| format!("无法启动弹窗进程：{error}"))?;
    track(child);
    Ok(())
}

/// 记下子进程，稍后回收，避免 MCP 这种长驻进程留下僵尸。
/// 命令行那次调用会马上 `process::exit`，线程随之结束，子进程由系统领养。
fn track(child: Child) {
    {
        let mut kids = REAPER.lock().unwrap_or_else(|error| error.into_inner());
        kids.push(child);
        reap_finished(&mut kids);
    }
    ensure_reaper();
}

fn ensure_reaper() {
    if REAPER_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let spawned = thread::Builder::new()
        .name("popup-reap".into())
        .spawn(|| loop {
            thread::sleep(Duration::from_millis(200));
            let mut kids = REAPER.lock().unwrap_or_else(|error| error.into_inner());
            reap_finished(&mut kids);
        })
        .is_ok();
    if !spawned {
        REAPER_STARTED.store(false, Ordering::SeqCst);
    }
}

fn reap_finished(kids: &mut Vec<Child>) {
    kids.retain_mut(|child| match child.try_wait() {
        Ok(None) => true,
        Ok(Some(_)) | Err(_) => false,
    });
}
