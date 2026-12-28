#!/bin/sh
# Installs RCP, or updates it: downloads the build for this computer, checks it and runs `rcp setup`.
#
#   curl -fsSL https://github.com/getpier-dev/rcp/releases/latest/download/install.sh | sh
#
# Anything after `sh -s --` goes to setup, so `sh -s -- claude service` sets up only those.
#
#   RCP_VERSION=0.3.0     install that version instead of the newest
#   RCP_INSTALL_DIR=...   put the programs somewhere else (default ~/.local/share/rcp/bin)
#   RCP_NO_SETUP=1        download only
set -eu

main() {
  releases="${RCP_RELEASES:-https://github.com/getpier-dev/rcp/releases}"
  dir="${RCP_INSTALL_DIR:-$HOME/.local/share/rcp/bin}"

  need curl
  need tar

  arch=$(uname -m)
  case "$(uname -s)" in
    Darwin)
      # A shell running under Rosetta says x86_64 on Apple silicon.
      [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ] && arch=arm64
      os=apple-darwin
      ;;
    Linux) os=unknown-linux-musl ;;
    *) die "this script is for macOS and Linux. On Windows, run this in PowerShell: irm $releases/latest/download/install.ps1 | iex" ;;
  esac
  case "$arch" in
    arm64 | aarch64) arch=aarch64 ;;
    x86_64 | amd64) arch=x86_64 ;;
    *) die "there's no build for $arch yet. Build it from source: https://github.com/getpier-dev/rcp#build-from-source" ;;
  esac
  file="rcp-$arch-$os.tar.gz"

  if [ -n "${RCP_VERSION:-}" ]; then
    from="$releases/download/v${RCP_VERSION#v}"
  else
    from="$releases/latest/download"
  fi

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM

  say "Downloading $file"
  get "$from/$file" "$tmp/$file"
  get "$from/SHA256SUMS" "$tmp/SHA256SUMS"
  want=$(awk -v f="$file" '$2 == f { print $1 }' "$tmp/SHA256SUMS")
  [ -n "$want" ] || die "SHA256SUMS doesn't list $file"
  [ "$(sha256 "$tmp/$file")" = "$want" ] || die "the download doesn't match its checksum. Nothing was installed; try again."

  mkdir "$tmp/new"
  tar -xzf "$tmp/$file" -C "$tmp/new"
  version=$("$tmp/new/rcp" --version) || die "the download doesn't run on this computer"

  mkdir -p "$dir"
  for f in "$tmp/new"/*; do
    name=$(basename "$f")
    # Copied beside the old one, then swapped in: rcpd may be running.
    cp "$f" "$dir/.$name.new"
    chmod 755 "$dir/.$name.new"
    mv -f "$dir/.$name.new" "$dir/$name"
  done
  say "Installed $version in $dir"

  if [ -n "${RCP_NO_SETUP:-}" ]; then
    say "Next: $dir/rcp setup"
    return
  fi
  "$dir/rcp" setup "$@"
  say "Restart your coding agents so they pick it up."
}

say() { printf '%s\n' "$*"; }
die() {
  printf 'rcp install: %s\n' "$*" >&2
  exit 1
}
need() { command -v "$1" >/dev/null 2>&1 || die "$1 is needed"; }
get() { curl -fsSL --retry 3 -o "$2" "$1" || die "couldn't download $1"; }
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    die "sha256sum or shasum is needed to check the download"
  fi
}

# Called on the last line, so a download cut short runs nothing.
main "$@"
