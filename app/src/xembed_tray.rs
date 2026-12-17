//! Linux Mint Cinnamon 的面板托盘是 XEmbed（`_NET_SYSTEM_TRAY_S0`），不提供
//! `org.kde.StatusNotifierWatcher`。Slint 自带的托盘走的是后者，所以在 Mint 上没有图标。
//!
//! 托盘选择窗口本身经常是深度 0。用这个深度去 PutImage 会被 X 拒绝，窗口上就只剩创建时
//! 涂上的纯色块。Cinnamon 公布的 32 位视觉嵌进去后又会被合成成近乎纯黑的方块，带 SHAPE
//! 的窗口则停在未映射的插槽里，面板上根本不出现。
//!
//! 这里用根窗口的视觉把铃铛画进图标，背景取屏幕底边最常见的颜色，也就是面板本身的颜色。
//! 方块和面板融在一起，露出来的是铃铛。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as XrandrConnectionExt;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, ImageFormat, PropMode, WindowClass, CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub enum TrayCommand {
    Show,
    Menu(TrayMenuAnchor),
}

/// 外部（界面）发给托盘线程的消息：切换「有稍后提醒」角标、更新悬浮提示。
#[derive(Clone, Debug)]
pub enum TrayIconMsg {
    Badge(bool),
    /// 更新面板悬浮提示（XEmbed 用 _NET_WM_NAME 当 tooltip）。
    Tooltip(String),
}

/// 右键时图标在根窗口上的位置。菜单要在窗口创建前就算好，不能等窗口出现再挪。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayMenuAnchor {
    pub pointer_x: i32,
    pub pointer_y: i32,
    pub icon_x: i32,
    pub icon_y: i32,
    pub icon_w: i32,
    pub icon_h: i32,
    pub screen_w: i32,
    pub screen_h: i32,
    /// Bounds of the monitor containing the icon in virtual-desktop coordinates.
    pub monitor_x: i32,
    pub monitor_y: i32,
    pub monitor_w: i32,
    pub monitor_h: i32,
    pub monitor_scale_milli: u32,
}

const ICON: u16 = 22;
const MIN_ICON: u16 = 16;
const DOCK_TIMEOUT: Duration = Duration::from_secs(3);
/// 停靠前先挪到所有屏幕外面。坐标是 i16，-10000 落在正常多屏布局之外。
/// 窗口管理器一旦把这个窗口收成普通窗口，标题用的就是悬浮提示
/// 「桌面提醒 · 后台运行中」，桌面上就会一直挂着一个缩小的弹窗。
const ICON_PARKED_XY: i16 = -10_000;

fn dock_request(icon: u32, tray: u32, opcode: u32) -> ClientMessageEvent {
    ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: tray,
        type_: opcode,
        data: [x11rb::CURRENT_TIME, 0, icon, 0, 0].into(),
    }
}

/// 注册 XEmbed 托盘图标，等待面板接收图标后返回消息发送端。
pub fn spawn(tx: Sender<TrayCommand>) -> Result<Sender<TrayIconMsg>, String> {
    let (icon_tx, icon_rx) = mpsc::channel::<TrayIconMsg>();
    if !tray_present() {
        return Err("当前会话没有 XEmbed 系统托盘".into());
    }
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = cancel.clone();
    let thread = thread::Builder::new()
        .name("reminder-tray".into())
        .spawn(move || {
            if let Err(error) = tray_loop(tx, icon_rx, ready_tx, thread_cancel) {
                eprintln!("托盘图标退出：{error}");
            }
        })
        .map_err(|error| format!("无法启动托盘线程：{error}"))?;
    match ready_rx.recv_timeout(DOCK_TIMEOUT) {
        Ok(Ok(())) => Ok(icon_tx),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            cancel.store(true, Ordering::Release);
            drop(icon_tx);
            let _ = thread.join();
            Err("XEmbed 托盘图标未获得可见尺寸".into())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = thread.join();
            Err("XEmbed 托盘线程在图标停靠前异常退出".into())
        }
    }
}

fn is_icon_reparent(
    event: &x11rb::protocol::xproto::ReparentNotifyEvent,
    window: u32,
    root: u32,
) -> bool {
    // 只在图标窗口带 override_redirect 时成立：窗口管理器不会先把它收进自己的框。
    // 否则框的 reparent（parent 也不是根窗口）会被当成「面板已经停靠」。
    event.window == window && event.parent != root
}

fn usable_icon_size(width: u16, height: u16) -> bool {
    width >= MIN_ICON && height >= MIN_ICON
}

fn confirm_docked_icon(
    ready: &mut Option<SyncSender<Result<(), String>>>,
    docked: bool,
    configured: bool,
    width: u16,
    height: u16,
) {
    if docked && configured && usable_icon_size(width, height) {
        if let Some(ready) = ready.take() {
            let _ = ready.send(Ok(()));
        }
    }
}

fn tray_present() -> bool {
    let Ok((conn, screen)) = RustConnection::connect(None) else {
        return false;
    };
    tray_owner(&conn, screen).unwrap_or(0) != 0
}

fn tray_owner(conn: &RustConnection, screen: usize) -> Result<u32, String> {
    let name = format!("_NET_SYSTEM_TRAY_S{screen}");
    let atom = intern(conn, &name)?;
    let owner = conn
        .get_selection_owner(atom)
        .map_err(|error| error.to_string())?
        .reply()
        .map_err(|error| error.to_string())?
        .owner;
    Ok(owner)
}

