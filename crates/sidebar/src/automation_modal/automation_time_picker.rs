use super::AutomationModal;
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Role, ScrollStrategy,
    UniformListScrollHandle, WeakEntity, uniform_list,
};
use std::time::{Duration, Instant};
use ui::{ListItem, ScrollAxes, Scrollbars, WithScrollbar, prelude::*};
use util::ResultExt as _;

const SLOTS_PER_HOUR: usize = 4;
const SLOT_COUNT: usize = 24 * SLOTS_PER_HOUR;
const ROW_HEIGHT: Rems = rems(1.75);

fn time_label(slot: usize) -> String {
    format!(
        "{:02}:{:02}",
        slot / SLOTS_PER_HOUR,
        slot % SLOTS_PER_HOUR * 15
    )
}

pub(super) struct AutomationTimePicker {
    modal: WeakEntity<AutomationModal>,
    focus: FocusHandle,
    trigger: FocusHandle,
    saved: Option<usize>,
    highlighted: usize,
    scroll: UniformListScrollHandle,
    digits: String,
    last_digit: Option<Instant>,
}

pub(super) fn open(
    modal: &WeakEntity<AutomationModal>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<AutomationTimePicker>> {
    let entity = modal.upgrade()?;
    let schedule = &entity.read(cx).schedule;
    let saved = (0..SLOT_COUNT).find(|&slot| time_label(slot) == schedule.time.as_ref());
    let highlighted = saved.unwrap_or(0);
    let trigger = schedule.time_focus.clone();
    Some(cx.new(|cx| {
        let focus = cx.focus_handle();
        cx.on_blur(&focus, window, |_, _, cx| cx.emit(DismissEvent))
            .detach();
        let scroll = UniformListScrollHandle::new();
        scroll.scroll_to_item_strict(highlighted, ScrollStrategy::Center);
        AutomationTimePicker {
            modal: modal.clone(),
            focus,
            trigger,
            saved,
            highlighted,
            scroll,
            digits: String::new(),
            last_digit: None,
        }
    }))
}

impl AutomationTimePicker {
    fn highlight(&mut self, slot: usize, cx: &mut Context<Self>) {
        self.highlighted = slot;
        self.scroll.scroll_to_item(slot, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn navigate(&mut self, slot: usize, cx: &mut Context<Self>) {
        self.digits.clear();
        self.highlight(slot, cx);
    }

    fn type_digit(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke.key;
        if event.keystroke.modifiers.modified() || !matches!(key.as_bytes(), [b'0'..=b'9']) {
            return;
        }
        cx.stop_propagation();
        let now = Instant::now();
        if self
            .last_digit
            .is_none_or(|last| now.duration_since(last) > Duration::from_secs(1))
        {
            self.digits.clear();
        }
        self.last_digit = Some(now);
        self.digits.push_str(key);
        let matching_slot = |digits: &str| {
            (0..SLOT_COUNT).find(|&slot| time_label(slot).replace(':', "").starts_with(digits))
        };
        let slot = matching_slot(&self.digits).or_else(|| {
            self.digits.clear();
            self.digits.push_str(key);
            matching_slot(key)
        });
        if let Some(slot) = slot {
            self.highlight(slot, cx);
        }
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger.focus(window, cx);
        cx.emit(DismissEvent);
    }

    fn confirm(&self, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.modal
            .update(cx, |modal, cx| {
                modal.schedule.time = time_label(slot).into();
                cx.notify();
            })
            .log_err();
        self.close(window, cx);
    }
}

impl Focusable for AutomationTimePicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<DismissEvent> for AutomationTimePicker {}

impl Render for AutomationTimePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("automation-time-menu")
            .role(Role::Menu)
            .aria_label("When")
            .track_focus(&self.focus)
            .key_context("menu")
            .elevation_2(cx)
            .w(rems(7.))
            .p_1()
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, _, cx| {
                this.navigate(this.highlighted.saturating_sub(1), cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| {
                this.navigate((this.highlighted + 1).min(SLOT_COUNT - 1), cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectFirst, _, cx| this.navigate(0, cx)))
            .on_action(
                cx.listener(|this, _: &menu::SelectLast, _, cx| this.navigate(SLOT_COUNT - 1, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.confirm(this.highlighted, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.close(window, cx)))
            .on_key_down(cx.listener(Self::type_digit))
            .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                window.prevent_default()
            })
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .child(
                uniform_list(
                    "automation-times",
                    SLOT_COUNT,
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        range
                            .map(|slot| {
                                let time = time_label(slot);
                                let saved = Some(slot) == this.saved;
                                ListItem::new(slot)
                                    .height(ROW_HEIGHT)
                                    .aria_role(Role::MenuItemRadio)
                                    .aria_label(time.clone())
                                    .aria_checked(saved)
                                    .toggle_state(slot == this.highlighted)
                                    .when(slot == this.highlighted, |row| {
                                        row.aria_active_descendant()
                                    })
                                    .child(Label::new(time))
                                    .when(saved, |row| {
                                        row.end_slot(
                                            Icon::new(IconName::Check).size(IconSize::Small),
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm(slot, window, cx)
                                    }))
                            })
                            .collect()
                    }),
                )
                .debug_selector(|| "automation-times".into())
                .track_scroll(&self.scroll)
                .h((ROW_HEIGHT * window.rem_size() * 7.).min(window.viewport_size().height * 0.5)),
            )
            .custom_scrollbars(
                Scrollbars::new(ScrollAxes::Vertical).tracked_scroll_handle(&self.scroll),
                window,
                cx,
            )
    }
}
