use alloc::{boxed::Box, vec, vec::Vec};
use core::mem;
use miniz_oxide::inflate::{
    TINFLStatus,
    core::{
        DecompressorOxide, decompress,
        inflate_flags::{TINFL_FLAG_PARSE_ZLIB_HEADER, TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF},
    },
};
use slint::platform::software_renderer::Rgb565Pixel;

use crate::{
    camera::{self, Frame},
    waveshare_5dsi_touch_a::{HEIGHT as PANEL_HEIGHT, WIDTH as PANEL_WIDTH},
};

#[cfg(feature = "camera-mjpeg")]
use slint::ComponentHandle as _;

use super::PlayerScreen;

const VIEW_WIDTH: usize = camera::WIDTH * 2;
const VIEW_HEIGHT: usize = camera::HEIGHT * 2;
// Center the view inside the Camera panel's video area, then rotate it into scanout coordinates.
const VIEW_X: usize = (PANEL_HEIGHT - 128 - VIEW_WIDTH) / 2;
const VIEW_Y: usize = (130 + PANEL_WIDTH - 32 - VIEW_HEIGHT) / 2;
const SCANOUT_X: usize = PANEL_WIDTH - VIEW_Y - VIEW_HEIGHT;
const SCANOUT_Y: usize = VIEW_X;

#[derive(Default)]
pub(super) struct CameraUi {
    video: Option<Video>,
    #[cfg(feature = "camera-h264")]
    h264: Option<crate::camera_h264::Decoder>,
    #[cfg(feature = "camera-mjpeg")]
    mjpeg: Option<Mjpeg>,
    generation: u32,
    active: bool,
    fullscreen: bool,
    has_frame: bool,
    dirty: bool,
    /// The pull-down overlay is on top, so the video must not be drawn.
    covered: bool,
}

