/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The window around the page: a frosted frame with no titlebar, a minimal
//! sidebar (traffic lights, navigation, address, tabs) that can collapse
//! and peek in from the left edge, and a Ctrl-Tab switcher with thumbnails.

use std::sync::Arc;

use gpui::{
    AnyElement, Context, Div, ImageSource, MouseButton, ObjectFit, Pixels, RenderImage,
    Rgba, Stateful, Window, div, img, point, prelude::*, px, rgba,
};
use servo::{EventLoopWaker, WebView};

use crate::Preview;

/// Gap between the window edge and the page card.
pub const FRAME: Pixels = px(6.);
pub const SIDEBAR_WIDTH: Pixels = px(232.);
pub const PAGE_RADIUS: Pixels = px(10.);
/// Where macOS draws the traffic lights, inside the sidebar's top row.
pub const TRAFFIC_LIGHTS: gpui::Point<Pixels> = point(px(16.), px(17.));

pub fn frame_bg() -> Rgba {
    rgba(0xedeae5d9)
}
fn floating_bg() -> Rgba {
    rgba(0xf3f1edf5)
}
pub fn ink() -> Rgba {
    rgba(0x2b2a28ff)
}
fn muted() -> Rgba {
    rgba(0x8a8782ff)
}
fn hover_bg() -> Rgba {
    rgba(0x0000000d)
}
fn pill_bg() -> Rgba {
    rgba(0x0000000c)
}
fn active_bg() -> Rgba {
    rgba(0xffffffcc)
}
pub fn accent() -> Rgba {
    rgba(0x5b7fe0ff)
}

/// A browser tab: its page, any popups it opened (front last), and the
/// pictures the sidebar and switcher show for it.
pub struct Tab {
    pub page: WebView,
    pub openers: Vec<WebView>,
    pub thumbnail: Option<Arc<RenderImage>>,
    pub favicon: Option<Arc<RenderImage>>,
}

impl Tab {
    pub fn new(page: WebView) -> Self {
        Self { page, openers: Vec::new(), thumbnail: None, favicon: None }
    }

    pub fn title(&self) -> String {
        let title = self.page.page_title().filter(|t| !t.trim().is_empty());
        let host = self.page.url().and_then(|u| u.host_str().map(str::to_owned));
        title.or(host).unwrap_or_else(|| "New Tab".into())
    }
}

/// Shortens a title to `max` characters with an ellipsis. GPUI's
/// `text_ellipsis` doesn't apply inside these flex rows, so titles are cut here.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max - 1).collect();
    format!("{}…", cut.trim_end())
}

/// An RGBA picture from Servo as a GPUI image (BGRA), at most `max_width` wide.
pub fn render_image(mut rgba: image::RgbaImage, max_width: u32) -> Arc<RenderImage> {
    if rgba.width() > max_width {
        let height = (rgba.height() * max_width / rgba.width()).max(1);
        rgba = image::imageops::thumbnail(&rgba, max_width, height);
    }
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]))
}

/// The page's favicon, when Servo has one in a format we can show.
pub fn favicon(page: &WebView) -> Option<Arc<RenderImage>> {
    let icon = page.favicon()?;
    let (w, h) = (icon.width, icon.height);
    let data = icon.data();
    let rgba: Vec<u8> = match icon.format {
        servo::PixelFormat::RGBA8 => data.to_vec(),
        servo::PixelFormat::BGRA8 => data.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect(),
        _ => return None,
    };
    let image = image::RgbaImage::from_raw(w, h, rgba.get(..(w * h * 4) as usize)?.to_vec())?;
    Some(render_image(image, 64))
}