fn tray_loop(
    tx: Sender<TrayCommand>,
    rx: Receiver<TrayIconMsg>,
    ready: SyncSender<Result<(), String>>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(connection) => connection,
        Err(error) => {
            let error = error.to_string();
            let _ = ready.send(Err(error.clone()));
            return Err(error);
        }
    };
    let root = conn.setup().roots[screen_num].root;
    let mut icon = match dock(&conn, screen_num) {
        Ok(icon) => icon,
        Err(error) => {
            let _ = ready.send(Err(error.clone()));
            return Err(error);
        }
    };
    let mut ready = Some(ready);
    loop {
        if cancel.load(Ordering::Acquire) {
            free_pixmap(&conn, &icon);
            let _ = conn.destroy_window(icon.window);
            let _ = conn.flush();
            return Ok(());
        }
        // 先处理界面发来的消息（角标开关），再看有没有 X 事件。
        loop {
            let msg = match rx.try_recv() {
                Ok(msg) => msg,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    free_pixmap(&conn, &icon);
                    let _ = conn.destroy_window(icon.window);
                    let _ = conn.flush();
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Err("XEmbed 托盘启动已取消".into()));
                    }
                    return Ok(());
                }
            };
            match msg {
                TrayIconMsg::Badge(on) => {
                    if icon.badge != on {
                        icon.badge = on;
                        if let Err(error) = paint(&conn, &mut icon) {
                            eprintln!("托盘图标绘制失败：{error}");
                        }
                    }
                }
                TrayIconMsg::Tooltip(text) => {
                    if let Err(error) = set_net_wm_name(&conn, icon.window, &text) {
                        eprintln!("托盘提示更新失败：{error}");
                    }
                }
            }
        }
        let event = match conn.poll_for_event() {
            Ok(Some(event)) => event,
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => {
                let error = error.to_string();
                free_pixmap(&conn, &icon);
                let _ = conn.destroy_window(icon.window);
                let _ = conn.flush();
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(error.clone()));
                }
                return Err(error);
            }
        };
        match event {
            Event::Expose(expose) if expose.window == icon.window && expose.count == 0 => {
                if let Err(error) = paint(&conn, &mut icon) {
                    eprintln!("托盘图标绘制失败：{error}");
                }
            }
            Event::ConfigureNotify(cfg) if cfg.window == icon.window => {
                icon.width = cfg.width.max(1);
                icon.height = cfg.height.max(1);
                icon.configured = true;
                confirm_docked_icon(
                    &mut ready,
                    icon.docked,
                    icon.configured,
                    icon.width,
                    icon.height,
                );
                if let Err(error) = paint(&conn, &mut icon) {
                    eprintln!("托盘图标绘制失败：{error}");
                }
            }
            Event::ReparentNotify(reparent) if reparent.window == icon.window => {
                if is_icon_reparent(&reparent, icon.window, root) {
                    icon.docked = true;
                }
                confirm_docked_icon(
                    &mut ready,
                    icon.docked,
                    icon.configured,
                    icon.width,
                    icon.height,
                );
                if let Err(error) = paint(&conn, &mut icon) {
                    eprintln!("托盘图标绘制失败：{error}");
                }
            }
            Event::ButtonRelease(button) if button.event == icon.window && button.detail == 1 => {
                let _ = tx.send(TrayCommand::Show);
            }
            Event::ButtonRelease(button) if button.event == icon.window && button.detail == 3 => {
                let anchor = menu_anchor(
                    &conn,
                    screen_num,
                    icon.window,
                    i32::from(button.root_x),
                    i32::from(button.root_y),
                );
                let _ = tx.send(TrayCommand::Menu(anchor));
            }
            Event::DestroyNotify(destroyed)
                if destroyed.window == icon.window || destroyed.window == icon.tray =>
            {
                free_pixmap(&conn, &icon);
                if let Ok(next) = dock(&conn, screen_num) {
                    icon = next;
                }
            }
            _ => {}
        }
    }
}

struct IconWindow {
    window: u32,
    tray: u32,
    gc: u32,
    pixmap: u32,
    pixmap_w: u16,
    pixmap_h: u16,
    docked: bool,
    width: u16,
    height: u16,
    configured: bool,
    depth: u8,
    red: u32,
    green: u32,
    blue: u32,
    bg: (u8, u8, u8),
    /// 是否有稍后提醒在等待：有则在图标右上角画橙色角标。
    badge: bool,
}

struct TrayVisual {
    id: u32,
    depth: u8,
    red: u32,
    green: u32,
    blue: u32,
}

fn dock(conn: &RustConnection, screen_num: usize) -> Result<IconWindow, String> {
    let tray = tray_owner(conn, screen_num)?;
    if tray == 0 {
        return Err("系统托盘不在".into());
    }
    let mut icon = open_icon_window(conn, screen_num, tray)?;
    checked(conn.map_window(icon.window))?;
    paint(conn, &mut icon)?;
    let opcode = intern(conn, "_NET_SYSTEM_TRAY_OPCODE")?;
    let message = dock_request(icon.window, tray, opcode);
    checked(conn.send_event(false, tray, EventMask::NO_EVENT, message))?;
    conn.flush().map_err(|error| error.to_string())?;
    Ok(icon)
}

