/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Browser UI that Servo asks the embedder to draw: `<select>` pickers,
//! context menus, `alert`/`confirm`/`prompt`, permission prompts, file
//! pickers, the IME caret and popup windows (`window.open`, `target=_blank`).
//!
//! Servo hands these over from `WebViewDelegate` callbacks while it spins its
//! event loop. The delegate queues them as `Request`s and `Preview::pump`
//! takes them on the UI thread, where they become GPUI overlays.

use std::cell::RefCell;

use gpui::{
    AnyElement, Context, CursorStyle, Entity, MouseButton, PathPromptOptions, Pixels, Window, div,
    prelude::*, px, rgb, rgba,
};
use servo::{
    ContextMenu, CreateNewWebViewRequest, Cursor, DeviceIntRect, EmbedderControl,
    EmbedderControlId, EventLoopWaker, PermissionRequest, SelectElement, SelectElementOptionOrOptgroup,
    SimpleDialog, WebView,
};

use crate::{Preview, navigation::AddressBar};

/// Something a page asked for, waiting for the UI thread.
pub enum Request {
    Control(EmbedderControl),
    Hide(EmbedderControlId),
    Popup(CreateNewWebViewRequest),
    Closed(WebView),
    Permission(PermissionRequest),
}

#[derive(Default)]
pub struct Requests(RefCell<Vec<Request>>);

impl Requests {
    pub fn push(&self, request: Request) {
        self.0.borrow_mut().push(request);
    }

    pub fn take(&self) -> Vec<Request> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

/// The overlay showing over the page. Dropping one answers Servo with its
/// default (the current selection, OK for an alert, cancel otherwise).
pub enum Control {
    Select(SelectElement),
    Menu(ContextMenu),
    Dialog(SimpleDialog, Option<Entity<AddressBar>>),
}

impl Control {
    fn id(&self) -> Option<EmbedderControlId> {
        match self {
            Control::Select(select) => Some(select.id()),
            Control::Menu(menu) => Some(menu.id()),
            Control::Dialog(..) => None,
        }
    }
}

fn describe(request: &Request) -> String {
    match request {
        Request::Control(EmbedderControl::SelectElement(s)) => format!("select with {} options", s.options().len()),
        Request::Control(EmbedderControl::ContextMenu(m)) => format!("context menu with {} items", m.items().len()),
        Request::Control(EmbedderControl::SimpleDialog(d)) => format!("dialog {:?}", d.message()),
        Request::Control(EmbedderControl::FilePicker(_)) => "file picker".into(),
        Request::Control(EmbedderControl::ColorPicker(_)) => "color picker".into(),
        Request::Control(EmbedderControl::InputMethod(i)) => format!("ime at {:?}", i.position()),
        Request::Hide(_) => "hide control".into(),
        Request::Popup(_) => "popup".into(),
        Request::Closed(_) => "page closed".into(),
        Request::Permission(p) => format!("permission {:?}", p.feature()),
    }
}

pub fn cursor_style(cursor: Cursor) -> CursorStyle {
    match cursor {
        Cursor::Pointer => CursorStyle::PointingHand,
        Cursor::Text => CursorStyle::IBeam,
        Cursor::VerticalText => CursorStyle::IBeamCursorForVerticalLayout,
        Cursor::Crosshair | Cursor::Cell => CursorStyle::Crosshair,
        Cursor::Grab | Cursor::Move | Cursor::AllScroll => CursorStyle::OpenHand,
        Cursor::Grabbing => CursorStyle::ClosedHand,
        Cursor::NotAllowed | Cursor::NoDrop => CursorStyle::OperationNotAllowed,
        Cursor::Alias => CursorStyle::DragLink,
        Cursor::Copy => CursorStyle::DragCopy,
        Cursor::ContextMenu => CursorStyle::ContextualMenu,
        Cursor::EResize => CursorStyle::ResizeRight,
        Cursor::WResize => CursorStyle::ResizeLeft,
        Cursor::EwResize => CursorStyle::ResizeLeftRight,
        Cursor::NResize => CursorStyle::ResizeUp,
        Cursor::SResize => CursorStyle::ResizeDown,
        Cursor::NsResize => CursorStyle::ResizeUpDown,
        Cursor::NwResize | Cursor::SeResize | Cursor::NwseResize => {
            CursorStyle::ResizeUpLeftDownRight
        }
        Cursor::NeResize | Cursor::SwResize | Cursor::NeswResize => {
            CursorStyle::ResizeUpRightDownLeft
        }
        Cursor::ColResize => CursorStyle::ResizeColumn,
        Cursor::RowResize => CursorStyle::ResizeRow,
        Cursor::None => CursorStyle::None,
        _ => CursorStyle::Arrow,
    }
}

impl Preview {
    /// Act on what the page asked for since the last pump.
    pub(crate) fn handle_requests(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for request in self.events.requests.take() {
            if self.events.diagnostics {
                eprintln!("[request] {}", describe(&request));
            }
            match request {
                Request::Control(control) => self.show_control(control, window, cx),
                Request::Hide(id) => {
                    if self.control.as_ref().and_then(Control::id) == Some(id) {
                        self.control = None;
                    }
                    if self.ime.is_some_and(|(ime, _)| ime == id) {
                        self.ime = None;
                    }
                }
                Request::Popup(request) => self.open_popup(request),
                Request::Closed(page) => self.close_page(&page),
                Request::Permission(request) => self.permission = Some(request),
            }
            cx.notify();
        }
    }

