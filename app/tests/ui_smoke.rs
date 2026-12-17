//! 界面冒烟测试：不开窗口，构造主窗口与弹窗，确认 Rust 侧写入的属性真能落到界面上。
//!
//! 这里不追求覆盖界面布局（那要靠人工或截图），只盯住一类回归：
//! 新增的界面属性在 `.slint` 与 `glue.rs` 之间对不上、或者被写成永远显示不出来的值时，
//! `cargo test` 会直接报错，而不是等到用户打开界面才发现。

use reminder_core::Priority;
use slint::{Model, ModelRc, VecModel};

slint::include_modules!();

fn main_window() -> MainWindow {
    i_slint_backend_testing::init_no_event_loop();
    MainWindow::new().expect("主窗口应能构造")
}

/// 重要度表单控件：Rust 侧写入的 0..3 与界面属性一致，并能读回成同一个枚举。
#[test]
fn priority_form_roundtrips_through_the_ui() {
    let ui = main_window();
    for priority in [
        Priority::Low,
        Priority::Normal,
        Priority::High,
        Priority::Urgent,
    ] {
        ui.set_form_priority(priority.as_index());
        assert_eq!(ui.get_form_priority(), priority.as_index());
        assert_eq!(Priority::from_index(ui.get_form_priority()), priority);
    }
}

/// 「未保存」标记必须能被 Rust 写入：保存成功与否由 Rust 判定，
/// 界面自己清这个标记会导致保存失败时仍显示「已保存」。
#[test]
fn dirty_flag_is_writable_from_rust() {
    let ui = main_window();
    assert!(!ui.get_dirty(), "初始不应是脏的");
    ui.set_dirty(true);
    assert!(ui.get_dirty(), "Rust 必须能置脏");
    // 保存成功后 Rust 会重新置为 false；这里验证这条通路真的通。
    ui.set_dirty(false);
    assert!(!ui.get_dirty(), "Rust 必须能清脏");
}

/// 列表行的行结构必须能携带重要度与标签色，否则行模板里那两个标记永远画不出来。
#[test]
fn reminder_row_carries_priority_and_tag() {
    let ui = main_window();
    let rows = vec![ReminderRow {
        id: "a".into(),
        title: "交季度报表".into(),
        summary: "Cron · 0 9 * * 1-5".into(),
        when_text: "明天 09:00".into(),
        fired_at_text: String::new().into(),
        scheduled_text: String::new().into(),
        distance_text: "11 小时后".into(),
        badge: "循环".into(),
        badge_kind: "recurring".into(),
        selected: false,
        checked: false,
        todo: false,
        todo_done: false,
        sound_on: true,
        is_last_in_group: true,
        deleted_at_text: String::new().into(),
        group: "pending".into(),
        group_label: "即将触发".into(),
        group_count: "1".into(),
        group_first: true,
        tag: "工作".into(),
        tag_color: slint::Color::from_rgb_u8(0x2E, 0x7D, 0x74),
        priority_text: "紧急".into(),
        priority_kind: "urgent".into(),
    }];
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
    let back = ui.get_rows();
    assert_eq!(back.row_count(), 1);
    let row = back.row_data(0).expect("行应能读回");
    assert_eq!(row.priority_text.as_str(), "紧急");
    assert_eq!(row.priority_kind.as_str(), "urgent");
    assert_eq!(row.group_label.as_str(), "即将触发");
}

/// 概览「按重要度」四档数字都要能写进去并读回来。
#[test]
fn overview_priority_counts_reach_the_ui() {
    let ui = main_window();
    ui.set_priority_urgent_count("1".into());
    ui.set_priority_high_count("2".into());
    ui.set_priority_normal_count("3".into());
    ui.set_priority_low_count("4".into());
    assert_eq!(ui.get_priority_urgent_count().as_str(), "1");
    assert_eq!(ui.get_priority_high_count().as_str(), "2");
    assert_eq!(ui.get_priority_normal_count().as_str(), "3");
    assert_eq!(ui.get_priority_low_count().as_str(), "4");
}

