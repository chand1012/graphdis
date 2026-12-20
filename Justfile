[default]
default:
    @just --list

# Build the release firmware. Optionally embed a local config:

# just build config.local.toml
build config="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "{{ config }}" ]; then
        test -f "{{ config }}" || { echo "config not found: {{ config }}" >&2; exit 1; }
        GRAPHDIS_CONFIG="{{ config }}" cargo build --release --locked
    else
        cargo build --release --locked
    fi

# Validate a config with the host checker (same parser as the firmware).
check-config config:
    #!/usr/bin/env bash
    set -euo pipefail
    test -f "{{ config }}" || { echo "config not found: {{ config }}" >&2; exit 1; }
    host_target="$(rustc +stable --print host-tuple)"
    cargo +stable run --locked --no-default-features \
        --target "$host_target" --example check_config \
        --config 'unstable.build-std=[]' -- "{{ config }}"

# Build and flash the board (no serial monitor: espflash's monitor input
# reader fails on this setup). Optionally embed and validate a local config
# first, and select a serial port:
#   just upload
#   just upload config.local.toml

# just upload config.local.toml /dev/cu.usbserial-0001
upload config="" port="":
    #!/usr/bin/env bash
    set -euo pipefail
    args=()
    if [ -n "{{ config }}" ]; then
        just check-config "{{ config }}"
        export GRAPHDIS_CONFIG="{{ config }}"
    fi
    cargo build --release --locked
    if [ -n "{{ port }}" ]; then
        args+=(--port "{{ port }}")
    fi
    # ${args[@]+...} expands to nothing when args is empty; plain "${args[@]}"
    # is an unbound-variable error under set -u on bash 3.2 (macOS).
    # No --monitor: flashing only, so the monitor's input-reader failure
    # cannot fail the upload after a successful flash.
    espflash flash --chip esp32 --partition-table partitions.csv ${args[@]+"${args[@]}"} target/xtensa-esp32-none-elf/release/graphdis

# Remove all build artifacts.
clean:
    cargo clean
