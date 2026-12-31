#!/usr/bin/env bash
# Builds this firmware for ESP Studio (../esp-sim). It has a target folder of its own, so
# that a simulator build is never flashed to the board by mistake.
#
# The network is on, but whatever would act as the real panel is off: its Music Assistant
# player, microphone, room audio, intercom, camera and remote log. --as-panel turns these on;
# switch the real panel off first, because the two would share one identity.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
# These win over [env] in .cargo. An empty address turns a service off.
export P4_WIFI_SSID=ESP-Studio OTA_TOKEN=
case "${1-}" in
  --as-panel) ;;
  "")
    export SENDSPIN_SERVER_IP= MUSIC_ASSISTANT_PLAYER_ID= MIC_STREAM_IP= SPEAKER_STREAM_SOURCE= \
      INTERCOM_IP= CAMERA_RELAY_IP= REMOTE_LOG_IP= TIMER_AGENT_IP="${SIM_TIMER_AGENT_IP-}"
    ;;
  *)
    echo "usage: simulator/build.sh [--as-panel]" >&2
    exit 2
    ;;
esac
target=target/simulator
cargo build --locked --features simulator --target-dir "$target"
espflash save-image --chip esp32p4 --merge --flash-size 16mb --partition-table partitions.csv \
  "$target/riscv32imafc-unknown-none-elf/debug/p4-dev-kit" "$target/p4-dev-kit.bin"
