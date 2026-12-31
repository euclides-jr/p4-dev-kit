//! Baseline H.264 playback experiment using the ESP32-P4 libtinyh264 decoder.

use alloc::{format, vec::Vec};
use core::{alloc::Layout, ffi::c_void, net::Ipv4Addr, ptr, slice};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Instant, with_timeout};
use embedded_io_async::{Read as _, Write as _};
use slint::platform::software_renderer::Rgb565Pixel;

use crate::{
    camera::{self, Frame},
    waveshare_5dsi_touch_a::WIDTH as PANEL_WIDTH,
};

const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const PADDED_HEIGHT: usize = 368;
const VIEW_HEIGHT: usize = HEIGHT * 3 / 2;
const MAX_ACCESS_UNIT: usize = 256 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn receive(
    stack: Stack<'_>,
    address: Ipv4Addr,
    port: u16,
    token: &str,
    view: u32,
) {
    let status = if stack.is_config_up() {
        receive_stream(stack, address, port, token, view).await
    } else {
        Frame::Offline
    };
    camera::publish(view, status).await;
}

async fn receive_stream(
    stack: Stack<'_>,
    address: Ipv4Addr,
    port: u16,
    token: &str,
    view: u32,
) -> Frame {
    let Some(mut buffers) =
        crate::board::allocate_buffer(17 * 1024, esp_alloc::MemoryCapability::External)
    else {
        return Frame::Unreachable;
    };
    let (rx, tx) = buffers.split_at_mut(16 * 1024);
    let mut socket = TcpSocket::new(stack, rx, tx);
    let request = format!(
        "GET /stream.h264 HTTP/1.0\r\nHost: {address}:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    let status = with_timeout(IO_TIMEOUT, async {
        socket.connect((address, port)).await.ok()?;
        socket.write_all(request.as_bytes()).await.ok()?;
        let mut header = [0; 512];
        for end in 1..=header.len() {
            socket.read_exact(&mut header[end - 1..end]).await.ok()?;
            if header[..end].ends_with(b"\r\n\r\n") {
                let status = core::str::from_utf8(&header[..end]).ok()?;
                return status.split_whitespace().nth(1)?.parse::<u16>().ok();
            }
        }
        None
    })
    .await;
    match status {
        Ok(Some(200)) => (),
        Ok(Some(401)) => return Frame::Unauthorized,
        Ok(Some(503)) => return Frame::Waiting,
        _ => return Frame::Unreachable,
    }
    camera::publish(view, Frame::H264Start).await;

    let mut waiting_for_idr = true;
    loop {
        let packet = with_timeout(IO_TIMEOUT, async {
            let mut size = [0; 4];
            socket.read_exact(&mut size).await.ok()?;
            let size = u32::from_be_bytes(size) as usize;
            if !(1..=MAX_ACCESS_UNIT).contains(&size) {
                return None;
            }
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(size).ok()?;
            bytes.resize(size, 0);
            socket.read_exact(&mut bytes).await.ok()?;
            Some(bytes)
        })
        .await;
        match packet {
            Ok(Some(bytes)) if waiting_for_idr => {
                if bytes
                    .windows(4)
                    .any(|nal| nal[..3] == [0, 0, 1] && nal[3] & 31 == 5)
                {
                    camera::publish(view, Frame::H264(bytes)).await;
                    waiting_for_idr = false;
                }
            }
            Ok(Some(bytes)) => {
                // A missing reference frame invalidates its dependent pictures.
                waiting_for_idr = !camera::try_publish(view, Frame::H264(bytes));
            }
            _ => return Frame::Unreachable,
        }
    }
}

#[repr(C)]
struct Config {
    dual_task_enabled: u32,
    dual_task_core: u32,
    dual_task_priority: u32,
}

unsafe extern "C" {
    fn h264bsdAlloc(config: *mut Config) -> *mut c_void;
    fn h264bsdSetBitstreamMutable(handle: *mut c_void, mutable: u32);
    fn h264bsdDecode(
        handle: *mut c_void,
        bytes: *mut u8,
        remaining: *mut u32,
        picture: *mut *mut u8,
        width: *mut u32,
        height: *mut u32,
    ) -> u32;
    fn h264bsdShutdown(handle: *mut c_void);
    fn h264bsdFree(handle: *mut c_void);
}

