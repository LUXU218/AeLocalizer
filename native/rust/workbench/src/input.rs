use i_slint_core::{
    item_tree::ItemTreeRc,
    items::{AccessibleRole, PopupClosePolicy},
    lengths::{LogicalPoint, LogicalRect},
    window::{PopupWindowLocation, WindowInner, WindowKind},
};
use slint::{
    ComponentHandle, Window,
    platform::WindowEvent as SlintEvent,
    winit_030::{
        EventResult, WinitWindowAccessor,
        winit::event::{ElementState, MouseButton, WindowEvent},
    },
};

use crate::{NamePointerPhase, Workbench};

pub(crate) fn install_popup_dismissal(window: &Window) {
    install(window, None);
}

pub(crate) fn install_workbench_input(ui: &Workbench) {
    install(ui.window(), Some(ui.as_weak()));
}

fn install(window: &Window, workbench: Option<slint::Weak<Workbench>>) {
    let mut cursor = None;
    let mut shift = false;
    let mut translation_pointer = TranslationPointer::default();
    window.on_winit_window_event(move |window, event| {
        let phase = match *event {
            WindowEvent::ModifiersChanged(modifiers) => {
                shift = modifiers.state().shift_key();
                None
            }
            WindowEvent::CursorMoved { position, .. } => {
                cursor = Some(position);
                Some(NamePointerPhase::Move)
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => Some(if state == ElementState::Pressed {
                NamePointerPhase::Press
            } else {
                NamePointerPhase::Release
            }),
            WindowEvent::Focused(false) => {
                shift = false;
                Some(NamePointerPhase::Cancel)
            }
            _ => None,
        };
        let (Some(phase), Some(point)) = (phase, cursor) else {
            return EventResult::Propagate;
        };
        let point = point.to_logical::<f32>(f64::from(window.scale_factor()));
        let point = LogicalPoint::new(point.x, point.y);
        if phase == NamePointerPhase::Press {
            dismiss_popup_outside(window, point);
        }
        if let Some(ui) = workbench.as_ref().and_then(slint::Weak::upgrade)
            && translation_pointer.route(&ui, phase, point, shift)
            && phase != NamePointerPhase::Cancel
        {
            return EventResult::PreventDefault;
        }
        EventResult::Propagate
    });
}

#[derive(Default)]
struct TranslationPointer {
    taken: bool,
}

impl TranslationPointer {
    fn route(
        &mut self,
        ui: &Workbench,
        phase: NamePointerPhase,
        position: LogicalPoint,
        extend: bool,
    ) -> bool {
        let window = ui.window();
        if !WindowInner::from_pub(window).active_popups().is_empty() {
            ui.invoke_name_translation_pointer(NamePointerPhase::Cancel, 0.0, 0.0, false);
            self.taken = false;
            return false;
        }
        let handled = ui.invoke_name_translation_pointer(phase, position.x, position.y, extend);
        if handled && phase == NamePointerPhase::Move && !self.taken {
            // A native text selection remains active until the list confirms a cross-row drag.
            window.dispatch_event(SlintEvent::PointerExited);
        }
        self.taken = handled && matches!(phase, NamePointerPhase::Press | NamePointerPhase::Move);
        handled
    }
}

fn dismiss_popup_outside(window: &Window, position: LogicalPoint) {
    let window = WindowInner::from_pub(window);
    let popup_id = window.active_popups().last().and_then(|popup| {
        if !matches!(popup.window_kind, WindowKind::Popup)
            || popup.close_policy != PopupClosePolicy::CloseOnClickOutside
        {
            return None;
        }
        let PopupWindowLocation::ChildWindow(offset) = &popup.location else {
            return None;
        };
        let tree = ItemTreeRc::borrow_pin(&popup.component);
        let bounds = tree.as_ref().item_geometry(0);
        if bounds.contains(position - offset.to_vector()) {
            return None;
        }
        if let Some(trigger) = popup.parent_item.upgrade()
            && trigger.accessible_role() == AccessibleRole::Combobox
        {
            let bounds = trigger.geometry();
            let origin = trigger.map_to_window(bounds.origin);
            if LogicalRect::new(origin, bounds.size).contains(position) {
                // Let Slint dismiss the popup when its own trigger is clicked again.
                return None;
            }
        }
        Some(popup.popup_id)
    });
    if let Some(popup_id) = popup_id {
        // Slint 1.19 dismisses an embedded popup after hit testing. Close it
        // before the original press so the control under it receives that press.
        window.close_popup(popup_id);
    }
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