impl CameraUi {
    pub(super) fn update(&mut self, screen: &PlayerScreen) {
        let covered = screen.get_overlay_showing();
        if self.covered && !covered {
            // Put the picture back without waiting for the next frame.
            self.dirty = self.has_frame;
        }
        self.covered = covered;
        let active = screen.get_camera_active();
        if !active && screen.get_camera_fullscreen() {
            screen.set_camera_fullscreen(false);
        }
        // Only MJPEG has a full-screen stream; the other paths keep their window.
        let fullscreen = cfg!(feature = "camera-mjpeg") && active && screen.get_camera_fullscreen();
        if active != self.active || fullscreen != self.fullscreen {
            self.active = active;
            self.fullscreen = fullscreen;
            self.has_frame = false;
            self.dirty = false;
            #[cfg(feature = "camera-mjpeg")]
            if let Some(mjpeg) = &mut self.mjpeg {
                // Drop the old picture: its size belongs to the previous view.
                mjpeg.jpeg = None;
                mjpeg.shown = false;
            }
            if active && camera::configured() {
                log::info!(
                    "Camera: opening {} view",
                    if fullscreen { "full-screen" } else { "windowed" }
                );
                self.generation = self.generation.wrapping_add(1);
                camera::set_view(Some(self.generation), fullscreen);
                screen.set_camera_status("Opening camera…".into());
            } else {
                camera::set_view(None, false);
                // Leaving the tab forgets the zoom; switching to full screen keeps it.
                #[cfg(feature = "camera-mjpeg")]
                camera::set_zoom(camera::Zoom::NONE);
                self.video = None;
                #[cfg(feature = "camera-h264")]
                {
                    self.h264 = None;
                }
                #[cfg(feature = "camera-mjpeg")]
                if let Some(mjpeg) = &mut self.mjpeg {
                    mjpeg.shown = false;
                }
                screen.set_camera_status("Camera relay is not configured".into());
            }
        }
        let Some((generation, frame)) = camera::take_frame() else {
            return;
        };
        if !active || generation != self.generation {
            return;
        }

        let status = match frame {
            Frame::Image(bytes) => {
                #[cfg(feature = "camera-h264")]
                {
                    self.h264 = None;
                }
                #[cfg(feature = "camera-mjpeg")]
                if let Some(mjpeg) = &mut self.mjpeg {
                    mjpeg.shown = false;
                }
                let video = self.video.get_or_insert_with(Video::new);
                if video.decode(&bytes) {
                    self.show_frame(screen, "Camera preview is streaming");
                    return;
                }
                if screen.get_camera_status() != "Camera frame could not be decoded" {
                    log::warn!("Camera relay returned an invalid frame");
                }
                "Camera frame could not be decoded"
            }
            #[cfg(feature = "camera-h264")]
            Frame::H264Start => {
                self.video = None;
                self.h264 = crate::camera_h264::Decoder::new();
                if self.h264.is_some() {
                    "Opening H.264 stream…"
                } else {
                    "H.264 decoder has no memory"
                }
            }
            #[cfg(feature = "camera-h264")]
            Frame::H264(mut bytes) => {
                let Some(decoder) = &mut self.h264 else {
                    return;
                };
                match decoder.decode(&mut bytes) {
                    Ok(true) => {
                        self.show_frame(screen, "Camera H.264 preview is streaming");
                        return;
                    }
                    Ok(false) => return,
                    Err(error) => {
                        if screen.get_camera_status() != error {
                            log::warn!("Camera H.264: {error}");
                        }
                        error
                    }
                }
            }
            #[cfg(feature = "camera-mjpeg")]
            Frame::Jpeg(bytes) => {
                // The decoder owns the JPEG/DMA2D engines and PSRAM buffers; keep it.
                let mjpeg = self.mjpeg.get_or_insert_with(Mjpeg::new);
                match mjpeg.error.take() {
                    None => {
                        // Decoded into the back buffer by draw(), after Slint renders.
                        mjpeg.jpeg = Some(bytes);
                        mjpeg.shown = true;
                        self.show_frame(screen, "Camera MJPEG preview is streaming");
                        return;
                    }
                    Some(error) => {
                        mjpeg.shown = false;
                        if screen.get_camera_status() != "Camera frame could not be decoded" {
                            log::warn!("Camera MJPEG: {error}");
                        }
                        "Camera frame could not be decoded"
                    }
                }
            }
            Frame::Waiting => "Waiting for camera…",
            Frame::Offline => "Wi-Fi is offline",
            Frame::Unreachable => "Camera relay is unreachable",
            Frame::Unauthorized => "Camera relay rejected its token",
        };
        self.has_frame = false;
        if screen.get_camera_status() != status {
            log::info!("Camera: {status}");
            screen.set_camera_status(status.into());
        }
    }

    fn show_frame(&mut self, screen: &PlayerScreen, message: &str) {
        self.has_frame = true;
        self.dirty = true;
        crate::gt911::wake();
        if !screen.get_camera_status().is_empty() {
            log::info!("{message}");
            screen.set_camera_status("".into());
        }
    }

    pub(super) fn streaming(&self) -> bool {
        self.active && self.has_frame
    }

    pub(super) fn take_redraw(&mut self) -> bool {
        !self.covered && mem::take(&mut self.dirty)
    }

    pub(super) fn draw(&mut self, framebuffer: &mut [Rgb565Pixel]) {
        if !self.has_frame || self.covered {
            return;
        }
        #[cfg(feature = "camera-h264")]
        if let Some(decoder) = &self.h264 {
            decoder.draw(framebuffer, SCANOUT_X, SCANOUT_Y);
            return;
        }
        #[cfg(feature = "camera-mjpeg")]
        if let Some(mjpeg) = &mut self.mjpeg
            && mjpeg.shown
        {
            mjpeg.draw(framebuffer, self.fullscreen);
            return;
        }
        // The RGB565 fallback only has a windowed picture.
        if self.fullscreen {
            return;
        }
        if let Some(video) = &self.video {
            video.draw(framebuffer);
        }
    }
}

// The MJPEG picture is 544 x 960 in scanout orientation (960 x 544 on screen),
// centred in the Camera panel's video area like the other paths.
/// Double-tap steps through these zoom percentages, then back to the whole picture.
#[cfg(feature = "camera-mjpeg")]
const ZOOM_LEVELS: [u16; 3] = [100, 200, 300];