    fn show_control(&mut self, control: EmbedderControl, window: &mut Window, cx: &mut Context<Self>) {
        match control {
            EmbedderControl::SelectElement(select) => self.control = Some(Control::Select(select)),
            EmbedderControl::ContextMenu(menu) => self.control = Some(Control::Menu(menu)),
            EmbedderControl::SimpleDialog(dialog) => {
                let field = match &dialog {
                    SimpleDialog::Prompt(prompt) => {
                        let weak = cx.entity().downgrade();
                        let value = prompt.current_value().to_owned();
                        let field = cx.new(|cx| {
                            AddressBar::field(
                                &value,
                                "",
                                cx.focus_handle(),
                                move |_, _, cx| {
                                    let _ = weak.update(cx, |this, cx| this.answer_dialog(true, cx));
                                },
                                window,
                                cx,
                            )
                        });
                        field.update(cx, |field, cx| field.focus(window, cx));
                        Some(field)
                    }
                    _ => None,
                };
                self.control = Some(Control::Dialog(dialog, field));
            }
            EmbedderControl::FilePicker(mut picker) => {
                let paths = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: picker.allow_select_multiple(),
                    prompt: None,
                });
                let wakes = self.wakes.clone();
                cx.spawn(async move |_, _| {
                    match paths.await {
                        Ok(Ok(Some(paths))) => {
                            picker.select(&paths);
                            picker.submit();
                        }
                        _ => picker.dismiss(),
                    }
                    wakes.wake();
                })
                .detach();
            }
            EmbedderControl::InputMethod(ime) => self.ime = Some((ime.id(), ime.position())),
            // GPUI has no color picker; dropping keeps the input's current color.
            EmbedderControl::ColorPicker(_) => {}
        }
    }

    /// `window.open` and `target=_blank`: the popup takes over the panel
    /// until it closes, and its opener stays alive for `window.opener`.
    fn open_popup(&mut self, request: CreateNewWebViewRequest) {
        let popup = request
            .builder(self.surface.clone())
            .hidpi_scale_factor(euclid::Scale::new(self.scale))
            .delegate(self.events.clone())
            .build();
        self.control = None;
        self.page.hide();
        self.page.set_focused(false);
        let tab = &mut self.tabs[self.active];
        let opener = std::mem::replace(&mut tab.page, popup.clone());
        tab.openers.push(opener);
        self.page = popup;
        self.page.show();
        self.page.set_focused(true);
        self.page.resize(self.surface.size());
        self.wakes.wake();
    }

    pub(crate) fn close_page(&mut self, page: &WebView) {
        if *page != self.page {
            for tab in &mut self.tabs {
                tab.openers.retain(|opener| opener != page);
                // A background tab's popup closed: its opener is in front again.
                if tab.page == *page && let Some(opener) = tab.openers.pop() {
                    tab.page = opener;
                }
            }
            return;
        }
        let tab = &mut self.tabs[self.active];
        let Some(opener) = tab.openers.pop() else { return };
        tab.page = opener.clone();
        self.control = None;
        self.page.hide();
        self.page = opener;
        self.page.show();
        self.page.set_focused(true);
        self.page.resize(self.surface.size());
        self.wakes.wake();
    }

    pub(crate) fn answer_dialog(&mut self, accept: bool, cx: &mut Context<Self>) {
        let Some(Control::Dialog(dialog, field)) = self.control.take() else { return };
        match dialog {
            SimpleDialog::Alert(alert) => alert.confirm(),
            SimpleDialog::Confirm(confirm) if accept => confirm.confirm(),
            SimpleDialog::Confirm(confirm) => confirm.dismiss(),
            SimpleDialog::Prompt(mut prompt) if accept => {
                if let Some(field) = field {
                    prompt.set_current_value(field.read(cx).text());
                }
                prompt.confirm();
            }
            SimpleDialog::Prompt(prompt) => prompt.dismiss(),
        }
        self.wakes.wake();
        cx.notify();
    }

    /// Escape and Enter while a dialog or picker is open.
    pub(crate) fn control_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        match (&self.control, key) {
            (Some(Control::Dialog(..)), "enter") => self.answer_dialog(true, cx),
            (Some(Control::Dialog(..)), "escape") => self.answer_dialog(false, cx),
            (Some(Control::Menu(_)), "escape") => {
                if let Some(Control::Menu(menu)) = self.control.take() {
                    menu.dismiss();
                }
            }
            (Some(Control::Select(_)), "escape") => self.control = None,
            (Some(_), _) => {}
            (None, _) => return false,
        }
        self.wakes.wake();
        cx.notify();
        true
    }

    /// A rectangle Servo gave in device pixels, in window coordinates.
    pub(crate) fn device_rect(&self, rect: DeviceIntRect) -> gpui::Bounds<Pixels> {
        let s = self.scale;
        gpui::Bounds::new(
            self.bounds.origin + gpui::point(px(rect.min.x as f32 / s), px(rect.min.y as f32 / s)),
            gpui::size(px(rect.width() as f32 / s), px(rect.height() as f32 / s)),
        )
    }

    /// The overlays over the page, in window coordinates.
    pub(crate) fn overlays(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = Vec::new();
        if let Some(request) = &self.permission {
            let host = self.page.url().and_then(|url| url.host_str().map(str::to_owned));
            out.push(
                div()
                    .absolute()
                    .left(self.bounds.origin.x)
                    .top(self.bounds.origin.y)
                    .w(self.bounds.size.width)
                    .flex()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .bg(rgb(0xfff3de))
                    .text_color(rgb(0x262626))
                    .text_size(px(13.))
                    .occlude()
                    .child(format!(
                        "{} wants to use {:?}.",
                        host.as_deref().unwrap_or("This page"),
                        request.feature()
                    ))
                    .child(div().flex_1())
                    .child(button("perm-block", "Block").on_click(cx.listener(|this, _, _, cx| {
                        if let Some(request) = this.permission.take() {
                            request.deny();
                        }
                        this.wakes.wake();
                        cx.notify();
                    })))
                    .child(button("perm-allow", "Allow").on_click(cx.listener(|this, _, _, cx| {
                        if let Some(request) = this.permission.take() {
                            request.allow();
                        }
                        this.wakes.wake();
                        cx.notify();
                    })))
                    .into_any_element(),
            );
        }
        let Some(control) = &self.control else { return out };
        // Clicking outside a picker or menu closes it, like a native one.
        let backdrop = div()
            .id("backdrop")
            .absolute()
            .left(self.bounds.origin.x)
            .top(self.bounds.origin.y)
            .w(self.bounds.size.width)
            .h(self.bounds.size.height)
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    match this.control.take() {
                        Some(Control::Menu(menu)) => menu.dismiss(),
                        Some(Control::Dialog(dialog, field)) => this.control = Some(Control::Dialog(dialog, field)),
                        _ => {}
                    }
                    this.wakes.wake();
                    cx.notify();
                }),
            );
        match control {
            Control::Select(select) => {
                let at = self.device_rect(select.position());
                let selected = select.selected_options();
                let mut list = menu_box(at, "select-list");
                for item in select.options() {
                    match item {
                        SelectElementOptionOrOptgroup::Option(option) => {
                            list = list.child(select_row(option, &selected, cx));
                        }
                        SelectElementOptionOrOptgroup::Optgroup { label, options } => {
                            list = list.child(
                                div().px_2().py_1().text_color(rgb(0x787873)).child(label.clone()),
                            );
                            for option in options {
                                list = list.child(select_row(option, &selected, cx).pl_4());
                            }
                        }
                    }
                }
                out.push(backdrop.into_any_element());
                out.push(list.into_any_element());
            }
            Control::Menu(menu) => {
                let at = self.device_rect(menu.position());
                let mut list = menu_box(at, "context-menu");
                for (index, item) in menu.items().iter().enumerate() {
                    match item {
                        servo::ContextMenuItem::Separator => {
                            list = list.child(div().my_1().h(px(1.)).bg(rgb(0x45453f)));
                        }
                        servo::ContextMenuItem::Item { label, action, enabled } => {
                            let action = *action;
                            list = list.child(
                                row(("menu-item", index), label.clone(), *enabled, false).when(*enabled, |row| {
                                    row.on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            if let Some(Control::Menu(menu)) = this.control.take() {
                                                menu.select(action);
                                            }
                                            this.wakes.wake();
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                }),
                            );
                        }
                    }
                }
                out.push(backdrop.into_any_element());
                out.push(list.into_any_element());
            }
            Control::Dialog(dialog, field) => {
                let host = self.page.url().and_then(|url| url.host_str().map(str::to_owned));
                let asks = !matches!(dialog, SimpleDialog::Alert(_));
                let card = div()
                    .w(px(380.))
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .rounded_lg()
                    .bg(rgb(0x262622))
                    .text_color(rgb(0xefefec))
                    .text_size(px(13.))
                    .shadow_lg()
                    // Page text is web content; say whose it is so it can't pose as the browser.
                    .child(
                        div()
                            .text_color(rgb(0xb0b0aa))
                            .child(format!("{} says", host.as_deref().unwrap_or("This page"))),
                    )
                    .child(dialog.message().to_owned())
                    .when_some(field.clone(), |card, field| {
                        card.child(div().rounded_md().bg(rgb(0x343430)).px_2().h(px(27.)).flex().items_center().child(field))
                    })
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .when(asks, |el| {
                                el.child(button("dialog-cancel", "Cancel").on_click(cx.listener(
                                    |this, _, _, cx| this.answer_dialog(false, cx),
                                )))
                            })
                            .child(button("dialog-ok", "OK").on_click(
                                cx.listener(|this, _, _, cx| this.answer_dialog(true, cx)),
                            )),
                    );
                out.push(
                    backdrop
                        .bg(rgba(0x00000066))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(card)
                        .into_any_element(),
                );
            }
        }
        out
    }
}