/// 建出图标窗口，但先不映射、不向面板请求停靠。
///
/// 映射留给 `dock`：测试要能检查「窗口管理器不会把它当成普通窗口」，
/// 又不能真的在桌面上闪出一个图标。
fn open_icon_window(
    conn: &RustConnection,
    screen_num: usize,
    tray: u32,
) -> Result<IconWindow, String> {
    let bg = panel_color(conn, screen_num);
    let screen = &conn.setup().roots[screen_num];
    let visual = screen_visual(screen);
    let background = pack(
        bg.0,
        bg.1,
        bg.2,
        255,
        visual.red,
        visual.green,
        visual.blue,
        0,
    );
    let window = conn.generate_id().map_err(|error| error.to_string())?;
    // override_redirect：窗口管理器不接管、不加框、不放进任务栏。
    // 不设的话，映射之后、面板 reparent 之前，窗口管理器会先把它收进自己的框，
    // 标题就是下面写的 _NET_WM_NAME。框留在桌面上，看起来就是后台运行时
    // 一直挂着的那个小弹窗；我们还会把这次 reparent 误当成「已经停靠」。
    // 先放在屏幕外，是为了面板领走之前那一小段时间也不在 (0,0) 闪一下。
    checked(
        conn.create_window(
            visual.depth,
            window,
            screen.root,
            ICON_PARKED_XY,
            ICON_PARKED_XY,
            ICON,
            ICON,
            0,
            WindowClass::INPUT_OUTPUT,
            visual.id,
            &CreateWindowAux::new()
                .background_pixel(background)
                .border_pixel(0)
                .override_redirect(1)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::STRUCTURE_NOTIFY,
                ),
        ),
    )?;
    // 万一某个窗口管理器仍然看见它，也不要进任务栏、预览和窗口列表。
    mark_not_a_normal_window(conn, window)?;
    let xembed = intern(conn, "_XEMBED_INFO")?;
    checked(conn.change_property32(PropMode::REPLACE, window, xembed, xembed, &[0, 1]))?;
    let utf8 = intern(conn, "UTF8_STRING")?;
    let net_name = intern(conn, "_NET_WM_NAME")?;
    checked(conn.change_property8(
        PropMode::REPLACE,
        window,
        net_name,
        utf8,
        "桌面提醒".as_bytes(),
    ))?;
    checked(conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"reminder-desktop",
    ))?;
    // 面板的悬浮提示读 _NET_WM_NAME（UTF8），设计稿要求「桌面提醒 · 后台运行中」。
    set_net_wm_name(conn, window, "桌面提醒 · 后台运行中")?;
    let gc = conn.generate_id().map_err(|error| error.to_string())?;
    checked(conn.create_gc(gc, window, &CreateGCAux::new()))?;
    Ok(IconWindow {
        window,
        tray,
        gc,
        pixmap: 0,
        pixmap_w: 0,
        pixmap_h: 0,
        docked: false,
        width: ICON,
        height: ICON,
        configured: false,
        depth: visual.depth,
        red: visual.red,
        green: visual.green,
        blue: visual.blue,
        bg,
        badge: false,
    })
}

fn screen_visual(screen: &x11rb::protocol::xproto::Screen) -> TrayVisual {
    for depth in &screen.allowed_depths {
        for visual in &depth.visuals {
            if visual.visual_id == screen.root_visual {
                return TrayVisual {
                    id: screen.root_visual,
                    depth: depth.depth,
                    red: visual.red_mask,
                    green: visual.green_mask,
                    blue: visual.blue_mask,
                };
            }
        }
    }
    TrayVisual {
        id: screen.root_visual,
        depth: screen.root_depth,
        red: 0x00ff_0000,
        green: 0x0000_ff00,
        blue: 0x0000_00ff,
    }
}

fn panel_color(conn: &RustConnection, screen_num: usize) -> (u8, u8, u8) {
    let (root, width, height) = {
        let screen = &conn.setup().roots[screen_num];
        (screen.root, screen.width_in_pixels, screen.height_in_pixels)
    };
    let y = i16::try_from(height.saturating_sub(1)).unwrap_or(0);
    let Ok(cookie) = conn.get_image(ImageFormat::Z_PIXMAP, root, 0, y, width.max(1), 1, u32::MAX)
    else {
        return (28, 28, 32);
    };
    let Ok(image) = cookie.reply() else {
        return (28, 28, 32);
    };
    let mut counts = std::collections::HashMap::<(u8, u8, u8), u32>::new();
    let mut index = 0;
    while index + 2 < image.data.len() {
        let color = (
            image.data[index + 2],
            image.data[index + 1],
            image.data[index],
        );
        *counts.entry(color).or_insert(0) += 1;
        index += 4;
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(color, _)| color)
        .unwrap_or((28, 28, 32))
}

fn paint(conn: &RustConnection, icon: &mut IconWindow) -> Result<(), String> {
    let width = icon.width.max(1);
    let height = icon.height.max(1);
    icon.width = width;
    icon.height = height;
    let pixels = tray_image(icon);
    if icon.pixmap == 0 || icon.pixmap_w != width || icon.pixmap_h != height {
        let pixmap = conn.generate_id().map_err(|error| error.to_string())?;
        checked(conn.create_pixmap(icon.depth, pixmap, icon.window, width, height))?;
        checked(conn.put_image(
            ImageFormat::Z_PIXMAP,
            pixmap,
            icon.gc,
            width,
            height,
            0,
            0,
            0,
            icon.depth,
            &pixels,
        ))?;
        // 先换成新背景，再释放旧的。托盘清窗口时画的就是这张图。
        checked(conn.change_window_attributes(
            icon.window,
            &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
        ))?;
        if icon.pixmap != 0 {
            let _ = conn.free_pixmap(icon.pixmap);
        }
        icon.pixmap = pixmap;
        icon.pixmap_w = width;
        icon.pixmap_h = height;
    } else {
        checked(conn.put_image(
            ImageFormat::Z_PIXMAP,
            icon.pixmap,
            icon.gc,
            width,
            height,
            0,
            0,
            0,
            icon.depth,
            &pixels,
        ))?;
    }
    checked(conn.clear_area(false, icon.window, 0, 0, 0, 0))?;
    checked(conn.put_image(
        ImageFormat::Z_PIXMAP,
        icon.window,
        icon.gc,
        width,
        height,
        0,
        0,
        0,
        icon.depth,
        &pixels,
    ))?;
    conn.flush().map_err(|error| error.to_string())?;
    Ok(())
}

fn free_pixmap(conn: &RustConnection, icon: &IconWindow) {
    if icon.pixmap != 0 {
        let _ = conn.free_pixmap(icon.pixmap);
    }
}

