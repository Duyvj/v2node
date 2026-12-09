#!/usr/bin/env bash
# One-time setup of the WSL2 Ubuntu used for Linux reference recordings (ADR-017). Run as root.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq build-essential curl ca-certificates git pkg-config musl-tools >/dev/null
GOV=1.27.4
if ! /usr/local/go/bin/go version 2>/dev/null | grep -q "go$GOV"; then
  curl -fsSL "https://go.dev/dl/go$GOV.linux-amd64.tar.gz" -o /tmp/go.tgz
  rm -rf /usr/local/go && tar -C /usr/local -xzf /tmp/go.tgz && rm /tmp/go.tgz
fi
if [ ! -x "$HOME/.cargo/bin/cargo" ]; then
  curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.0
fi
. "$HOME/.cargo/env"
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl >/dev/null
rustup component add rustfmt clippy >/dev/null
command -v rust-anything >/dev/null || cargo install rust-anything --locked --quiet
/usr/local/go/bin/go version
cargo --version
rust-anything --version
