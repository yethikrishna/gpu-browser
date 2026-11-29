/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Addresses and the one-line text field the browser uses for its address
//! bar and for a page's `prompt()`.
//!
//! The text field is adapted from GPUI's `examples/input.rs`
//! (Copyright Zed Industries, Inc., Apache-2.0): editing, selection,
//! clipboard and IME follow that example. It handles its own keys rather than
//! registering global key bindings, scrolls long text to keep the caret in
//! view, and shows only the host while unfocused when used as an address bar.

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, GlobalElementId, KeyDownEvent, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, point,
    prelude::*, px, relative, rgb, rgba, size,
};
use unicode_segmentation::UnicodeSegmentation;
use url::{Host, Url};

pub fn demo_url() -> Url {
    let html = url::form_urlencoded::byte_serialize(include_bytes!("preview.html"))
        .collect::<String>()
        .replace('+', "%20");
    Url::parse(&format!("data:text/html;charset=utf-8,{html}")).unwrap()
}

pub fn parse_address(input: &str) -> Result<Url, &'static str> {
    let input = input.trim();
    let error = "Enter a valid HTTP or HTTPS address";
    if input.is_empty() || input.chars().any(char::is_whitespace) {
        return Err(error);
    }
    if let Some((scheme, rest)) = input.split_once("://")
        && !scheme.contains(['/', '?', '#'])
    {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
            || rest.starts_with(['/', '?', '#', '\\'])
        {
            return Err(error);
        }
        return Url::parse(input).ok().filter(Url::has_host).ok_or(error);
    }

    let authority = input.split(['/', '?', '#']).next().unwrap_or_default();
    if !authority.starts_with('[')
        && let Some((_, port)) = authority.split_once(':')
        && (port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(error);
    }
    let url = Url::parse(&format!("https://{input}")).map_err(|_| error)?;
    if !url.has_host() || !url.username().is_empty() || url.password().is_some() {
        return Err(error);
    }
    let local = match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if local {
        // Parse again to retain explicit ports such as 443 on HTTP.
        return Url::parse(&format!("http://{input}")).map_err(|_| error);
    }
    Ok(url)
}

pub fn shortcut(keys: gpui::Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        keys.platform
    } else {
        keys.control
    }
}

type Submit = dyn Fn(&str, &mut Window, &mut App);

pub struct AddressBar {
    focus: FocusHandle,
    content: String,
    /// The last address set from outside, restored by Escape.
    url: String,
    placeholder: SharedString,
    error: Option<&'static str>,
    submit: std::rc::Rc<Submit>,
    /// The browser's address field: light colors, and just the host until focused.
    compact: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    /// How far long text is scrolled left to keep the caret visible.
    scroll_x: Pixels,
    is_selecting: bool,
    _blur: gpui::Subscription,
}

impl AddressBar {
    pub fn new(
        url: &Url,
        focus: FocusHandle,
        navigate: impl Fn(&str, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut bar = Self::field(display_url(url), "Search or enter address", focus, navigate, window, cx);
        bar.compact = true;
        bar
    }

    /// A one-line text field that calls `submit` with its text on Enter,
    /// e.g. for a page's `prompt()`.
    pub fn field(
        text: &str,
        placeholder: &'static str,
        focus: FocusHandle,
        submit: impl Fn(&str, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let blur = cx.on_blur(&focus, window, |bar, _, cx| {
            bar.is_selecting = false;
            bar.scroll_x = px(0.);
            cx.notify();
        });
        Self {
            focus,
            content: text.to_owned(),
            url: text.to_owned(),
            placeholder: placeholder.into(),
            error: None,
            submit: std::rc::Rc::new(submit),
            compact: false,
            selected_range: text.len()..text.len(),
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            scroll_x: px(0.),
            is_selecting: false,
            _blur: blur,
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    /// Takes the keyboard and selects everything, ready to type over.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus);
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        cx.notify();
    }

    /// Empties the field, for a new tab.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.url.clear();
        self.set_content(String::new());
        self.error = None;
        cx.notify();
    }

    pub fn set_url(&mut self, url: &Url, cx: &mut Context<Self>) {
        self.url = display_url(url).to_owned();
        if self.content != self.url {
            self.set_content(self.url.clone());
        }
        self.error = None;
        cx.notify();
    }

    /// A navigation the page made: don't type over what the user is editing.
    pub fn update_url(&mut self, url: &Url, window: &Window, cx: &mut Context<Self>) {
        let edited = self.content != self.url;
        if self.focus.is_focused(window) && edited {
            self.url = display_url(url).to_owned();
            cx.notify();
            return;
        }
        let select_all = self.focus.is_focused(window);
        self.set_url(url, cx);
        if select_all {
            self.selected_range = 0..self.content.len();
        }
    }

    pub fn show_error(&mut self, error: &'static str, cx: &mut Context<Self>) {
        self.error = Some(error);
        cx.notify();
    }

    fn set_content(&mut self, text: String) {
        self.selected_range = text.len()..text.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.content = text;
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed { self.selected_range.start } else { self.selected_range.end }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(index, _)| (index < offset).then_some(index))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(index, _)| (index > offset).then_some(index))
            .unwrap_or(self.content.len())
    }

