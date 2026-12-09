#!/usr/bin/env bash
# Build this checkout and install it beside the released agtx as `agtx-dev`.
#
# Never touches the regular `agtx` binary. The install is copy-to-temp + rename
# in the target directory, so it is safe while an `agtx-dev` is running
# (copying onto a running binary fails with ETXTBSY).
#
# Run it through an alias that isolates state, e.g.
#   alias agtx-dev='AGTX_DATA_DIR=$HOME/.local/share/agtx-dev \
#     AGTX_CONFIG_DIR=$HOME/.config/agtx-dev AGTX_TMUX_SERVER=agtx-dev \
#     AGTX_NO_UPDATE_CHECK=1 ~/.local/bin/agtx-dev'
# Sharing the regular data dir lets the dev binary re-deploy every live
# worktree's hooks and MCP configs to itself at startup; sharing the tmux
# server shares a project's session; leaving the update check on lets `u`
# replace the dev build with the upstream release.
#
# Usage: scripts/dev-install.sh [--no-serve] [extra cargo build args...]
#   AGTX_DEV_INSTALL_DIR  install directory (default: ~/.local/bin)
set -euo pipefail

features=(--features serve)
cargo_args=()
# A target triple moves the binary to `target/<triple>/release`.
triple="${CARGO_BUILD_TARGET:-}"
while [ $# -gt 0 ]; do
    case "$1" in
        --no-serve) features=() ;;
        --target)
            [ $# -ge 2 ] || { echo "--target needs a value" >&2; exit 2; }
            triple="$2"
            cargo_args+=("$1" "$2")
            shift
            ;;
        --target=*)
            triple="${1#--target=}"
            cargo_args+=("$1")
            ;;
        *) cargo_args+=("$1") ;;
    esac
    shift
done

repo_root="$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
install_dir="${AGTX_DEV_INSTALL_DIR:-$HOME/.local/bin}"
target="$install_dir/agtx-dev"

cd "$repo_root"
# `${a[@]+"${a[@]}"}`: an empty array under `set -u` is an error in bash < 4.4.
cargo build --release ${features[@]+"${features[@]}"} ${cargo_args[@]+"${cargo_args[@]}"}

mkdir -p "$install_dir"
staged="$install_dir/.agtx-dev.new.$$"
trap 'rm -f "$staged"' EXIT
cp "${CARGO_TARGET_DIR:-target}/${triple:+$triple/}release/agtx" "$staged"
chmod +x "$staged"
mv -f "$staged" "$target"

echo
echo "Installed: $target"
echo "Version:   $("$target" --version)"
echo "Source:    $repo_root @ $(git rev-parse --abbrev-ref HEAD) ($(git rev-parse --short HEAD))"
echo "Run it via the agtx-dev alias (isolated data/config dir, no self-update)."
