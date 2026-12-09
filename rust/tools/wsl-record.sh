#!/usr/bin/env bash
# Records the Linux reference baselines of the Go original inside WSL2 (ADR-017). Run as root.
# Works on a copy in the Linux filesystem (/root/v2node-ref) and writes results back to the repo:
#   rust/tools/cases-linux-go/F*          mock-panel runs
#   rust/tools/cases-linux-go/inbounds/   NodeInfo / inbound / routing dumps
#   rust/app-cases/                       CLI cases (rust-anything app record), replaces the Windows ones
set -euo pipefail
export PATH=/usr/local/go/bin:$HOME/.cargo/bin:$PATH GOEXPERIMENT=jsonv2 GOFLAGS=-mod=mod
WIN=$(cd "$(dirname "$(readlink -f "$0")")/../.." && pwd)
REF=/root/v2node-ref
rm -rf "$REF" && mkdir -p "$REF"
# copy the original + port tooling, without Windows build outputs
tar -C "$WIN" --exclude=./build_assets --exclude='*.exe' --exclude=./rust/app-cases --exclude='./rust/tools/cases-*' -cf - . | tar -C "$REF" -xf -
find "$REF/rust/tools" -name '*.sh' -exec sed -i 's/\r$//' {} +
cd "$REF"
go build -trimpath -o build_assets/v2node .
go build -trimpath -o build_assets/v2node-core ./rust/core
(cd rust/tools/mockpanel && go build -o mockpanel .)
go build -trimpath -o rust/tools/xray-client github.com/xtls/xray-core/main
./build_assets/v2node version

OUT="$WIN/rust/tools/cases-linux-go"
mkdir -p "$OUT"
bash rust/tools/record-cases.sh build_assets/v2node "$REF/rust/tools/cases-linux-go"
DUMP_NODES="$REF/rust/tools/mockpanel/fixtures-nodes" DUMP_OUT="$REF/rust/tools/cases-linux-go/inbounds" \
  go test ./core -run TestDumpInbounds -count=1 >/dev/null
rm -rf "$OUT" && cp -r "$REF/rust/tools/cases-linux-go" "$OUT"

rust-anything app record . --name v2node --inputs rust/tools/cli-inputs.jsonl --normalize timestamps --timeout 20 -- build_assets/v2node
rust-anything app replay . | tail -2
rm -rf "$WIN/rust/app-cases" && cp -r "$REF/rust/app-cases" "$WIN/rust/app-cases"
echo "done"
