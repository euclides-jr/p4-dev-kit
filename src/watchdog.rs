//! Hang detection; see `esp_firmware_common::watchdog`. This file lists the
//! application's heartbeats.
use esp_firmware_common::watchdog::{Heartbeat, REMOTE_LOG};
pub use esp_firmware_common::watchdog::{SENDSPIN, internal_min_free};

/// Slint/DSI loop on core 1; draws at least every 16 ms plus a VSYNC wait.
pub static DISPLAY: Heartbeat = Heartbeat::new("display (core 1)", 5_000);
/// I2S refill loop on the audio interrupt executor; polls every millisecond.
pub static AUDIO: Heartbeat = Heartbeat::new("audio", 2_000);
/// Intercom microphone capture loop, which polls every 4 ms.
pub static MIC: Heartbeat = Heartbeat::new("mic", 2_000);
static HEARTBEATS: [&Heartbeat; 5] = [&DISPLAY, &AUDIO, &SENDSPIN, &REMOTE_LOG, &MIC];

/// Start the hardware watchdog and its supervisor. Call after startup work
/// that may block for seconds (flash archive, Wi-Fi initialization).
pub fn start(spawner: embassy_executor::Spawner, timg1: esp_hal::peripherals::TIMG1<'static>) {
    esp_firmware_common::watchdog::start(spawner, timg1, &HEARTBEATS);
}
