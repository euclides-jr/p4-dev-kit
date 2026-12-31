//! Serial + UDP logging; see `esp_firmware_common::remote_log`. This file
//! holds the build-time settings and the application's periodic metrics.
use crate::sendspin::pcm;
use embassy_executor::Spawner;
use embassy_net::Stack;
use esp_firmware_common::remote_log;

/// Install the logger first thing in `main`.
pub fn init() {
    remote_log::init(remote_log::Config {
        ip: option_env!("REMOTE_LOG_IP"),
        port: option_env!("REMOTE_LOG_PORT"),
        level: option_env!("ESP_LOG"),
        own_target: Some("p4_dev_kit"),
    });
}

pub fn start(spawner: Spawner, stack: Stack<'static>) {
    remote_log::start(spawner, stack, metrics);
}

/// Periodic status, sent only to the UDP receiver to keep the serial log quiet.
fn metrics() {
    use esp_alloc::MemoryCapability::{External, Internal};
    let internal = esp_alloc::HEAP.free_caps(Internal.into());
    let internal_min = crate::watchdog::internal_min_free().unwrap_or(internal as u32);
    let psram = esp_alloc::HEAP.free_caps(External.into());
    let stack_unused = crate::stack::unused_bytes();
    let pcm_queued = if pcm::enabled() { pcm::status().len } else { 0 };
    let (mic_sent, mic_dropped, mic_restarts) = crate::mic::diagnostics();
    if let Some(speaker) = crate::speaker::diagnostics() {
        let stats = speaker.stats;
        remote_log::enqueue(
            log::Level::Info,
            format_args!(
                "metrics spk_packets={} spk_late={} spk_underruns={} spk_resets={} spk_level_frames={} spk_target_frames={} spk_max_gap_us={} spk_rejected={} mic_sent={mic_sent} mic_dropped={mic_dropped} mic_restarts={mic_restarts}",
                stats.packets,
                stats.late,
                stats.underruns,
                stats.resets,
                speaker.level,
                speaker.target,
                speaker.max_gap_us,
                speaker.rejected,
            ),
        );
    }
    remote_log::enqueue(
        log::Level::Info,
        format_args!(
            "metrics pcm_q_bytes={pcm_queued} internal_free={internal} internal_min={internal_min} psram_free={psram} stack_unused={stack_unused} log_queued={}",
            remote_log::queued()
        ),
    );
}
