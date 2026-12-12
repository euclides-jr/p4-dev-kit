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

#[path = "../websocket.rs"]
mod websocket;

#[path = "../wall_clock.rs"]
mod wall_clock;

#[path = "../wifi.rs"]
mod wifi;

#[path = "../crash.rs"]
mod crash;
#[path = "../log_line.rs"]
mod log_line;
#[path = "../mic.rs"]
mod mic;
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
