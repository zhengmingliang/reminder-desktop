//! 托盘菜单的「点外面就关掉」。
//!
//! 菜单是 override-redirect 的弹出窗口：它不会拿到焦点，窗口管理器也不会替它盯着
//! 外部点击，所以 Slint / winit 这一层完全收不到「用户在别处点了一下」的事件。
//! 结果就是菜单弹出来之后只能靠点菜单自己的条目关掉。
//!
//! 在 X11 上，我们不要用 `XGrabPointer` 抢占指针：那样会把菜单自己的点击事件也截走，
//! 导致菜单项的 `TouchArea.clicked` 收不到。代替方案是监听根窗口上的 XI2 RawButton
//! 事件，并在事件到达时查询当前指针位置；只有点到了菜单外面才关闭菜单，菜单内点击
//! 仍由 Slint / winit 正常处理。
//!
//! 平台差异：
//! - X11：走 XI2 RawButton 监听路径，不抢指针。
//! - Wayland 或 XI2 不可用时：这里返回「不支持」，由调用方退回到「菜单失焦就关」的软路径。

use std::sync::mpsc::{Receiver, Sender, TryRecvError};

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
    /// 判断点是否位于菜单内。
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

/// 监听器状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchStatus {
    Pending,
    OutsideClick,
    Unavailable,
}

/// 监听器对外暴露的控制端。
pub struct OutsideClickWatch {
    stop: Sender<()>,
    events: Receiver<WatchStatus>,
}

impl OutsideClickWatch {
    /// 读取监听状态（非阻塞）。线程退出或通道断开都视为不可用。
    pub fn poll(&self) -> WatchStatus {
        match self.events.try_recv() {
            Ok(status) => status,
            Err(TryRecvError::Empty) => WatchStatus::Pending,
            Err(TryRecvError::Disconnected) => WatchStatus::Unavailable,
        }
    }

    /// 菜单关掉之后调用，结束监听线程。
    pub fn stop(&self) {
        let _ = self.stop.send(());
    }
}

