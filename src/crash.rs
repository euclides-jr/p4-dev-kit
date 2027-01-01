//! Panic capture and crash archive; see `esp_firmware_common::crash`.
esp_firmware_common::panic_handler!();

/// Archive a retained panic and report the stored one. Call once at startup,
/// before tasks start and before OTA takes ownership of the flash.
pub fn boot(flash: &mut esp_hal::flash::Flash<'_, esp_hal::Blocking>) {
    esp_firmware_common::crash::boot(flash, BUILD_ID);
}
