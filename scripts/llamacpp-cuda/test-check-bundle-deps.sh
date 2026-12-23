#!/usr/bin/env bash
# Self-test for check-bundle-deps.sh, reproducing the b9861 defect: a binary
# that NEEDs libgomp.so.1 without the bundle shipping it must fail the gate,
# naming the library; shipping it in lib/ must pass. Needs cc and readelf.
#
# Usage: scripts/llamacpp-cuda/test-check-bundle-deps.sh
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/bundle/lib"
echo 'int lmforge_dep(void) { return 0; }' > "$work/dep.c"
echo 'int lmforge_dep(void); int main(void) { return lmforge_dep(); }' > "$work/main.c"
cc -shared -fPIC -Wl,-soname,libgomp.so.1 -o "$work/libgomp.so.1" "$work/dep.c"
cc -o "$work/bundle/llama-server" "$work/main.c" "$work/libgomp.so.1"

if out="$(bash "$here/check-bundle-deps.sh" "$work/bundle" 2>&1)"; then
  echo "FAIL: the gate passed a bundle that does not ship libgomp.so.1" >&2
  exit 1
fi
if ! grep -q "llama-server needs libgomp.so.1" <<<"$out"; then
  printf 'FAIL: the gate did not name the missing library:\n%s\n' "$out" >&2
  exit 1
fi
echo "rejected as expected: $(head -n 1 <<<"$out")"

cp "$work/libgomp.so.1" "$work/bundle/lib/"
bash "$here/check-bundle-deps.sh" "$work/bundle"

# A version symlink must resolve inside the bundle.
ln -s libgomp.so.1.0.0 "$work/bundle/lib/libgomp.so"
if out="$(bash "$here/check-bundle-deps.sh" "$work/bundle" 2>&1)"; then
  echo "FAIL: the gate passed a dangling symlink" >&2
  exit 1
fi
grep -q "lib/libgomp.so is a dangling symlink" <<<"$out" \
  || { printf 'FAIL: dangling symlink not named:\n%s\n' "$out" >&2; exit 1; }
echo "rejected as expected: $(head -n 1 <<<"$out")"
ln -sf libgomp.so.1 "$work/bundle/lib/libgomp.so"
bash "$here/check-bundle-deps.sh" "$work/bundle"
echo "check-bundle-deps self-test passed"
