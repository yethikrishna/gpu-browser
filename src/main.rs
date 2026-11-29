/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod chrome;
mod controls;
#[cfg(target_os = "macos")]
mod gpu_surface;
mod navigation;
mod page_text;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use chrome::{FRAME, PAGE_RADIUS, Tab};
use controls::{Control, Request, Requests};

use navigation::{AddressBar, demo_url, parse_address};

use async_channel::{Receiver, Sender};
use dpi::PhysicalSize;
use gpui::{
    App, Application, Bounds, FocusHandle, ImageSource, ObjectFit, Pixels, Point, RenderImage,
    TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds, WindowOptions, canvas, div,
    img, prelude::*, px, rgb, size,
};
use servo::{
    ClipboardAction, Code, CreateNewWebViewRequest, Cursor, DeviceIntPoint, DeviceIntRect,
    DevicePoint, EmbedderControl, EmbedderControlId, EventLoopWaker, InputEvent, Key, KeyState,
    KeyboardEvent, LoadStatus, Location, Modifiers, MouseButton, MouseButtonAction,
    MouseButtonEvent, MouseLeftViewportEvent, MouseMoveEvent, NamedKey, PermissionRequest,
    RenderingContext, RgbaImage, Servo, ServoBuilder, SoftwareRenderingContext, WebView,
    WebViewBuilder, WebViewDelegate, WebViewId, WheelDelta, WheelEvent, WheelMode,
};
use url::Url;

#[derive(Clone)]
struct BrowserWake(Sender<()>);

impl EventLoopWaker for BrowserWake {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        let _ = self.0.try_send(());
    }
}

#[derive(Default)]
struct PageEvents {
    frame_ready: Cell<bool>,
    diagnostics: bool,
    crashed: Cell<bool>,
    navigation_changed: Cell<bool>,
    cursor: Cell<Cursor>,
    title: RefCell<Option<Option<String>>>,
    loading: Cell<bool>,
    loaded: Cell<bool>,
    favicon_changed: Cell<bool>,
    requests: Requests,
}

impl WebViewDelegate for PageEvents {
    fn show_console_message(&self, page: WebView, level: servo::ConsoleLogLevel, message: String) {
        if self.diagnostics
            && matches!(
                level,
                servo::ConsoleLogLevel::Error | servo::ConsoleLogLevel::Warn
            )
        {
            let host = page.url().and_then(|url| url.host_str().map(str::to_owned));
            eprintln!(
                "[Servo {level:?} {}] {message}",
                host.as_deref().unwrap_or("page")
            );
        }
    }

    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        eprintln!("Servo page failed: {reason}");
        self.crashed.set(true);
    }

    fn notify_new_frame_ready(&self, _: WebView) {
        self.frame_ready.set(true);
    }

    fn notify_history_changed(&self, _: WebView, _: Vec<Url>, _: usize) {
        self.navigation_changed.set(true);
    }

    fn notify_favicon_changed(&self, _: WebView) {
        self.favicon_changed.set(true);
    }

    fn notify_cursor_changed(&self, _: WebView, cursor: Cursor) {
        self.cursor.set(cursor);
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        *self.title.borrow_mut() = Some(title);
    }

    fn notify_load_status_changed(&self, _: WebView, status: LoadStatus) {
        self.loading.set(!matches!(status, LoadStatus::Complete));
        if matches!(status, LoadStatus::Complete) {
            self.loaded.set(true);
        }
    }

    fn show_embedder_control(&self, _: WebView, control: EmbedderControl) {
        self.requests.push(Request::Control(control));
    }

    fn hide_embedder_control(&self, _: WebView, id: EmbedderControlId) {
        self.requests.push(Request::Hide(id));
    }

    fn request_create_new(&self, _: WebView, request: CreateNewWebViewRequest) {
        self.requests.push(Request::Popup(request));
    }

    fn notify_closed(&self, page: WebView) {
        self.requests.push(Request::Closed(page));
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        self.requests.push(Request::Permission(request));
    }
}

