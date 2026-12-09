#!/usr/bin/env bash
# Compares two record-cases.sh outputs case by case (stdout, stderr, exit code, log file, TLS files,
# panel requests), after normalizing timestamps, ports, xray session ids and pointers.
#   compare-cases.sh <go cases dir> <rust cases dir> <case>...
G=$1; R=$2; shift 2
norm() { sed -E 's/[0-9]{4}\/[0-9]{2}\/[0-9]{2} [0-9:.]+/TS/g; s/127\.0\.0\.1:[0-9]+/ADDR/g; s/\[[0-9]{6,}\]/[ID]/g; s/0xc[0-9a-f]+/0xPTR/g; s/goroutine [0-9]+/goroutine N/g' "$1" 2>/dev/null; }
for d in "$@"; do
  for f in stdout.txt stderr.txt exit.txt v2node.log tls-files.txt; do
    [ -e $G/$d/$f ] || [ -e $R/$d/$f ] || continue
    if ! diff -q <(norm $G/$d/$f) <(norm $R/$d/$f) >/dev/null; then
      echo "### $d/$f differs"; diff <(norm $G/$d/$f) <(norm $R/$d/$f) | head -40
    fi
  done
  diff <(jq -c '[.method,.path,.status,.headers]' $G/$d/requests.jsonl) <(jq -c '[.method,.path,.status,.headers]' $R/$d/requests.jsonl) >/dev/null || { echo "### $d requests differ"; diff <(jq -c '[.method,.path,.status]' $G/$d/requests.jsonl) <(jq -c '[.method,.path,.status]' $R/$d/requests.jsonl) | head; }
  echo "--- $d checked"
done