//! Standalone 3-second "ghost pointer" overlay for the host worker.
//!
//! When a viewer pings a spot on the remote screen, the host briefly shows a
//! focus ring there so the person sitting at the host can see where the viewer
//! is pointing. The worker starts it for the first `WireMessage::PointerPing` it allows.
//!
//! Two layers:
//! - A pure core ([`PointerState`], [`sanitize_label`], [`ScreenBounds`],
//!   [`fade_alpha`] and the software rasterizer) with no OS dependency, covered
//!   by unit tests that run without an interactive desktop.
//! - A thin Win32 shell ([`GhostPointerOverlay`]): one dedicated GUI thread
//!   owning a layered, click-through, never-activating topmost window that is
//!   painted exclusively through `UpdateLayeredWindow` (no `WM_PAINT`, so no
//!   GDI flicker) and never takes the cursor or keyboard focus.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

/// Total time a ping stays on screen.
pub(crate) const PING_LIFETIME: Duration = Duration::from_millis(3_000);
/// Tail of [`PING_LIFETIME`] spent fading out.
pub(crate) const FADE_OUT: Duration = Duration::from_millis(600);
/// Minimum spacing between two displayed pings.
pub(crate) const MIN_PING_INTERVAL: Duration = Duration::from_millis(45);
/// Maximum label length, in characters, after sanitization.
pub(crate) const MAX_LABEL_CHARS: usize = 24;
/// Characters of raw (untrusted) label input inspected at most.
const MAX_LABEL_SCAN: usize = 256;
/// Redraw cadence while fading (~60 fps).
const FADE_FRAME: Duration = Duration::from_millis(16);

/// Reduces an untrusted sender label to at most [`MAX_LABEL_CHARS`] printable
/// characters: control, invisible, bidi-override and private-use characters
/// are dropped and every whitespace run collapses to one space.
pub(crate) fn sanitize_label(raw: &str) -> String {
    let mut label = String::new();
    let mut len = 0;
    let mut gap = false;
    for ch in raw.chars().take(MAX_LABEL_SCAN) {
        if ch.is_whitespace() {
            gap = len > 0;
            continue;
        }
        if !is_printable(ch) {
            continue;
        }
        let needed = 1 + usize::from(gap);
        if len + needed > MAX_LABEL_CHARS {
            break;
        }
        if gap {
            label.push(' ');
            gap = false;
        }
        label.push(ch);
        len += needed;
    }
    label
}

fn is_printable(ch: char) -> bool {
    !ch.is_control()
        && !matches!(
            ch,
            '\u{00AD}' // soft hyphen
            | '\u{034F}' // combining grapheme joiner
            | '\u{061C}' // Arabic letter mark
            | '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}' // blank Hangul fillers
            | '\u{180B}'..='\u{180F}' // Mongolian format controls
            | '\u{200B}'..='\u{200F}' // zero-width characters, directional marks
            | '\u{202A}'..='\u{202E}' // bidi embeddings and overrides
            | '\u{2060}'..='\u{206F}' // word joiner, invisible operators, bidi isolates
            | '\u{E000}'..='\u{F8FF}' // private use
            | '\u{FE00}'..='\u{FE0F}' // variation selectors
            | '\u{FEFF}' // zero-width no-break space
            | '\u{FFF0}'..='\u{FFFB}' // interlinear annotation and unassigned specials
            | '\u{FFFE}' | '\u{FFFF}' // noncharacters
            | '\u{E0000}'..='\u{E0FFF}' // tags, variation selectors supplement
            | '\u{F0000}'..='\u{10FFFF}' // supplementary private use
        )
}

/// Virtual-screen rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScreenBounds {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl ScreenBounds {
    pub(crate) const fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    /// Clamps a point to the nearest pixel inside the bounds.
    pub(crate) fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        let axis = |value: i32, origin: i32, extent: i32| {
            let last = (i64::from(origin) + i64::from(extent.max(1)) - 1).min(i64::from(i32::MAX));
            i64::from(value).clamp(i64::from(origin), last) as i32
        };
        (
            axis(x, self.left, self.width),
            axis(y, self.top, self.height),
        )
    }
}

/// Opacity of a ping `elapsed` after it was shown: opaque, then a smooth
/// (smoothstep) fade over the final [`FADE_OUT`], then gone.
pub(crate) fn fade_alpha(elapsed: Duration) -> u8 {
    let remaining = PING_LIFETIME.saturating_sub(elapsed);
    if remaining >= FADE_OUT {
        return u8::MAX;
    }
    let t = remaining.as_secs_f32() / FADE_OUT.as_secs_f32();
    (255.0 * t * t * (3.0 - 2.0 * t)).round() as u8
}

/// A sanitized ping at a clamped screen position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ping {
    pub x: i32,
    pub y: i32,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PingOutcome {
    /// Displayed immediately; the 3-second lifetime restarts.
    Shown,
    /// Arrived inside [`MIN_PING_INTERVAL`]: kept as the newest pending ping
    /// and displayed by [`PointerState::advance`] once the interval elapsed.
    Deferred,
}

/// Pure overlay state machine. Time is injected so it is testable without a
/// clock, a window or a desktop.
#[derive(Debug, Default)]
pub(crate) struct PointerState {
    shown: Option<(Ping, Instant)>,
    deferred: Option<Ping>,
    last_shown: Option<Instant>,
}

impl PointerState {
    /// Accepts a ping. It replaces the previous position and restarts the
    /// auto-hide timer, at most once per [`MIN_PING_INTERVAL`]; pings arriving
    /// faster coalesce so the newest one always wins.
    pub(crate) fn submit(
        &mut self,
        now: Instant,
        x: i32,
        y: i32,
        label: &str,
        bounds: ScreenBounds,
    ) -> PingOutcome {
        let (x, y) = bounds.clamp(x, y);
        let ping = Ping {
            x,
            y,
            label: sanitize_label(label),
        };
        if self.rate_limited(now) {
            self.deferred = Some(ping);
            PingOutcome::Deferred
        } else {
            self.show(ping, now);
            PingOutcome::Shown
        }
    }

    pub(crate) fn rate_limited(&self, now: Instant) -> bool {
        self.last_shown
            .is_some_and(|at| now.saturating_duration_since(at) < MIN_PING_INTERVAL)
    }

    fn show(&mut self, ping: Ping, now: Instant) {
        self.shown = Some((ping, now));
        self.deferred = None;
        self.last_shown = Some(now);
    }

    /// Advances time: displays a deferred ping once the rate limit allows it
    /// and expires the visible one after [`PING_LIFETIME`].
    pub(crate) fn advance(&mut self, now: Instant) {
        if !self.rate_limited(now) {
            if let Some(ping) = self.deferred.take() {
                self.show(ping, now);
            }
        }
        if self
            .shown
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= PING_LIFETIME)
        {
            self.shown = None;
        }
    }

    /// Drops the visible and any pending ping.
    pub(crate) fn hide(&mut self) {
        self.shown = None;
        self.deferred = None;
    }

    /// The ping to draw and its opacity, if any.
    pub(crate) fn visible(&self, now: Instant) -> Option<(&Ping, u8)> {
        let (ping, at) = self.shown.as_ref()?;
        let elapsed = now.saturating_duration_since(*at);
        (elapsed < PING_LIFETIME).then(|| (ping, fade_alpha(elapsed)))
    }

    /// Delay until [`Self::advance`] has work to do or the opacity changes.
    /// `None` while nothing is visible or pending.
    pub(crate) fn next_wake(&self, now: Instant) -> Option<Duration> {
        let deferred = self.deferred.as_ref().map(|_| {
            self.last_shown.map_or(Duration::ZERO, |at| {
                MIN_PING_INTERVAL.saturating_sub(now.saturating_duration_since(at))
            })
        });
        let shown = self.shown.as_ref().map(|(_, at)| {
            let elapsed = now.saturating_duration_since(*at);
            let steady = PING_LIFETIME - FADE_OUT;
            if elapsed < steady {
                steady - elapsed
            } else {
                FADE_FRAME.min(PING_LIFETIME.saturating_sub(elapsed))
            }
        });
        match (deferred, shown) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

// Geometry in logical pixels at 96 DPI, scaled by the monitor DPI.
const RING_EXTENT: f32 = 22.0;
const RING_OUTER_RADIUS: f32 = 19.0;
const RING_OUTER_HALF_WIDTH: f32 = 1.25;
const RING_BLUE_RADIUS: f32 = 16.0;
const RING_BLUE_HALF_WIDTH: f32 = 2.0;
const RING_INNER_RADIUS: f32 = 13.25;
const RING_INNER_HALF_WIDTH: f32 = 0.75;
const RING_FILL_RADIUS: f32 = 12.75;
const RING_FILL_ALPHA: f32 = 0.16;
const DOT_OUTLINE_RADIUS: f32 = 5.0;
const DOT_RADIUS: f32 = 3.25;
const CHIP_GAP: f32 = 4.0;
const CHIP_PAD_X: f32 = 8.0;
const CHIP_PAD_Y: f32 = 3.0;
const CHIP_ALPHA: f32 = 0.88;
const LABEL_FONT_PX: f32 = 13.0;

const BLUE: (u8, u8, u8) = (0x2F, 0x81, 0xF7);
const WHITE: (u8, u8, u8) = (0xFF, 0xFF, 0xFF);
const WHITE_STROKE_ALPHA: f32 = 0.95;
const CHIP_FILL: (u8, u8, u8) = (0x0D, 0x1B, 0x33);

fn clamp_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chip {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    pad_x: usize,
    pad_y: usize,
}

/// Size of the overlay bitmap and where the pinged point sits inside it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OverlayLayout {
    pub width: usize,
    pub height: usize,
    /// Bitmap pixel that must land exactly on the pinged screen position.
    pub hot_x: usize,
    pub hot_y: usize,
    pub scale: f32,
    chip: Option<Chip>,
}

