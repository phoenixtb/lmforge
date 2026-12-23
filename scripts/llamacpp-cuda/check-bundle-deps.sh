#!/usr/bin/env bash
# Fail unless a staged CUDA bundle is self-contained (ADR-004).
#
# Every NEEDED entry of the llama-* binaries and of every bundled library must
# be shipped in <bundle>/lib or belong to the base-system allowlist: the glibc
# family, libstdc++, libgcc_s, and the NVIDIA driver's libcuda. Anything else
# (libgomp, OpenSSL, curl, ...) is a library a minimal host may not have.
#
# `ldd` inside the build container cannot prove this: it resolves against the
# container's own system libraries, which is how libgomp.so.1 slipped into
# the b9861 bundle unshipped. readelf reads the requirement, not its
# resolution on this machine.
#
# Usage: scripts/llamacpp-cuda/check-bundle-deps.sh <bundle_dir>
set -euo pipefail

dir="${1:?usage: check-bundle-deps.sh <bundle_dir>}"
command -v readelf >/dev/null || { echo "readelf required (binutils)" >&2; exit 2; }
readelf -h "$dir/llama-server" >/dev/null 2>&1 \
  || { echo "$dir/llama-server is missing or not an ELF file" >&2; exit 2; }

allowed_re='^(libc\.so\.6|libm\.so\.6|libdl\.so\.2|libpthread\.so\.0|librt\.so\.1|ld-linux-x86-64\.so\.2|ld-linux-aarch64\.so\.1|libstdc\+\+\.so\.6|libgcc_s\.so\.1|libcuda\.so\.1)$'

status=0
checked=0
shopt -s nullglob

# Version symlinks are kept as links (build-variant.sh copies with -P); each
# must resolve inside the bundle, or the loader finds nothing at runtime.
for link in "$dir"/lib/*; do
  [[ -L "$link" ]] || continue
  if [[ ! -e "$link" ]]; then
    echo "  lib/$(basename "$link") is a dangling symlink -> $(readlink "$link")" >&2
    status=1
  elif [[ "$(readlink "$link")" == /* ]]; then
    echo "  lib/$(basename "$link") points outside the bundle -> $(readlink "$link")" >&2
    status=1
  fi
done
for obj in "$dir"/llama-* "$dir"/lib/*.so*; do
  # Symlinks point at a file this loop already checks.
  [[ -f "$obj" && ! -L "$obj" ]] || continue
  checked=$((checked + 1))
  while read -r lib; do
    [[ -n "$lib" ]] || continue
    [[ -e "$dir/lib/$lib" ]] && continue
    [[ "$lib" =~ $allowed_re ]] && continue
    echo "  $(basename "$obj") needs $lib: not bundled and not in the base-system allowlist" >&2
    status=1
  done < <(readelf -d "$obj" 2>/dev/null | sed -n 's/.*(NEEDED).*\[\(.*\)\]$/\1/p')
done

if ((status)); then
  echo "Bundle $dir is not self-contained (see entries above)." >&2
  exit 1
fi
echo "Bundle dependency gate passed: $checked objects, every NEEDED entry bundled or allowlisted."