/// A second tap this soon after the first, and this close to it, makes a double-tap.
#[cfg(feature = "camera-mjpeg")]
const DOUBLE_TAP_INTERVAL: embassy_time::Duration = embassy_time::Duration::from_millis(400);
/// Double-tap tolerance, and the movement that turns a touch into a drag,
/// as fractions of the video width.
#[cfg(feature = "camera-mjpeg")]
const DOUBLE_TAP_DISTANCE: f32 = 0.06;
#[cfg(feature = "camera-mjpeg")]
const DRAG_DISTANCE: f32 = 0.02;

#[cfg(feature = "camera-mjpeg")]
#[derive(Clone, Copy)]
struct Touch {
    /// The view when the finger went down.
    zoom: camera::Zoom,
    dragged: bool,
    /// The previous tap's time and position, if it can start a double-tap.
    last_tap: Option<(embassy_time::Instant, f32, f32)>,
}

/// Connect the video's double-tap and drag to the relay's zoom and pan.
#[cfg(feature = "camera-mjpeg")]
pub(super) fn bind_zoom(screen: &PlayerScreen) {
    let touch = alloc::rc::Rc::new(core::cell::Cell::new(Touch {
        zoom: camera::Zoom::NONE,
        dragged: false,
        last_tap: None,
    }));
    let weak = screen.as_weak();
    let tap = touch.clone();
    screen.on_camera_tap(move |x, y| {
        let mut state = tap.get();
        let now = embassy_time::Instant::now();
        let double = !state.dragged
            && state.last_tap.is_some_and(|(at, last_x, last_y)| {
                now - at <= DOUBLE_TAP_INTERVAL
                    && (x - last_x).abs() <= DOUBLE_TAP_DISTANCE
                    && (y - last_y).abs() <= DOUBLE_TAP_DISTANCE * 16.0 / 9.0
            });
        // A drag or a completed double-tap cannot start the next double-tap.
        state.last_tap = (!state.dragged && !double).then_some((now, x, y));
        tap.set(state);
        if !double {
            return;
        }
        let fullscreen = weak.upgrade().is_some_and(|screen| screen.get_camera_fullscreen());
        let zoom = camera::zoom();
        let (width, height) = visible(zoom.level, fullscreen);
        let level = ZOOM_LEVELS
            .iter()
            .position(|&level| level == zoom.level)
            .map_or(ZOOM_LEVELS[1], |index| ZOOM_LEVELS[(index + 1) % ZOOM_LEVELS.len()]);
        // Centre the next level on the picture point under the finger.
        camera::set_zoom(centred(
            level,
            fraction(zoom.x) + (x - 0.5) * width,
            fraction(zoom.y) + (y - 0.5) * height,
            fullscreen,
        ));
    });
    let pan_start = touch.clone();
    screen.on_camera_pan_start(move || {
        let mut state = pan_start.get();
        state.zoom = camera::zoom();
        state.dragged = false;
        pan_start.set(state);
    });
    let weak = screen.as_weak();
    screen.on_camera_pan(move |x, y| {
        let mut state = touch.get();
        if !state.dragged && x.abs().max(y.abs() * 9.0 / 16.0) < DRAG_DISTANCE {
            return;
        }
        state.dragged = true;
        touch.set(state);
        let zoom = state.zoom;
        if zoom.level <= 100 {
            return;
        }
        let fullscreen = weak.upgrade().is_some_and(|screen| screen.get_camera_fullscreen());
        let (width, height) = visible(zoom.level, fullscreen);
        // The picture follows the finger, so the view centre moves the other way.
        camera::set_zoom(centred(
            zoom.level,
            fraction(zoom.x) - x * width,
            fraction(zoom.y) - y * height,
            fullscreen,
        ));
    });
}