impl OverlayLayout {
    /// `text` is the rendered label size in pixels. The label chip sits below
    /// the ring, or above it when `label_above`.
    pub(crate) fn new(scale: f32, text: Option<(usize, usize)>, label_above: bool) -> Self {
        let scale = clamp_scale(scale);
        let half = (RING_EXTENT * scale).ceil() as usize;
        let ring_box = 2 * half + 1;
        let Some((text_width, text_height)) = text.filter(|(w, h)| *w > 0 && *h > 0) else {
            return Self {
                width: ring_box,
                height: ring_box,
                hot_x: half,
                hot_y: half,
                scale,
                chip: None,
            };
        };
        let px = |logical: f32| (logical * scale).round() as usize;
        let (pad_x, pad_y, gap) = (px(CHIP_PAD_X), px(CHIP_PAD_Y), px(CHIP_GAP));
        let (chip_width, chip_height) = (text_width + 2 * pad_x, text_height + 2 * pad_y);
        let half_width = half.max(chip_width.div_ceil(2));
        let (hot_y, chip_y) = if label_above {
            (chip_height + gap + half, 0)
        } else {
            (half, ring_box + gap)
        };
        Self {
            width: 2 * half_width + 1,
            height: ring_box + gap + chip_height,
            hot_x: half_width,
            hot_y,
            scale,
            chip: Some(Chip {
                x: half_width - chip_width / 2,
                y: chip_y,
                width: chip_width,
                height: chip_height,
                pad_x,
                pad_y,
            }),
        }
    }

    /// Layout for a ping on a monitor with these `columns` that ends above row `bottom`:
    /// the label flips above the ring or slides sideways instead of leaving the monitor.
    pub(crate) fn for_ping(
        scale: f32,
        text: Option<(usize, usize)>,
        (x, y): (i32, i32),
        columns: Range<i32>,
        bottom: i32,
    ) -> Self {
        let below = Self::new(scale, text, false);
        let reach = (below.height - below.hot_y) as i64;
        if below.chip.is_some() && i64::from(y) + reach > i64::from(bottom) {
            Self::new(scale, text, true)
        } else {
            below
        }
        .slide_label(x, columns)
    }

    /// The hot spot stays on the pinged point, only the label moves.
    fn slide_label(mut self, x: i32, columns: Range<i32>) -> Self {
        let Some(chip) = self.chip.as_mut() else {
            return self;
        };
        let (x, width) = (i64::from(x), chip.width as i64);
        // Left edge of the label, counted from the pinged point.
        let centered = chip.x as i64 - self.hot_x as i64;
        // One that is wider than the monitor shows its beginning.
        let start = (x + centered)
            .min(i64::from(columns.end) - width)
            .max(i64::from(columns.start))
            - x;
        if start == centered {
            return self;
        }
        let start = start.clamp(-width, 0);
        let half = (RING_EXTENT * self.scale).ceil() as i64;
        let (left, right) = (half.max(-start), half.max(start + width));
        chip.x = (left + start) as usize;
        self.hot_x = left as usize;
        self.width = (left + 1 + right) as usize;
        self
    }
}

/// Premultiplied ARGB pixels (`0xAARRGGBB`, the in-memory layout of a 32-bit
/// `BI_RGB` DIB), row-major and top-down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Canvas {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}

/// 8-bit glyph coverage of the rendered label (0 = empty, 255 = solid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextMask {
    pub width: usize,
    pub height: usize,
    pub coverage: Vec<u8>,
}

/// Source-over blend of a straight color at `alpha` onto a premultiplied pixel.
fn blend(pixel: &mut u32, (r, g, b): (u8, u8, u8), alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    let keep = 1.0 - alpha;
    let [db, dg, dr, da] = pixel.to_le_bytes();
    let mix = |source: u8, dest: u8| (f32::from(source) * alpha + f32::from(dest) * keep).round();
    // Rounding is monotonic and every color term is bounded by its alpha
    // term, so the result stays premultiplied (channel <= alpha).
    *pixel = u32::from_le_bytes([
        mix(b, db) as u8,
        mix(g, dg) as u8,
        mix(r, dr) as u8,
        mix(u8::MAX, da) as u8,
    ]);
}

/// Rasterizes the anti-aliased blue/white focus ring, its center dot and the
/// optional label chip.
pub(crate) fn render_overlay(layout: &OverlayLayout, text: Option<&TextMask>) -> Canvas {
    let mut canvas = Canvas {
        width: layout.width,
        height: layout.height,
        pixels: vec![0; layout.width * layout.height],
    };
    draw_ring(&mut canvas, layout);
    if let (Some(chip), Some(mask)) = (layout.chip, text) {
        draw_chip(&mut canvas, chip, mask);
    }
    canvas
}

fn draw_ring(canvas: &mut Canvas, layout: &OverlayLayout) {
    let scale = layout.scale;
    let half = (RING_EXTENT * scale).ceil() as usize;
    for dy in 0..=2 * half {
        for dx in 0..=2 * half {
            let (x, y) = (layout.hot_x + dx - half, layout.hot_y + dy - half);
            let (fx, fy) = (dx as f32 - half as f32, dy as f32 - half as f32);
            let distance = (fx * fx + fy * fy).sqrt();
            // One-pixel coverage ramps give the anti-aliased edges.
            let disc = |radius: f32| (radius * scale + 0.5 - distance).clamp(0.0, 1.0);
            let band = |radius: f32, half_width: f32| {
                (half_width * scale + 0.5 - (distance - radius * scale).abs()).clamp(0.0, 1.0)
            };
            let pixel = &mut canvas.pixels[y * canvas.width + x];
            blend(pixel, BLUE, disc(RING_FILL_RADIUS) * RING_FILL_ALPHA);
            blend(
                pixel,
                WHITE,
                band(RING_OUTER_RADIUS, RING_OUTER_HALF_WIDTH) * WHITE_STROKE_ALPHA,
            );
            blend(pixel, BLUE, band(RING_BLUE_RADIUS, RING_BLUE_HALF_WIDTH));
            blend(
                pixel,
                WHITE,
                band(RING_INNER_RADIUS, RING_INNER_HALF_WIDTH) * WHITE_STROKE_ALPHA,
            );
            blend(pixel, WHITE, disc(DOT_OUTLINE_RADIUS));
            blend(pixel, BLUE, disc(DOT_RADIUS));
        }
    }
}

