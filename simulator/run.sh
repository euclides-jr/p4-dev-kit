#!/usr/bin/env bash
# Opens this circuit in ESP Studio. The app is built from its own folder, because cargo would
# otherwise take this project's RISC-V target for it.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
(cd ../../esp-sim && cargo build --locked --bin esp-sim)
exec ../../esp-sim/target/debug/esp-sim
