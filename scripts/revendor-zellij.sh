#!/usr/bin/env bash
# Re-vendor zellij's CLI into crates/sint/src/zellij_embed/.
#
#   scripts/revendor-zellij.sh [VERSION]                  re-vendor (default: the pinned zellij-client version)
#   scripts/revendor-zellij.sh --check [VERSION]          fail if the vendored files differ from upstream + patches
#   scripts/revendor-zellij.sh --update-patches [VERSION] re-derive the patches from the files as they are now
#
# The embedded files are upstream zellij's `src/commands.rs` and the `main()`
# of `src/lib.rs`, rustfmt'd, plus two small patches in scripts/zellij-embed/.
# The patches carry every local edit (argv instead of process args, the
# `Quiet` wrapper, the exit) and use `@VERSION@` for the zellij version so they
# survive a bump. When a patch no longer applies, upstream moved a line we
# edit: fix the vendored file by hand, then run --update-patches.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
embed=$root/crates/sint/src/zellij_embed
patches=$root/scripts/zellij-embed

mode=vendor
case "${1:-}" in
  --check) mode=check; shift ;;
  --update-patches) mode=update; shift ;;
esac
ver=${1:-$(sed -n 's/^zellij-client = "=\(.*\)"/\1/p' "$root/crates/sint/Cargo.toml")}
[[ $ver =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "bad zellij version: '$ver'" >&2; exit 2; }

# Untrusted download: its own fresh directory, nothing from it is executed.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -sSfL "https://crates.io/api/v1/crates/zellij/$ver/download" -o "$work/z.crate"
tar -xzf "$work/z.crate" -C "$work"
up=$work/zellij-$ver/src

# upstream file -> our file; rustfmt over stdin so it does not chase `mod x;`.
declare -A map=([commands.rs]=commands.rs [lib.rs]=mod.rs)

pristine=$work/pristine
mkdir -p "$pristine"
for src in "${!map[@]}"; do
  rustfmt --edition 2021 <"$up/$src" >"$pristine/${map[$src]}"
done

if [[ $mode == update ]]; then
  for f in commands.rs mod.rs; do
    sed "s/v$ver/v@VERSION@/" "$embed/$f" >"$work/current-$f"
    # diff exits 1 when the files differ, which is the normal case.
    diff -u --label "$f" --label "$f" "$pristine/$f" "$work/current-$f" >"$patches/${f%.rs}.patch" || true
    echo "wrote scripts/zellij-embed/${f%.rs}.patch"
  done
  exit 0
fi

out=$work/out
mkdir -p "$out"
for f in commands.rs mod.rs; do
  cp "$pristine/$f" "$out/$f"
  patch -s --no-backup-if-mismatch -F3 "$out/$f" <"$patches/${f%.rs}.patch" \
    || { echo "scripts/zellij-embed/${f%.rs}.patch does not apply to zellij $ver" >&2; exit 1; }
  sed -i "s/@VERSION@/$ver/g" "$out/$f"
done

if [[ $mode == check ]]; then
  status=0
  for f in commands.rs mod.rs; do
    diff -u "$embed/$f" "$out/$f" || status=1
  done
  [[ $status == 0 ]] || { echo "zellij_embed is not upstream $ver + patches; run scripts/revendor-zellij.sh" >&2; exit 1; }
  echo "zellij_embed matches zellij $ver + patches"
else
  cp "$out/commands.rs" "$out/mod.rs" "$embed/"
  echo "vendored zellij $ver into crates/sint/src/zellij_embed/ (review the diff, then bump Cargo.toml and build)"
fi
