#!/usr/bin/env bash

set -exo pipefail

export RAPHAEL_TRANSLATIONS_UPDATE_TOML=true

RAPHAEL_TRANSLATIONS_RESET_APPEARANCES=true \
cargo build --package raphael-gui --all-features

cargo build --package raphael-gui --all-features --config ./.cargo/config_wasm.toml