struct Preview {
    page: WebView,
    servo: Servo,
    surface: Rc<dyn RenderingContext>,
    /// The zero-copy path: Servo draws into IOSurfaces GPUI samples directly.
    #[cfg(target_os = "macos")]
    gpu: Option<Rc<gpu_surface::IoSurfaceRenderingContext>>,
    #[cfg(target_os = "macos")]
    gpu_frame: Option<core_video::pixel_buffer::CVPixelBuffer>,
    stats: Option<FrameStats>,
    events: Rc<PageEvents>,
    wakes: BrowserWake,
    bounds: Bounds<Pixels>,
    scale: f32,
    frame: Option<Arc<RenderImage>>,
    page_crashed: bool,
    composition: Option<String>,
    /// Every tab; `page` is always `tabs[active].page`.
    tabs: Vec<Tab>,
    active: usize,
    sidebar_pinned: bool,
    /// The collapsed sidebar sliding in over the page.
    peek: bool,
    /// The Ctrl-Tab switcher, with the tab it would switch to.
    switcher: Option<usize>,
    /// Page pictures Servo finished taking, for tab thumbnails.
    shots: Rc<RefCell<Vec<(WebViewId, RgbaImage)>>>,
    traffic_lights: Option<bool>,
    /// `GPU_BROWSER_UI=switcher`: tabs still to show once each before opening it.
    debug_tour: Option<Vec<usize>>,
    /// When a picture of the tab in front was last asked for and hasn't come.
    picture_asked: Cell<Option<std::time::Instant>>,
    control: Option<Control>,
    permission: Option<PermissionRequest>,
    /// The focused text field, for placing IME candidates.
    ime: Option<(EmbedderControlId, DeviceIntRect)>,
    probe: Option<String>,
    focus: FocusHandle,
    address_bar: gpui::Entity<AddressBar>,
    _pump: gpui::Task<()>,
    _page_blur: gpui::Subscription,
}

impl Preview {
    fn new(
        url: Url,
        frames: Frames,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (send, recv) = async_channel::bounded(1);
        let wakes = BrowserWake(send);
        let servo = ServoBuilder::default()
            .opts(servo::Opts {
                multiprocess: true,
                hard_fail: false,
                ..Default::default()
            })
            .event_loop_waker(Box::new(wakes.clone()))
            .build();
        let diagnostics = std::env::var_os("GPU_BROWSER_DIAGNOSTICS").is_some();
        if diagnostics {
            servo.setup_logging();
        }
        let events = Rc::new(PageEvents {
            diagnostics,
            ..Default::default()
        });
        let scale = window.scale_factor();
        let surface: Rc<dyn RenderingContext> = match &frames {
            Frames::Copy(surface) => surface.clone(),
            #[cfg(target_os = "macos")]
            Frames::Gpu(surface) => surface.clone(),
        };
        let page = WebViewBuilder::new(&servo, surface.clone())
            .url(url.clone())
            .hidpi_scale_factor(euclid::Scale::new(scale))
            .delegate(events.clone())
            .build();
        page.show();

        let weak = cx.entity().downgrade();
        let timer = cx.background_executor().clone();
        let pump = window.spawn(cx, async move |cx| {
            let mut animating = false;
            while wait_for_servo(&recv, &timer, animating).await {
                let result =
                    cx.update(|window, cx| weak.update(cx, |preview, cx| preview.pump(window, cx)));
                match result {
                    Ok(Ok(active)) => animating = active,
                    _ => break,
                }
            }
        });
        wakes.wake();

        let weak = cx.entity().downgrade();
        let address_bar = cx.new(|cx| {
            AddressBar::new(
                &url,
                cx.focus_handle(),
                move |input, window, cx| {
                    let _ = weak.update(cx, |preview, cx| preview.navigate(input, window, cx));
                },
                window,
                cx,
            )
        });
        let focus = cx.focus_handle();
        window.focus(&focus);
        page.set_focused(true);
        let page_blur = cx.on_blur(&focus, window, |this, _, _| {
            this.cancel_composition();
            this.page.set_focused(false);
            this.wakes.wake();
        });

        Self {
            page: page.clone(),
            servo,
            surface,
            #[cfg(target_os = "macos")]
            gpu: match frames {
                Frames::Gpu(gpu) => Some(gpu),
                Frames::Copy(_) => None,
            },
            #[cfg(target_os = "macos")]
            gpu_frame: None,
            stats: std::env::var_os("GPU_BROWSER_STATS").map(|_| FrameStats::default()),
            events,
            wakes,
            bounds: Bounds::default(),
            scale,
            frame: None,
            page_crashed: false,
            composition: None,
            tabs: vec![Tab::new(page.clone())],
            active: 0,
            sidebar_pinned: true,
            peek: false,
            switcher: None,
            shots: Rc::default(),
            traffic_lights: None,
            debug_tour: None,
            picture_asked: Cell::new(None),
            control: None,
            permission: None,
            ime: None,
            probe: std::env::var("GPU_BROWSER_EVAL").ok(),
            focus,
            address_bar,
            _pump: pump,
            _page_blur: page_blur,
        }
    }

    fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.servo.spin_event_loop();
        if self.events.crashed.replace(false) {
            self.page_crashed = true;
            cx.notify();
        }
        if self.events.navigation_changed.replace(false) {
            if let Some(url) = self.page.url() {
                self.address_bar
                    .update(cx, |bar, cx| bar.update_url(&url, window, cx));
            }
            cx.notify();
        }
        if self.events.title.take().is_some() {
            window.set_window_title(&self.tabs[self.active].title());
            cx.notify();
        }
        if self.events.loaded.replace(false) {
            self.run_probe();
            self.capture_thumbnail();
            cx.notify();
        }
        // Servo can drop a picture asked for while a tab is just coming to
        // the front; ask again if none came within a second.
        if self.picture_asked.get().is_some_and(|asked| asked.elapsed() > Duration::from_millis(1000)) {
            self.capture_thumbnail();
        }
        if self.tabs[self.active].thumbnail.is_some() && self.picture_asked.get().is_none() && let Some(tour) = &mut self.debug_tour {
            match tour.pop() {
                Some(next) => self.select_tab(next, window, cx),
                None => {
                    self.debug_tour = None;
                    self.switcher = Some((self.active + 1) % self.tabs.len());
                    cx.notify();
                }
            }
        }
        if self.events.favicon_changed.replace(false) {
            for tab in &mut self.tabs {
                tab.favicon = chrome::favicon(&tab.page);
            }
            cx.notify();
        }
        for (id, picture) in self.shots.take() {
            // Servo pictures whatever is on screen, so a picture only belongs
            // to the tab that is still in front when it arrives.
            if id != self.page.id() {
                continue;
            }
            self.picture_asked.set(None);
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.page.id() == id) {
                if let Some(old) = tab.thumbnail.replace(chrome::render_image(picture, 360)) {
                    let _ = window.drop_image(old);
                }
                cx.notify();
            }
        }
        self.handle_requests(window, cx);
        if self.events.frame_ready.replace(false) {
            let started = std::time::Instant::now();
            self.page.paint();
            #[cfg(target_os = "macos")]
            if let Some(gpu) = &self.gpu {
                self.surface.present();
                self.gpu_frame = gpu.frame();
                let surfaces = gpu.allocated.get();
                if let Some(stats) = &mut self.stats {
                    stats.record(started.elapsed(), "gpu", surfaces);
                }
                cx.notify();
                return self.page.animating();
            }
            // Copy the pixels before presenting, which swaps the software buffers.
            let rect = DeviceIntRect::from_origin_and_size(
                DeviceIntPoint::zero(),
                self.surface.size2d().to_i32(),
            );
            if let Some(mut pixels) = self.surface.read_to_image(rect) {
                for pixel in pixels.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
                let image = Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]));
                if let Some(old) = self.frame.replace(image) {
                    let _ = window.drop_image(old);
                }
                cx.notify();
            }
            self.surface.present();
            if let Some(stats) = &mut self.stats {
                stats.record(started.elapsed(), "copy", 0);
            }
        }
        self.page.animating()
    }

    /// `GPU_BROWSER_EVAL=<script>` runs a script once the first page loads and
    /// prints its result, for checking the engine without clicking around.
    fn run_probe(&mut self) {
        let Some(script) = self.probe.take() else { return };
        self.page.evaluate_javascript(script, |result| eprintln!("[probe] {result:?}"));
        self.wakes.wake();
    }

    fn navigate(&mut self, input: &str, window: &mut Window, cx: &mut Context<Self>) {
        match parse_address(input) {
            Ok(url) => self.open(url, window, cx),
            Err(error) => self
                .address_bar
                .update(cx, |bar, cx| bar.show_error(error, cx)),
        }
    }

    fn open(&mut self, url: Url, window: &mut Window, cx: &mut Context<Self>) {
        self.page_crashed = false;
        self.peek = false;
        window.focus(&self.focus);
        self.page.set_focused(true);
        self.address_bar.update(cx, |bar, cx| bar.set_url(&url, cx));
        self.page.load(url);
        self.wakes.wake();
        cx.notify();
    }

    fn build_page(&self, url: Url) -> WebView {
        let page = WebViewBuilder::new(&self.servo, self.surface.clone())
            .url(url)
            .hidpi_scale_factor(euclid::Scale::new(self.scale))
            .delegate(self.events.clone())
            .build();
        page.resize(self.surface.size());
        page
    }

    /// Opens a tab and switches to it. Without an address, the address field
    /// takes the keyboard so one can be typed.
    fn new_tab(&mut self, url: Option<Url>, window: &mut Window, cx: &mut Context<Self>) {
        let blank = url.is_none();
        let page = self.build_page(url.unwrap_or_else(|| Url::parse("about:blank").unwrap()));
        self.tabs.push(Tab::new(page));
        self.select_tab(self.tabs.len() - 1, window, cx);
        if blank {
            self.address_bar.update(cx, |bar, cx| bar.clear(cx));
            self.focus_address(window, cx);
        }
    }

    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if index != self.active {
            self.control = None;
            self.permission = None;
            self.ime = None;
            self.page.hide();
            self.page.set_focused(false);
            self.active = index;
            self.page = self.tabs[index].page.clone();
            self.page.show();
            self.page.resize(self.surface.size());
            self.page_crashed = false;
            window.set_window_title(&self.tabs[index].title());
            // A fresh picture of the tab now in front, for the switcher.
            self.capture_thumbnail();
        }
        window.focus(&self.focus);
        self.page.set_focused(true);
        match self.page.url() {
            Some(url) if url.scheme() != "about" => self.address_bar.update(cx, |bar, cx| bar.set_url(&url, cx)),
            _ => self.address_bar.update(cx, |bar, cx| bar.clear(cx)),
        }
        self.wakes.wake();
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            // The last tab becomes a fresh one rather than an empty window.
            self.new_tab(None, window, cx);
        }
        let closing_active = index == self.active;
        let tab = self.tabs.remove(index);
        if index < self.active || (closing_active && self.active == self.tabs.len()) {
            self.active = self.active.saturating_sub(1);
        }
        if closing_active {
            tab.page.hide();
            let next = self.active;
            // Make select_tab switch even though `active` already points there.
            self.active = usize::MAX;
            self.page = tab.page.clone();
            self.active_after_close(next, window, cx);
        }
        // Dropping the tab's last handles closes its pages in Servo.
        drop(tab);
        cx.notify();
    }

    fn active_after_close(&mut self, next: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = next;
        self.page = self.tabs[next].page.clone();
        self.page.show();
        self.page.resize(self.surface.size());
        self.control = None;
        self.permission = None;
        self.ime = None;
        self.page_crashed = false;
        window.set_window_title(&self.tabs[next].title());
        self.select_tab(next, window, cx);
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_pinned = !self.sidebar_pinned;
        self.peek = false;
        if !self.sidebar_pinned {
            window.focus(&self.focus);
        }
        cx.notify();
    }

    fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sidebar_pinned {
            self.peek = true;
        }
        self.address_bar.update(cx, |bar, cx| bar.focus(window, cx));
        cx.notify();
    }

    fn address_focused(&self, window: &Window, cx: &App) -> bool {
        self.address_bar.read(cx).is_focused(window)
    }

    /// `GPU_BROWSER_UI=collapsed,switcher` starts with the sidebar collapsed or
    /// the tab switcher open, for screenshots of those states.
    fn debug_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(states) = std::env::var("GPU_BROWSER_UI") else { return };
        for state in states.split(',') {
            match state.trim() {
                "collapsed" => self.toggle_sidebar(window, cx),
                "address" => self.focus_address(window, cx),
                "peek" => {
                    self.sidebar_pinned = false;
                    self.peek = true;
                }
                "switcher" => {
                    // Visit each tab first so the switcher has their pictures.
                    self.debug_tour = Some((0..self.tabs.len()).filter(|&i| i != self.active).rev().collect());
                }
                _ => {}
            }
        }
    }

    /// Asks Servo for a picture of the tab in front, for the switcher.
    fn capture_thumbnail(&self) {
        self.picture_asked.set(Some(std::time::Instant::now()));
        // Make sure the pump runs again to check on it.
        let wakes = self.wakes.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1100));
            wakes.wake();
        });
        let shots = self.shots.clone();
        let wakes = self.wakes.clone();
        let id = self.page.id();
        self.page.take_screenshot(None, move |result| {
            match result {
                Ok(picture) => {
                    shots.borrow_mut().push((id, picture));
                    wakes.wake();
                }
                Err(error) => log::warn!("No tab picture: {error:?}"),
            }
        });
        self.wakes.wake();
    }

    /// Browser shortcuts, taken before the page or address field sees them.
    fn shortcut(&mut self, keys: &gpui::Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let command = navigation::shortcut(keys.modifiers);
        let count = self.tabs.len();
        match keys.key.as_str() {
            "tab" if keys.modifiers.control => {
                let from = self.switcher.unwrap_or(self.active);
                if self.switcher.is_none() {
                    self.capture_thumbnail();
                }
                let to = if keys.modifiers.shift { (from + count - 1) % count } else { (from + 1) % count };
                self.switcher = Some(to);
                cx.notify();
            }
            "escape" if self.switcher.is_some() => {
                self.switcher = None;
                cx.notify();
            }
            "enter" if self.switcher.is_some() => {
                let to = self.switcher.take().unwrap_or(self.active);
                self.select_tab(to, window, cx);
            }
            "t" if command => self.new_tab(None, window, cx),
            "w" if command => self.close_tab(self.active, window, cx),
            "s" if command => self.toggle_sidebar(window, cx),
            "l" if command => self.focus_address(window, cx),
            "r" if command => {
                self.page_crashed = false;
                self.page.reload();
                self.wakes.wake();
            }
            "[" if command && self.page.can_go_back() => {
                self.page.go_back(1);
                self.wakes.wake();
            }
            "]" if command && self.page.can_go_forward() => {
                self.page.go_forward(1);
                self.wakes.wake();
            }
            digit if command && digit.len() == 1 && ('1'..='9').contains(&digit.chars().next().unwrap()) => {
                let n: usize = digit.parse().unwrap();
                // ⌘9 is the last tab, as in other browsers.
                let index = if n == 9 { count - 1 } else { (n - 1).min(count - 1) };
                self.select_tab(index, window, cx);
            }
            _ => return false,
        }
        true
    }

    fn resize(&mut self, bounds: Bounds<Pixels>, scale: f32) {
        self.bounds = bounds;
        if self.scale != scale {
            self.scale = scale;
            self.page.set_hidpi_scale_factor(euclid::Scale::new(scale));
            self.wakes.wake();
        }
        let physical_size = PhysicalSize::new(
            (f32::from(bounds.size.width) * scale).round().max(1.) as u32,
            (f32::from(bounds.size.height) * scale).round().max(1.) as u32,
        );
        if self.surface.size() != physical_size {
            self.page.resize(physical_size);
            self.wakes.wake();
        }
    }

    fn point(&self, position: Point<Pixels>) -> DevicePoint {
        let local = position - self.bounds.origin;
        DevicePoint::new(
            f32::from(local.x) * self.scale,
            f32::from(local.y) * self.scale,
        )
    }

    fn mouse_button(
        &mut self,
        action: MouseButtonAction,
        button: gpui::MouseButton,
        position: Point<Pixels>,
        window: &mut Window,
    ) {
        let button = match button {
            gpui::MouseButton::Left => MouseButton::Primary,
            gpui::MouseButton::Right => MouseButton::Secondary,
            gpui::MouseButton::Middle => MouseButton::Auxiliary,
            // Like other browsers, the side buttons go back and forward.
            gpui::MouseButton::Navigate(direction) => {
                if action == MouseButtonAction::Up {
                    match direction {
                        gpui::NavigationDirection::Back if self.page.can_go_back() => self.page.go_back(1),
                        gpui::NavigationDirection::Forward if self.page.can_go_forward() => self.page.go_forward(1),
                        _ => return,
                    };
                    self.wakes.wake();
                }
                return;
            }
        };
        if action == MouseButtonAction::Down {
            window.focus(&self.focus);
            self.page.set_focused(true);
        }
        self.input(InputEvent::MouseButton(MouseButtonEvent::new(
            action,
            button,
            self.point(position).into(),
        )));
    }

    fn input(&self, event: InputEvent) {
        self.page.notify_input_event(event);
        self.wakes.wake();
    }

    fn key(&self, keystroke: &gpui::Keystroke, state: KeyState, repeat: bool) {
        let key = match keystroke.key.as_str() {
            "backspace" => Key::Named(NamedKey::Backspace),
            "delete" => Key::Named(NamedKey::Delete),
            "enter" => Key::Named(NamedKey::Enter),
            "escape" => Key::Named(NamedKey::Escape),
            "tab" => Key::Named(NamedKey::Tab),
            "left" => Key::Named(NamedKey::ArrowLeft),
            "right" => Key::Named(NamedKey::ArrowRight),
            "up" => Key::Named(NamedKey::ArrowUp),
            "down" => Key::Named(NamedKey::ArrowDown),
            "pageup" => Key::Named(NamedKey::PageUp),
            "pagedown" => Key::Named(NamedKey::PageDown),
            "home" => Key::Named(NamedKey::Home),
            "end" => Key::Named(NamedKey::End),
            "space" => Key::Character(" ".into()),
            f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u8>().is_ok() => {
                match f.to_ascii_uppercase().parse() {
                    Ok(named) => Key::Named(named),
                    Err(_) => return,
                }
            }
            fallback => match keystroke.key_char.as_deref() {
                Some(text) => Key::Character(text.into()),
                None if fallback.chars().count() == 1 => Key::Character(fallback.into()),
                None => return,
            },
        };
        self.input(InputEvent::Keyboard(KeyboardEvent::new_without_event(
            state,
            key,
            code(&keystroke.key),
            Location::Standard,
            modifiers(keystroke.modifiers),
            repeat,
            false,
        )));
    }
}

