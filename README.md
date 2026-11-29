# GPU Browser

An experimental web browser built on [Servo](https://servo.org) and [GPUI](https://www.gpui.rs/). On macOS, Servo draws each page with the GPU into IOSurfaces that GPUI's Metal renderer shows directly, so frames never pass through the CPU.

It's a prototype: expect rough edges, and use it with pages you trust (see [Security](#security)).

## Build and run

You need a recent stable Rust (tested with 1.100), plus [Servo's build prerequisites](https://book.servo.org/building/building.html) and [GPUI's platform requirements](https://www.gpui.rs/). The first build compiles Servo and takes a while.

```sh
cargo run --release
cargo run --release -- https://servo.org localhost:3000
```

Each address on the command line opens as a tab. With none, a demo page opens with a button for each browser control (select, dialogs, popups, file input, key codes).

### Audio and video

Install GStreamer with its development files and H.264/AAC decoders (on macOS, `brew install gstreamer`; elsewhere see [GStreamer's downloads](https://gstreamer.freedesktop.org/download/)), then build with the `media` feature:

```sh
cargo run --release --features media
```

With GStreamer 1.28 on macOS, H.264/AAC MP4, VP8/Opus WebM, MP3 and WebAudio play. Servo has no Media Source Extensions or EME, so sites that stream through MSE (YouTube, Twitch, hls.js, dash.js) or need DRM won't play. A `<video>` or `<audio>` with the `loop` attribute fails in Servo 0.8 with `SetTrackFailed`.

In a development build, Servo first looks for its GStreamer plugins in a `lib/` folder next to the executable, logs `Error initializing GStreamer` when they aren't there, and falls back to the system's plugins. That warning is expected.

## The window

The window has no titlebar. The page is a rounded card inside a thin frosted frame. The sidebar holds the traffic lights, back/forward/reload, the address (just the host until you click it), New Tab and the tab list with favicons. Collapse it with ⌘S or ◧: the page takes the whole window and the traffic lights hide. Move the pointer to the left edge to slide the sidebar back in over the page. Drag the top frame or the sidebar's empty space to move the window.

| Shortcut | |
|---|---|
| ⌘T / ⌘W | New tab / close tab |
| Ctrl-Tab, Ctrl-Shift-Tab | Tab switcher with thumbnails; release Ctrl to switch, Esc to cancel |
| ⌘1…⌘8, ⌘9 | That tab, the last tab |
| ⌘L | Address field |
| ⌘S | Collapse or pin the sidebar |
| ⌘R, ⌘[ / ⌘] | Reload, back / forward |

On Windows and Linux, Ctrl takes the place of ⌘.

The browser draws Servo's embedder controls in GPUI: `<select>` pickers, context menus, `alert`/`confirm`/`prompt` (labelled with the page's host so a page can't pose as the browser), permission prompts and file pickers. It places IME candidates under the focused field and follows the page's cursor. A popup from `window.open` or `target=_blank` takes over its tab until it closes, and its opener stays alive for `window.opener`. Color pickers aren't drawn yet; the input keeps its color.

Servo's clipboard, devtools, Web Crypto (`crypto.subtle`), WebGL and Brotli stream features are on.

## Zero-copy frames

On macOS (`src/gpu_surface.rs`), Servo's WebRender draws with OpenGL, through surfman, into IOSurfaces. GPUI's Metal renderer samples the newest one through `Window::paint_rounded_surface`. Surfaces rotate, and one GPUI may still be sampling is never handed back to WebRender.

`GPU_BROWSER_COPY=1` switches to the copy path instead: software rendering, with the pixels read back and uploaded as a GPUI image each frame. It's also the fallback when no GPU context can be made, and the only path on Windows and Linux for now.

Measured on an Apple Silicon Mac with two CSS animations over a page of text, in a 1000×720 window at 2× scale, for 8 seconds each:

| | GPU (default) | Copy (`GPU_BROWSER_COPY=1`) |
|---|---|---|
| Servo paint to hand-off, average | 0.8 ms | 3.9 ms |
| Servo paint to hand-off, worst of 60 | 2.0 ms | 7.3 ms |
| CPU, all browser processes | 42% | 58% |
| Memory, all browser processes | 172 MB | 222 MB |

The rotation settled at 5 IOSurfaces and didn't grow. `GPU_BROWSER_STATS=1` prints the paint-to-hand-off time every 60 frames.

## Debugging

| Variable | Effect |
|---|---|
| `GPU_BROWSER_DIAGNOSTICS=1` | Prints the page's console warnings and errors, and every control or popup the page asks for as `[request]` |
| `GPU_BROWSER_EVAL=<js>` | Runs a JavaScript expression once the first page loads and prints its result as `[probe]` |
| `GPU_BROWSER_UI=collapsed`, `peek`, `address` or `switcher` | Starts in that state, for screenshots (`switcher` first visits every tab so they all have thumbnails) |
| `GPU_BROWSER_COPY=1`, `GPU_BROWSER_STATS=1` | See [Zero-copy frames](#zero-copy-frames) |

```sh
GPU_BROWSER_DIAGNOSTICS=1 RUST_LOG=warn cargo run --release
```

## Security

Page scripts run in separate Servo content processes, and a crashed page leaves the window usable. That's crash isolation, not a sandbox: Servo isn't hardened like the major browsers, so don't point this at untrusted sites.

## Patched dependencies

The browser builds against Servo 0.8.0 and GPUI 0.2.2 from crates.io, with four crates vendored and patched (`[patch.crates-io]` in `Cargo.toml`). Each keeps its own license.

- **`vendor/gpui`** (GPUI 0.2.2, Apache-2.0): `paint_surface` only accepted YUV video frames. It now also draws single-plane BGRA surfaces with OpenGL's bottom-to-top rows, and `paint_rounded_surface` rounds their corners in the shader. See `draw_surfaces` in `src/platform/mac/metal_renderer.rs` and `surface_bgra_fragment` in `src/platform/mac/shaders.metal`.
- **`vendor/servo-script`** (servo-script 0.8.0, MPL-2.0): when a DOM binding tries to throw while a SpiderMonkey exception is already pending, the pending exception is kept instead of panicking. When asynchronous cleanup needs its own error value, the pending exception and its stack are saved and restored around it. See `dom/bindings/error.rs`.
- **`vendor/stylo_derive`** (stylo_derive 0.23.0, MPL-2.0): generated CSS function serializers name `std::fmt::Error` explicitly, which fixes type inference when they apply `?` to an otherwise unconstrained `Ok(())`.
- **`vendor/zed-font-kit`** (zed-font-kit 0.14.1-zed, MIT or Apache-2.0): uses `freetype-sys` 0.23, the binding version Servo uses, so the two agree on which crate links FreeType.

The address field (`src/navigation.rs`) is adapted from GPUI's `examples/input.rs` (Apache-2.0).

## License

GPU Browser is licensed under the [Mozilla Public License 2.0](LICENSE), like Servo. The vendored crates in `vendor/` keep their own licenses, listed above.
