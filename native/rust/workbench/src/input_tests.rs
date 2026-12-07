use i_slint_core::{
    accessibility::AccessibleStringProperty, item_tree::ItemRc, lengths::logical_position_to_api,
};
use slint::{
    ComponentHandle, ModelRc, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};

use super::*;
use crate::{CaptureState, NamesState, PanelsState, Workbench};

#[test]
fn sidebar_switches_on_the_first_press_and_release() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.show().unwrap();

    click(ui.window(), by_label(ui.window(), "搜索插件或厂商"));
    for (label, route) in [("效果名称", 1), ("词条补录", 3), ("插件翻译", 0)] {
        click(ui.window(), by_label(ui.window(), label));
        assert_eq!(ui.get_route(), route, "{label}");
    }
}

#[test]
fn names_workspace_uses_the_available_height_after_resizing() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_route(1);
    ui.show().unwrap();
    let window = ui.window();

    for height in [500.0, 760.0, 880.0] {
        window.set_size(slint::LogicalSize::new(1180.0, height));
        let sidebar = by_label(window, "工作台导航");
        assert_eq!(sidebar.geometry().size.height, height - 44.0 - 28.0);
    }
}

#[test]
fn clicking_sidebar_dismisses_version_popup_and_switches_page() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_versions(ModelRc::new(VecModel::from(vec![
        "2024".into(),
        "2025".into(),
    ])));
    ui.set_version_index(1);
    ui.show().unwrap();
    let window = ui.window();
    let inner = WindowInner::from_pub(window);
    inner.ensure_tree_instantiated();
    let combo = find_item(ItemRc::new_root(inner.component()), &|item| {
        item.accessible_role() == AccessibleRole::Combobox
    })
    .unwrap();

    click(window, combo);
    assert_eq!(inner.active_popups().len(), 1);
    let PopupWindowLocation::ChildWindow(offset) = inner.active_popups()[0].location else {
        panic!("Expected embedded version popup");
    };
    dismiss_popup_outside(window, offset + LogicalPoint::new(8.0, 8.0).to_vector());
    assert_eq!(inner.active_popups().len(), 1);

    click(window, by_label(window, "效果名称"));
    assert_eq!(ui.get_route(), 1);
    assert!(inner.active_popups().is_empty());
}

#[test]
fn clicking_batch_backdrop_closes_the_popup_without_switching_pages() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(1);
    ui.global::<NamesState>().set_scanned(true);
    ui.show().unwrap();
    let window = ui.window();
    let inner = WindowInner::from_pub(window);

    click(window, by_label(window, "批量写入"));
    assert_eq!(inner.active_popups().len(), 1);
    let viewport = window.size().to_logical(window.scale_factor());
    let card_corner = LogicalPoint::new(
        (viewport.width - (viewport.width - 40.0).min(720.0)) / 2.0 + 20.0,
        (viewport.height - (viewport.height - 40.0).min(460.0)) / 2.0 + 8.0,
    );
    click_at(window, card_corner);
    assert_eq!(inner.active_popups().len(), 1);

    click(window, by_label(window, "词条补录"));
    assert_eq!(ui.get_route(), 1);
    assert!(inner.active_popups().is_empty());
    click(window, by_label(window, "词条补录"));
    assert_eq!(ui.get_route(), 3);
}

#[test]
fn capture_filter_and_override_open_on_first_click() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(3);
    ui.show().unwrap();
    let window = ui.window();
    let inner = WindowInner::from_pub(window);

    click(window, by_label(window, "复选框"));
    assert_eq!(ui.global::<CaptureState>().get_term_filter(), 3);
    click(window, by_label(window, "效果名"));
    assert_eq!(ui.global::<CaptureState>().get_term_filter(), 4);
    click(window, by_label(window, "按效果改下拉译名"));
    assert_eq!(inner.active_popups().len(), 1);
}

#[test]
fn capture_manual_editor_accepts_input_after_one_click() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(3);
    ui.show().unwrap();

    let window = ui.window();
    click(window, by_label(window, "手动补词"));
    window.dispatch_event(WindowEvent::KeyPressed { text: "Q".into() });
    assert_eq!(ui.global::<CaptureState>().get_paste().as_str(), "Q");
}

#[test]
fn capture_pending_details_render_and_retry_uses_the_pending_action() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(3);
    crate::pages::capture::observe_auto(
        &ui,
        &serde_json::json!({
            "available": true, "canRetry": true, "status": "有待处理的词条",
            "pending": [{
                "kind": "enum", "effect": "Sample Effect", "parameter": "Blend",
                "en": "Sample Blend", "reason": "下拉译名超出当前 AE 的可用容量"
            }],
        }),
    );
    let action = std::rc::Rc::new(std::cell::RefCell::new(slint::SharedString::default()));
    let published = action.clone();
    ui.global::<CaptureState>().on_action(move |name| {
        published.replace(name);
    });
    ui.show().unwrap();
    let window = ui.window();
    let inner = WindowInner::from_pub(window);

    click(window, by_label(window, "待处理（1）"));
    let pane = inner.active_popups()[0].component.clone();
    assert!(
        find_item(ItemRc::new_root(pane), &|item| {
            item.accessible_string_property(AccessibleStringProperty::Label)
                .is_some_and(|text| text == "Sample Blend")
        })
        .is_some()
    );
    window.dispatch_event(WindowEvent::KeyPressed {
        text: "\u{001b}".into(),
    });
    assert!(inner.active_popups().is_empty());
    click(window, by_label(window, "重试待处理"));
    assert_eq!(action.borrow().as_str(), "retry-pending");
}