fn draw_chip(canvas: &mut Canvas, chip: Chip, mask: &TextMask) {
    let (half_w, half_h) = (chip.width as f32 / 2.0, chip.height as f32 / 2.0);
    let radius = half_h.min(half_w);
    for row in 0..chip.height {
        for column in 0..chip.width {
            // Signed distance to a pill-shaped rounded rectangle.
            let qx = (column as f32 + 0.5 - half_w).abs() - (half_w - radius);
            let qy = (row as f32 + 0.5 - half_h).abs() - (half_h - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let distance = outside + qx.max(qy).min(0.0) - radius;
            let pixel = &mut canvas.pixels[(chip.y + row) * canvas.width + chip.x + column];
            blend(
                pixel,
                CHIP_FILL,
                (0.5 - distance).clamp(0.0, 1.0) * CHIP_ALPHA,
            );
        }
    }
    let columns = mask.width.min(chip.width.saturating_sub(2 * chip.pad_x));
    let rows = mask.height.min(chip.height.saturating_sub(2 * chip.pad_y));
    for row in 0..rows {
        for column in 0..columns {
            let coverage = mask.coverage[row * mask.width + column];
            let index = (chip.y + chip.pad_y + row) * canvas.width + chip.x + chip.pad_x + column;
            blend(
                &mut canvas.pixels[index],
                WHITE,
                f32::from(coverage) / 255.0,
            );
        }
    }
}

#[cfg(windows)]
pub(crate) use shell::GhostPointerOverlay;

#[cfg(not(windows))]
pub(crate) struct GhostPointerOverlay(());

#[cfg(not(windows))]
impl GhostPointerOverlay {
    pub fn start() -> Result<Self, String> {
        Err("ghost pointer overlay is only available on Windows".into())
    }
    pub fn show_ping(&self, _screen_x: i32, _screen_y: i32, _sender_label: &str) {}
    pub fn hide_immediately(&self) {}
}

#[cfg(windows)]
mod shell {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc, Mutex, MutexGuard,
        },
        thread,
    };
    use tailnet_desk_protocol::DesktopKind;
    use windows::{
        core::{w, PCWSTR},
        Win32::{
            Foundation::{
                GetLastError, COLORREF, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM,
                LRESULT, POINT, SIZE, WPARAM,
            },
            Graphics::Gdi::{
                CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
                GdiFlush, GetMonitorInfoW, GetTextExtentPoint32W, MonitorFromPoint, SelectObject,
                SetBkMode, SetTextColor, TextOutW, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY,
                BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DEFAULT_CHARSET,
                DIB_RGB_COLORS, FW_SEMIBOLD, HBITMAP, HDC, HGDIOBJ, MONITORINFO,
                MONITOR_DEFAULTTONEAREST, TRANSPARENT,
            },
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                HiDpi::{
                    GetDpiForMonitor, SetThreadDpiAwarenessContext,
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
                },
                WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
                    GetSystemMetrics, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
                    SetTimer, SetWindowPos, ShowWindow, UpdateLayeredWindow, HTTRANSPARENT,
                    HWND_TOPMOST, MA_NOACTIVATE, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
                    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                    SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP, WM_CLOSE, WM_MOUSEACTIVATE,
                    WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
                },
            },
        },
    };

    const CLASS_NAME: PCWSTR = w!("TailnetDeskGhostPointer");
    const WM_WAKE: u32 = WM_APP + 0x47;
    const TIMER_ID: usize = 1;
    const START_TIMEOUT: Duration = Duration::from_secs(5);
    const STOP_TIMEOUT: Duration = Duration::from_secs(2);
    /// Upper bounds for GDI surfaces derived from an (untrusted) label.
    const MAX_TEXT_WIDTH: usize = 2_048;
    const MAX_TEXT_HEIGHT: usize = 256;

    struct PingRequest {
        x: i32,
        y: i32,
        label: String,
    }

    /// Latest-wins hand-off from callers to the GUI thread. A hide always
    /// precedes the ping stored after it.
    #[derive(Default)]
    struct Mailbox {
        hide: bool,
        ping: Option<PingRequest>,
    }

    #[derive(Default)]
    struct Shared {
        mailbox: Mutex<Mailbox>,
        /// Live overlay HWND. Held while posting so a cross-thread message
        /// never races `DestroyWindow` or reaches a recycled handle.
        window: Mutex<Option<isize>>,
        /// At most one `WM_WAKE` is queued however fast pings arrive.
        wake_posted: AtomicBool,
        quit: AtomicBool,
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    impl Shared {
        fn post(&self, message: u32) -> bool {
            let window = lock(&self.window);
            let Some(raw) = *window else {
                return false;
            };
            // SAFETY: Holding `window` keeps the GUI thread from destroying the
            // HWND. `PostMessageW` only queues the message and never blocks.
            unsafe { PostMessageW(HWND(raw as *mut _), message, WPARAM(0), LPARAM(0)).is_ok() }
        }

        fn wake(&self) {
            if !self.wake_posted.swap(true, Ordering::AcqRel) && !self.post(WM_WAKE) {
                self.wake_posted.store(false, Ordering::Release);
            }
        }

        fn request_quit(&self) {
            self.quit.store(true, Ordering::Release);
            self.post(WM_CLOSE);
        }
    }

    /// Handle to the overlay GUI thread. All methods return immediately and
    /// may be called from any thread, including async executors.
    pub(crate) struct GhostPointerOverlay {
        shared: Arc<Shared>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl GhostPointerOverlay {
        /// Spawns the GUI thread and its hidden overlay window on the
        /// interactive `Default` desktop. Fails without side effects when no
        /// such desktop is available (headless, Session 0, or the console is
        /// currently on a secure desktop); callers may retry later.
        pub fn start() -> Result<Self, String> {
            let shared = Arc::new(Shared::default());
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let worker = Arc::clone(&shared);
            let thread = thread::Builder::new()
                .name("svc-ghost-pointer".into())
                .spawn(move || run(worker, ready_tx))
                .map_err(|err| format!("ghost pointer thread: {err}"))?;
            match ready_rx.recv_timeout(START_TIMEOUT) {
                Ok(Ok(())) => Ok(Self {
                    shared,
                    thread: Some(thread),
                }),
                Ok(Err(reason)) => {
                    join_bounded(thread, STOP_TIMEOUT);
                    Err(reason)
                }
                Err(_) => {
                    // Never wait on a stuck GUI thread; it tears itself down
                    // as soon as it observes the quit request.
                    shared.request_quit();
                    Err("ghost pointer overlay did not start in time".into())
                }
            }
        }

        /// Shows (or moves) the ghost pointer at a virtual-screen position in
        /// physical pixels. The position is clamped to the virtual screen, the
        /// label is sanitized to [`MAX_LABEL_CHARS`] printable characters, the
        /// 3-second auto-hide restarts, and updates are limited to one per
        /// [`MIN_PING_INTERVAL`] with the newest ping always winning.
        pub fn show_ping(&self, screen_x: i32, screen_y: i32, sender_label: &str) {
            let label = sanitize_label(sender_label);
            lock(&self.shared.mailbox).ping = Some(PingRequest {
                x: screen_x,
                y: screen_y,
                label,
            });
            self.shared.wake();
        }

        /// Hides the overlay right away and drops any pending ping. Use on
        /// secure desktops (UAC, lock screen), privacy pause and disconnect.
        pub fn hide_immediately(&self) {
            {
                let mut mailbox = lock(&self.shared.mailbox);
                mailbox.hide = true;
                mailbox.ping = None;
            }
            self.shared.wake();
        }
    }

    impl Drop for GhostPointerOverlay {
        fn drop(&mut self) {
            self.shared.request_quit();
            if let Some(thread) = self.thread.take() {
                join_bounded(thread, STOP_TIMEOUT);
            }
        }
    }

    /// Joins the GUI thread, detaching instead of hanging if it is stuck.
    fn join_bounded(thread: thread::JoinHandle<()>, limit: Duration) {
        let deadline = Instant::now() + limit;
        while !thread.is_finished() {
            if Instant::now() >= deadline {
                tracing::warn!("ghost pointer overlay thread did not stop in time; detaching");
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let _ = thread.join();
    }

    fn run(shared: Arc<Shared>, ready: mpsc::SyncSender<Result<(), String>>) {
        let engine = tailnet_desk_input::attach_thread_to_default_desktop()
            .map_err(|err| format!("ghost pointer overlay needs the Default desktop: {err}"))
            .and_then(|()| Engine::create(&shared));
        match engine {
            Ok(mut engine) => {
                if ready.send(Ok(())).is_ok() {
                    drop(ready);
                    engine.run();
                }
                // The window must be gone before the desktop binding is released.
                drop(engine);
            }
            Err(reason) => {
                let _ = ready.send(Err(reason));
            }
        }
        let _ = tailnet_desk_input::release_thread_desktop();
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            // Belt and braces on top of WS_EX_TRANSPARENT / WS_EX_NOACTIVATE.
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_CLOSE => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }

    /// 32-bit top-down DIB section selected into its own memory DC.
    struct Dib {
        dc: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
        bits: *mut u32,
        len: usize,
    }

    impl Dib {
        fn new(width: usize, height: usize) -> Option<Self> {
            let len = width.checked_mul(height).filter(|len| *len > 0)?;
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: i32::try_from(width).ok()?,
                    biHeight: -i32::try_from(height).ok()?,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: `info` describes a valid 32-bit bitmap. Every handle
            // created here is released on each failure path or by `Drop`.
            unsafe {
                let dc = CreateCompatibleDC(None);
                if dc.is_invalid() {
                    return None;
                }
                let mut bits = std::ptr::null_mut();
                match CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(bitmap) if !bits.is_null() => Some(Self {
                        dc,
                        bitmap,
                        previous: SelectObject(dc, bitmap),
                        bits: bits.cast(),
                        len,
                    }),
                    Ok(bitmap) => {
                        let _ = DeleteObject(bitmap);
                        let _ = DeleteDC(dc);
                        None
                    }
                    Err(_) => {
                        let _ = DeleteDC(dc);
                        None
                    }
                }
            }
        }

        fn pixels(&mut self) -> &mut [u32] {
            // SAFETY: The section owns `len` zero-initialized, page-aligned
            // 32-bit pixels for as long as `self.bitmap` lives.
            unsafe {
                let _ = GdiFlush();
                std::slice::from_raw_parts_mut(self.bits, self.len)
            }
        }
    }

    impl Drop for Dib {
        fn drop(&mut self) {
            // SAFETY: Handles are owned by this value and released exactly once.
            unsafe {
                SelectObject(self.dc, self.previous);
                let _ = DeleteObject(self.bitmap);
                let _ = DeleteDC(self.dc);
            }
        }
    }

    /// Renders the label with GDI (white on black, grayscale anti-aliasing)
    /// and returns only its coverage, so GDI never touches the alpha channel
    /// of the overlay bitmap.
    fn rasterize_label(label: &str, scale: f32) -> Option<TextMask> {
        if label.is_empty() {
            return None;
        }
        let text: Vec<u16> = label.encode_utf16().collect();
        let font_height = -((LABEL_FONT_PX * clamp_scale(scale)).round() as i32);
        // SAFETY: The font outlives both device contexts it is selected into
        // and is deselected before either context or the font is deleted.
        unsafe {
            let font = CreateFontW(
                font_height,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                u32::from(DEFAULT_CHARSET.0),
                0,
                0,
                u32::from(ANTIALIASED_QUALITY.0),
                0,
                w!("Segoe UI"),
            );
            if font.is_invalid() {
                return None;
            }
            let mask = (|| {
                let probe = Dib::new(1, 1)?;
                let previous = SelectObject(probe.dc, font);
                let mut size = SIZE::default();
                let measured = GetTextExtentPoint32W(probe.dc, &text, &mut size).as_bool();
                SelectObject(probe.dc, previous);
                if !measured || size.cx <= 0 || size.cy <= 0 {
                    return None;
                }
                let width = (size.cx as usize).min(MAX_TEXT_WIDTH);
                let height = (size.cy as usize).min(MAX_TEXT_HEIGHT);
                let mut dib = Dib::new(width, height)?;
                let previous = SelectObject(dib.dc, font);
                SetBkMode(dib.dc, TRANSPARENT);
                SetTextColor(dib.dc, COLORREF(0x00FF_FFFF));
                let drawn = TextOutW(dib.dc, 0, 0, &text).as_bool();
                SelectObject(dib.dc, previous);
                if !drawn {
                    return None;
                }
                let coverage = dib
                    .pixels()
                    .iter()
                    .map(|pixel| {
                        let [b, g, r, _] = pixel.to_le_bytes();
                        b.max(g).max(r)
                    })
                    .collect();
                Some(TextMask {
                    width,
                    height,
                    coverage,
                })
            })();
            let _ = DeleteObject(font);
            mask
        }
    }

    /// DPI scale, columns and exclusive bottom edge of the monitor nearest to a point.
    fn monitor_metrics(x: i32, y: i32) -> (f32, Range<i32>, i32) {
        // SAFETY: Read-only queries with correctly sized out-parameters.
        unsafe {
            let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
            let (mut dpi_x, mut dpi_y) = (96, 96);
            let scale = match GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) {
                Ok(()) => dpi_y as f32 / 96.0,
                Err(_) => 1.0,
            };
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (columns, bottom) = if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let area = info.rcMonitor;
                (area.left..area.right, area.bottom)
            } else {
                (i32::MIN..i32::MAX, i32::MAX)
            };
            (clamp_scale(scale), columns, bottom)
        }
    }

    /// Virtual-screen bounds, or `None` while nothing may be drawn: the
    /// console shows a secure desktop (UAC, lock screen) or has no display.
    fn drawable_bounds() -> Option<ScreenBounds> {
        if crate::query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            return None;
        }
        // SAFETY: No arguments beyond the metric index.
        let bounds = unsafe {
            ScreenBounds {
                left: GetSystemMetrics(SM_XVIRTUALSCREEN),
                top: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
            }
        };
        (!bounds.is_empty()).then_some(bounds)
    }

    struct TextCache {
        label: String,
        scale: f32,
        mask: Option<TextMask>,
    }

    struct Surface {
        dib: Dib,
        layout: OverlayLayout,
    }

    /// GUI-thread state. The window and every GDI object stay on this thread.
    struct Engine {
        shared: Arc<Shared>,
        hwnd: HWND,
        state: PointerState,
        text: Option<TextCache>,
        surface: Option<Surface>,
        shown: bool,
    }

    impl Engine {
        fn create(shared: &Arc<Shared>) -> Result<Self, String> {
            // SAFETY: The class name and window procedure are 'static. The
            // window is created hidden and is owned by the calling thread.
            let hwnd = unsafe {
                // Ping coordinates are physical pixels from the capture pipeline.
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let instance: HINSTANCE = GetModuleHandleW(None)
                    .map_err(|err| format!("ghost pointer module handle: {err}"))?
                    .into();
                let class = WNDCLASSW {
                    hInstance: instance,
                    lpfnWndProc: Some(window_proc),
                    lpszClassName: CLASS_NAME,
                    ..Default::default()
                };
                if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                    return Err("ghost pointer window class registration failed".into());
                }
                CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TRANSPARENT
                        | WS_EX_TOPMOST
                        | WS_EX_NOACTIVATE
                        | WS_EX_TOOLWINDOW,
                    CLASS_NAME,
                    PCWSTR::null(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    instance,
                    None,
                )
                .map_err(|err| format!("ghost pointer window: {err}"))?
            };
            *lock(&shared.window) = Some(hwnd.0 as isize);
            Ok(Self {
                shared: Arc::clone(shared),
                hwnd,
                state: PointerState::default(),
                text: None,
                surface: None,
                shown: false,
            })
        }

        fn run(&mut self) {
            // A quit requested before the window was published has no message.
            if self.shared.quit.load(Ordering::Acquire) {
                return;
            }
            let mut message = MSG::default();
            // SAFETY: This thread owns the queue and the only window dispatched to.
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                match message.message {
                    WM_WAKE if message.hwnd == self.hwnd => self.drain_mailbox(),
                    WM_TIMER if message.hwnd == self.hwnd && message.wParam.0 == TIMER_ID => {
                        self.refresh(Instant::now(), false);
                    }
                    _ => unsafe {
                        DispatchMessageW(&message);
                    },
                }
            }
        }

        fn drain_mailbox(&mut self) {
            // Clear the flag before taking the mail so a concurrent sender
            // either sees its request taken here or posts a fresh wake.
            self.shared.wake_posted.store(false, Ordering::Release);
            let Mailbox { hide, ping } = std::mem::take(&mut *lock(&self.shared.mailbox));
            let now = Instant::now();
            if hide {
                self.state.hide();
            }
            let mut raise = false;
            if let Some(request) = ping {
                match drawable_bounds() {
                    Some(bounds) => {
                        self.state
                            .submit(now, request.x, request.y, &request.label, bounds);
                        raise = true;
                    }
                    None => self.state.hide(),
                }
            }
            self.refresh(now, raise);
        }

        /// Brings the window in line with the state machine and re-arms the timer.
        fn refresh(&mut self, now: Instant, raise: bool) {
            self.state.advance(now);
            let frame = self
                .state
                .visible(now)
                .map(|(ping, alpha)| (ping.clone(), alpha));
            let presented = frame.is_some_and(|(ping, alpha)| self.present(&ping, alpha, raise));
            if !presented {
                // Nothing to show, or GDI failed: never leave a stale frame up.
                if self.state.visible(now).is_some() {
                    self.state.hide();
                }
                self.conceal();
            }
            let hwnd = self.hwnd;
            // SAFETY: The timer belongs to this thread's own window.
            self.arm(now, |millis| unsafe {
                SetTimer(hwnd, TIMER_ID, millis, None) != 0
            });
        }

        fn arm(&mut self, now: Instant, set_timer: impl FnOnce(u32) -> bool) {
            let Some(delay) = self.state.next_wake(now) else {
                // SAFETY: The timer belongs to this thread's own window.
                let _ = unsafe { KillTimer(self.hwnd, TIMER_ID) };
                return;
            };
            if !set_timer(delay.as_millis().clamp(1, u128::from(u32::MAX)) as u32) {
                // Nothing else would ever take the pointer off the screen.
                tracing::warn!("no timer for the ghost pointer; hiding it now");
                self.state.hide();
                self.conceal();
            }
        }

        fn present(&mut self, ping: &Ping, alpha: u8, raise: bool) -> bool {
            let (scale, columns, bottom) = monitor_metrics(ping.x, ping.y);
            if !self
                .text
                .as_ref()
                .is_some_and(|text| text.label == ping.label && text.scale == scale)
            {
                self.text = Some(TextCache {
                    label: ping.label.clone(),
                    scale,
                    mask: rasterize_label(&ping.label, scale),
                });
                self.surface = None;
            }
            let mask = self.text.as_ref().and_then(|text| text.mask.as_ref());
            let layout = OverlayLayout::for_ping(
                scale,
                mask.map(|mask| (mask.width, mask.height)),
                (ping.x, ping.y),
                columns,
                bottom,
            );
            if !self
                .surface
                .as_ref()
                .is_some_and(|surface| surface.layout == layout)
            {
                let canvas = render_overlay(&layout, mask);
                self.surface = Dib::new(canvas.width, canvas.height).map(|mut dib| {
                    dib.pixels().copy_from_slice(&canvas.pixels);
                    Surface { dib, layout }
                });
            }
            let Some(surface) = self.surface.as_ref() else {
                return false;
            };
            let origin = POINT {
                x: ping.x.saturating_sub(layout.hot_x as i32),
                y: ping.y.saturating_sub(layout.hot_y as i32),
            };
            let size = SIZE {
                cx: layout.width as i32,
                cy: layout.height as i32,
            };
            let source = POINT::default();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            // SAFETY: All pointers reference locals that outlive the call and
            // the source DC holds a premultiplied 32-bit bitmap of `size`.
            unsafe {
                if UpdateLayeredWindow(
                    self.hwnd,
                    None,
                    Some(&origin),
                    Some(&size),
                    surface.dib.dc,
                    Some(&source),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .is_err()
                {
                    return false;
                }
                if !self.shown {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    self.shown = true;
                }
                if raise {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
            }
            true
        }

        fn conceal(&mut self) {
            if self.shown {
                // SAFETY: This thread owns the window.
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.shown = false;
            }
        }
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            // Unpublish first so no cross-thread post can target a dying HWND.
            *lock(&self.shared.window) = None;
            self.surface = None;
            // SAFETY: The window and its timer belong to this thread.
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_ID);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::{
            Foundation::RECT,
            UI::WindowsAndMessaging::{
                GetForegroundWindow, GetWindowLongW, GetWindowRect, IsWindowVisible,
                WindowFromPoint, GWL_EXSTYLE,
            },
        };

        fn overlay_window(overlay: &GhostPointerOverlay) -> HWND {
            HWND(lock(&overlay.shared.window).expect("live overlay window") as *mut _)
        }

        fn visible(hwnd: HWND) -> bool {
            // SAFETY: Read-only query on a window handle.
            unsafe { IsWindowVisible(hwnd).as_bool() }
        }

        fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
            let deadline = Instant::now() + limit;
            while !done() {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(5));
            }
            true
        }

        #[test]
        fn start_is_headless_safe_and_drop_joins_without_hanging() {
            // Wave 2 shares the handle across session tasks.
            fn assert_send_sync<T: Send + Sync>() {}
            assert_send_sync::<GhostPointerOverlay>();

            let started = Instant::now();
            match GhostPointerOverlay::start() {
                Ok(overlay) => {
                    // Created hidden: nothing is drawn by starting or hiding.
                    let hwnd = overlay_window(&overlay);
                    assert!(!visible(hwnd));
                    overlay.hide_immediately();
                    overlay.hide_immediately();
                    let shared = Arc::clone(&overlay.shared);
                    drop(overlay);
                    assert!(lock(&shared.window).is_none());
                    // A late post after shutdown is a harmless no-op.
                    assert!(!shared.post(WM_WAKE));
                }
                // No interactive Default desktop (CI, SSH, Session 0).
                Err(reason) => assert!(!reason.is_empty()),
            }
            assert!(started.elapsed() < START_TIMEOUT + STOP_TIMEOUT);
        }

        #[test]
        fn a_pointer_that_no_timer_can_remove_is_hidden_at_once() {
            // No window at all: only the state is under test, nothing is drawn.
            let mut engine = Engine {
                shared: Arc::default(),
                hwnd: HWND::default(),
                state: PointerState::default(),
                text: None,
                surface: None,
                shown: false,
            };
            let screen = ScreenBounds {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            };
            let now = Instant::now();
            engine.state.submit(now, 10, 10, "a", screen);
            engine.state.submit(now, 20, 20, "b", screen);
            let mut asked = 0;
            engine.arm(now, |millis| {
                asked = millis;
                true
            });
            assert_eq!(asked, MIN_PING_INTERVAL.as_millis() as u32);
            assert!(engine.state.visible(now).is_some());
            engine.arm(now, |_| false);
            assert_eq!(engine.state.visible(now), None);
            assert_eq!(
                engine.state.next_wake(now),
                None,
                "the later one is gone too"
            );
        }

        #[test]
        fn label_rasterization_never_needs_a_desktop_window() {
            // GDI memory DCs work without an interactive desktop; when they
            // do not, the overlay simply shows the ring without a label.
            assert!(rasterize_label("", 1.0).is_none());
            if let Some(mask) = rasterize_label("QA-Viewer", 1.0) {
                assert_eq!(mask.coverage.len(), mask.width * mask.height);
                assert!(mask.width > 8 && mask.height > 8);
                assert!(mask.coverage.iter().any(|c| *c > 200), "glyphs drawn");
                assert!(mask.coverage.contains(&0), "background kept");
                let doubled = rasterize_label("QA-Viewer", 2.0).unwrap();
                assert!(doubled.height > mask.height && doubled.width > mask.width);
            }
            let widest = "W".repeat(MAX_LABEL_CHARS);
            if let Some(mask) = rasterize_label(&widest, 4.0) {
                assert!(mask.width <= MAX_TEXT_WIDTH && mask.height <= MAX_TEXT_HEIGHT);
            }
        }

        #[test]
        #[ignore = "draws on the interactive desktop; run manually with --ignored"]
        fn interactive_ping_is_topmost_click_through_and_auto_hides() {
            const EXPECTED: u32 = WS_EX_LAYERED.0
                | WS_EX_TRANSPARENT.0
                | WS_EX_TOPMOST.0
                | WS_EX_NOACTIVATE.0
                | WS_EX_TOOLWINDOW.0;
            let overlay = GhostPointerOverlay::start().expect("interactive Default desktop");
            let hwnd = overlay_window(&overlay);
            // SAFETY: Read-only window queries.
            let foreground = unsafe { GetForegroundWindow() };

            overlay.show_ping(400, 300, "QA-Viewer");
            assert!(wait_until(Duration::from_secs(1), || visible(hwnd)));
            // SAFETY: Read-only window queries with a valid out-parameter.
            unsafe {
                let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                assert_eq!(style & EXPECTED, EXPECTED, "{style:#x}");
                let mut rect = RECT::default();
                GetWindowRect(hwnd, &mut rect).unwrap();
                assert!(rect.left < 400 && 400 < rect.right, "{rect:?}");
                assert!(rect.top < 300 && 300 < rect.bottom, "{rect:?}");
                // Click-through: hit testing sees whatever lies underneath.
                assert_ne!(WindowFromPoint(POINT { x: 400, y: 300 }), hwnd);
                assert_eq!(GetForegroundWindow(), foreground, "focus was taken");
            }

            overlay.hide_immediately();
            assert!(wait_until(Duration::from_secs(1), || !visible(hwnd)));

            // Far outside the virtual screen: clamped onto it, never lost.
            overlay.show_ping(i32::MAX, i32::MAX, "edge");
            assert!(wait_until(Duration::from_secs(1), || visible(hwnd)));
            thread::sleep(MIN_PING_INTERVAL * 2);

            // Full lifecycle: visible through the hold, gone after the fade.
            overlay.show_ping(400, 300, "QA-Viewer");
            thread::sleep(PING_LIFETIME - FADE_OUT - Duration::from_millis(300));
            assert!(visible(hwnd), "hidden before the 3-second lifetime");
            assert!(wait_until(FADE_OUT + Duration::from_secs(1), || !visible(
                hwnd
            )));
            // SAFETY: Read-only window query.
            assert_eq!(unsafe { GetForegroundWindow() }, foreground);
            drop(overlay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: ScreenBounds = ScreenBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn label_is_reduced_to_24_printable_characters() {
        assert_eq!(sanitize_label("Alice-PC"), "Alice-PC");
        assert_eq!(
            sanitize_label("  desk \t\r\n  of\u{00A0}\u{3000}Bob  "),
            "desk of Bob"
        );
        assert_eq!(sanitize_label("서재 데스크톱 🖥"), "서재 데스크톱 🖥");
        assert_eq!(sanitize_label(""), "");
        assert_eq!(sanitize_label(" \t\n\u{200B}\u{FEFF}"), "");

        // Control, escape, zero-width, bidi-override and private-use characters vanish.
        assert_eq!(
            sanitize_label("a\0b\x1b[31mc\u{7f}d\u{200B}e\u{202E}f\u{2066}g\u{E000}h\u{FE0F}i"),
            "ab[31mcdefghi"
        );
        assert_eq!(sanitize_label("evil\u{202E}txt.exe"), "eviltxt.exe");
        assert_eq!(sanitize_label("a\u{3164}\u{115F}b"), "ab");

        // Truncated by characters (not bytes), never ending in a dangling space.
        assert_eq!(sanitize_label(&"x".repeat(100)), "x".repeat(24));
        assert_eq!(sanitize_label(&"가".repeat(100)), "가".repeat(24));
        assert_eq!(sanitize_label(&"🙂".repeat(100)).chars().count(), 24);
        let spaced = sanitize_label(&format!("{} tail", "x".repeat(23)));
        assert_eq!(spaced, "x".repeat(23));
        let exact = sanitize_label(&format!("{} t", "x".repeat(22)));
        assert_eq!(exact, format!("{} t", "x".repeat(22)));
        for raw in [
            "a b c d e f g h i j k l m n o p",
            "\u{0}\u{1}",
            "ＡＢＣ　ＤＥＦ",
        ] {
            let label = sanitize_label(raw);
            assert!(label.chars().count() <= MAX_LABEL_CHARS, "{label:?}");
            assert_eq!(label.trim(), label);
            assert!(!label.chars().any(char::is_control));
            assert!(!label.contains("  "));
            // Sanitizing is idempotent.
            assert_eq!(sanitize_label(&label), label);
        }

        // Hostile input is scanned only up to a fixed bound.
        let flood = format!("{}late", "\u{200B}".repeat(10_000));
        assert_eq!(sanitize_label(&flood), "");
    }

    #[test]
    fn coordinates_clamp_to_the_virtual_screen() {
        assert_eq!(SCREEN.clamp(100, 200), (100, 200));
        assert_eq!(SCREEN.clamp(0, 0), (0, 0));
        assert_eq!(SCREEN.clamp(1919, 1079), (1919, 1079));
        assert_eq!(SCREEN.clamp(1920, 1080), (1919, 1079));
        assert_eq!(SCREEN.clamp(-5, 5000), (0, 1079));
        assert_eq!(SCREEN.clamp(i32::MIN, i32::MAX), (0, 1079));

        // A secondary monitor left of / above the primary has a negative origin.
        let spanning = ScreenBounds {
            left: -2560,
            top: -360,
            width: 4480,
            height: 1440,
        };
        assert_eq!(spanning.clamp(-3000, -1000), (-2560, -360));
        assert_eq!(spanning.clamp(-100, 500), (-100, 500));
        assert_eq!(spanning.clamp(9000, 9000), (1919, 1079));

        // Degenerate or extreme bounds never panic or overflow.
        let empty = ScreenBounds {
            left: 10,
            top: 20,
            width: 0,
            height: -3,
        };
        assert!(empty.is_empty());
        assert!(!SCREEN.is_empty());
        assert_eq!(empty.clamp(500, -500), (10, 20));
        let huge = ScreenBounds {
            left: i32::MAX - 1,
            top: i32::MIN,
            width: i32::MAX,
            height: i32::MAX,
        };
        assert_eq!(huge.clamp(0, 0), (i32::MAX - 1, -2));
        assert_eq!(huge.clamp(i32::MAX, i32::MIN), (i32::MAX, i32::MIN));
    }

    #[test]
    fn alpha_holds_then_fades_smoothly_over_the_final_600ms() {
        assert_eq!(PING_LIFETIME, ms(3_000));
        assert_eq!(FADE_OUT, ms(600));
        for held in [0, 1, 1_000, 2_399, 2_400] {
            assert_eq!(fade_alpha(ms(held)), 255, "{held}ms");
        }
        assert_eq!(fade_alpha(ms(2_700)), 128); // smoothstep midpoint
        assert!(fade_alpha(ms(2_401)) >= 254);
        assert!(fade_alpha(ms(2_999)) <= 1);
        for gone in [3_000, 3_001, 60_000] {
            assert_eq!(fade_alpha(ms(gone)), 0, "{gone}ms");
        }
        assert_eq!(fade_alpha(Duration::MAX), 0);

        // Monotonic, and smooth: no visible jump between 60 fps frames.
        let mut previous = 255;
        for elapsed in (2_400..=3_000).step_by(16) {
            let alpha = fade_alpha(ms(elapsed));
            assert!(alpha <= previous, "{elapsed}ms: {alpha} > {previous}");
            assert!(
                previous - alpha <= 12,
                "{elapsed}ms: jump {previous} -> {alpha}"
            );
            previous = alpha;
        }
        // Ease-in-out: slower at both ends than in the middle.
        let step = |from: u64| fade_alpha(ms(from)) - fade_alpha(ms(from + 50));
        assert!(step(2_400) < step(2_675));
        assert!(step(2_950) < step(2_675));
    }

    #[test]
    fn ping_shows_for_three_seconds_then_hides() {
        let t0 = Instant::now();
        let mut state = PointerState::default();
        assert_eq!(state.visible(t0), None);
        assert_eq!(state.next_wake(t0), None);

        assert_eq!(
            state.submit(t0, 5_000, -10, " Alice\u{202E}-PC ", SCREEN),
            PingOutcome::Shown
        );
        let expected = Ping {
            x: 1919,
            y: 0,
            label: "Alice-PC".into(),
        };
        assert_eq!(state.visible(t0), Some((&expected, 255)));
        // Sleeps through the steady phase, then wakes once per frame to fade.
        assert_eq!(state.next_wake(t0), Some(ms(2_400)));
        assert_eq!(state.next_wake(t0 + ms(1_000)), Some(ms(1_400)));
        assert_eq!(state.next_wake(t0 + ms(2_400)), Some(FADE_FRAME));
        assert_eq!(state.next_wake(t0 + ms(2_995)), Some(ms(5)));

        state.advance(t0 + ms(2_700));
        assert_eq!(state.visible(t0 + ms(2_700)), Some((&expected, 128)));
        state.advance(t0 + ms(2_999));
        assert!(state.visible(t0 + ms(2_999)).is_some());

        // Even before `advance` runs, an expired ping is never reported visible.
        assert_eq!(state.visible(t0 + ms(3_000)), None);
        assert_eq!(state.next_wake(t0 + ms(3_000)), Some(Duration::ZERO));
        state.advance(t0 + ms(3_000));
        assert_eq!(state.visible(t0 + ms(3_000)), None);
        assert_eq!(state.next_wake(t0 + ms(3_000)), None);
    }

    #[test]
    fn a_new_ping_replaces_the_position_and_restarts_the_timer() {
        let t0 = Instant::now();
        let mut state = PointerState::default();
        state.submit(t0, 100, 100, "a", SCREEN);

        // Late in the fade a new ping snaps back to fully opaque elsewhere.
        let t1 = t0 + ms(2_800);
        assert!(state.visible(t1).unwrap().1 < 255);
        assert_eq!(state.submit(t1, 300, 400, "b", SCREEN), PingOutcome::Shown);
        let (ping, alpha) = state.visible(t1).unwrap();
        assert_eq!(
            (ping.x, ping.y, ping.label.as_str(), alpha),
            (300, 400, "b", 255)
        );

        // The lifetime counts from the newest ping, not the first.
        state.advance(t0 + ms(3_100));
        assert!(state.visible(t0 + ms(3_100)).is_some());
        state.advance(t1 + ms(2_999));
        assert!(state.visible(t1 + ms(2_999)).is_some());
        state.advance(t1 + ms(3_000));
        assert_eq!(state.visible(t1 + ms(3_000)), None);

        // A ping after expiry starts a fresh cycle.
        let t2 = t1 + ms(10_000);
        assert_eq!(state.submit(t2, 1, 2, "", SCREEN), PingOutcome::Shown);
        assert_eq!(state.visible(t2).unwrap().1, 255);
    }

    #[test]
    fn pings_are_rate_limited_to_45ms_and_the_newest_one_wins() {
        assert_eq!(MIN_PING_INTERVAL, ms(45));
        let t0 = Instant::now();
        let mut state = PointerState::default();
        assert!(!state.rate_limited(t0));
        assert_eq!(
            state.submit(t0, 10, 10, "first", SCREEN),
            PingOutcome::Shown
        );
        assert!(state.rate_limited(t0));
        assert!(state.rate_limited(t0 + ms(44)));
        assert!(!state.rate_limited(t0 + ms(45)));

        // A burst inside the window is coalesced, not drawn.
        for (offset, x) in [(5, 20), (15, 30), (44, 40)] {
            assert_eq!(
                state.submit(t0 + ms(offset), x, x, "burst", SCREEN),
                PingOutcome::Deferred
            );
            state.advance(t0 + ms(offset));
            assert_eq!(state.visible(t0 + ms(offset)).unwrap().0.x, 10);
        }
        // The engine is told exactly when to come back for the pending ping.
        assert_eq!(state.next_wake(t0 + ms(44)), Some(ms(1)));
        assert_eq!(state.next_wake(t0 + ms(20)), Some(ms(25)));

        // Once the interval elapsed only the newest burst position appears,
        // and its own 3-second lifetime starts at that moment.
        let t1 = t0 + ms(45);
        state.advance(t1);
        let (ping, alpha) = state.visible(t1).unwrap();
        assert_eq!((ping.x, ping.label.as_str(), alpha), (40, "burst", 255));
        assert_eq!(state.next_wake(t1), Some(ms(2_400)));
        assert!(state.visible(t1 + ms(2_999)).is_some());
        assert_eq!(state.visible(t1 + ms(3_000)), None);

        // The displayed ping re-arms the limiter.
        assert_eq!(
            state.submit(t1 + ms(10), 50, 50, "", SCREEN),
            PingOutcome::Deferred
        );
        assert_eq!(
            state.submit(t1 + ms(45), 60, 60, "", SCREEN),
            PingOutcome::Shown
        );
        // Showing directly discards the older pending ping.
        state.advance(t1 + ms(200));
        assert_eq!(state.visible(t1 + ms(200)).unwrap().0.x, 60);

        // A steady stream never updates faster than the interval.
        let mut state = PointerState::default();
        let mut shown_at = Vec::new();
        for tick in 0..500u64 {
            let now = t0 + ms(tick);
            state.submit(now, tick as i32, 0, "", SCREEN);
            state.advance(now);
            let x = state.visible(now).unwrap().0.x;
            if shown_at.last().map(|(_, last)| *last) != Some(x) {
                shown_at.push((tick, x));
            }
        }
        assert!(shown_at.len() >= 10);
        for pair in shown_at.windows(2) {
            assert!(pair[1].0 - pair[0].0 >= 45, "{pair:?}");
        }
    }

    #[test]
    fn hide_drops_the_visible_and_the_pending_ping() {
        let t0 = Instant::now();
        let mut state = PointerState::default();
        state.submit(t0, 10, 10, "a", SCREEN);
        assert_eq!(
            state.submit(t0 + ms(10), 20, 20, "b", SCREEN),
            PingOutcome::Deferred
        );
        state.hide();
        assert_eq!(state.visible(t0 + ms(10)), None);
        assert_eq!(state.next_wake(t0 + ms(10)), None);
        // The deferred ping must not resurface after a privacy hide.
        state.advance(t0 + ms(100));
        assert_eq!(state.visible(t0 + ms(100)), None);
        assert_eq!(state.next_wake(t0 + ms(100)), None);

        // Hiding twice or while idle is fine, and the next ping works.
        state.hide();
        assert_eq!(
            state.submit(t0 + ms(200), 30, 30, "c", SCREEN),
            PingOutcome::Shown
        );
        assert_eq!(state.visible(t0 + ms(200)).unwrap().0.x, 30);

        // A clock that appears to run backwards never panics or underflows.
        let mut state = PointerState::default();
        state.submit(t0 + ms(500), 1, 1, "", SCREEN);
        assert!(state.rate_limited(t0));
        assert_eq!(state.visible(t0).unwrap().1, 255);
        state.advance(t0);
        assert_eq!(state.next_wake(t0), Some(ms(2_400)));
    }

    fn argb(pixel: u32) -> (u8, u8, u8, u8) {
        let [b, g, r, a] = pixel.to_le_bytes();
        (a, r, g, b)
    }

    fn assert_premultiplied(canvas: &Canvas) {
        assert_eq!(canvas.pixels.len(), canvas.width * canvas.height);
        for (index, pixel) in canvas.pixels.iter().enumerate() {
            let (a, r, g, b) = argb(*pixel);
            assert!(r <= a && g <= a && b <= a, "pixel {index}: {pixel:#010x}");
        }
    }

    #[test]
    fn ring_is_an_antialiased_premultiplied_blue_white_target() {
        let layout = OverlayLayout::new(1.0, None, false);
        assert_eq!((layout.width, layout.height), (45, 45));
        assert_eq!((layout.hot_x, layout.hot_y), (22, 22));
        let canvas = render_overlay(&layout, None);
        assert_premultiplied(&canvas);
        let at = |dx: i32, dy: i32| {
            argb(canvas.pixels[(22 + dy) as usize * canvas.width + (22 + dx) as usize])
        };

        // Crisp opaque blue center dot with a white outline.
        assert_eq!(at(0, 0), (255, BLUE.0, BLUE.1, BLUE.2));
        assert_eq!(at(2, 0), (255, BLUE.0, BLUE.1, BLUE.2));
        assert_eq!(at(4, 0), (255, 255, 255, 255));
        // Faint see-through fill between dot and ring.
        let (a, r, g, b) = at(9, 0);
        assert!((30..=50).contains(&a), "{a}");
        assert!(b > r && b >= g);
        // Opaque blue focus ring flanked by near-opaque white strokes.
        for (dx, dy) in [(16, 0), (-16, 0), (0, 16), (0, -16)] {
            assert_eq!(at(dx, dy), (255, BLUE.0, BLUE.1, BLUE.2), "({dx},{dy})");
        }
        for (dx, dy) in [(19, 0), (0, -19), (13, 0)] {
            let (a, r, g, b) = at(dx, dy);
            assert!(a >= 235 && r >= 235 && g >= 235 && b >= 235, "({dx},{dy})");
        }
        // Fully transparent outside the ring and in the corners.
        assert_eq!(at(22, 0), (0, 0, 0, 0));
        assert_eq!(at(-22, -22), (0, 0, 0, 0));
        assert_eq!(at(22, 22), (0, 0, 0, 0));

        // Anti-aliased: partially covered edge pixels exist on the outer rim.
        let partial = canvas
            .pixels
            .iter()
            .filter(|pixel| (1..=254).contains(&argb(**pixel).0))
            .count();
        assert!(partial > 100, "{partial}");
        // Symmetric about the hot spot in both axes.
        for y in 0..canvas.height {
            for x in 0..canvas.width {
                let pixel = canvas.pixels[y * canvas.width + x];
                assert_eq!(pixel, canvas.pixels[y * canvas.width + (44 - x)]);
                assert_eq!(pixel, canvas.pixels[(44 - y) * canvas.width + x]);
            }
        }
    }

    #[test]
    fn layout_scales_with_dpi_and_places_the_label_chip() {
        // The ring scales with the monitor DPI; nonsense scales are clamped.
        let doubled = OverlayLayout::new(2.0, None, false);
        assert_eq!((doubled.width, doubled.height), (89, 89));
        assert_eq!((doubled.hot_x, doubled.hot_y), (44, 44));
        assert_eq!(
            OverlayLayout::new(0.1, None, false),
            OverlayLayout::new(1.0, None, false)
        );
        assert_eq!(
            OverlayLayout::new(99.0, None, false),
            OverlayLayout::new(4.0, None, false)
        );
        assert_eq!(OverlayLayout::new(f32::NAN, None, false).width, 45);
        assert_eq!(
            OverlayLayout::new(1.0, Some((0, 14)), false),
            OverlayLayout::new(1.0, None, false)
        );
        let canvas = render_overlay(&doubled, None);
        assert_premultiplied(&canvas);
        assert_eq!(argb(canvas.pixels[44 * 89 + 44 + 32]).0, 255); // blue ring at 2x radius

        // Label below the ring: wider than the ring, centered on the hot spot.
        let text = (100, 16);
        let below = OverlayLayout::new(1.0, Some(text), false);
        assert_eq!((below.width, below.height), (117, 45 + 4 + 22));
        assert_eq!((below.hot_x, below.hot_y), (58, 22));
        let chip = below.chip.unwrap();
        assert_eq!((chip.x, chip.y, chip.width, chip.height), (0, 49, 116, 22));
        // A short label keeps the ring-sized bitmap and centers the chip.
        let narrow = OverlayLayout::new(1.0, Some((10, 16)), false);
        assert_eq!((narrow.width, narrow.hot_x), (45, 22));
        assert_eq!(narrow.chip.unwrap().x, 22 - 13);

        // Label above: same size, hot spot moves down by chip + gap.
        let above = OverlayLayout::new(1.0, Some(text), true);
        assert_eq!((above.width, above.height), (below.width, below.height));
        assert_eq!((above.hot_x, above.hot_y), (58, 22 + 4 + 22));
        assert_eq!(above.chip.unwrap().y, 0);

        // The chip flips above only when it would cross the monitor's bottom edge.
        let reach = (below.height - below.hot_y) as i32; // 49
        let at_row = |text, y, bottom| {
            OverlayLayout::for_ping(1.0, text, (960, y), i32::MIN..i32::MAX, bottom)
        };
        assert_eq!(at_row(Some(text), 500, 1080), below);
        assert_eq!(at_row(Some(text), 1080 - reach, 1080), below);
        assert_eq!(at_row(Some(text), 1080 - reach + 1, 1080), above);
        assert_eq!(at_row(Some(text), 1079, 1080), above);
        assert_eq!(at_row(Some(text), i32::MAX, i32::MAX), above);
        // Without a label there is nothing to flip.
        assert_eq!(
            at_row(None, 1079, 1080),
            OverlayLayout::new(1.0, None, false)
        );
    }

    #[test]
    fn the_label_stays_on_the_monitor_at_its_left_and_right_edge() {
        let mask = TextMask {
            width: 100,
            height: 16,
            coverage: vec![255; 1600],
        };
        let text = Some((mask.width, mask.height));
        // The second monitor, with a neighbour on both sides. The label is 116 wide.
        for y in [500, 1079] {
            for (x, label) in [
                (1920, 1920),
                (1977, 1920),
                (1978, 1920),
                (1979, 1921),
                (2880, 2822),
                (3782, 3724),
                (3783, 3724),
                (3839, 3724),
            ] {
                let layout = OverlayLayout::for_ping(1.0, text, (x, y), 1920..3840, 1080);
                let chip = layout.chip.unwrap();
                let origin = x - layout.hot_x as i32;
                assert_eq!(origin + chip.x as i32, label, "pinged at {x}");
                assert_eq!(chip.y == 0, y == 1079);
                assert!(chip.x + chip.width <= layout.width);
                // The ring is still whole and exactly on the pinged point.
                let canvas = render_overlay(&layout, Some(&mask));
                let at = |dx: usize| canvas.pixels[layout.hot_y * canvas.width + dx];
                let blue = (255, BLUE.0, BLUE.1, BLUE.2);
                for dx in [layout.hot_x - 16, layout.hot_x, layout.hot_x + 16] {
                    assert_eq!(argb(at(dx)), blue, "pinged at {x}");
                }
            }
        }
        // A label that is wider than the monitor shows its beginning.
        let narrow = OverlayLayout::for_ping(1.0, text, (30, 0), 0..60, 1080);
        assert_eq!(narrow.hot_x - narrow.chip.unwrap().x, 30);
    }

    #[test]
    fn label_chip_is_a_dark_pill_with_white_text() {
        // Synthetic glyph mask: a solid 20x8 bar with a half-covered column.
        let mut mask = TextMask {
            width: 40,
            height: 12,
            coverage: vec![0; 40 * 12],
        };
        for row in 2..10 {
            for column in 10..30 {
                mask.coverage[row * 40 + column] = if column == 10 { 128 } else { 255 };
            }
        }
        for above in [false, true] {
            let layout = OverlayLayout::new(1.0, Some((mask.width, mask.height)), above);
            let canvas = render_overlay(&layout, Some(&mask));
            assert_premultiplied(&canvas);
            let chip = layout.chip.unwrap();
            let at = |x: usize, y: usize| argb(canvas.pixels[y * canvas.width + x]);
            let (text_x, text_y) = (chip.x + chip.pad_x, chip.y + chip.pad_y);

            // Solid glyph coverage is pure opaque white.
            assert_eq!(at(text_x + 20, text_y + 5), (255, 255, 255, 255));
            // Half coverage blends white over the chip.
            let (a, r, _, b) = at(text_x + 10, text_y + 5);
            assert!(a > 230 && (120..=160).contains(&r) && b > r, "{a} {r} {b}");
            // Uncovered text area shows the translucent navy chip.
            let (a, r, g, b) = at(text_x + 2, text_y + 5);
            assert!((215..=232).contains(&a), "{a}");
            assert!(r < g && g < b && b < 60, "{r} {g} {b}");
            // Pill ends are rounded: the chip's corner pixel stays transparent.
            assert_eq!(at(chip.x, chip.y), (0, 0, 0, 0));
            assert_eq!(at(chip.x + chip.width - 1, chip.y + chip.height - 1).0, 0);
            // The ring is still drawn at the hot spot.
            assert_eq!(
                at(layout.hot_x, layout.hot_y),
                (255, BLUE.0, BLUE.1, BLUE.2)
            );
            assert_eq!(at(layout.hot_x + 16, layout.hot_y).0, 255);
        }

        // A mask larger than the chip's text area is clipped, never out of bounds.
        let layout = OverlayLayout::new(1.0, Some((8, 4)), false);
        let oversized = TextMask {
            width: 300,
            height: 90,
            coverage: vec![255; 300 * 90],
        };
        assert_premultiplied(&render_overlay(&layout, Some(&oversized)));
        // A layout without chip ignores any mask.
        let bare = OverlayLayout::new(1.0, None, false);
        assert_eq!(
            render_overlay(&bare, Some(&oversized)),
            render_overlay(&bare, None)
        );
    }
}
