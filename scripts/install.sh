#!/bin/sh
# Builds target/release/roadboard. Herdr runs this as the plugin build step,
# and `herdr plugin link` runs it in a local checkout.
set -u
cd "$(dirname "$0")/.." || exit 1

# Login shells used by Herdr plugin builds may not source the user's Rust
# environment. Prefer the standard rustup location (and common Nix profile
# locations) before checking for cargo so local installs work without requiring
# a shell-specific PATH setup.
for cargo_dir in "$HOME/.cargo/bin" "/nix/var/nix/profiles/default/bin" "$HOME/.nix-profile/bin"; do
  case ":${PATH:-}:" in
    *":$cargo_dir:"*) ;;
    *) [ -d "$cargo_dir" ] && PATH="$cargo_dir${PATH:+:$PATH}" ;;
  esac
done
export PATH

say() { printf 'roadboard install: %s\n' "$*" >&2; }

if ! command -v cargo >/dev/null 2>&1; then
  say "cargo not found. Install Rust 1.89+ (https://rustup.rs) and a C compiler."
  exit 1
fi

# Offline-friendly when the lockfile is already populated; otherwise normal fetch.
cargo build --release --locked || cargo build --release || exit $?
sh scripts/link-command.sh
