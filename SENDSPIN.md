# Sendspin playback

Configure Wi-Fi as usual, then set `SENDSPIN_SERVER_IP` to the Music Assistant server IPv4 address and `SENDSPIN_IDENTITY_KEY` to a persistent base64url-encoded 32-byte private key before building. Generate a separate key for each board, for example:

```sh
install -d -m 700 ~/.config/p4-dev-kit
test -s ~/.config/p4-dev-kit/sendspin-identity || (umask 077; python3 -c 'import secrets; print(secrets.token_urlsafe(32))' > ~/.config/p4-dev-kit/sendspin-identity)
export SENDSPIN_SERVER_IP=192.168.1.10
export SENDSPIN_IDENTITY_KEY="$(cat ~/.config/p4-dev-kit/sendspin-identity)"
cargo build
```

Reuse the key on subsequent builds. It is embedded in the firmware, so keep the key and firmware private. Authorize the identity in Music Assistant and select the ESP32-P4 player. The client connects to port 8927 and supports 48 kHz, 16-bit stereo PCM, volume and mute. The player advertises a 576,000-byte receive window, 500 ms startup lead, and 400 ms ongoing lead. A 3 MiB PSRAM queue absorbs bursts and uses TCP backpressure when full. The firmware averages left and right before I²S for the onboard mono ES8311 output.

The touchscreen sends Previous, Play/Pause, and Next to the current Music Assistant group. Controls become available when Music Assistant activates the Sendspin controller role and advertises the applicable commands. The center icon follows the group’s playback state.

## Music Assistant library

The **Music** tab browses albums, playlists, and folders above the player. Browsing uses the Music Assistant API on LAN port 8095. Create a long-lived token with `library.read` access in Music Assistant, then set `MUSIC_ASSISTANT_TOKEN` in the build environment before building and flashing. Set `MUSIC_ASSISTANT_IP` if the library is served from a different host than `SENDSPIN_SERVER_IP`.

Select **Folders** to open a provider and browse its directories. **Back** returns to the previous folder and page.

The play button starts a track or replaces the queue with the tracks directly
inside a folder with no subfolders. Playback targets
`MUSIC_ASSISTANT_PLAYER_ID`, which is set to the P4’s Music Assistant player in
`.cargo/config.toml`. Playback also requires `queues.read` and `queues.control`
access.

The token is embedded in the firmware and sent over HTTP on the local network. Keep the token and firmware private.

## Playback timing

The queue retains server timestamps until rendering. The clock filter estimates offset and drift from timestamped probes. I²S descriptor progress determines the local presentation schedule, which inserts silence or trims late samples at discontinuities and interpolates small frame corrections during playback. Stream end, a full clear, and disconnect discard queued audio and stop I²S output. A timestamped clear keeps the queued prefix before that timestamp. Samples already submitted to I²S can take up to about 80 ms to play after a timestamped clear.

The codec uses a 12.288 MHz MCLK (256 Fs). At 48 kHz the PCM stream uses 192,000 bytes per second before transport overhead.

Wi-Fi, the Sendspin session, and I²S run on core 0. I²S refills use its interrupt executor. Slint, DSI scanout setup, and touch polling run on core 1. USB host polling runs on core 0 alongside the network tasks. The P4 HAL serializes ROM cache range operations across cores because both DSI and I²S DMA use them. The serial log reports submitted PCM bytes, sampled post-volume peak, queue depth, and maximum refill gap. The two decryption buffers use internal SRAM when space is available.

The P4 uses cached SRAM, unlike the S3 reference implementation. DMA descriptors must occupy separate cache lines so a CPU refill cannot overwrite ownership updates made by DMA. ESP-Hosted RPC replies are decoded into persistent buffers to avoid large nested stack copies. The SDIO receive buffer holds up to 64 KiB per batch; the network queues accommodate a full batch without waiting for RX space while TCP acknowledgements need sending.

A temporary TCP diagnostic received and acknowledged 8 MiB at about 999 KiB/s. The test endpoint is not included in the normal firmware. On-board playback continuity and synchronization require a Music Assistant playback check.

Volume and mute apply during rendering, so they affect audio already queued in PSRAM. Commands received during clock synchronization take effect and persist across Sendspin and Wi-Fi reconnects. A board restart or power cycle restores 25% volume with mute off.

Run the shared framing and clock tests and the board-specific PCM tests:

```sh
cargo +stable test --manifest-path ../esp-audio-common/Cargo.toml --target x86_64-unknown-linux-gnu
rustc --edition 2024 --test src/lib.rs -o /tmp/p4-sendspin-tests
/tmp/p4-sendspin-tests
```
