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
        todo: false,
        todo_done: false,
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
    // 测试后端不会自动把焦点交给界面，这里显式要一次。
    // 真实运行时同样要这么做：Slint 不替窗口挑初始焦点项，焦点项为空时按键整条被丢掉。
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

/// Home / End 跳到首尾，PageUp / PageDown 按 page-step 翻页。
/// 边界截断在 core::move_selection 里有单测，这里只验证按键派发到的步长。
#[test]
fn home_end_and_page_keys_dispatch_expected_steps() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().unwrap();
    ui.set_rows(ModelRc::new(VecModel::from(vec![
        row("a", "第一条"),
        row("b", "第二条"),
    ])));
    ui.show().unwrap();

    let moves = Rc::new(RefCell::new(Vec::new()));
    {
        let moves = moves.clone();
        ui.on_list_move(move |delta| moves.borrow_mut().push(delta));
    }
    let window = ui.window();
    ui.invoke_take_key_focus();
    let press = |text: slint::SharedString| {
        window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
    };

    press(slint::platform::Key::PageDown.into());
    press(slint::platform::Key::PageUp.into());
    press(slint::platform::Key::Home.into());
    press(slint::platform::Key::End.into());
    assert_eq!(
        *moves.borrow(),
        vec![5, -5, -1_000_000, 1_000_000],
        "翻页与首尾要派发到对应的步长"
    );

    // 页步可调：改小后 PageDown 跟着变小。
    ui.set_page_step(2);
    press(slint::platform::Key::PageDown.into());
    assert_eq!(
        moves.borrow().last().copied(),
        Some(2),
        "page-step 应能调小"
    );
}

/// 侧栏列表只要拿到键盘焦点，方向键就归它——不管右侧停在概览还是编辑页。
///
/// 之前用 `main-view == "overview"` 当开关，点过任意一条就切到 "edit"，
/// 于是「点一条之后快捷键全哑」；现在改由侧栏那一层 FocusScope 的焦点决定。
#[test]
fn list_keeps_arrow_keys_in_both_views() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().unwrap();
    ui.set_rows(ModelRc::new(VecModel::from(vec![
        row("a", "第一条"),
        row("b", "第二条"),
    ])));
    ui.show().unwrap();

    let moves = Rc::new(RefCell::new(0));
    {
        let moves = moves.clone();
        ui.on_list_move(move |_| *moves.borrow_mut() += 1);
    }
    let window = ui.window();
    let press = |text: slint::SharedString| {
        window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
    };

    ui.set_main_view("overview".into());
    ui.invoke_take_key_focus();
    press(slint::platform::Key::DownArrow.into());
    assert_eq!(*moves.borrow(), 1, "概览页里方向键归列表");

    ui.set_main_view("edit".into());
    press(slint::platform::Key::DownArrow.into());
    assert_eq!(*moves.borrow(), 2, "编辑页里焦点仍在侧栏，方向键照样翻列表");
}

/// Esc 的退层顺序：有关键字先清搜索，有多选/回收站先退出，最后才把焦点交回列表。
#[test]
fn escape_clears_search_before_leaving_the_field() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().unwrap();
    ui.set_rows(ModelRc::new(VecModel::from(vec![row("a", "第一条")])));
    ui.show().unwrap();

    let searches = Rc::new(RefCell::new(Vec::new()));
    {
        let searches = searches.clone();
        ui.on_search_changed(move |text| searches.borrow_mut().push(text.to_string()));
    }
    let window = ui.window();
    ui.invoke_take_key_focus();
    let press = |text: slint::SharedString| {
        window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
    };

    ui.set_search_text("报表".into());
    press(slint::platform::Key::Escape.into());
    assert_eq!(ui.get_search_text().as_str(), "", "Esc 应先清空搜索关键字");
    assert_eq!(
        searches.borrow().last().map(String::as_str),
        Some(""),
        "清空要同步通知 Rust 侧刷新列表"
    );

    // 已经是空的：Esc 就把焦点交回列表，不再重复清。
    let before = searches.borrow().len();
    press(slint::platform::Key::Escape.into());
    assert_eq!(
        searches.borrow().len(),
        before,
        "空关键字时 Esc 不该再触发一次搜索回调"
    );
}

/// 焦点只落在窗口那一层时（比如点了编辑页的空白），方向键不能去翻列表，
/// 但 Ctrl+N / Ctrl+S / Ctrl+F 这类全局键仍然要走到。
#[test]
fn window_focus_keeps_arrows_away_from_list() {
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
    let created = Rc::new(RefCell::new(0));
    {
        let created = created.clone();
        ui.on_new_reminder(move || *created.borrow_mut() += 1);
    }
    let window = ui.window();
    ui.invoke_take_window_focus();
    let text: slint::SharedString = slint::platform::Key::DownArrow.into();
    window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text });
    assert_eq!(*moves.borrow(), 0, "窗口级焦点不该翻列表");

    // 组合键走的是外层 FocusScope，跟列表焦点无关。
    let press = |text: slint::SharedString, control: bool| {
        window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(slint::platform::WindowEvent::KeyReleased { text: text.clone() });
        let _ = control;
    };
    press("n".into(), true);
    // 测试后端无法真正按下 Ctrl，这里只保证普通字符不会误触发新建。
    assert_eq!(*created.borrow(), 0, "不带修饰键的 n 不该新建");
}

/// 选中一条之后，Del 移入回收站、Space 切换启用。
#[test]
fn delete_and_space_reach_list_callbacks() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().unwrap();
    ui.set_rows(ModelRc::new(VecModel::from(vec![row("a", "第一条")])));
    ui.set_list_selected("a".into());
    ui.show().unwrap();

    let removed = Rc::new(RefCell::new(0));
    {
        let removed = removed.clone();
        ui.on_list_remove(move || *removed.borrow_mut() += 1);
    }
    let toggled = Rc::new(RefCell::new(0));
    {
        let toggled = toggled.clone();
        ui.on_list_toggle(move || *toggled.borrow_mut() += 1);
    }
    let window = ui.window();
    ui.invoke_take_key_focus();
    let press = |text: slint::SharedString| {
        window.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
    };
    press(slint::platform::Key::Delete.into());
    press(" ".into());
    assert_eq!(*removed.borrow(), 1, "Del 应移入回收站");
    assert_eq!(*toggled.borrow(), 1, "Space 应切换启用");

    // 没有选中项时这两个键都不该动手。
    ui.set_list_selected("".into());
    press(slint::platform::Key::Delete.into());
    press(" ".into());
    assert_eq!(*removed.borrow(), 1, "没选中时 Del 不动");
    assert_eq!(*toggled.borrow(), 1, "没选中时 Space 不动");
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