    /// The start of the word before `offset`, for Option-Left and Option-Backspace.
    fn previous_word(&self, offset: usize) -> usize {
        self.content[..offset]
            .unicode_word_indices()
            .last()
            .map_or(0, |(index, _)| index)
    }

    fn next_word(&self, offset: usize) -> usize {
        self.content[offset..]
            .unicode_word_indices()
            .next()
            .map_or(self.content.len(), |(index, word)| offset + index + word.len())
    }

    fn replace_selection(&mut self, text: &str, cx: &mut Context<Self>) {
        let range = self.marked_range.take().unwrap_or(self.selected_range.clone());
        self.content.replace_range(range.clone(), text);
        let end = range.start + text.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.error = None;
        cx.notify();
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref()) else {
            return 0;
        };
        if self.content.is_empty() {
            return 0;
        }
        line.closest_index_for_x(position.x - bounds.left() + self.scroll_x)
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        let command = shortcut(keys.modifiers);
        let word = keys.modifiers.alt;
        let select = keys.modifiers.shift;
        let cursor = self.cursor_offset();
        match (command, keys.key.as_str()) {
            (_, "enter") => {
                let input = self.content.clone();
                let submit = self.submit.clone();
                window.defer(cx, move |window, cx| submit(&input, window, cx));
            }
            (_, "escape") => {
                self.set_content(self.url.clone());
                self.selected_range = 0..self.content.len();
                self.error = None;
            }
            (true, "a") => {
                self.selected_range = 0..self.content.len();
                self.selection_reversed = false;
            }
            (true, "c" | "x") => {
                if !self.selected_range.is_empty() {
                    let text = self.content[self.selected_range.clone()].to_owned();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if keys.key == "x" {
                        self.replace_selection("", cx);
                    }
                }
            }
            (true, "v") => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.replace_selection(text.trim().replace('\n', " ").as_str(), cx);
                }
            }
            (_, "backspace") => {
                if self.selected_range.is_empty() {
                    let to = if word { self.previous_word(cursor) } else if command { 0 } else { self.previous_boundary(cursor) };
                    self.selected_range = to..cursor;
                }
                self.replace_selection("", cx);
            }
            (_, "delete") => {
                if self.selected_range.is_empty() {
                    let to = if word { self.next_word(cursor) } else { self.next_boundary(cursor) };
                    self.selected_range = cursor..to;
                }
                self.replace_selection("", cx);
            }
            (_, "left") => {
                let to = if command { 0 } else if word { self.previous_word(cursor) } else if !select && !self.selected_range.is_empty() { self.selected_range.start } else { self.previous_boundary(cursor) };
                if select { self.select_to(to, cx) } else { self.move_to(to, cx) }
            }
            (_, "right") => {
                let to = if command { self.content.len() } else if word { self.next_word(cursor) } else if !select && !self.selected_range.is_empty() { self.selected_range.end } else { self.next_boundary(cursor) };
                if select { self.select_to(to, cx) } else { self.move_to(to, cx) }
            }
            (_, "home" | "up") => if select { self.select_to(0, cx) } else { self.move_to(0, cx) },
            (_, "end" | "down") => if select { self.select_to(self.content.len(), cx) } else { self.move_to(self.content.len(), cx) },
            // Everything else that types reaches the field through the IME.
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if !self.focus.is_focused(window) {
            // The first click selects everything, as address bars do.
            self.focus(window, cx);
            return;
        }
        if event.click_count >= 2 {
            self.selected_range = 0..self.content.len();
            cx.notify();
            return;
        }
        self.is_selecting = true;
        let index = self.index_for_mouse_position(event.position);
        if event.modifiers.shift { self.select_to(index, cx) } else { self.move_to(index, cx) }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for ch in self.content.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for ch in self.content.chars() {
            if utf8 >= offset {
                break;
            }
            utf8 += ch.len_utf8();
            utf16 += ch.len_utf16();
        }
        utf16
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }
}

