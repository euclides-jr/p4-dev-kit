#![no_std]
#![no_main]
#![deny(clippy::mem_forget, clippy::large_stack_frames)]

extern crate alloc;

#[path = "../waveshare_5dsi_touch_a.rs"]
mod waveshare_5dsi_touch_a;

#[path = "../gt911.rs"]
mod gt911;

#[path = "../slint_platform.rs"]
mod slint_platform;

#[path = "../slint_ui.rs"]
mod slint_ui;

#[path = "../timer.rs"]
mod timer;

#[path = "../timer_agent.rs"]
mod timer_agent;

#[path = "../usb_host.rs"]
mod usb_host;

#[path = "../uvc.rs"]
mod uvc;

#[path = "../perf.rs"]
mod perf;

#[path = "../audio.rs"]
mod audio;

#[path = "../alarm.rs"]
mod alarm;

#[path = "../app.rs"]
mod app;

#[path = "../camera.rs"]
mod camera;

#[cfg(feature = "camera-h264")]
#[path = "../camera_h264.rs"]
mod camera_h264;

#[cfg(feature = "camera-mjpeg")]
#[path = "../camera_mjpeg.rs"]
mod camera_mjpeg;

#[cfg(feature = "camera-mjpeg")]
#[allow(dead_code)]
#[path = "../jpeg_hw.rs"]
mod jpeg_hw;

#[cfg(all(feature = "camera-mjpeg", feature = "camera-h264"))]
compile_error!(
    "camera-h264 replaces the default camera-mjpeg: build with --no-default-features --features ppa-preview-sleep,camera-h264"
);

#[path = "../board.rs"]
mod board;

#[path = "../sendspin.rs"]
mod sendspin;

#[path = "../lan_http.rs"]
mod lan_http;

#[path = "../intercom_audio.rs"]
mod intercom_audio;

#[path = "../intercom_mute_wire.rs"]
mod intercom_mute_wire;

#[path = "../intercom.rs"]
mod intercom;

#[path = "../music_library.rs"]
mod music_library;

#[path = "../home_assistant.rs"]
mod home_assistant;

#[path = "../weather.rs"]
mod weather;

#[path = "../websocket.rs"]
mod websocket;

#[path = "../wall_clock.rs"]
mod wall_clock;

#[path = "../wifi.rs"]
mod wifi;

#[path = "../crash.rs"]
mod crash;
#[path = "../mic.rs"]
mod mic;
#[path = "../ota.rs"]
mod ota;
#[path = "../remote_log.rs"]
mod remote_log;
#[path = "../speaker.rs"]
mod speaker;
#[path = "../stack.rs"]
mod stack;
#[path = "../watchdog.rs"]
mod watchdog;

esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    // Before anything else uses the stack below this frame.
    stack::paint();
    board::run(spawner).await
}
