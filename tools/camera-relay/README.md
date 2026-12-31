# P4 camera relay

The Camera tab requests display-ready RGB565 frames from a LAN relay while it is
open. The relay decodes the RTSP video, scales it to 480×270 at three frames per
second, rotates it into panel orientation, and compresses it for the LAN.
The relay opens the selected RTSP stream on demand and disconnects after five
seconds without frame requests. It keeps only the latest frame in memory.

On the relay host, place a `camera-credentials` file containing `username=` and
`password=` lines alongside `compose.yaml`. Put a unique URL-safe token in
`camera-relay-token`. Both files are excluded from Git and the build context.

Set `CAMERA_RELAY_BIND` in `.env` to the relay host's LAN IP and run
`docker compose up -d --build`. `CAMERA_RTSP_URL` can override the default
`rtsp://192.168.178.65:554/stream1`. Keep this endpoint on the local network.

Set `CAMERA_RELAY_IP` to that LAN address. Copy the relay token to the firmware
repository's ignored `.cargo/camera-relay-token` file, or supply it as
`CAMERA_RELAY_TOKEN` when building. The camera username and password stay on
the relay host.

## H.264 playback experiment

The optional `camera-h264` firmware feature decodes Constrained Baseline on the
P4. The relay takes `CAMERA_H264_RTSP_URL` (the camera's `/stream2` by default),
encodes a 640×360 view at 10 fps, and pads it to a 640×368 coded frame. It sends
length-prefixed Annex B access units over a persistent authenticated TCP
connection. The firmware retains the RGB565 path as a connection fallback.

Build with the `esp32p4/libtinyh264.a` archive from Espressif's
[`esp-h264-component` repository](https://github.com/espressif/esp-h264-component/tree/b4f229b5330a40bcdd150b421ecf91a71b359efb/esp_h264/sw/libs/esp32p4)
and the Espressif RISC-V GCC/binutils toolchain. The decoder uses its single-task
mode on the display core. Espressif's GNU linker handles the archive's P4
hardware-loop relocations.

```bash
export CAMERA_H264_LIB=/path/to/esp_h264/sw/libs/esp32p4/libtinyh264.a
export CAMERA_H264_CC=/path/to/riscv32-esp-elf-gcc
export CAMERA_H264_AR=/path/to/riscv32-esp-elf-ar
cargo rustc --locked --bin p4-dev-kit --features camera-h264 -- \
  -C linker=/path/to/riscv32-esp-elf-ld -C linker-flavor=ld
```

Set `CAMERA_H264_AUTOSTART=1` for an unattended benchmark that opens Camera at
boot. The serial log reports decoder latency and display frame counts.
