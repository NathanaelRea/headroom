#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "$0")"
repo=$(pwd -P)
conf="$HOME/.config/headroom"
state="$HOME/.local/state/headroom"
bin="$HOME/.local/bin"
units="$HOME/.config/systemd/user"
export CARGO_TARGET_DIR="$repo/target"
hr="$CARGO_TARGET_DIR/release/hr"
unit_names=(headroom.service headroom.socket background-headroom.slice headroom-watch.service headroom-watch.path)
unset HEADROOM_INSTANCE HEADROOM_CONFIG_DIR HEADROOM_STATE_DIR HEADROOM_RUNTIME_DIR HEADROOM_SHIM_PATH
umask 077

if (( $# )); then
    echo "usage: install.sh" >&2
    exit 1
fi
cargo build --release

# Keep existing links only if they resolve to this checkout.
check_link() {
    local dest=$1 target=$2
    if [[ ! -e "$dest" && ! -L "$dest" ]]; then return 0; fi
    if [[ -L "$dest" && "$(readlink -f -- "$dest")" == "$(readlink -f -- "$target")" ]]; then return 0; fi
    echo "Already exists: $dest" >&2
    exit 1
}
for name in hr headroom; do check_link "$bin/$name" "$hr"; done
for unit in "${unit_names[@]}"; do check_link "$units/$unit" "$repo/systemd/$unit"; done

mkdir -p "$conf" "$state" "$bin" "$units"
if [[ ! -e "$conf/config.toml" ]]; then cp config.example.toml "$conf/config.toml"; fi
if [[ ! -e "$conf/heavy.toml" ]]; then cp heavy.example.toml "$conf/heavy.toml"; fi
for name in hr headroom; do
    [[ -L "$bin/$name" ]] || ln -sT -- "$hr" "$bin/$name"
done
for unit in "${unit_names[@]}"; do
    [[ -L "$units/$unit" ]] || ln -sT -- "$repo/systemd/$unit" "$units/$unit"
done
systemctl --user daemon-reload
systemctl --user try-restart headroom.service
systemctl --user enable --now headroom.socket headroom-watch.path
"$hr" shims