/// Part of the camera picture the view shows at a zoom level, as fractions of
/// its width and height. The windowed view crops 16:9 scaled to 968x544 to 960x544.
#[cfg(feature = "camera-mjpeg")]
fn visible(level: u16, fullscreen: bool) -> (f32, f32) {
    let width = if fullscreen { 1.0 } else { 960.0 / 968.0 };
    let scale = 100.0 / f32::from(level.max(100));
    (width * scale, scale)
}

#[cfg(feature = "camera-mjpeg")]
fn fraction(units: u16) -> f32 {
    f32::from(units) / 10_000.0
}

/// A zoom centred as close to (x, y) as keeps the view inside the picture.
#[cfg(feature = "camera-mjpeg")]
fn centred(level: u16, x: f32, y: f32, fullscreen: bool) -> camera::Zoom {
    let (width, height) = visible(level, fullscreen);
    let units = |centre: f32, size: f32| {
        (centre.clamp(size / 2.0, 1.0 - size / 2.0) * 10_000.0 + 0.5) as u16
    };
    camera::Zoom {
        level,
        x: units(x, width),
        y: units(y, height),
    }
}

#[cfg(feature = "camera-mjpeg")]
const MJPEG_SCANOUT_X: usize = PANEL_WIDTH
    - (130 + PANEL_WIDTH - 32 - crate::camera_mjpeg::WIDTH) / 2
    - crate::camera_mjpeg::WIDTH;
#[cfg(feature = "camera-mjpeg")]
const MJPEG_SCANOUT_Y: usize = (PANEL_HEIGHT - 128 - crate::camera_mjpeg::HEIGHT) / 2;

// FullscreenButton geometry from ui/demo.slint, in UI (landscape) pixels.
#[cfg(feature = "camera-mjpeg")]
const BUTTON: usize = 56;
#[cfg(feature = "camera-mjpeg")]
const GLYPH_INSET: usize = 16;
/// #0000008c: black at 140/255 opacity.
#[cfg(feature = "camera-mjpeg")]
const BUTTON_ALPHA: u32 = 0x8c;
/// Top-right corner of the 960 x 544 video, 16 px in.
#[cfg(feature = "camera-mjpeg")]
const WINDOW_BUTTON: (usize, usize) = (
    MJPEG_SCANOUT_Y + crate::camera_mjpeg::HEIGHT - 16 - BUTTON,
    PANEL_WIDTH - MJPEG_SCANOUT_X - crate::camera_mjpeg::WIDTH + 16,
);
#[cfg(feature = "camera-mjpeg")]
const FULLSCREEN_BUTTON: (usize, usize) = (PANEL_HEIGHT - 16 - BUTTON, 16);
/// Corner brackets (x, y, width, height) on the button's 24 px glyph grid.
#[cfg(feature = "camera-mjpeg")]
const EXPAND_BARS: [(usize, usize, usize, usize); 8] = [
    (0, 0, 8, 3), (0, 0, 3, 8), (16, 0, 8, 3), (21, 0, 3, 8),
    (0, 21, 8, 3), (0, 16, 3, 8), (16, 21, 8, 3), (21, 16, 3, 8),
];
#[cfg(feature = "camera-mjpeg")]
const COLLAPSE_BARS: [(usize, usize, usize, usize); 8] = [
    (0, 5, 8, 3), (5, 0, 3, 8), (16, 5, 8, 3), (16, 0, 3, 8),
    (0, 16, 8, 3), (5, 16, 3, 8), (16, 16, 8, 3), (16, 16, 3, 8),
];

/// 4 x 4 supersampled coverage of a circle filling a BUTTON-sized square.
#[cfg(feature = "camera-mjpeg")]
fn circle_coverage() -> Box<[u8]> {
    // Work in eighths of a pixel so sample centres are integers.
    let radius = (BUTTON * 4) as i32;
    // PSRAM: internal SRAM is reserved for small, hot allocations.
    let mut coverage =
        crate::board::allocate_buffer(BUTTON * BUTTON, esp_alloc::MemoryCapability::External)
            .expect("PSRAM for the camera button");
    for (index, value) in coverage.iter_mut().enumerate() {
        let (x, y) = ((index % BUTTON) as i32 * 8, (index / BUTTON) as i32 * 8);
        for sample in 0..16 {
            let dx = x + (sample % 4) * 2 + 1 - radius;
            let dy = y + (sample / 4) * 2 + 1 - radius;
            *value += u8::from(dx * dx + dy * dy <= radius * radius);
        }
    }
    coverage
}