/// The physical key, for pages that read `KeyboardEvent.code`. GPUI reports
/// keys by their unshifted US-layout name.
fn code(key: &str) -> Code {
    let name = match key {
        "backspace" => "Backspace",
        "delete" => "Delete",
        "enter" => "Enter",
        "escape" => "Escape",
        "tab" => "Tab",
        "space" => "Space",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "home" => "Home",
        "end" => "End",
        "-" => "Minus",
        "=" => "Equal",
        "[" => "BracketLeft",
        "]" => "BracketRight",
        "\\" => "Backslash",
        ";" => "Semicolon",
        "'" => "Quote",
        "`" => "Backquote",
        "," => "Comma",
        "." => "Period",
        "/" => "Slash",
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphabetic() => {
            return format!("Key{}", k.to_ascii_uppercase()).parse().unwrap_or(Code::Unidentified);
        }
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() => {
            return format!("Digit{k}").parse().unwrap_or(Code::Unidentified);
        }
        f if f.len() > 1 && f.starts_with('f') => {
            return f.to_ascii_uppercase().parse().unwrap_or(Code::Unidentified);
        }
        _ => return Code::Unidentified,
    };
    name.parse().unwrap_or(Code::Unidentified)
}

/// How Servo's frames reach GPUI.
enum Frames {
    /// Software rendering, read back and uploaded as an image each frame.
    Copy(Rc<SoftwareRenderingContext>),
    /// GPU rendering into IOSurfaces that GPUI draws directly.
    #[cfg(target_os = "macos")]
    Gpu(Rc<gpu_surface::IoSurfaceRenderingContext>),
}