pub(crate) struct Decoder {
    handle: ptr::NonNull<c_void>,
    width: u32,
    height: u32,
    pixels: Vec<Rgb565Pixel>,
    report_at: Instant,
    decoded: u32,
    decode_us: u64,
    convert_us: u64,
}

impl Decoder {
    pub(crate) fn new() -> Option<Self> {
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(WIDTH * HEIGHT).ok()?;
        pixels.resize(WIDTH * HEIGHT, Rgb565Pixel(0));
        // SAFETY: libtinyh264 owns PIE and hardware-loop state on the display
        // core. It does not yield or schedule another task while decoding.
        unsafe {
            core::arch::asm!("csrsi 0x7f2, 1", "csrsi 0x7f1, 1", options(nostack));
        }
        let mut config = Config {
            dual_task_enabled: 0,
            dual_task_core: 1,
            dual_task_priority: 17,
        };
        // SAFETY: Config matches the upstream C layout. This decoder stays on the UI executor.
        let handle = ptr::NonNull::new(unsafe { h264bsdAlloc(&mut config) })?;
        // SAFETY: Every input passed to decode() is exclusively borrowed and writable.
        unsafe { h264bsdSetBitstreamMutable(handle.as_ptr(), 1) };
        Some(Self {
            handle,
            width: 0,
            height: 0,
            pixels,
            report_at: Instant::now() + IO_TIMEOUT,
            decoded: 0,
            decode_us: 0,
            convert_us: 0,
        })
    }

    pub(crate) fn decode(&mut self, packet: &mut [u8]) -> Result<bool, &'static str> {
        let mut bytes = packet;
        let mut decoded = false;
        let started = Instant::now();
        for _ in 0..32 {
            let mut remaining = bytes.len() as u32;
            let mut picture = ptr::null_mut();
            // SAFETY: The decoder owns the output and may initialize it until the next decode call.
            let status = unsafe {
                h264bsdDecode(
                    self.handle.as_ptr(),
                    bytes.as_mut_ptr(),
                    &mut remaining,
                    &mut picture,
                    &mut self.width,
                    &mut self.height,
                )
            };
            match status {
                0 | 2 => (),
                1 if !picture.is_null()
                    && self.width == WIDTH as u32
                    && self.height == PADDED_HEIGHT as u32 =>
                {
                    self.decode_us += started.elapsed().as_micros();
                    self.decoded += 1;
                    let convert_started = Instant::now();
                    // SAFETY: Successful decode returned a complete, validated-size I420 picture.
                    self.convert(unsafe {
                        slice::from_raw_parts(picture, WIDTH * PADDED_HEIGHT * 3 / 2)
                    });
                    self.convert_us += convert_started.elapsed().as_micros();
                    decoded = true;
                }
                1 if picture.is_null() => (),
                1 => return Err("unexpected decoded picture dimensions"),
                _ => return Err("Baseline H.264 decoder rejected an access unit"),
            }
            let used = bytes
                .len()
                .checked_sub(remaining as usize)
                .ok_or("invalid consumed length")?;
            if remaining == 0 {
                if self.decoded > 0 && Instant::now() >= self.report_at {
                    log::info!(
                        "Camera H.264: {} pictures, mean decode {} ms, mean color conversion {} ms",
                        self.decoded,
                        self.decode_us / u64::from(self.decoded) / 1000,
                        self.convert_us / u64::from(self.decoded) / 1000,
                    );
                    self.decoded = 0;
                    self.decode_us = 0;
                    self.convert_us = 0;
                    self.report_at = Instant::now() + IO_TIMEOUT;
                }
                return Ok(decoded);
            }
            if used == 0 && status != 1 {
                return Err("decoder did not consume input");
            }
            bytes = &mut bytes[used..];
        }
        Err("too many NAL units in an access unit")
    }

    fn convert(&mut self, picture: &[u8]) {
        let (luma, chroma) = picture.split_at(WIDTH * PADDED_HEIGHT);
        let (u, v) = chroma.split_at(chroma.len() / 2);
        const TILE: usize = 16;
        for top in (0..HEIGHT).step_by(TILE) {
            for left in (0..WIDTH).step_by(TILE) {
                for x in (left..left + TILE).step_by(2) {
                    let (column, next_column) =
                        self.pixels[x * HEIGHT..][..2 * HEIGHT].split_at_mut(HEIGHT);
                    for y in (top..(top + TILE).min(HEIGHT)).step_by(2) {
                        let source_y = y + (PADDED_HEIGHT - HEIGHT) / 2;
                        let chroma_index = (source_y / 2) * (WIDTH / 2) + x / 2;
                        let pu = i32::from(u[chroma_index]) - 128;
                        let pv = i32::from(v[chroma_index]) - 128;
                        let r = 409 * pv + 128;
                        let g = -100 * pu - 208 * pv + 128;
                        let b = 516 * pu + 128;
                        let source = source_y * WIDTH + x;
                        let rotated = HEIGHT - 1 - y;
                        column[rotated] = rgb565(luma[source], r, g, b);
                        next_column[rotated] = rgb565(luma[source + 1], r, g, b);
                        column[rotated - 1] = rgb565(luma[source + WIDTH], r, g, b);
                        next_column[rotated - 1] = rgb565(luma[source + WIDTH + 1], r, g, b);
                    }
                }
            }
        }
    }

    pub(crate) fn draw(&self, framebuffer: &mut [Rgb565Pixel], x: usize, y: usize) {
        let mut line = [Rgb565Pixel(0); VIEW_HEIGHT];
        for (row, source) in self.pixels.chunks_exact(HEIGHT).enumerate() {
            for (input, output) in source.chunks_exact(2).zip(line.chunks_exact_mut(3)) {
                output.copy_from_slice(&[input[0], input[0], input[1]]);
            }
            let destination = (y + (row * 3).div_ceil(2)) * PANEL_WIDTH + x;
            framebuffer[destination..][..VIEW_HEIGHT].copy_from_slice(&line);
            if row % 2 == 0 {
                framebuffer[destination + PANEL_WIDTH..][..VIEW_HEIGHT].copy_from_slice(&line);
            }
        }
    }
}

