#!/usr/bin/env bash
# Rebuild this checkout and replace the binary used by the existing Linux launchers.
# Usage: scripts/install-linux.sh
set -euo pipefail

if [[ $(uname -s) != Linux ]]; then
  echo "error: this script only supports Linux" >&2
  exit 1
fi
if [[ $# -ne 0 ]]; then
  echo "Usage: scripts/install-linux.sh" >&2
  exit 1
fi

repoRoot="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repoRoot"
targetDirectory="${CARGO_TARGET_DIR:-$repoRoot/target}"
installDirectory="$HOME/.local/share/rusty-teams"

cargo build --locked --release -p app --bin teams --target-dir "$targetDirectory"

mkdir -p "$installDirectory"
replacement="$(mktemp "$installDirectory/.teams-update.XXXXXX")"
trap 'rm -f -- "$replacement"' EXIT
install -m 755 "$targetDirectory/release/teams" "$replacement"
cmp "$targetDirectory/release/teams" "$replacement"
# Rename on the same filesystem so a running app can keep using the old binary.
mv -fT -- "$replacement" "$installDirectory/teams"

echo "Installed: $installDirectory/teams"
echo "Quit Rusty Teams (including its tray icon), then reopen your existing launcher."