impl Frames {
    fn new() -> Self {
        #[cfg(target_os = "macos")]
        if std::env::var_os("GPU_BROWSER_COPY").is_none() {
            match gpu_surface::IoSurfaceRenderingContext::new(PhysicalSize::new(1, 1)) {
                Ok(gpu) => return Frames::Gpu(Rc::new(gpu)),
                Err(error) => eprintln!("GPU frames unavailable ({error:?}); copying frames instead"),
            }
        }
        let surface = SoftwareRenderingContext::new(PhysicalSize::new(1, 1))
            .expect("Could not create the Servo software surface");
        Frames::Copy(Rc::new(surface))
    }
}

/// `GPU_BROWSER_STATS=1` prints how long each frame took to get from Servo to
/// GPUI (painting plus handing over), averaged over 60 frames.
#[derive(Default)]
struct FrameStats {
    frames: u32,
    total: Duration,
    worst: Duration,
}

impl FrameStats {
    fn record(&mut self, took: Duration, path: &str, surfaces: u64) {
        self.frames += 1;
        self.total += took;
        self.worst = self.worst.max(took);
        if self.frames == 60 {
            eprintln!(
                "[frames] {path}: avg {:.2} ms, worst {:.2} ms over 60 frames{}",
                self.total.as_secs_f64() * 1000. / 60.,
                self.worst.as_secs_f64() * 1000.,
                if surfaces > 0 { format!(", {surfaces} IOSurfaces made so far") } else { String::new() },
            );
            *self = Self::default();
        }
    }
}