fn display_url(url: &Url) -> &str {
    if url.scheme() == "data" || url.scheme() == "about" { "" } else { url.as_str() }
}

impl EntityInputHandler for AddressBar {
    fn text_for_range(&mut self, range: Range<usize>, actual: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        let range = self.range_from_utf16(&range);
        actual.replace(self.range_to_utf16(&range));
        self.content.get(range).map(str::to_owned)
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: self.range_to_utf16(&self.selected_range), reversed: self.selection_reversed })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        let range = range
            .map(|range| self.range_from_utf16(&range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        // One line only: the IME may hand over pasted newlines.
        let text = text.lines().next().unwrap_or_default();
        self.content.replace_range(range.clone(), text);
        let end = range.start + text.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.error = None;
        cx.notify();
    }

    fn replace_and_mark_text_in_range(&mut self, range: Option<Range<usize>>, text: &str, selected: Option<Range<usize>>, _: &mut Window, cx: &mut Context<Self>) {
        let range = range
            .map(|range| self.range_from_utf16(&range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.content.replace_range(range.clone(), text);
        self.marked_range = (!text.is_empty()).then(|| range.start..range.start + text.len());
        self.selected_range = selected
            .map(|selected| self.range_from_utf16(&selected))
            .map(|selected| range.start + selected.start..range.start + selected.end)
            .unwrap_or_else(|| range.start + text.len()..range.start + text.len());
        self.error = None;
        cx.notify();
    }

    fn bounds_for_range(&mut self, range: Range<usize>, bounds: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range);
        let left = bounds.left() - self.scroll_x;
        Some(Bounds::from_corners(
            point(left + line.x_for_index(range.start), bounds.top()),
            point(left + line.x_for_index(range.end), bounds.bottom()),
        ))
    }

    fn character_index_for_point(&mut self, point: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        let bounds = self.last_bounds?;
        let line = self.last_layout.as_ref()?;
        let index = line.index_for_x(point.x - bounds.left() + self.scroll_x)?;
        Some(self.offset_to_utf16(index))
    }
}

/// Paints the field's text, selection and caret, and receives typing.
struct TextElement {
    bar: Entity<AddressBar>,
}

struct PrepaintState {
    line: ShapedLine,
    origin_x: Pixels,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&gpui::InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&gpui::InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) -> PrepaintState {
        let bar = self.bar.read(cx);
        let style = window.text_style();
        let empty = bar.content.is_empty();
        let text: SharedString = if empty { bar.placeholder.clone() } else { bar.content.clone().into() };
        let color = if empty { rgb(if bar.compact { 0x8a8782 } else { 0xb0b0aa }).into() } else { style.color };
        let run = TextRun { len: text.len(), font: style.font(), color, background_color: None, underline: None, strikethrough: None };
        let runs = match bar.marked_range.as_ref().filter(|_| !empty) {
            Some(marked) => vec![
                TextRun { len: marked.start, ..run.clone() },
                TextRun { len: marked.end - marked.start, underline: Some(UnderlineStyle { color: Some(run.color), thickness: px(1.), wavy: false }), ..run.clone() },
                TextRun { len: text.len() - marked.end, ..run },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect(),
            None => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(text, font_size, &runs, None);

        // Keep the caret in view when the text is wider than the field.
        let cursor_x = if empty { px(0.) } else { line.x_for_index(bar.cursor_offset()) };
        let width = bounds.size.width;
        let mut scroll = bar.scroll_x;
        if cursor_x - scroll > width - px(2.) {
            scroll = cursor_x - width + px(2.);
        } else if cursor_x < scroll {
            scroll = cursor_x;
        }
        scroll = scroll.max(px(0.));
        let origin_x = bounds.left() - scroll;
        let caret = rgb(if bar.compact { 0x2b2a28 } else { 0xe6e6e1 });
        let (selection, cursor) = if bar.selected_range.is_empty() || empty {
            (None, Some(fill(Bounds::new(point(origin_x + cursor_x, bounds.top()), size(px(1.5), bounds.size.height)), caret)))
        } else {
            let from = line.x_for_index(bar.selected_range.start);
            let to = line.x_for_index(bar.selected_range.end);
            (
                Some(fill(Bounds::from_corners(point(origin_x + from, bounds.top()), point(origin_x + to, bounds.bottom())), rgba(0x7193e968))),
                None,
            )
        };
        if scroll != bar.scroll_x {
            self.bar.update(cx, |bar, _| bar.scroll_x = scroll);
        }
        PrepaintState { line, origin_x, cursor, selection }
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&gpui::InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), prepaint: &mut PrepaintState, window: &mut Window, cx: &mut App) {
        let focus = self.bar.read(cx).focus.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.bar.clone()), cx);
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            if let Some(selection) = prepaint.selection.take() {
                window.paint_quad(selection);
            }
            let _ = prepaint.line.paint(point(prepaint.origin_x, bounds.top()), window.line_height(), window, cx);
            if focus.is_focused(window) && let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        });
        let line = prepaint.line.clone();
        self.bar.update(cx, |bar, _| {
            bar.last_layout = Some(line);
            bar.last_bounds = Some(bounds);
        });
    }
}