fn menu_box(at: gpui::Bounds<Pixels>, id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .absolute()
        .left(at.origin.x)
        .top(at.origin.y + at.size.height)
        .min_w(at.size.width.max(px(160.)))
        .max_h(px(360.))
        .overflow_y_scroll()
        .py_1()
        .rounded_md()
        .bg(rgb(0x262622))
        .text_color(rgb(0xefefec))
        .text_size(px(13.))
        .shadow_lg()
        .occlude()
}

fn row(id: impl Into<gpui::ElementId>, label: String, enabled: bool, selected: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_2()
        .py(px(3.))
        .child(label)
        .when(selected, |el| el.bg(rgb(0x3b5bab)))
        .when(enabled, |el| el.cursor_pointer().hover(|el| el.bg(rgb(0x393934))))
        .when(!enabled, |el| el.text_color(rgb(0x787873)))
}

fn select_row(
    option: &servo::SelectElementOption,
    selected: &[usize],
    cx: &mut Context<Preview>,
) -> gpui::Stateful<gpui::Div> {
    let id = option.id;
    let enabled = !option.is_disabled;
    row(("select-option", id), option.label.clone(), enabled, selected.contains(&id)).when(enabled, |row| {
        row.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                if let Some(Control::Select(mut select)) = this.control.take() {
                    if select.allow_select_multiple() {
                        let mut chosen = select.selected_options();
                        match chosen.iter().position(|&o| o == id) {
                            Some(i) => {
                                chosen.remove(i);
                            }
                            None => chosen.push(id),
                        }
                        select.select(chosen);
                        // Multiple selection stays open until a click outside.
                        this.control = Some(Control::Select(select));
                    } else {
                        select.select(vec![id]);
                        select.submit();
                    }
                }
                this.wakes.wake();
                cx.stop_propagation();
                cx.notify();
            }),
        )
    })
}

fn button(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(0x393934))
        .text_color(rgb(0xefefec))
        .cursor_pointer()
        .hover(|el| el.bg(rgb(0x45453f)))
        .child(label)
}