#[inline(always)]
fn rgb565(luma: u8, r: i32, g: i32, b: i32) -> Rgb565Pixel {
    let luma = (i32::from(luma) - 16).max(0) * 298;
    let r = ((luma + r) >> 8).clamp(0, 255) as u16;
    let g = ((luma + g) >> 8).clamp(0, 255) as u16;
    let b = ((luma + b) >> 8).clamp(0, 255) as u16;
    Rgb565Pixel(((r & 0xf8) << 8) | ((g & 0xfc) << 3) | (b >> 3))
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: This instance owns the handle and no decode is in progress.
        unsafe {
            h264bsdShutdown(self.handle.as_ptr());
            h264bsdFree(self.handle.as_ptr());
        }
    }
}

const ALIGN: usize = 16;

#[unsafe(no_mangle)]
extern "C" fn camera_h264_alloc(bytes: usize, zero: i32) -> *mut u8 {
    let Some(layout) = bytes
        .max(1)
        .checked_add(ALIGN)
        .and_then(|len| Layout::from_size_align(len, ALIGN).ok())
    else {
        return ptr::null_mut();
    };
    // SAFETY: The allocation is owned by the C decoder. Its private prefix stores the layout.
    unsafe {
        let allocation =
            esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout);
        if allocation.is_null() {
            return allocation;
        }
        allocation.cast::<usize>().write(layout.size());
        let payload = allocation.add(ALIGN);
        if zero != 0 {
            payload.write_bytes(0, bytes);
        }
        payload
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn camera_h264_free(payload: *mut u8) {
    if !payload.is_null() {
        // SAFETY: The decoder returns a live pointer allocated by camera_h264_alloc.
        unsafe {
            let allocation = payload.sub(ALIGN);
            let layout =
                Layout::from_size_align_unchecked(allocation.cast::<usize>().read(), ALIGN);
            alloc::alloc::dealloc(allocation, layout);
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn camera_h264_unexpected_task() -> ! {
    panic!("H.264 decoder unexpectedly requested its FreeRTOS backend");
}
