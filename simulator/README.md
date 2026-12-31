# Simulation

This firmware in ESP Studio (`../esp-sim`), with the 5-DSI-TOUCH-A panel, its touch and
backlight, and the ES8311 codec:

```sh
simulator/build.sh   # after changes to the firmware
simulator/run.sh     # then press F5
```

The mouse is a finger on the glass. The panel goes dark after a minute without a touch, as on
the board; a click wakes it.

Wi-Fi works through a simulated ESP32-C6, with an access point of its own (`ESP-Studio`), so
the image does not hold the real passphrase. From there the firmware reaches the real network:
the clock, the weather from Home Assistant, and the Music Assistant library are live.

Whatever would act as the real panel is off: its Music Assistant player, microphone, room audio,
intercom, camera, and remote log. `simulator/build.sh --as-panel` turns these on. Switch the real
panel off first, because both would use the same identity. Even then nothing can connect to the
simulation, so room audio, which the bridge sends by itself, is not expected to arrive.

USB and the crash log's hardware watchdog are not covered.

With `simulator`, `src/wifi.rs` also pads what it sends to the C6 to whole 512-byte blocks:
esp-emu 1.7.0 loses frames that take two SDIO transfers.

The `simulator` feature turns on `esp-emu` in `vendor/esp-hal`, which works around two gaps
in esp-emu 1.7.0 on the ESP32-P4: its interrupt status registers always read zero, and its
DW_GDMA runs only once `gdma_cpu_clk_en` is set, which esp-hal leaves alone. Builds without
the feature are unchanged.

Apart from the Wi-Fi passphrase, the image holds the same credentials as the real firmware, so do not share it.
