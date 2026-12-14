#!/usr/bin/env bash
# Fail if zellij's real client os-input overrides a `ClientOsApi` method that
# `quiet::Quiet` does not forward.
#
# `Quiet` wraps `ClientOsInputOutput`. Every trait method with a default body
# compiles without an override, so when a zellij bump adds an override to the
# real implementation the compiler says nothing and `Quiet` silently falls
# back to the trait default (0.46 added four of them).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
dir=$(cd "$root" && cargo metadata --format-version 1 --locked 2>/dev/null \
  | python3 -I -c '
import json, os, sys
for p in json.load(sys.stdin)["packages"]:
    if p["name"] == "zellij-client":
        print(os.path.dirname(p["manifest_path"]))
        break
')
[[ -n $dir ]] || { echo "zellij-client not found in cargo metadata" >&2; exit 2; }

# Method names inside `impl ClientOsApi for ClientOsInputOutput { ... }`.
real=$(awk '
  /^impl ClientOsApi for ClientOsInputOutput/ { on = 1; next }
  on && /^}/ { exit }
  on && /^    fn [a-z_0-9]+/ { sub(/^    fn /, ""); sub(/[^a-z_0-9].*/, ""); print }
' "$dir/src/os_input_output.rs" | sort -u)
[[ -n $real ]] || { echo "found no methods in zellij-client's ClientOsInputOutput impl" >&2; exit 2; }

ours=$(awk '/^    fn [a-z_0-9]+/ { sub(/^    fn /, ""); sub(/[^a-z_0-9].*/, ""); print }' \
  "$root/crates/sint/src/zellij_embed/quiet.rs" | sort -u)

# Methods the real implementation overrides and Quiet does not mention.
missing=$(comm -23 <(printf '%s\n' "$real") <(printf '%s\n' "$ours") || true)
if [[ -n $missing ]]; then
  echo "quiet::Quiet does not forward these ClientOsInputOutput overrides:" >&2
  printf '  %s\n' $missing >&2
  exit 1
fi
echo "quiet::Quiet forwards all $(printf '%s\n' "$real" | wc -l) ClientOsInputOutput overrides"