impl Drop for OutsideClickWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 开始监听菜单外的点击。平台或 XI2 不支持时返回 None，调用方应退回软路径。
pub fn watch(rect: MenuRect) -> Option<OutsideClickWatch> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // 纯 Wayland 会话没有 X 服务器可用，无法使用 XI2 监听。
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
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xinput::{ConnectionExt as _, Device, EventMask, XIEventMask};

    let (connection, screen_num) = x11rb::connect(None).ok()?;
    let screen = connection.setup().roots.get(screen_num)?;
    let root = screen.root;
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (events_tx, events_rx) = mpsc::channel::<WatchStatus>();

    let version_ok = connection
        .xinput_xi_query_version(2, 2)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some();
    if !version_ok {
        return None;
    }

    let subscribed = connection
        .xinput_xi_select_events(
            root,
            &[EventMask {
                deviceid: Device::ALL_MASTER.into(),
                mask: vec![
                    XIEventMask::RAW_BUTTON_PRESS,
                    XIEventMask::RAW_BUTTON_RELEASE,
                ],
            }],
        )
        .ok()
        .is_some_and(|cookie| cookie.check().is_ok());
    if !subscribed {
        return None;
    }

    thread::Builder::new()
        .name("tray-menu-outside-click".into())
        .spawn(move || loop {
            match stop_rx.try_recv() {
                Ok(()) => break,
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {}
            }
            let event = match connection.poll_for_event() {
                Ok(Some(event)) => event,
                Ok(None) => {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(_) => {
                    let _ = events_tx.send(WatchStatus::Unavailable);
                    break;
                }
            };
            use x11rb::protocol::Event;
            match event {
                Event::XinputRawButtonPress(_) | Event::XinputRawButtonRelease(_) => {
                    match xinput_click_outside(&connection, root, rect) {
                        Ok(true) => {
                            let _ = events_tx.send(WatchStatus::OutsideClick);
                            break;
                        }
                        Ok(false) => {}
                        Err(()) => {
                            let _ = events_tx.send(WatchStatus::Unavailable);
                            break;
                        }
                    }
                }
                _ => {}
            }
        })
        .ok()?;

    Some(OutsideClickWatch {
        stop: stop_tx,
        events: events_rx,
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xinput_click_outside<C>(
    connection: &C,
    root: x11rb::protocol::xproto::Window,
    rect: MenuRect,
) -> Result<bool, ()>
where
    C: x11rb::connection::Connection + x11rb::protocol::xproto::ConnectionExt + ?Sized,
{
    let reply = connection
        .query_pointer(root)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?;
    if !reply.same_screen {
        return Err(());
    }
    Ok(!rect.contains(i32::from(reply.root_x), i32::from(reply.root_y)))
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

    /// XI2 监听不应该抢指针：菜单里、菜单外的事件都应由 Slint / winit 正常处理，
    /// 我们只观察「点击是否落在菜单外」并在该时机关闭菜单。
    ///
    /// 所以这里的断言改为：监听开启后，另一条连接仍然能抓到指针；关闭监听后也不应
    /// 造成额外的全局阻塞。
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn xi2_watch_does_not_grab_pointer() {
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

        // 基线：不论监听器是否开启，另一客户端都应可抓到指针；我们不吞掉输入。
        let Some(watch) = watch(MenuRect {
            x: 40,
            y: 40,
            width: 200,
            height: 200,
        }) else {
            eprintln!("watch 未启用（可能是 Wayland），跳过");
            return;
        };
        std::thread::sleep(Duration::from_millis(150));

        let grabbed = try_grab();
        assert_eq!(
            grabbed,
            Some(GrabStatus::SUCCESS),
            "XI2 监听必须不抢指针，否则菜单项点击会被吞掉（实际 {:?}）",
            grabbed
        );
        let _ = connection.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = connection.flush();

        watch.stop();
        drop(watch);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            try_grab(),
            Some(GrabStatus::SUCCESS),
            "停止监听后仍然不能留下全局抓取副作用"
        );
        let _ = connection.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = connection.flush();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn xi2_watch_detects_click_outside_but_ignores_click_inside() {
        if std::env::var_os("REMINDER_X11_TESTS").is_none() {
            eprintln!("设置 REMINDER_X11_TESTS=1 后在隔离的 X11/Xvfb 会话中运行");
            return;
        }

        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt as _;

        let (connection, screen_num) =
            x11rb::connect(None).expect("测试要求可用的隔离 X11 display");
        let root = connection.setup().roots[screen_num].root;
        let watch = watch(MenuRect {
            x: 40,
            y: 40,
            width: 200,
            height: 200,
        })
        .expect("隔离 X11 display 必须支持 XI2 RawButton");

        connection
            .warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 80, 80)
            .expect("warp pointer")
            .check()
            .expect("warp pointer request");
        connection.flush().expect("flush pointer warp");
        std::thread::sleep(Duration::from_millis(80));
        fake_click(&connection, root, 80, 80);
        let inside_deadline = std::time::Instant::now() + Duration::from_millis(150);
        while std::time::Instant::now() < inside_deadline {
            assert_eq!(watch.poll(), WatchStatus::Pending, "菜单内点击不应关闭菜单");
            std::thread::sleep(Duration::from_millis(10));
        }

        connection
            .warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 500, 500)
            .expect("warp pointer")
            .check()
            .expect("warp pointer request");
        connection.flush().expect("flush pointer warp");
        std::thread::sleep(Duration::from_millis(80));
        fake_click(&connection, root, 500, 500);

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline && watch.poll() == WatchStatus::Pending {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            watch.poll(),
            WatchStatus::OutsideClick,
            "菜单外点击应通知关闭"
        );
        watch.stop();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn fake_click(connection: &x11rb::rust_connection::RustConnection, root: u32, x: i16, y: i16) {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;

        for event_type in [BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT] {
            connection
                .xtest_fake_input(event_type, 1, x11rb::CURRENT_TIME, root, x, y, 0)
                .expect("XTest fake input")
                .check()
                .expect("XTest fake input request");
        }
        connection.flush().expect("flush fake click");
    }

    #[test]
    fn watch_poll_distinguishes_events_and_listener_failure() {
        let (event_tx, event_rx) = mpsc::channel();
        let watch = OutsideClickWatch {
            stop: mpsc::channel().0,
            events: event_rx,
        };
        assert_eq!(watch.poll(), WatchStatus::Pending);
        event_tx.send(WatchStatus::OutsideClick).unwrap();
        assert_eq!(watch.poll(), WatchStatus::OutsideClick);
        event_tx.send(WatchStatus::Unavailable).unwrap();
        assert_eq!(watch.poll(), WatchStatus::Unavailable);
        assert_eq!(watch.poll(), WatchStatus::Pending);

        drop(event_tx);
        assert_eq!(watch.poll(), WatchStatus::Unavailable);
    }
}