#[test]
fn engine_rescue_disclosure_and_action_fit_at_workbench_minimum_size() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(2);
    ui.window().set_size(slint::LogicalSize::new(840.0, 500.0));
    let action = std::rc::Rc::new(std::cell::RefCell::new(slint::SharedString::default()));
    let published = action.clone();
    ui.on_engine_action(move |command| {
        published.replace(command);
    });
    ui.show().unwrap();

    let window = ui.window();
    click(window, by_label(window, "AE 启动故障处理"));
    click(window, by_label(window, "停止引擎并结束 AE"));
    assert_eq!(action.borrow().as_str(), "engine-rescue-target");
}

#[test]
fn panel_restore_dialog_focuses_confirmation_and_supports_cancellation() {
    use std::{cell::RefCell, rc::Rc};

    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_route(5);
    ui.set_service_ready(true);
    let state = ui.global::<PanelsState>();
    state.set_can_restore(true);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let received = actions.clone();
    state.on_action(move |action| received.borrow_mut().push(action));
    ui.show().unwrap();
    let window = ui.window();
    let inner = WindowInner::from_pub(window);
    let press = |key: Key| {
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    };

    for (signed, open_label) in [(false, "恢复原文"), (true, "移除汉化副本")] {
        state.set_signed_copy(signed);
        click(window, by_label(window, open_label));
        assert_eq!(inner.active_popups().len(), 1);
        click(window, by_label(window, "设置"));
        assert_eq!(ui.get_route(), 5);
        assert_eq!(inner.active_popups().len(), 1);
        press(Key::Escape);
        assert!(inner.active_popups().is_empty());
        assert!(actions.borrow().is_empty());

        click(window, by_label(window, open_label));
        press(Key::Tab);
        press(Key::Return);
        assert!(inner.active_popups().is_empty());
        assert!(actions.borrow().is_empty());

        click(window, by_label(window, open_label));
        press(Key::Return);
        assert!(inner.active_popups().is_empty());
        assert_eq!(actions.borrow().as_slice(), ["restore"]);
        actions.borrow_mut().clear();
    }
}

#[test]
fn engine_channel_toggles_are_available_before_scanning() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(2);
    let action = std::rc::Rc::new(std::cell::RefCell::new(None));
    let published = action.clone();
    ui.on_channel_toggle(move |channel, on| {
        published.replace(Some((channel, on)));
    });
    ui.show().unwrap();
    let window = ui.window();

    click(window, by_label(window, "参数名与下拉值"));
    assert_eq!(action.borrow().clone(), Some(("lang".into(), true)));
}

fn by_label(window: &Window, label: &str) -> ItemRc {
    let inner = WindowInner::from_pub(window);
    inner.ensure_tree_instantiated();
    find_item(ItemRc::new_root(inner.component()), &|item| {
        item.accessible_string_property(AccessibleStringProperty::Label)
            .is_some_and(|text| text == label)
    })
    .unwrap_or_else(|| panic!("Cannot find control: {label}"))
}

fn find_item(item: ItemRc, matches: &impl Fn(&ItemRc) -> bool) -> Option<ItemRc> {
    if matches(&item) {
        return Some(item);
    }
    let mut child = item.first_child();
    while let Some(item) = child {
        child = item.next_sibling();
        if let Some(found) = find_item(item, matches) {
            return Some(found);
        }
    }
    None
}

fn click(window: &Window, item: ItemRc) {
    let bounds = item.geometry();
    click_at(window, item.map_to_native_window(bounds.center()));
}

fn click_at(window: &Window, position: LogicalPoint) {
    dismiss_popup_outside(window, position);
    let position = logical_position_to_api(position);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
}