/// Shows or hides the window's close, minimize and zoom buttons. The
/// sidebar holds them; with it collapsed, the page keeps the whole window.
#[cfg(target_os = "macos")]
pub fn set_traffic_lights(window: &Window, visible: bool) {
    use objc2::{msg_send, runtime::AnyObject};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else { return };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else { return };
    unsafe {
        let view = handle.ns_view.as_ptr() as *mut AnyObject;
        let ns_window: *mut AnyObject = msg_send![view, window];
        if ns_window.is_null() {
            return;
        }
        // NSWindowCloseButton, NSWindowMiniaturizeButton, NSWindowZoomButton.
        for kind in 0usize..3 {
            let button: *mut AnyObject = msg_send![ns_window, standardWindowButton: kind];
            if !button.is_null() {
                let _: () = msg_send![button, setHidden: !visible];
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_traffic_lights(_: &Window, _: bool) {}

fn icon_button(id: &'static str, glyph: &'static str, enabled: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .size(px(26.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(7.))
        .text_size(px(15.))
        .child(glyph)
        .when(enabled, |el| el.text_color(ink()).cursor_pointer().hover(|el| el.bg(hover_bg())))
        .when(!enabled, |el| el.text_color(rgba(0x2b2a2840)))
}

/// A small square for the tab's favicon, or its first letter.
fn tab_icon(tab: &Tab) -> AnyElement {
    match &tab.favicon {
        Some(icon) => img(ImageSource::Render(icon.clone()))
            .size(px(16.))
            .rounded(px(4.))
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        None => {
            let letter = tab.title().chars().next().unwrap_or('•').to_uppercase().to_string();
            div()
                .size(px(16.))
                .flex_none()
                .rounded(px(4.))
                .bg(pill_bg())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.5))
                .text_color(muted())
                .child(letter)
                .into_any_element()
        }
    }
}

impl Preview {
    /// The sidebar's contents, for the pinned and the peeking sidebar alike.
    pub(crate) fn sidebar(&self, floating: bool, cx: &mut Context<Self>) -> Div {
        let page = &self.page;
        let (can_back, can_forward) = (page.can_go_back(), page.can_go_forward());
        let drag = |id: &'static str| {
            div().id(id).flex_1().h_full().on_mouse_down(MouseButton::Left, |event, window, _| {
                if event.click_count == 2 {
                    window.titlebar_double_click();
                } else {
                    window.start_window_move();
                }
            })
        };
        let top = div()
            .flex()
            .items_center()
            .h(px(30.))
            .gap(px(2.))
            // Room for the traffic lights.
            .child(div().w(px(62.)).h_full().flex_none())
            .child(drag("drag-top"))
            .child(icon_button("toggle-sidebar", "◧", true).on_click(cx.listener(|this, _, window, cx| {
                this.toggle_sidebar(window, cx);
            })))
            .child(icon_button("back", "‹", can_back).on_click(cx.listener(|this, _, _, cx| {
                if this.page.can_go_back() {
                    this.page_crashed = false;
                    this.page.go_back(1);
                    this.wakes.wake();
                    cx.notify();
                }
            })))
            .child(icon_button("forward", "›", can_forward).on_click(cx.listener(|this, _, _, cx| {
                if this.page.can_go_forward() {
                    this.page_crashed = false;
                    this.page.go_forward(1);
                    this.wakes.wake();
                    cx.notify();
                }
            })))
            .child(icon_button("reload", "↻", true).on_click(cx.listener(|this, _, _, cx| {
                this.page_crashed = false;
                this.page.reload();
                this.wakes.wake();
                cx.notify();
            })));

        let address = div()
            .mt(px(8.))
            .h(px(34.))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded(px(10.))
            .bg(pill_bg())
            .text_size(px(13.))
            .text_color(ink())
            .child(self.address_bar.clone());

        let new_tab = div()
            .id("new-tab")
            .mt(px(10.))
            .h(px(30.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded(px(8.))
            .text_size(px(13.))
            .text_color(muted())
            .cursor_pointer()
            .hover(|el| el.bg(hover_bg()))
            .child(div().w(px(16.)).flex().justify_center().text_size(px(16.)).child("+"))
            .child("New Tab")
            .on_click(cx.listener(|this, _, window, cx| this.new_tab(None, window, cx)));

        let mut tabs = div().id("tabs").flex().flex_col().gap(px(2.)).overflow_y_scroll();
        for (index, tab) in self.tabs.iter().enumerate() {
            let active = index == self.active;
            let loading = active && self.events.loading.get();
            tabs = tabs.child(
                div()
                    .id(("tab", index))
                    .group("tab-row")
                    .h(px(32.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .rounded(px(8.))
                    .text_size(px(13.))
                    .text_color(if active { ink() } else { rgba(0x2b2a28cc) })
                    .cursor_pointer()
                    .when(active, |el| el.bg(active_bg()).shadow_sm())
                    .when(!active, |el| el.hover(|el| el.bg(hover_bg())))
                    .child(tab_icon(tab))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(clip(&tab.title(), 23)))
                    .when(loading, |el| el.child(div().size(px(6.)).rounded_full().bg(accent())))
                    .child(
                        div()
                            .id(("close-tab", index))
                            .size(px(20.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(5.))
                            .text_size(px(14.))
                            .text_color(muted())
                            .when(!active, |el| el.opacity(0.).group_hover("tab-row", |s| s.opacity(1.)))
                            .hover(|el| el.bg(hover_bg()))
                            .child("×")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab(index, window, cx);
                            })),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.select_tab(index, window, cx))),
            );
        }

        div()
            .w(SIDEBAR_WIDTH - if floating { FRAME } else { px(0.) })
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .px(px(8.))
            .pt(px(8.))
            .pb(px(8.))
            .text_color(ink())
            .child(top)
            .child(address)
            .child(new_tab)
            .child(div().mt(px(6.)).h(px(1.)).mx(px(8.)).bg(rgba(0x0000000f)))
            .child(div().mt(px(6.)).flex_1().min_h_0().flex().flex_col().child(tabs).child(drag("drag-bottom")))
    }

    /// The sidebar sliding in over the page while the pointer is at the left
    /// edge of a window whose sidebar is collapsed.
    pub(crate) fn peeking_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("peek")
            .absolute()
            .left(FRAME)
            .top(FRAME)
            .bottom(FRAME)
            .rounded(px(12.))
            .bg(floating_bg())
            .shadow_xl()
            .border_1()
            .border_color(rgba(0x0000000f))
            .occlude()
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                if !hovered && this.peek && !this.address_focused(window, cx) {
                    this.peek = false;
                    cx.notify();
                }
            }))
            .child(self.sidebar(true, cx))
            .into_any_element()
    }

    /// Ctrl-Tab: every tab as a card, the highlighted one framed.
    pub(crate) fn switcher(&self, selected: usize, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div().flex().flex_wrap().justify_center().gap(px(14.)).max_w(px(980.)).px(px(24.));
        for (index, tab) in self.tabs.iter().enumerate() {
            let chosen = index == selected;
            let picture = match &tab.thumbnail {
                Some(image) => img(ImageSource::Render(image.clone()))
                    .size_full()
                    .rounded(px(9.))
                    .object_fit(ObjectFit::Cover)
                    .into_any_element(),
                None => div()
                    .size_full()
                    .rounded(px(9.))
                    .bg(rgba(0xfbfaf8ff))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(px(18.)).rounded_full().border_1().border_color(muted()))
                    .into_any_element(),
            };
            row = row.child(
                div()
                    .id(("switch", index))
                    .w(px(176.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .h(px(112.))
                            .p(px(3.))
                            .rounded(px(12.))
                            .when(chosen, |el| el.bg(rgba(0xffffffe6)).shadow_lg())
                            .child(div().size_full().rounded(px(9.)).overflow_hidden().shadow_sm().child(picture))
                            .child(
                                div()
                                    .absolute()
                                    .left(px(10.))
                                    .bottom(px(10.))
                                    .size(px(26.))
                                    .rounded(px(7.))
                                    .bg(rgba(0xffffffee))
                                    .shadow_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(tab_icon(tab)),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(11.5))
                            .text_color(if chosen { ink() } else { muted() })
                            .child(clip(&tab.title(), 27)),
                    )
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.switcher != Some(index) {
                            this.switcher = Some(index);
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.switcher = None;
                        this.select_tab(index, window, cx);
                    })),
            );
        }
        div()
            .id("switcher")
            .absolute()
            .inset_0()
            .bg(rgba(0xedeae5eb))
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.switcher = None;
                cx.notify();
            }))
            .child(row)
            .into_any_element()
    }
}