fn menu_anchor(
    conn: &RustConnection,
    screen_num: usize,
    window: u32,
    event_x: i32,
    event_y: i32,
) -> TrayMenuAnchor {
    let screen = &conn.setup().roots[screen_num];
    let (icon_x, icon_y, icon_w, icon_h) = icon_rect(conn, screen.root, window);
    let monitors = randr_monitors(
        conn,
        screen.root,
        screen.width_in_pixels,
        screen.height_in_pixels,
    );
    let mut anchor = TrayMenuAnchor {
        pointer_x: event_x,
        pointer_y: event_y,
        icon_x,
        icon_y,
        icon_w,
        icon_h,
        screen_w: i32::from(screen.width_in_pixels),
        screen_h: i32::from(screen.height_in_pixels),
        monitor_x: 0,
        monitor_y: 0,
        monitor_w: 0,
        monitor_h: 0,
        monitor_scale_milli: 1000,
    };
    anchor = anchor_on_monitor(anchor, &monitors);
    if anchor.monitor_w <= 0 || anchor.monitor_h <= 0 {
        anchor.monitor_w = i32::from(screen.width_in_pixels);
        anchor.monitor_h = i32::from(screen.height_in_pixels);
    }
    let (pointer_x, pointer_y) = conn
        .query_pointer(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .filter(|pointer| pointer.same_screen)
        .map(|pointer| (i32::from(pointer.root_x), i32::from(pointer.root_y)))
        .unwrap_or((event_x, event_y));
    anchor.pointer_x = pointer_x;
    anchor.pointer_y = pointer_y;
    anchor
}

fn randr_monitors(
    conn: &RustConnection,
    root: u32,
    screen_w: u16,
    screen_h: u16,
) -> Vec<(i32, i32, i32, i32, u32)> {
    let monitors = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| {
            reply
                .monitors
                .into_iter()
                .filter(|monitor| monitor.width > 0 && monitor.height > 0)
                .map(|monitor| {
                    (
                        i32::from(monitor.x),
                        i32::from(monitor.y),
                        i32::from(monitor.width),
                        i32::from(monitor.height),
                        monitor_scale_milli(
                            monitor.width,
                            monitor.height,
                            monitor.width_in_millimeters,
                            monitor.height_in_millimeters,
                        ),
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if monitors.is_empty() {
        return vec![(0, 0, i32::from(screen_w), i32::from(screen_h), 1000)];
    }
    let screen_bounds = (0, 0, i32::from(screen_w), i32::from(screen_h));
    let mut monitors: Vec<_> = monitors
        .into_iter()
        .filter_map(|(x, y, w, h, scale)| {
            let left = x.max(screen_bounds.0);
            let top = y.max(screen_bounds.1);
            let right = x.saturating_add(w).min(screen_bounds.0 + screen_bounds.2);
            let bottom = y.saturating_add(h).min(screen_bounds.1 + screen_bounds.3);
            (right > left && bottom > top).then_some((left, top, right - left, bottom - top, scale))
        })
        .collect();
    if monitors.is_empty() {
        vec![screen_bounds_with_scale(screen_w, screen_h)]
    } else {
        monitors.sort_by_key(|(x, y, _, _, _)| (*y, *x));
        monitors
    }
}

fn screen_bounds_with_scale(screen_w: u16, screen_h: u16) -> (i32, i32, i32, i32, u32) {
    (0, 0, i32::from(screen_w), i32::from(screen_h), 1000)
}

fn monitor_scale_milli(width: u16, height: u16, width_mm: u32, height_mm: u32) -> u32 {
    if width_mm == 0 || height_mm == 0 {
        return 1000;
    }
    let pixels_per_mm = (f64::from(width) * f64::from(height)
        / (f64::from(width_mm) * f64::from(height_mm)))
    .sqrt();
    let scale = ((pixels_per_mm * (12.0 * 25.4 / 96.0)).round() / 12.0).max(1.0);
    if scale.is_finite() && scale <= 20.0 {
        (scale * 1000.0).round() as u32
    } else {
        1000
    }
}

fn icon_rect(conn: &RustConnection, root: u32, window: u32) -> (i32, i32, i32, i32) {
    let Ok(cookie) = conn.get_geometry(window) else {
        return (0, 0, 0, 0);
    };
    let Ok(geom) = cookie.reply() else {
        return (0, 0, 0, 0);
    };
    let Ok(cookie) = conn.translate_coordinates(window, root, 0, 0) else {
        return (0, 0, 0, 0);
    };
    let Ok(translated) = cookie.reply() else {
        return (0, 0, 0, 0);
    };
    (
        i32::from(translated.dst_x),
        i32::from(translated.dst_y),
        i32::from(geom.width),
        i32::from(geom.height),
    )
}

/// 托盘菜单的逻辑尺寸，和设计稿一致（264 宽）。菜单窗口和定位共用这两个值。
pub const MENU_W: i32 = 264;
/// 菜单高度的估算值：只用于「窗口建好之前先算落点」。
/// 真实高度由内容决定，菜单显示后会回读真实尺寸并重算位置与外部点击矩形。
/// 实测约 300 逻辑像素（含「下一次」那一行），这里取整到一个稳定值。
pub const MENU_H: i32 = 300;

/// Select the monitor containing the tray icon, in virtual-desktop physical coordinates.
pub fn anchor_on_monitor(
    mut anchor: TrayMenuAnchor,
    monitors: &[(i32, i32, i32, i32, u32)],
) -> TrayMenuAnchor {
    let (point_x, point_y) = if anchor.icon_w > 0 && anchor.icon_h > 0 {
        (
            anchor.icon_x.saturating_add(anchor.icon_w / 2),
            anchor.icon_y.saturating_add(anchor.icon_h / 2),
        )
    } else {
        (anchor.pointer_x, anchor.pointer_y)
    };
    if let Some(&(x, y, w, h, scale_milli)) = monitors.iter().find(|&&(x, y, w, h, _)| {
        w > 0
            && h > 0
            && point_x >= x
            && point_x < x.saturating_add(w)
            && point_y >= y
            && point_y < y.saturating_add(h)
    }) {
        anchor.monitor_x = x;
        anchor.monitor_y = y;
        anchor.monitor_w = w;
        anchor.monitor_h = h;
        anchor.monitor_scale_milli = scale_milli.max(1);
    }
    anchor
}

/// Position the menu above the icon on its own monitor; only use the virtual root as fallback.
pub fn tray_menu_origin(anchor: &TrayMenuAnchor, menu_w: i32, menu_h: i32) -> (i32, i32) {
    let gap = 6;
    let (bounds_x, bounds_y, bounds_w, bounds_h) = if anchor.monitor_w > 0 && anchor.monitor_h > 0 {
        (
            anchor.monitor_x,
            anchor.monitor_y,
            anchor.monitor_w,
            anchor.monitor_h,
        )
    } else {
        (0, 0, anchor.screen_w, anchor.screen_h)
    };
    let (mut x, mut y) = if anchor.icon_w > 0 && anchor.icon_h > 0 {
        let right = anchor.icon_x.saturating_add(anchor.icon_w);
        let above = anchor.icon_y.saturating_sub(menu_h).saturating_sub(gap);
        let below = anchor
            .icon_y
            .saturating_add(anchor.icon_h)
            .saturating_add(gap);
        let bottom = bounds_y.saturating_add(bounds_h);
        let y = if above >= bounds_y {
            above
        } else if below.saturating_add(menu_h) <= bottom {
            below
        } else if anchor.icon_y.saturating_sub(bounds_y) >= bottom.saturating_sub(anchor.icon_y) {
            above
        } else {
            below
        };
        (right.saturating_sub(menu_w), y)
    } else {
        let above = anchor.pointer_y.saturating_sub(menu_h).saturating_sub(gap);
        let below = anchor.pointer_y.saturating_add(gap);
        let bottom = bounds_y.saturating_add(bounds_h);
        let y = if above >= bounds_y {
            above
        } else if below.saturating_add(menu_h) <= bottom {
            below
        } else {
            above
        };
        (anchor.pointer_x, y)
    };
    if bounds_w > 0 {
        let max_x = bounds_x
            .saturating_add(bounds_w)
            .saturating_sub(menu_w)
            .max(bounds_x);
        x = x.clamp(bounds_x, max_x);
    } else {
        x = x.max(bounds_x);
    }
    if bounds_h > 0 {
        let max_y = bounds_y
            .saturating_add(bounds_h)
            .saturating_sub(menu_h)
            .max(bounds_y);
        y = y.clamp(bounds_y, max_y);
    } else {
        y = y.max(bounds_y);
    }
    (x, y)
}

/// 设计稿里的托盘图标底色：深青色 #0B6B63。
const TILE_TEAL: (u8, u8, u8) = (0x0B, 0x6B, 0x63);
/// 圆角方块：角落之外露出面板底色，其余区域都是青色底。
fn tile_shape(nx: f32, ny: f32) -> bool {
    const R: f32 = 0.24;
    let dx = nx - nx.clamp(R, 1.0 - R);
    let dy = ny - ny.clamp(R, 1.0 - R);
    dx * dx + dy * dy <= R * R
}

/// 托盘图标原图：设计稿第 10 页的规格，128×128 的深青圆角方块 + 白色铃铛。
const TRAY_PNG: &[u8] = include_bytes!("../assets/tray/icon-128.png");

fn tray_source() -> Result<&'static image::RgbaImage, String> {
    static SOURCE: OnceLock<image::RgbaImage> = OnceLock::new();
    if let Some(loaded) = SOURCE.get() {
        return Ok(loaded);
    }
    let decoded = image::load_from_memory(TRAY_PNG).map_err(|error| error.to_string())?;
    let rgba = decoded.to_rgba8();
    Ok(SOURCE.get_or_init(|| rgba))
}

/// 把设计稿图标缩放到托盘窗口尺寸，叠在面板底色上；有稍后提醒时补橙色角标。
fn tray_image(icon: &IconWindow) -> Vec<u8> {
    let width = icon.width.max(1);
    let height = icon.height.max(1);
    let Ok(source) = tray_source() else {
        return bell_image(width, height, icon.red, icon.green, icon.blue, icon.bg);
    };
    let scaled = image::imageops::resize(
        source,
        u32::from(width),
        u32::from(height),
        image::imageops::FilterType::Lanczos3,
    );
    // 设计稿：角标直径约为图标的 38%，外面一圈 2px 面板底色描边。
    let radius = (f32::from(width) * 0.19).max(2.5);
    let ring = radius + (f32::from(width) * 0.08).max(1.0);
    let cx = f32::from(width) - ring - 0.5;
    let cy = ring - 0.5;
    let badge = (247, 144, 9); // #F79009
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let px = scaled.get_pixel(u32::from(x), u32::from(y)).0;
            let a = f32::from(px[3]) / 255.0;
            let (mut r, mut g, mut b) = (
                (f32::from(px[0]) * a + f32::from(icon.bg.0) * (1.0 - a)).round() as u8,
                (f32::from(px[1]) * a + f32::from(icon.bg.1) * (1.0 - a)).round() as u8,
                (f32::from(px[2]) * a + f32::from(icon.bg.2) * (1.0 - a)).round() as u8,
            );
            if icon.badge {
                let dx = f32::from(x) + 0.5 - cx;
                let dy = f32::from(y) + 0.5 - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist <= radius {
                    (r, g, b) = badge;
                } else if dist <= ring {
                    (r, g, b) = icon.bg;
                }
            }
            data.extend_from_slice(
                &pack(r, g, b, 255, icon.red, icon.green, icon.blue, 0).to_ne_bytes(),
            );
        }
    }
    data
}

fn bell_image(
    width: u16,
    height: u16,
    red: u32,
    green: u32,
    blue: u32,
    bg: (u8, u8, u8),
) -> Vec<u8> {
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let nx = (f32::from(x) + 0.5) / f32::from(width);
            let ny = (f32::from(y) + 0.5) / f32::from(height);
            let (r, g, b) = if !tile_shape(nx, ny) {
                bg
            } else if bell_shape(nx, ny) {
                (255, 255, 255)
            } else {
                TILE_TEAL
            };
            data.extend_from_slice(&pack(r, g, b, 255, red, green, blue, 0).to_ne_bytes());
        }
    }
    data
}