async fn wait_for_servo(
    recv: &Receiver<()>,
    executor: &gpui::BackgroundExecutor,
    animating: bool,
) -> bool {
    if animating {
        futures_lite::future::race(async { recv.recv().await.is_ok() }, async {
            executor.timer(Duration::from_millis(16)).await;
            true
        })
        .await
    } else {
        recv.recv().await.is_ok()
    }
}

fn modifiers(keys: gpui::Modifiers) -> Modifiers {
    let mut flags = Modifiers::empty();
    flags.set(Modifiers::SHIFT, keys.shift);
    flags.set(Modifiers::CONTROL, keys.control);
    flags.set(Modifiers::ALT, keys.alt);
    flags.set(Modifiers::META, keys.platform);
    flags
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let input_view = entity.clone();
        let focus = self.focus.clone();
        #[cfg(target_os = "macos")]
        let gpu_frame = self.gpu_frame.clone();
        #[cfg(target_os = "macos")]
        let has_frame = self.frame.is_some() || self.gpu_frame.is_some();
        #[cfg(not(target_os = "macos"))]
        let has_frame = self.frame.is_some();
        let surface = canvas(
            move |bounds, window, cx| {
                entity.update(cx, |this, _| this.resize(bounds, window.scale_factor()));
            },
            move |bounds, _, window, cx| {
                #[cfg(target_os = "macos")]
                if let Some(frame) = gpu_frame.clone() {
                    window.paint_rounded_surface(bounds, PAGE_RADIUS, frame);
                }
                window.handle_input(
                    &focus,
                    gpui::ElementInputHandler::new(bounds, input_view),
                    cx,
                );
            },
        )
        .absolute()
        .size_full();

        let page = div()
            .id("servo-page")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .rounded(PAGE_RADIUS)
            .shadow_sm()
            .bg(rgb(0xffffff))
            .text_color(rgb(0x262626))
            .child(surface)
            .when_some(self.frame.clone(), |view, frame| {
                view.child(
                    img(ImageSource::Render(frame))
                        .size_full()
                        .rounded(PAGE_RADIUS)
                        .object_fit(ObjectFit::Fill),
                )
            })
            .when(self.page_crashed, |view| {
                view.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .bg(rgb(0xfff3de))
                        .p_3()
                        .child("This page crashed. Reload it or open another address."),
                )
            })
            .when(!has_frame && !self.page_crashed, |view| {
                view.child(div().p_4().text_color(rgb(0x8a8782)).child("Starting Servo…"))
            })
            .when(self.events.loading.get(), |view| {
                view.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(PAGE_RADIUS)
                        .right(PAGE_RADIUS)
                        .h(px(2.))
                        .rounded_full()
                        .bg(chrome::accent()),
                )
            })
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, _| {
                this.input(InputEvent::MouseMove(MouseMoveEvent::new(
                    this.point(event.position).into(),
                )));
            }))
            .cursor(controls::cursor_style(self.events.cursor.get()))
            .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                if !hovered {
                    this.input(InputEvent::MouseLeftViewport(MouseLeftViewportEvent {
                        focus_moving_to_another_iframe: false,
                    }));
                }
            }))
            .on_scroll_wheel(cx.listener(|this, event: &gpui::ScrollWheelEvent, _, _| {
                let delta = event.delta.pixel_delta(px(40.)) * this.scale;
                if delta.x == px(0.) && delta.y == px(0.) {
                    return;
                }
                // Both GPUI and Servo use positive deltas for scrolling up/left.
                // Servo's compositor applies them in device pixels.
                this.input(InputEvent::Wheel(WheelEvent::new(
                    WheelDelta {
                        x: f64::from(delta.x),
                        y: f64::from(delta.y),
                        z: 0.,
                        mode: WheelMode::DeltaPixel,
                    },
                    this.point(event.position).into(),
                )));
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                let keys = &event.keystroke;
                if this.control_key(&keys.key, cx) {
                    cx.stop_propagation();
                } else if let Some(action) = navigation::shortcut(keys.modifiers)
                    .then(|| match keys.key.as_str() {
                        "c" => Some(ClipboardAction::Copy),
                        "x" => Some(ClipboardAction::Cut),
                        "v" => Some(ClipboardAction::Paste),
                        _ => None,
                    })
                    .flatten()
                {
                    // Servo's clipboard delegate does the copying, and the page
                    // sees real copy/cut/paste events.
                    this.input(InputEvent::EditingAction(action));
                    cx.stop_propagation();
                } else {
                    this.key(keys, KeyState::Down, event.is_held);
                    // Servo already handles printable key events. Avoid a second
                    // insertion through the platform input handler.
                    if keys.key_char.is_some() {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, _| {
                this.key(&event.keystroke, KeyState::Up, false);
            }));
        let mut page = page;
        for button in [
            gpui::MouseButton::Left,
            gpui::MouseButton::Right,
            gpui::MouseButton::Middle,
            gpui::MouseButton::Navigate(gpui::NavigationDirection::Back),
            gpui::MouseButton::Navigate(gpui::NavigationDirection::Forward),
        ] {
            page = page
                .on_mouse_down(
                    button,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, _| {
                        this.mouse_button(MouseButtonAction::Down, button, event.position, window);
                    }),
                )
                .on_mouse_up(
                    button,
                    cx.listener(move |this, event: &gpui::MouseUpEvent, window, _| {
                        this.mouse_button(MouseButtonAction::Up, button, event.position, window);
                    }),
                );
        }
        let lights = self.sidebar_pinned || self.peek;
        if self.traffic_lights != Some(lights) {
            self.traffic_lights = Some(lights);
            chrome::set_traffic_lights(window, lights);
        }
        let pinned = self.sidebar_pinned;
        let overlays = self.overlays(cx);
        let switcher = self.switcher.map(|selected| self.switcher(selected, cx));
        div()
            .id("window")
            .relative()
            .size_full()
            .bg(chrome::frame_bg())
            .text_color(chrome::ink())
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if this.shortcut(&event.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_modifiers_changed(cx.listener(|this, event: &gpui::ModifiersChangedEvent, window, cx| {
                // Letting go of Ctrl picks the highlighted tab, as in other browsers.
                if !event.modifiers.control && let Some(to) = this.switcher.take() {
                    this.select_tab(to, window, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .size_full()
                    .when(pinned, |el| el.child(self.sidebar(false, cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .pt(FRAME)
                            .pr(FRAME)
                            .pb(FRAME)
                            .when(!pinned, |el| el.pl(FRAME))
                            .child(page),
                    ),
            )
            // The frame above the page moves the window, like a titlebar.
            .child(
                div()
                    .id("drag-frame")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(FRAME)
                    .on_mouse_down(gpui::MouseButton::Left, |event, window, _| {
                        if event.click_count == 2 {
                            window.titlebar_double_click();
                        } else {
                            window.start_window_move();
                        }
                    }),
            )
            .when(!pinned && !self.peek, |el| {
                el.child(
                    div()
                        .id("peek-edge")
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(10.))
                        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                            if *hovered {
                                this.peek = true;
                                cx.notify();
                            }
                        })),
                )
            })
            .when(!pinned && self.peek, |el| el.child(self.peeking_sidebar(cx)))
            .children(overlays)
            .children(switcher)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let address = args.next();
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| "Could not install the TLS crypto provider")?;

    if address.as_deref() == Some("--content-process") {
        let token = args.next().ok_or("Missing Servo content process token")?;
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Servo forwards errors logged during a script panic to the parent process.
            log::error!("{info}");
            report(info);
        }));
        servo::run_content_process(token);
        return Ok(());
    }
    let url = match address {
        Some(address) => parse_address(&address)?,
        None => demo_url(),
    };
    // Further addresses open as more tabs.
    let more: Vec<Url> = args.map(|a| parse_address(&a)).collect::<Result<_, _>>()?;

    Application::new().run(move |cx: &mut App| {
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
        let result = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("GPU Browser".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(chrome::TRAFFIC_LIGHTS),
                }),
                window_background: WindowBackgroundAppearance::Blurred,
                window_min_size: Some(size(px(520.), px(360.))),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    let mut preview = Preview::new(url, Frames::new(), window, cx);
                    for url in more {
                        preview.new_tab(Some(url), window, cx);
                    }
                    if !preview.tabs.is_empty() {
                        preview.select_tab(0, window, cx);
                    }
                    preview.debug_ui(window, cx);
                    preview
                })
            },
        );
        match result {
            Ok(_) => cx.activate(true),
            Err(error) => {
                eprintln!("Could not open the preview: {error:#}");
                cx.quit();
            }
        }
    });
    Ok(())
}
