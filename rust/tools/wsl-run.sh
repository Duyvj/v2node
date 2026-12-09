#!/usr/bin/env bash
# Run a command in the repo from WSL with a clean Linux-only environment.
#   wsl -d Ubuntu-24.04 -u root -- bash /mnt/c/<path to repo>/rust/tools/wsl-run.sh <command...>
export PATH=/root/.cargo/bin:/usr/local/go/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export CARGO_TARGET_DIR=/root/target GOEXPERIMENT=jsonv2 GOFLAGS=-mod=mod
cd "$(dirname "$(readlink -f "$0")")/../.."
exec "$@"
