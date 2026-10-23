//! 托盘菜单的「点外面就关掉」。
//!
//! 菜单是 override-redirect 的弹出窗口：它不会拿到焦点，窗口管理器也不会替它盯着
//! 外部点击，所以 Slint / winit 这一层完全收不到「用户在别处点了一下」的事件。
//! 结果就是菜单弹出来之后只能靠点菜单自己的条目关掉。
//!
//! 做法是经典的弹出菜单套路：用 `XGrabPointer` 独占指针。抓取期间所有按键事件都会
//! 先送到我们指定的窗口；只要按下的点不在菜单矩形里，就主动关掉菜单并释放抓取。
//! 抓取本身还会让菜单在鼠标移出时保持 hover 状态，和系统原生菜单一致。
//!
//! 平台差异：
//! - X11：走上面的抓取路径。
//! - Wayland：协议不允许客户端抢指针，这里直接返回「不支持」，由调用方退回到
//!   「菜单失焦就关」这条软路径。

use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

#[cfg(all(unix, not(target_os = "macos")))]
use std::sync::mpsc;
#[cfg(all(unix, not(target_os = "macos")))]
use std::thread;
#[cfg(all(unix, not(target_os = "macos")))]
use std::time::Duration;

/// 菜单矩形（根窗口坐标，物理像素）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl MenuRect {
    /// 点在不在菜单里。只有 X11 的抓取路径会问它；其它平台保留定义给测试与后续复用。
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

/// 监听器对外暴露的控制端。
pub struct OutsideClickWatch {
    stop: Sender<()>,
    /// 关闭信号：菜单该收起来了。用一个共享标志 + 通道，避免重复触发。
    closed: Arc<Mutex<Receiver<()>>>,
}

impl OutsideClickWatch {
    /// 是否收到了「点在外面」的通知（非阻塞）。
    pub fn take_outside_click(&self) -> bool {
        let guard = match self.closed.lock() {
            Ok(guard) => guard,
            Err(error) => error.into_inner(),
        };
        let mut hit = false;
        while guard.try_recv().is_ok() {
            hit = true;
        }
        hit
    }

    /// 菜单关掉之后调用，结束监听线程并释放指针抓取。
    pub fn stop(&self) {
        let _ = self.stop.send(());
    }
}

