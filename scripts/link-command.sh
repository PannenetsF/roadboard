#!/bin/sh
# Link $XDG_BIN_HOME/roadboard (else ~/.local/bin/roadboard) to the plugin's
# built binary, but only when running inside a real herdr plugin install dir
# (.tmp-install-*/checkout). No-op in local `herdr plugin link` checkouts.
set -u
checkout=${1:-$PWD}
case "$checkout" in
  */plugins/.tmp-install-*/checkout) ;;
  *) exit 0 ;;
esac
plugins=${checkout%/.tmp-install-*/checkout}
hash=$(printf %s roadboard | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c 1-12)
[ ${#hash} -eq 12 ] || exit 0
target="$plugins/github/roadboard-$hash/target/release/roadboard"
bin=${XDG_BIN_HOME:-$HOME/.local/bin}
link="$bin/roadboard"

if [ -L "$link" ]; then
  current=$(readlink "$link")
  case "$current" in
    "$plugins"/*) ;;
    *) [ -e "$link" ] && exit 0 ;;
  esac
elif [ -e "$link" ]; then
  exit 0
fi
mkdir -p "$bin" && ln -sfn "$target" "$link" || exit 0