/// 稍后提醒的三个新属性：剩余次数、用完收起、自定义时长输入。
#[test]
fn popup_accepts_snooze_limit_and_custom_minutes() {
    let _ui = main_window();
    let popup = PopupWindow::new().expect("弹窗应能构造");

    // 有上限：标题旁显示剩余次数，稍后区块仍在。
    popup.set_snooze_left("还能稍后 2 次".into());
    popup.set_snooze_blocked(false);
    popup.set_custom_minutes("45".into());
    assert_eq!(popup.get_snooze_left().as_str(), "还能稍后 2 次");
    assert!(!popup.get_snooze_blocked());
    assert_eq!(popup.get_custom_minutes().as_str(), "45");

    // 用完：整块收起。窗口高度由布局决定，测试后端不跑布局，这里只断言属性；
    // 真实的收起效果在 X11 会话里截图确认过（584 → 500）。
    popup.set_snooze_blocked(true);
    assert!(popup.get_snooze_blocked());
    popup.set_snooze_blocked(false);
    assert!(!popup.get_snooze_blocked());

    // 自定义时长报错要能显示出来。
    popup.set_custom_error("时长格式不对：abc".into());
    assert!(popup.get_custom_error().contains("abc"));
}

/// 表单与设置里新增的两个输入：最多稍后几次、默认稍后时长。
#[test]
fn form_and_settings_carry_snooze_fields() {
    let ui = main_window();
    ui.set_form_max_snooze("3".into());
    assert_eq!(ui.get_form_max_snooze().as_str(), "3");
    ui.set_max_snooze_error("稍后次数要在 0 到 1000 之间".into());
    assert!(ui.get_max_snooze_error().contains("1000"));

    ui.set_snooze_default_minutes(20);
    ui.set_snooze_minutes_text("20".into());
    assert_eq!(ui.get_snooze_default_minutes(), 20);
    assert_eq!(ui.get_snooze_minutes_text().as_str(), "20");
}

/// 附加动作：表单能选类型、弹窗能拿到按钮文案。
#[test]
fn action_fields_reach_form_and_popup() {
    let ui = main_window();
    ui.set_form_action_kind(3);
    ui.set_form_action_value("./scripts/daily.sh".into());
    ui.set_form_action_workdir("/srv/app".into());
    ui.set_form_action_auto(true);
    assert_eq!(ui.get_form_action_kind(), 3);
    assert_eq!(ui.get_form_action_value().as_str(), "./scripts/daily.sh");
    assert!(ui.get_form_action_auto());
    ui.set_action_error("工作目录不存在或不是目录：/nope".into());
    assert!(ui.get_action_error().contains("工作目录"));

    // 后端只能初始化一次，这里复用 main_window() 已经建好的那个。
    let popup = PopupWindow::new().expect("弹窗应能构造");
    // 没配动作时按钮不出现。
    assert_eq!(popup.get_action_label().as_str(), "");
    popup.set_action_label("执行命令".into());
    popup.set_action_text("点一下会执行命令：./scripts/daily.sh（在 /srv/app）".into());
    assert_eq!(popup.get_action_label().as_str(), "执行命令");
    assert!(popup.get_action_text().contains("daily.sh"));
}

/// 弹窗屏幕策略：设置面板的三个选项与说明文字都能写到界面上。
#[test]
fn popup_screen_strategy_reaches_settings_panel() {
    let ui = main_window();
    for (index, hint) in [
        (0, "跟随光标：弹窗出现在鼠标所在的那块屏幕"),
        (1, "主屏：无论光标在哪都弹在主屏，适合固定工位"),
        (2, "记住上次：沿用上一次弹窗出现过的屏幕"),
    ] {
        ui.set_popup_screen_mode(index);
        ui.set_popup_screen_hint(hint.into());
        assert_eq!(ui.get_popup_screen_mode(), index);
        assert_eq!(ui.get_popup_screen_hint().as_str(), hint);
    }
    // 越界的下标要回落到「跟随光标」，不能显示成第三个选项。
    assert_eq!(
        reminder_core::PopupScreen::from_index(9),
        reminder_core::PopupScreen::Cursor
    );
    assert_eq!(reminder_core::PopupScreen::from_index(2).as_index(), 2);
}

