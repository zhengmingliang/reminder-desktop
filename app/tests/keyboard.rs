//! 键盘导航的端到端测试：直接往窗口派发按键，看界面回调是否被触发。
//! 这里不依赖窗口管理器，也不需要真实的 X 会话。

use std::cell::RefCell;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

slint::include_modules!();

fn row(id: &str, title: &str) -> ReminderRow {
    ReminderRow {
        id: id.into(),
        title: title.into(),
        summary: "延迟 · 30 分钟".into(),
        when_text: "今天 10:30".into(),
        fired_at_text: String::new().into(),
        scheduled_text: String::new().into(),
        distance_text: "30 分钟后".into(),
        badge: "待触发".into(),
        badge_kind: "pending".into(),
        selected: false,
        checked: false,
        sound_on: true,
        is_last_in_group: false,
        deleted_at_text: String::new().into(),
        group: "pending".into(),
        group_label: "即将触发".into(),
        group_count: "3".into(),
        group_first: true,
        tag: String::new().into(),
        tag_color: slint::Color::from_argb_u8(0, 0, 0, 0),
        priority_text: "普通".into(),
        priority_kind: "normal".into(),
    }
}

/// 上下键要真的派发到界面回调上；回车键在列表页触发「打开」。
#[test]
fn arrow_keys_reach_list_callbacks() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().unwrap();
    ui.set_rows(ModelRc::new(VecModel::from(vec![
        row("a", "第一条"),
        row("b", "第二条"),
        row("c", "第三条"),
    ])));
    ui.set_main_view("overview".into());
    ui.show().unwrap();

    let moves: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let moves = moves.clone();
        ui.on_list_move(move |delta| moves.borrow_mut().push(delta));
    }
    let opens = Rc::new(RefCell::new(0));
    {
        let opens = opens.clone();
        ui.on_list_open(move || *opens.borrow_mut() += 1);
    }

    let window = ui.window();
    // 测试后端不会自动把焦点交给界面，这里显式要一次，模拟窗口被激活。
    ui.invoke_take_key_focus();
    let press = |text: slint::SharedString| {
        window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
    };
    press(slint::platform::Key::DownArrow.into());
    press(slint::platform::Key::DownArrow.into());
    press(slint::platform::Key::UpArrow.into());
    assert_eq!(*moves.borrow(), vec![1, 1, -1], "方向键应按顺序派发");

    // 列表为空时回车不该触发打开。
    ui.set_has_next(false);
    press(slint::platform::Key::Return.into());
    assert_eq!(*opens.borrow(), 0, "没有下一条时回车不应打开");

    ui.set_has_next(true);
    press(slint::platform::Key::Return.into());
    assert_eq!(*opens.borrow(), 1, "有下一条时回车应打开");
}

/// 编辑页里方向键不能被列表抢走，否则光标在输入框里就动不了。
#[test]
fn edit_view_keeps_arrow_keys() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().unwrap();
    ui.set_rows(ModelRc::new(VecModel::from(vec![row("a", "第一条")])));
    ui.set_main_view("edit".into());
    ui.show().unwrap();

    let moves = Rc::new(RefCell::new(0));
    {
        let moves = moves.clone();
        ui.on_list_move(move |_| *moves.borrow_mut() += 1);
    }
    let window = ui.window();
    ui.invoke_take_key_focus();
    let text: slint::SharedString = slint::platform::Key::DownArrow.into();
    window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text });
    assert_eq!(*moves.borrow(), 0, "编辑页里方向键要留给文本编辑");
}

/// 弹窗键盘：Esc 与 Enter 都是「知道了」，数字键选稍后，O 打开主窗口。
#[test]
fn popup_keys_trigger_expected_callbacks() {
    let ui = MainWindow::new().unwrap();
    let popup = PopupWindow::new().unwrap();
    popup.set_heading("交季度报表".into());
    popup.show().unwrap();
    popup.invoke_take_key_focus();

    let dismissed = Rc::new(RefCell::new(0));
    {
        let dismissed = dismissed.clone();
        popup.on_dismiss(move || *dismissed.borrow_mut() += 1);
    }
    let snoozed: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let snoozed = snoozed.clone();
        popup.on_snooze(move |minutes| snoozed.borrow_mut().push(minutes));
    }
    let opened = Rc::new(RefCell::new(0));
    {
        let opened = opened.clone();
        popup.on_open_main(move || *opened.borrow_mut() += 1);
    }

    let press = |text: slint::SharedString| {
        popup
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        popup
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
    };

    press("1".into());
    press("4".into());
    assert_eq!(*snoozed.borrow(), vec![5, 60], "数字键要选到对应的稍后时长");

    press("o".into());
    assert_eq!(*opened.borrow(), 1, "O 应打开主窗口");
    assert_eq!(*dismissed.borrow(), 0, "打开主窗口不该关掉弹窗");

    press(slint::platform::Key::Escape.into());
    press(slint::platform::Key::Return.into());
    assert_eq!(*dismissed.borrow(), 2, "Esc 与 Enter 都按「知道了」处理");

    // 稍后次数用完：数字键不再生效，只剩 Enter / Esc。
    popup.set_snooze_blocked(true);
    press("2".into());
    assert_eq!(*snoozed.borrow(), vec![5, 60], "用完次数后数字键应失效");
    press(slint::platform::Key::Return.into());
    assert_eq!(*dismissed.borrow(), 3, "用完次数后 Enter 仍能关闭");
    let _ = ui;
}