impl Render for AddressBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        let compact = self.compact;
        // Unfocused, the address field shows only where the page is.
        let label = (compact && !focused && self.error.is_none()).then(|| {
            let host = Url::parse(&self.url)
                .ok()
                .and_then(|url| url.host_str().map(|host| host.trim_start_matches("www.").to_owned()));
            match host {
                Some(host) => div().overflow_hidden().whitespace_nowrap().child(host),
                None => div().text_color(rgb(0x8a8782)).child(self.placeholder.clone()),
            }
        });
        div()
            .id("address")
            .track_focus(&self.focus)
            .flex_1()
            .min_w_0()
            .when(!compact, |el| el.px_2().rounded_md().bg(rgb(if focused { 0x41413d } else { 0x343430 })))
            .h(px(27.))
            .flex()
            .items_center()
            .overflow_hidden()
            .cursor(gpui::CursorStyle::IBeam)
            .map(|el| match label {
                Some(label) => el.child(label),
                None => el.child(TextElement { bar: cx.entity() }),
            })
            .when_some(self.error, |el, error| {
                el.child(div().flex_none().ml_2().text_color(rgb(if compact { 0xc0392b } else { 0xffb0a5 })).child(error))
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_key_down(cx.listener(Self::key_down))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_public_and_loopback_addresses() {
        for (input, expected) in [
            ("example.com", "https://example.com/"),
            (
                "example.com/?from=https://example.org",
                "https://example.com/?from=https://example.org",
            ),
            (
                "https://example.com/page?q=a#b",
                "https://example.com/page?q=a#b",
            ),
            ("localhost:3000", "http://localhost:3000/"),
            ("127.0.0.1:443", "http://127.0.0.1:443/"),
            ("[::1]:8080", "http://[::1]:8080/"),
            ("http://devbox:8080", "http://devbox:8080/"),
        ] {
            assert_eq!(parse_address(input).unwrap().as_str(), expected);
        }
    }

    #[test]
    fn reports_invalid_addresses() {
        for input in [
            "",
            "two words",
            "file:///etc/hosts",
            "javascript:alert(1)",
            "https://",
        ] {
            assert!(parse_address(input).is_err(), "{input}");
        }
    }
}