/// Blend toward black with `alpha` out of 255.
#[cfg(feature = "camera-mjpeg")]
fn darken(pixel: Rgb565Pixel, alpha: u32) -> Rgb565Pixel {
    let keep = 255 - alpha;
    let value = u32::from(pixel.0);
    let r = ((value >> 11) & 0x1f) * keep / 255;
    let g = ((value >> 5) & 0x3f) * keep / 255;
    let b = (value & 0x1f) * keep / 255;
    Rgb565Pixel(((r << 11) | (g << 5) | b) as u16)
}

#[cfg(feature = "camera-mjpeg")]
struct Mjpeg {
    decoder: crate::jpeg_hw::Decoder,
    /// The newest JPEG; each drawn back buffer gets its own decode of it.
    jpeg: Option<alloc::boxed::Box<[u8]>>,
    shown: bool,
    error: Option<crate::jpeg_hw::Error>,
    /// Decode straight into the framebuffer; cleared if the hardware rejects it.
    direct: bool,
    direct_worked: bool,
    report_at: embassy_time::Instant,
    draws: u32,
    draw_us: u64,
    max_draw_us: u64,
    /// Anti-aliased circle coverage (0-16) of the button background.
    button_coverage: Box<[u8]>,
}

#[cfg(feature = "camera-mjpeg")]
impl Mjpeg {
    #[inline(never)]
    fn new() -> Self {
        Self {
            decoder: crate::jpeg_hw::Decoder::new(),
            jpeg: None,
            shown: false,
            error: None,
            direct: true,
            direct_worked: false,
            report_at: embassy_time::Instant::now() + embassy_time::Duration::from_secs(5),
            draws: 0,
            draw_us: 0,
            max_draw_us: 0,
            button_coverage: circle_coverage(),
        }
    }