#[test]
fn accessibility_values_save_through_the_inline_editors() {
    use i_slint_core::accessibility::AccessibilityAction;
    use std::{cell::RefCell, rc::Rc};

    let action = AccessibilityAction::SetValue("S_辉光".into());
    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(1);
    let names = ui.global::<NamesState>();
    names.set_visible_count(1);
    names.set_rows(ModelRc::new(VecModel::from(vec![crate::EffectNameRow {
        en: "S_Glow".into(),
        zh: "S_光晕".into(),
        ..Default::default()
    }])));
    let saved = Rc::new(RefCell::new(Vec::new()));
    let published = saved.clone();
    names.on_save_name(move |en, zh| published.borrow_mut().push((en, zh)));
    ui.show().unwrap();
    let window = ui.window();
    by_label(window, "S_Glow 的中文译文").accessible_action(&action);
    assert_eq!(*saved.borrow(), [("S_Glow".into(), "S_辉光".into())]);

    let dictionary = ui.global::<crate::DictionaryState>();
    dictionary.set_rows(ModelRc::new(VecModel::from(vec![crate::DictionaryRow {
        en: "Sample".into(),
        zh: "样本".into(),
        ..Default::default()
    }])));
    let published = saved.clone();
    dictionary.on_save_entry(move |en, _, zh| published.borrow_mut().push((en, zh)));
    click(window, by_label(window, "词典"));
    by_label(window, "Sample 的译文")
        .accessible_action(&AccessibilityAction::SetValue("示例".into()));
    assert_eq!(saved.borrow()[1], ("Sample".into(), "示例".into()));
}

#[test]
fn effects_translation_column_keeps_native_editing_and_copies_across_rows() {
    use std::{cell::RefCell, rc::Rc};

    i_slint_backend_testing::init_no_event_loop();
    let ui = Workbench::new().unwrap();
    ui.set_service_ready(true);
    ui.set_route(1);
    let names = ui.global::<NamesState>();
    names.set_visible_count(3);
    names.set_selected_count(3);
    names.set_rows(ModelRc::new(VecModel::from(
        [("First", "甲"), ("Second", "乙"), ("Third", "丙")]
            .into_iter()
            .map(|(en, zh)| crate::EffectNameRow {
                en: en.into(),
                zh: zh.into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));
    let swept = Rc::new(RefCell::new(Vec::new()));
    let received = swept.clone();
    names.on_sweep(move |from, to| received.borrow_mut().push((from, to)));
    let toggled = Rc::new(RefCell::new(Vec::new()));
    let received = toggled.clone();
    names.on_toggle(move |en, extend| received.borrow_mut().push((en, extend)));
    let copied = Rc::new(RefCell::new(Vec::new()));
    let received = copied.clone();
    names.on_copy_selection(move |translated| received.borrow_mut().push(translated));
    let saved = Rc::new(RefCell::new(Vec::new()));
    let received = saved.clone();
    names.on_save_name(move |en, zh| received.borrow_mut().push((en, zh)));

    ui.show().unwrap();
    let window = ui.window();
    let point = |label| {
        let item = by_label(window, label);
        item.map_to_native_window(item.geometry().center())
    };
    let first = point("First 的中文译文");
    let third = point("Third 的中文译文");
    let mut router = TranslationPointer::default();
    let button = PointerEventButton::Left;
    let dispatch = |event| window.dispatch_event(event);

    assert!(!router.route(&ui, NamePointerPhase::Press, first, false));
    dispatch(WindowEvent::PointerPressed {
        position: logical_position_to_api(first),
        button,
    });
    let within = first + i_slint_core::lengths::LogicalVector::new(12.0, 0.0);
    assert!(!router.route(&ui, NamePointerPhase::Move, within, false));
    dispatch(WindowEvent::PointerMoved {
        position: logical_position_to_api(within),
    });
    assert!(!router.route(&ui, NamePointerPhase::Release, within, false));
    dispatch(WindowEvent::PointerReleased {
        position: logical_position_to_api(within),
        button,
    });
    dispatch(WindowEvent::KeyPressed { text: "Q".into() });
    dispatch(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(saved.borrow().len(), 1);
    assert_eq!(saved.borrow()[0].0.as_str(), "First");
    assert!(saved.borrow()[0].1.contains('Q'));
    assert!(swept.borrow().is_empty());

    assert!(!router.route(&ui, NamePointerPhase::Press, first, false));
    dispatch(WindowEvent::PointerPressed {
        position: logical_position_to_api(first),
        button,
    });
    assert!(router.route(&ui, NamePointerPhase::Move, third, false));
    assert!(router.route(&ui, NamePointerPhase::Release, third, false));
    assert_eq!(*swept.borrow(), [(0, 2)]);

    let ctrl_c = || {
        dispatch(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        dispatch(WindowEvent::KeyPressed { text: "c".into() });
        dispatch(WindowEvent::KeyReleased { text: "c".into() });
        dispatch(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
    };
    ctrl_c();
    assert_eq!(*copied.borrow(), [true]);

    click(window, by_label(window, "First"));
    ctrl_c();
    assert_eq!(*copied.borrow(), [true, false]);
    assert!(router.route(&ui, NamePointerPhase::Press, third, true));
    assert!(router.route(&ui, NamePointerPhase::Release, third, true));
    assert_eq!(toggled.borrow().last().unwrap(), &("Third".into(), true));
    ctrl_c();
    assert_eq!(*copied.borrow(), [true, false, true]);
}