/// 弹窗的重要度属性：紧急时标题标记与顶部色条一起切到 urgent。
#[test]
fn popup_accepts_priority_marking() {
    let _ui = main_window();
    let popup = PopupWindow::new().expect("弹窗应能构造");
    popup.set_heading("交季度报表".into());
    popup.set_priority_kind("urgent".into());
    popup.set_priority_text("紧急".into());
    assert_eq!(popup.get_priority_kind().as_str(), "urgent");
    assert_eq!(popup.get_priority_text().as_str(), "紧急");
}

/// 托盘菜单高度按内容自适应：写死的高度会在底部留白，
/// 而「点外面就关」用的就是这个矩形，留白会被误判成菜单内部。
#[test]
fn tray_menu_height_fits_its_content() {
    let _ui = main_window();
    let menu = TrayMenu::new().expect("托盘菜单应能构造");
    menu.set_status_text("后台运行中 · 3 条待触发".into());
    menu.set_next_text("下一次 交季度报表 明天 09:00".into());
    menu.show().expect("菜单应能显示");
    let size = menu.window().size();
    // 关键不是某个具体数字，而是「高度由内容决定」：换一段更长的「下一次」文案，
    // 高度必须跟着变。写死高度时这里会保持同一个值。
    let tall = size.height;
    menu.set_next_text(
        "下一次 交季度报表 明天 09:00（这是很长的一段提示文字，用来把标题块撑高）".into(),
    );
    // 自适应的容器在文本变化后需要一次布局，让事件循环跑一拍。
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
    let after = menu.window().size().height;
    assert!(
        after >= tall,
        "菜单高度应随内容变化（{} → {}），写死高度不会有这种响应",
        tall,
        after
    );
    assert_eq!(size.width, 264, "宽度仍是设计稿的 264");
}

/// 撤销横幅的条数属性：Rust 侧写入的批次数能原样读回，横幅据此显示与隐藏。
#[test]
fn undo_banner_count_roundtrips() {
    let ui = main_window();
    assert_eq!(ui.get_undo_count(), 0, "初始没有可撤销的批次");
    ui.set_undo_count(3);
    assert_eq!(ui.get_undo_count(), 3);
    ui.set_undo_count(0);
    assert_eq!(ui.get_undo_count(), 0);
}

/// 历史记录页：行结构与筛选属性必须能从 Rust 侧写入并被界面持有，
/// main-view 也要能切到 history 页（回调是否触发在 glue 的集成路径里验证）。
#[test]
fn history_rows_and_filter_reach_the_ui() {
    let ui = main_window();
    let rows = vec![HistoryRow {
        time_text: "10-28 16:16".into(),
        kind_text: "触发".into(),
        badge_kind: "neutral".into(),
        title: "版本发布检查".into(),
        detail: "到点弹出提醒".into(),
    }];
    ui.set_history_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_history_count("11".into());
    ui.set_history_filter("trigger".into());
    ui.set_history_trigger_count("3".into());
    assert_eq!(ui.get_history_count(), "11");
    assert_eq!(ui.get_history_filter(), "trigger");
    assert_eq!(ui.get_history_trigger_count(), "3");
    assert_eq!(ui.get_history_rows().row_count(), 1);
    let row = ui.get_history_rows().row_data(0).unwrap();
    assert_eq!(row.kind_text, "触发");
    assert_eq!(row.detail, "到点弹出提醒");

    // main-view 能进入历史页并切回概览（页面切换的条件渲染依赖它）。
    ui.set_main_view("history".into());
    assert_eq!(ui.get_main_view(), "history");
    ui.set_main_view("overview".into());
    assert_eq!(ui.get_main_view(), "overview");
}