fn bell_shape(nx: f32, ny: f32) -> bool {
    let cx = nx - 0.5;
    let knob = cx * cx + (ny - 0.16) * (ny - 0.16) <= 0.055 * 0.055;
    let body = if (0.22..0.64).contains(&ny) {
        let t = (ny - 0.22) / 0.42;
        cx.abs() <= 0.08 + t * 0.28
    } else {
        false
    };
    let lip = (0.60..0.72).contains(&ny) && cx.abs() <= 0.40;
    let clapper = cx * cx + (ny - 0.83) * (ny - 0.83) <= 0.065 * 0.065;
    knob || body || lip || clapper
}

#[allow(clippy::too_many_arguments)]
fn pack(r: u8, g: u8, b: u8, a: u8, red: u32, green: u32, blue: u32, alpha: u32) -> u32 {
    channel(r, red) | channel(g, green) | channel(b, blue) | channel(a, alpha)
}

fn channel(value: u8, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }
    (u32::from(value) * (mask >> mask.trailing_zeros()).min(255) / 255) << mask.trailing_zeros()
}

/// 标明这不是普通窗口：不进任务栏、不进工作区预览。
///
/// 类型用 UTILITY 而不是 DOCK。DOCK 会被一部分窗口管理器当成面板拉回屏幕里，
/// 正好抵消「先放在屏幕外」；UTILITY 只是「不要当普通窗口展示」。
fn mark_not_a_normal_window(conn: &RustConnection, window: u32) -> Result<(), String> {
    let kind = intern(conn, "_NET_WM_WINDOW_TYPE")?;
    let utility = intern(conn, "_NET_WM_WINDOW_TYPE_UTILITY")?;
    checked(conn.change_property32(PropMode::REPLACE, window, kind, AtomEnum::ATOM, &[utility]))?;
    let state = intern(conn, "_NET_WM_STATE")?;
    let skip_taskbar = intern(conn, "_NET_WM_STATE_SKIP_TASKBAR")?;
    let skip_pager = intern(conn, "_NET_WM_STATE_SKIP_PAGER")?;
    checked(conn.change_property32(
        PropMode::REPLACE,
        window,
        state,
        AtomEnum::ATOM,
        &[skip_taskbar, skip_pager],
    ))?;
    Ok(())
}

