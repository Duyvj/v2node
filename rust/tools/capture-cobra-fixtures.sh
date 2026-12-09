#!/usr/bin/env bash
# Captures cobra's static texts from the Linux Go build into rust/app/fixtures/cobra/ (embedded by the Rust CLI).
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")/../.."
B=/root/v2node-ref/build_assets/v2node
F=rust/app/fixtures/cobra
mkdir -p "$F"
"$B" --help > "$F/root-help.txt"
"$B" server --help > "$F/server-help.txt"
"$B" version --help > "$F/version-help.txt"
"$B" completion --help > "$F/completion-help.txt"
"$B" help help > "$F/help-help.txt"
for sh in bash zsh fish powershell; do
  "$B" completion "$sh" --help > "$F/completion-$sh-help.txt"
  "$B" completion "$sh" > "$F/completion-$sh.txt"
  "$B" completion "$sh" --no-descriptions > "$F/completion-$sh-nodesc.txt"
done
"$B" help nosuchtopic 2> "$F/root-usage-noflags.txt" >/dev/null || true
"$B" --bogus 2> "$F/root-flag-error.txt" >/dev/null || true
ls -la "$F"
