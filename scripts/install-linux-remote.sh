#!/usr/bin/env bash
# Build the current pushed commit over SSH, then update the existing local launchers' binary.
# Usage: scripts/install-linux-remote.sh SSH_HOST REMOTE_CHECKOUT
set -euo pipefail

if [[ $(uname -s) != Linux || $# -ne 2 ]]; then
  echo "Usage (Linux only): scripts/install-linux-remote.sh SSH_HOST REMOTE_CHECKOUT" >&2
  exit 1
fi

sshHost="$1"
remoteCheckout="$2"
repoRoot="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repoRoot"
branch="$(git symbolic-ref --quiet --short HEAD)" || {
  echo "error: check out the branch you pushed before running this script" >&2
  exit 1
}
commit="$(git rev-parse HEAD)"
architecture="$(uname -m)"
installDirectory="$HOME/.local/share/rusty-teams"
mkdir -p "$installDirectory"
replacement="$(mktemp "$installDirectory/.teams-update.XXXXXX")"
trap 'rm -f -- "$replacement"' EXIT

echo "Building pushed commit $commit ($branch) on $sshHost."
if [[ -n $(git status --porcelain) ]]; then
  echo "Note: uncommitted local changes are not included."
fi
printf -v remoteCommand 'bash -s -- %q %q %q %q' \
  "$remoteCheckout" "$branch" "$commit" "$architecture"

ssh -T -o BatchMode=yes -- "$sshHost" "$remoteCommand" > "$replacement" <<'REMOTE'
set -euo pipefail
# Only the finished binary goes to stdout; build and Git output stay on stderr.
exec 3>&1
exec 1>&2
checkout="$1"
branch="$2"
commit="$3"
architecture="$4"
if [[ $(uname -s) != Linux || $(uname -m) != "$architecture" ]]; then
  echo "error: the build machine must run Linux with the same CPU architecture" >&2
  exit 1
fi
export PATH="$HOME/.cargo/bin:$PATH"
for tool in cargo rustc clang mold pkg-config flock; do
  if ! command -v "$tool" >/dev/null; then
    echo "error: missing remote build tool '$tool'; install the README's Linux build dependencies" >&2
    exit 1
  fi
done
pkg-config --print-errors --exists glib-2.0 fontconfig alsa libpulse libva \
  xkbcommon xkbcommon-x11 x11 xcb xext xfixes xdamage xrandr xcomposite \
  wayland-client libpipewire-0.3
cd "$checkout"
exec 9>"$(git rev-parse --git-path launcher-build.lock)"
if ! flock -n 9; then
  echo "error: another launcher build is using this remote checkout" >&2
  exit 1
fi
if [[ -n $(git status --porcelain) ]]; then
  echo "error: the remote checkout has uncommitted changes; leaving it untouched" >&2
  exit 1
fi
git fetch origin "refs/heads/$branch"
if [[ $(git rev-parse FETCH_HEAD) != "$commit" ]]; then
  echo "error: remote origin/$branch does not match local HEAD; push your branch first" >&2
  exit 1
fi
git switch --detach "$commit"
target="$(rustc -vV | sed -n 's/^host: //p')"
if [[ -z "$target" ]]; then
  echo "error: could not determine the Rust host target" >&2
  exit 1
fi
targetDirectory="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --locked --release -p app --bin teams \
  --target "$target" --target-dir "$targetDirectory"
cat "$targetDirectory/$target/release/teams" >&3
REMOTE

if [[ ! -s "$replacement" ]]; then
  echo "error: the remote build returned an empty binary" >&2
  exit 1
fi
chmod 755 "$replacement"
if ! dependencies="$(ldd "$replacement")"; then
  printf 'error: could not check the downloaded binary:\n%s\n' "$dependencies" >&2
  exit 1
fi
if grep -q 'not found' <<< "$dependencies"; then
  printf 'error: the remote binary needs missing local libraries:\n%s\n' "$dependencies" >&2
  exit 1
fi
mv -fT -- "$replacement" "$installDirectory/teams"
echo "Installed: $installDirectory/teams"
echo "Quit Rusty Teams (including its tray icon), then reopen your existing launcher."
