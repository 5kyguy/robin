#!/bin/bash
# Install or update the standalone Robin binary from GitHub Releases.
set -euo pipefail

main() {
  if [[ $(uname -s) != Linux || $(uname -m) != x86_64 ]]; then
    echo "Robin releases are built for Linux x86_64." >&2
    exit 1
  fi

  local releases=https://github.com/5kyguy/robin/releases
  local dest="$HOME/.local/bin/robin"
  local checksum archive tag
  work=$(mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  cd "$work"

  curl --proto '=https' -fsSL "$releases/latest/download/SHA256SUMS" -o SHA256SUMS
  read -r checksum archive < SHA256SUMS
  if [[ ! $checksum =~ ^[[:xdigit:]]{64}$ || ! $archive =~ ^robin-(v[0-9]+\.[0-9]+\.[0-9]+)\.tar\.gz$ ]]; then
    echo "Unexpected Robin release manifest." >&2
    exit 1
  fi
  tag=${BASH_REMATCH[1]}
  curl --proto '=https' -fsSL "$releases/download/$tag/$archive" -o "$archive"
  printf '%s  %s\n' "$checksum" "$archive" | sha256sum --check -
  tar -xzf "$archive" -- "robin-$tag/robin"
  install -Dm755 "robin-$tag/robin" "$dest"
  echo "Installed Robin $tag to $dest"
}

main