    fn draw(&mut self, framebuffer: &mut [Rgb565Pixel], fullscreen: bool) {
        let Some(jpeg) = &self.jpeg else {
            return;
        };
        // Full-screen pictures fill the panel; windowed ones sit in the Camera panel.
        let (x, y) = if fullscreen {
            (0, 0)
        } else {
            (MJPEG_SCANOUT_X, MJPEG_SCANOUT_Y)
        };
        let started = embassy_time::Instant::now();
        // SAFETY: Rgb565Pixel is a transparent u16; the byte view covers the same memory.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                framebuffer.as_mut_ptr().cast::<u8>(),
                core::mem::size_of_val(framebuffer),
            )
        };
        let mut result = Err(crate::jpeg_hw::Error::Unsupported);
        if self.direct {
            result = self.decoder.decode_into(
                jpeg,
                bytes,
                PANEL_WIDTH,
                PANEL_HEIGHT,
                x,
                y,
            );
            match &result {
                Ok(()) if !self.direct_worked => {
                    self.direct_worked = true;
                    log::info!("Camera MJPEG: DMA2D copies frames into the framebuffer");
                }
                Err(crate::jpeg_hw::Error::Copy { .. } | crate::jpeg_hw::Error::Unsupported)
                    if !self.direct_worked =>
                {
                    log::warn!(
                        "Camera MJPEG: DMA2D framebuffer copy failed ({}), copying with the CPU",
                        result.as_ref().unwrap_err()
                    );
                    self.direct = false;
                }
                _ => (),
            }
        }
        if !self.direct {
            result = self.decoder.decode_little_endian(jpeg).map(|_| ());
            if result.is_ok() {
                self.copy(framebuffer, x, y);
            }
        }
        if let Err(error) = result {
            self.error = Some(error);
            return;
        }
        self.draw_button(framebuffer, fullscreen);
        let elapsed = started.elapsed().as_micros();
        self.draws += 1;
        self.draw_us += elapsed;
        self.max_draw_us = self.max_draw_us.max(elapsed);
        let now = embassy_time::Instant::now();
        if now >= self.report_at {
            log::info!(
                "Camera MJPEG: {} {} draws in 5 s, decode + {} copy mean {} us max {} us",
                self.draws,
                if fullscreen { "full-screen" } else { "windowed" },
                if !self.direct { "CPU" } else if fullscreen { "no" } else { "DMA" },
                self.draw_us / u64::from(self.draws),
                self.max_draw_us,
            );
            self.draws = 0;
            self.draw_us = 0;
            self.max_draw_us = 0;
            self.report_at = now + embassy_time::Duration::from_secs(5);
        }
    }

    fn copy(&self, framebuffer: &mut [Rgb565Pixel], x: usize, y: usize) {
        let (width, height) = self.decoder.size();
        if x + width > PANEL_WIDTH || y + height > PANEL_HEIGHT {
            return;
        }
        for (row, source) in self.decoder.pixels().chunks_exact(width).enumerate() {
            let destination = (y + row) * PANEL_WIDTH + x;
            for (output, input) in framebuffer[destination..][..width].iter_mut().zip(source) {
                *output = Rgb565Pixel(*input);
            }
        }
    }

    /// Redraw the Slint FullscreenButton over the video, which covers Slint's copy.
    fn draw_button(&self, framebuffer: &mut [Rgb565Pixel], fullscreen: bool) {
        let (left, top) = if fullscreen {
            FULLSCREEN_BUTTON
        } else {
            WINDOW_BUTTON
        };
        let bars = if fullscreen { &COLLAPSE_BARS } else { &EXPAND_BARS };
        for (y, coverage) in self.button_coverage.chunks_exact(BUTTON).enumerate() {
            for (x, &coverage) in coverage.iter().enumerate() {
                if coverage == 0 {
                    continue;
                }
                let glyph = bars.iter().any(|&(bx, by, bw, bh)| {
                    (GLYPH_INSET + bx..GLYPH_INSET + bx + bw).contains(&x)
                        && (GLYPH_INSET + by..GLYPH_INSET + by + bh).contains(&y)
                });
                // Slint renders rotated 90 degrees clockwise into the scanout buffer.
                let pixel = &mut framebuffer[(left + x) * PANEL_WIDTH + PANEL_WIDTH - 1 - (top + y)];
                *pixel = if glyph {
                    Rgb565Pixel(0xffff)
                } else {
                    darken(*pixel, BUTTON_ALPHA * u32::from(coverage) / 16)
                };
            }
        }
    }

}

struct Video {
    decoder: Box<DecompressorOxide>,
    pixels: Vec<u8>,
}

impl Video {
    #[inline(never)]
    fn new() -> Self {
        Self {
            decoder: Box::new(DecompressorOxide::new()),
            pixels: vec![0; camera::FRAME_BYTES],
        }
    }

    fn decode(&mut self, bytes: &[u8]) -> bool {
        self.decoder.init();
        let (status, consumed, produced) = decompress(
            &mut self.decoder,
            bytes,
            &mut self.pixels,
            0,
            TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        status == TINFLStatus::Done && consumed == bytes.len() && produced == self.pixels.len()
    }

    fn draw(&self, framebuffer: &mut [Rgb565Pixel]) {
        let mut line = [Rgb565Pixel(0); VIEW_HEIGHT];
        for (y, source) in self.pixels.chunks_exact(camera::HEIGHT * 2).enumerate() {
            for (input, output) in source.chunks_exact(2).zip(line.chunks_exact_mut(2)) {
                output.fill(Rgb565Pixel(u16::from_le_bytes([input[0], input[1]])));
            }
            let destination = (SCANOUT_Y + y * 2) * PANEL_WIDTH + SCANOUT_X;
            framebuffer[destination..][..VIEW_HEIGHT].copy_from_slice(&line);
            framebuffer[destination + PANEL_WIDTH..][..VIEW_HEIGHT].copy_from_slice(&line);
        }
    }
}