/// 面板把 _NET_WM_NAME 当托盘悬停提示，用 UTF8_STRING 写中文。
fn set_net_wm_name(conn: &RustConnection, window: u32, text: &str) -> Result<(), String> {
    let name = intern(conn, "_NET_WM_NAME")?;
    let utf8 = intern(conn, "UTF8_STRING")?;
    checked(conn.change_property8(PropMode::REPLACE, window, name, utf8, text.as_bytes()))?;
    conn.flush().map_err(|error| error.to_string())
}

fn checked(
    cookie: Result<x11rb::cookie::VoidCookie<'_, RustConnection>, x11rb::errors::ConnectionError>,
) -> Result<(), String> {
    cookie
        .map_err(|error| error.to_string())?
        .check()
        .map_err(|error| error.to_string())
}

fn intern(conn: &RustConnection, name: &str) -> Result<u32, String> {
    conn.intern_atom(false, name.as_bytes())
        .map_err(|error| error.to_string())?
        .reply()
        .map(|reply| reply.atom)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        anchor_on_monitor, bell_image, bell_shape, confirm_docked_icon, dock, dock_request,
        free_pixmap, intern, is_icon_reparent, monitor_scale_milli, open_icon_window, paint,
        tile_shape, tray_menu_origin, usable_icon_size, TrayMenuAnchor, ICON, ICON_PARKED_XY,
        MENU_H, MENU_W,
    };
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat, ReparentNotifyEvent};
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;

    #[test]
    fn dock_request_targets_the_manager_and_carries_the_icon_window() {
        let message = dock_request(42, 7, 99);
        assert_eq!(message.window, 7);
        assert_eq!(message.type_, 99);
        assert_eq!(message.format, 32);
        assert_eq!(message.data.as_data32(), [x11rb::CURRENT_TIME, 0, 42, 0, 0]);
    }

    #[test]
    fn a_docked_icon_needs_a_visible_allocation_before_ready() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut ready = Some(tx);
        confirm_docked_icon(&mut ready, true, true, 1, 27);
        assert!(rx.try_recv().is_err());
        confirm_docked_icon(&mut ready, true, true, 22, 27);
        assert_eq!(rx.try_recv().unwrap(), Ok(()));
        assert!(usable_icon_size(16, 16));
        assert!(!usable_icon_size(15, 27));
        assert!(!usable_icon_size(22, 1));
    }

    /// 图标窗口在被面板领走之前不能成为普通窗口，否则桌面上会一直挂着
    /// 标题为「桌面提醒 · 后台运行中」的小弹窗。
    #[test]
    fn tray_icon_is_not_a_normal_window() {
        let Ok((conn, screen_num)) = RustConnection::connect(None) else {
            eprintln!("没有 X 显示，跳过");
            return;
        };
        // 不映射、不请求停靠，避免测试时在桌面上闪一下。tray 编号这里用不到。
        let icon = match open_icon_window(&conn, screen_num, 1) {
            Ok(icon) => icon,
            Err(error) => {
                eprintln!("建不出图标窗口，跳过：{error}");
                return;
            }
        };
        let root = conn.setup().roots[screen_num].root;
        // 映射之后窗口管理器仍不该把它收进自己的框。收了的话，父窗口就不再是根窗口，
        // 桌面上就会留下标题为悬浮提示的那个小弹窗。
        conn.map_window(icon.window).unwrap().check().unwrap();
        conn.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150));
        let parent = conn
            .query_tree(icon.window)
            .unwrap()
            .reply()
            .unwrap()
            .parent;
        let attrs = conn
            .get_window_attributes(icon.window)
            .unwrap()
            .reply()
            .unwrap();
        let geom = conn.get_geometry(icon.window).unwrap().reply().unwrap();
        let kind = intern(&conn, "_NET_WM_WINDOW_TYPE").unwrap();
        let utility = intern(&conn, "_NET_WM_WINDOW_TYPE_UTILITY").unwrap();
        let state = intern(&conn, "_NET_WM_STATE").unwrap();
        let skip_taskbar = intern(&conn, "_NET_WM_STATE_SKIP_TASKBAR").unwrap();
        let skip_pager = intern(&conn, "_NET_WM_STATE_SKIP_PAGER").unwrap();
        let types: Vec<u32> = conn
            .get_property(false, icon.window, kind, AtomEnum::ANY, 0, 4)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .unwrap()
            .collect();
        let states: Vec<u32> = conn
            .get_property(false, icon.window, state, AtomEnum::ANY, 0, 4)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .unwrap()
            .collect();
        let _ = conn.free_gc(icon.gc);
        free_pixmap(&conn, &icon);
        let _ = conn.destroy_window(icon.window);
        let _ = conn.flush();
        assert_eq!(parent, root, "窗口管理器把托盘图标收成了普通窗口");
        assert!(attrs.override_redirect);
        assert_eq!((geom.x, geom.y), (ICON_PARKED_XY, ICON_PARKED_XY));
        assert_eq!((geom.width, geom.height), (ICON, ICON));
        assert_eq!(types, vec![utility]);
        assert!(states.contains(&skip_taskbar), "states {states:?}");
        assert!(states.contains(&skip_pager), "states {states:?}");
    }

    #[test]
    fn startup_is_confirmed_only_by_reparenting_our_icon() {
        let event = ReparentNotifyEvent {
            window: 42,
            parent: 7,
            ..Default::default()
        };
        assert!(is_icon_reparent(&event, 42, 1));
        assert!(!is_icon_reparent(&event, 43, 1));
        assert!(!is_icon_reparent(&event, 42, 7));
        assert!(!is_icon_reparent(&ReparentNotifyEvent::default(), 42, 1));
    }

    #[test]
    fn icon_is_a_teal_tile_with_a_white_bell() {
        let bg = (28, 28, 32);
        let data = bell_image(24, 24, 0x00ff_0000, 0x0000_ff00, 0x0000_00ff, bg);
        let mut white = 0;
        let mut teal = 0;
        let mut panel = 0;
        for px in data.chunks(4) {
            let word = u32::from_ne_bytes([px[0], px[1], px[2], px[3]]);
            let color = (
                ((word >> 16) & 0xff) as u8,
                ((word >> 8) & 0xff) as u8,
                (word & 0xff) as u8,
            );
            if color == (255, 255, 255) {
                white += 1;
            } else if color == (0x0B, 0x6B, 0x63) {
                teal += 1;
            } else if color == bg {
                panel += 1;
            }
        }
        assert!(white > 40, "white {white}");
        assert!(teal > white, "teal {teal} white {white}");
        assert!(panel > 0 && panel < 24 * 24 / 4, "panel {panel}");
        assert!(!tile_shape(0.02, 0.02));
        assert!(tile_shape(0.5, 0.02));
        assert!(bell_shape(0.5, 0.4));
        assert!(bell_shape(0.5, 0.83));
    }

    #[test]
    fn menu_opens_above_a_bottom_right_icon() {
        let anchor = TrayMenuAnchor {
            pointer_x: 3790,
            pointer_y: 1580,
            icon_x: 3779,
            icon_y: 1568,
            icon_w: 24,
            icon_h: 24,
            screen_w: 4480,
            screen_h: 1600,
            monitor_x: 1920,
            monitor_y: 0,
            monitor_w: 2560,
            monitor_h: 1600,
            monitor_scale_milli: 1000,
        };
        let (x, y) = tray_menu_origin(&anchor, MENU_W, MENU_H);
        assert!(x > 3000, "x={x}");
        assert!(x >= 1920 && x + MENU_W <= 4480, "x={x}");
        assert!(y >= 0 && y + MENU_H <= 1568, "y={y}");
        assert!(y + MENU_H <= 1600);
    }

    /// 会在当前桌面的托盘上短暂放一个铃铛。普通 `cargo test` 不跑。
    /// `REMINDER_TRAY_PREVIEW=1 cargo test -p reminder-desktop -- docked_icon -- --ignored --test-threads=1`
    #[test]
    #[ignore]
    fn docked_icon_uses_a_bell_not_a_flat_square() {
        if std::env::var_os("REMINDER_TRAY_PREVIEW").is_none() {
            return;
        }
        let (conn, screen_num) = RustConnection::connect(None).expect("display");
        let mut icon = dock(&conn, screen_num).expect("dock");
        let root = conn.setup().roots[screen_num].root;
        let screen_h = conn.setup().roots[screen_num].height_in_pixels;
        let bottom = i16::try_from(screen_h.saturating_sub(160)).unwrap_or(0);
        let start = std::time::Instant::now();
        let mut placed = None;
        while start.elapsed().as_millis() < 2_000 {
            while let Some(event) = conn.poll_for_event().unwrap() {
                match event {
                    Event::Expose(expose) if expose.window == icon.window && expose.count == 0 => {
                        paint(&conn, &mut icon).unwrap();
                    }
                    Event::ConfigureNotify(cfg) if cfg.window == icon.window => {
                        icon.width = cfg.width.max(1);
                        icon.height = cfg.height.max(1);
                        paint(&conn, &mut icon).unwrap();
                    }
                    Event::ReparentNotify(reparent) if reparent.window == icon.window => {
                        paint(&conn, &mut icon).unwrap();
                    }
                    _ => {}
                }
            }
            if let Ok(cookie) = conn.translate_coordinates(icon.window, root, 0, 0) {
                if let Ok(at) = cookie.reply() {
                    if at.dst_y >= bottom {
                        placed = Some((at.dst_x, at.dst_y));
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let Some((x, y)) = placed else {
            let _ = conn.destroy_window(icon.window);
            let _ = conn.flush();
            panic!("icon stayed off the panel, bg {:?}", icon.bg);
        };
        paint(&conn, &mut icon).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        let image = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                root,
                x,
                y,
                icon.width,
                icon.height,
                u32::MAX,
            )
            .unwrap()
            .reply()
            .expect("icon image");
        let stride = image.data.len() / usize::from(icon.height.max(1));
        let bg_luma = u32::from(icon.bg.0) + u32::from(icon.bg.1) + u32::from(icon.bg.2);
        let mut bright = 0usize;
        let mut ppm = format!("P6\n{} {}\n255\n", icon.width, icon.height).into_bytes();
        for row in 0..usize::from(icon.height) {
            for col in 0..usize::from(icon.width) {
                let i = row * stride + col * 4;
                let (b, g, r) = if i + 2 < image.data.len() {
                    (image.data[i], image.data[i + 1], image.data[i + 2])
                } else {
                    (0, 0, 0)
                };
                let luma = u32::from(r) + u32::from(g) + u32::from(b);
                if luma > bg_luma + 120 {
                    bright += 1;
                }
                ppm.extend_from_slice(&[r, g, b]);
            }
        }
        let total = usize::from(icon.width) * usize::from(icon.height);
        let report = format!(
            "window {:#x} {}x{} at {x},{y} depth {} bg {:?} bright {bright}/{total}",
            icon.window, icon.width, icon.height, icon.depth, icon.bg
        );
        let _ = std::fs::write("/tmp/tray-bell-preview.txt", &report);
        let _ = std::fs::write("/tmp/tray-bell-preview.ppm", &ppm);
        free_pixmap(&conn, &icon);
        let _ = conn.destroy_window(icon.window);
        let _ = conn.flush();
        assert!(
            bright >= 40 && bright * 10 < total * 8,
            "icon is not a bell: {report}"
        );
    }

    #[test]
    fn menu_stays_on_screen_when_the_icon_is_at_the_top_left() {
        let anchor = TrayMenuAnchor {
            pointer_x: 8,
            pointer_y: 8,
            icon_x: 0,
            icon_y: 0,
            icon_w: 24,
            icon_h: 24,
            screen_w: 1920,
            screen_h: 1080,
            monitor_x: 0,
            monitor_y: 0,
            monitor_w: 1920,
            monitor_h: 1080,
            monitor_scale_milli: 1000,
        };
        let (x, y) = tray_menu_origin(&anchor, MENU_W, MENU_H);
        assert_eq!((x, y), (0, 30));
    }

    #[test]
    fn menu_uses_the_monitor_that_contains_the_tray_icon() {
        let anchor = TrayMenuAnchor {
            pointer_x: 1898,
            pointer_y: 1050,
            icon_x: 1888,
            icon_y: 1040,
            icon_w: 24,
            icon_h: 24,
            screen_w: 4480,
            screen_h: 1600,
            monitor_x: 0,
            monitor_y: 0,
            monitor_w: 0,
            monitor_h: 0,
            monitor_scale_milli: 1000,
        };
        let monitors = [(0, 0, 1920, 1080, 1000), (1920, 0, 2560, 1600, 2000)];
        let anchor = anchor_on_monitor(anchor, &monitors);
        assert_eq!((anchor.monitor_x, anchor.monitor_y), (0, 0));
        assert_eq!(anchor.monitor_scale_milli, 1000);
        let (x, y) = tray_menu_origin(&anchor, MENU_W, MENU_H);
        assert!(x >= 0 && x + MENU_W <= 1920);
        assert!(y >= 0 && y + MENU_H <= 1080);

        let laptop_anchor = TrayMenuAnchor {
            pointer_x: 4000,
            pointer_y: 1500,
            icon_x: 4400,
            icon_y: 1550,
            icon_w: 24,
            icon_h: 24,
            screen_w: 4480,
            screen_h: 1600,
            monitor_x: 0,
            monitor_y: 0,
            monitor_w: 0,
            monitor_h: 0,
            monitor_scale_milli: 1000,
        };
        let laptop_anchor = anchor_on_monitor(laptop_anchor, &monitors);
        assert_eq!(laptop_anchor.monitor_x, 1920);
        assert_eq!(laptop_anchor.monitor_scale_milli, 2000);
        let scale = laptop_anchor.monitor_scale_milli as f32 / 1000.0;
        let physical_menu_w = (MENU_W as f32 * scale).round() as i32;
        let physical_menu_h = 584;
        let (bottom_x, bottom_y) =
            tray_menu_origin(&laptop_anchor, physical_menu_w, physical_menu_h);
        assert!(bottom_x >= 1920 && bottom_x + physical_menu_w <= 4480);
        assert!(bottom_y >= 0 && bottom_y + physical_menu_h <= 1600);
        assert_eq!(bottom_y, 960);

        let logical_height_misused_as_physical = (physical_menu_h as f32 / scale).round() as i32;
        let (_, wrong_y) = tray_menu_origin(
            &laptop_anchor,
            physical_menu_w,
            logical_height_misused_as_physical,
        );
        assert!(
            wrong_y + physical_menu_h > 1600,
            "回归场景应能暴露把逻辑高度当成物理高度的错误"
        );
    }

    #[test]
    fn monitor_scale_matches_winit_randr_dpi_quantization() {
        assert_eq!(monitor_scale_milli(1920, 1080, 527, 296), 1000);
        assert_eq!(monitor_scale_milli(2560, 1600, 345, 215), 2000);
        assert_eq!(monitor_scale_milli(100, 100, 0, 0), 1000);
    }
}