impl Drop for OutsideClickWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 开始监听菜单外的点击。返回 None 表示当前平台做不了（Wayland），
/// 调用方应当退回「失焦即关」的软路径。
pub fn watch(rect: MenuRect) -> Option<OutsideClickWatch> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // 纯 Wayland 会话没有 X 服务器可用，抢指针这条路走不通。
        if std::env::var_os("WAYLAND_DISPLAY").is_some() && std::env::var_os("DISPLAY").is_none() {
            return None;
        }
        start_x11(rect)
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let _ = rect;
        None
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn start_x11(rect: MenuRect) -> Option<OutsideClickWatch> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, GrabMode, GrabStatus};

    let (connection, screen_num) = x11rb::connect(None).ok()?;
    let screen = connection.setup().roots.get(screen_num)?;
    let root = screen.root;
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (closed_tx, closed_rx) = mpsc::channel::<()>();
    let closed = Arc::new(Mutex::new(closed_rx));

    let spawned = thread::Builder::new()
        .name("tray-menu-outside-click".into())
        .spawn(move || {
            // 抓取指针：所有按键事件都先送到 root。owner_events=false 让我们能拿到
            // 全局坐标，不必关心点在哪个子窗口上。
            let grabbed = connection
                .grab_pointer(
                    false,
                    root,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| reply.status == GrabStatus::SUCCESS)
                .unwrap_or(false);
            if !grabbed {
                // 抓不到就别假装能监听：让调用方知道这条路失败，退回软路径。
                let _ = closed_tx.send(());
                return;
            }
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                let event = match connection.poll_for_event() {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(_) => break,
                };
                use x11rb::protocol::Event;
                match event {
                    // 松开在菜单外、按下也在菜单外的，才当作「点外面」。
                    // 只看 ButtonRelease：按下那一刻菜单可能刚因为拖动而移动。
                    Event::ButtonRelease(release) => {
                        if !rect.contains(release.root_x as i32, release.root_y as i32) {
                            let _ = closed_tx.send(());
                            break;
                        }
                    }
                    // 菜单自己被销毁/重映射时也退出，避免抓着指针不放。
                    Event::DestroyNotify(_) => break,
                    _ => {}
                }
            }
            let _ = connection.ungrab_pointer(x11rb::CURRENT_TIME);
        })
        .ok()?;

    if spawned.is_finished() {
        // 线程瞬间结束，说明抓取失败。
        return None;
    }
    Some(OutsideClickWatch {
        stop: stop_tx,
        closed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn rect_contains_is_half_open() {
        let rect = MenuRect {
            x: 100,
            y: 200,
            width: 264,
            height: 292,
        };
        assert!(rect.contains(100, 200), "左上角属于菜单");
        assert!(rect.contains(363, 491), "右下角内侧仍属于菜单");
        assert!(!rect.contains(364, 491), "右边界外一格不属于菜单");
        assert!(!rect.contains(363, 492), "下边界外一格不属于菜单");
        assert!(!rect.contains(99, 200));
        assert!(!rect.contains(0, 0), "左上角之外必须判为外部点击");
    }

    /// 抓取真的生效：抓取期间另一条连接再抓应当失败，释放之后又能抓到。
    ///
    /// 这条比「合成一次点击」更可靠：XTest 的合成事件在 Xvfb / 部分合成器上
    /// 不一定走抓取路径，用它做断言会得到与时好时坏的测试。而「抢不到指针」
    /// 是 X 服务器的确定行为，正好能证明抓取已经挂上。
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn grab_blocks_a_second_client_and_releases_on_stop() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, GrabStatus};

        let Ok((connection, screen_num)) = x11rb::connect(None) else {
            eprintln!("没有 X 服务器，跳过");
            return;
        };
        let Some(screen) = connection.setup().roots.get(screen_num) else {
            eprintln!("没有屏幕，跳过");
            return;
        };
        let root = screen.root;

        let try_grab = || -> Option<GrabStatus> {
            connection
                .grab_pointer(
                    false,
                    root,
                    x11rb::protocol::xproto::EventMask::BUTTON_PRESS,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .ok()?
                .reply()
                .ok()
                .map(|reply| reply.status)
        };

        // 先确认基线：没人抓的时候能抓到，抓完立刻放手。
        if try_grab() != Some(GrabStatus::SUCCESS) {
            eprintln!("当前环境不允许抓指针，跳过");
            return;
        }
        let _ = connection.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = connection.flush();

        let rect = MenuRect {
            x: 40,
            y: 40,
            width: 200,
            height: 200,
        };
        let Some(watch) = watch(rect) else {
            eprintln!("watch 未启用（可能是 Wayland），跳过");
            return;
        };
        // 给监听线程一点时间完成抓取。
        std::thread::sleep(Duration::from_millis(150));

        let blocked = try_grab();
        let blocked_ok = blocked.is_some_and(|status| status != GrabStatus::SUCCESS);
        if !blocked_ok {
            // 万一抓到了，先放掉，避免影响后面的断言逻辑。
            let _ = connection.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = connection.flush();
        }
        assert!(
            blocked_ok,
            "监听生效时别的客户端不该抓到指针（实际 {:?}）",
            blocked
        );

        // 菜单关闭 → 释放抓取 → 别的客户端又能抓到。
        watch.stop();
        drop(watch);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            try_grab(),
            Some(GrabStatus::SUCCESS),
            "菜单关掉后必须把指针放出来，否则整个桌面点不动"
        );
        let _ = connection.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = connection.flush();
    }

    #[test]
    fn take_outside_click_is_idempotent() {
        let (tx, rx) = mpsc::channel::<()>();
        let watch = OutsideClickWatch {
            stop: mpsc::channel().0,
            closed: Arc::new(Mutex::new(rx)),
        };
        assert!(!watch.take_outside_click(), "没有通知时不该误判");
        tx.send(()).unwrap();
        tx.send(()).unwrap();
        assert!(watch.take_outside_click());
        assert!(!watch.take_outside_click(), "同一次通知只消费一次");
    }
}
