#!/usr/bin/env bash
# Build one lmforge llama.cpp CUDA variant tarball inside the Rocky8 devel
# container. Called by build-local.sh (Docker on host) or CI workflow.
#
# Usage (inside container, repo mounted at /work):
#   bash scripts/llamacpp-cuda/build-variant.sh cuda12 b9351
#   bash scripts/llamacpp-cuda/build-variant.sh cuda13 b9351
#
# Outputs (<id> = bundle-id.sh <tag>, e.g. b9861r2):
#   dist/llamacpp/lmforge-llamacpp-<id>-<variant>-linux-x64.tar.gz
#   dist/llamacpp/lmforge-llamacpp-<id>-<variant>-linux-x64.tar.gz.sha256
set -euo pipefail

VARIANT="${1:?variant required: cuda12|cuda13}"
TAG="${2:?llama.cpp tag required, e.g. b9351}"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# CI sets GITHUB_WORKSPACE; local Docker mount uses /work or repo root.
WORK="${GITHUB_WORKSPACE:-$ROOT}"
cd "$WORK"

# shellcheck source=scripts/llamacpp-cuda/variants.conf
source "$WORK/scripts/llamacpp-cuda/variants.conf"
BUNDLE_ID="$(bash "$WORK/scripts/llamacpp-cuda/bundle-id.sh" "$TAG")"
BUNDLE_REVISION=1
[[ "$BUNDLE_ID" == "${TAG}r"* ]] && BUNDLE_REVISION="${BUNDLE_ID#"${TAG}"r}"

case "$VARIANT" in
  cuda12)
    CUDA="$variant_cuda12_cuda"
    ARCHS="$variant_cuda12_archs"
    CUDART_SO="$variant_cuda12_cudart_so"
    CUBLAS_SO="$variant_cuda12_cublas_so"
    CUBLASLT_SO="$variant_cuda12_cublaslt_so"
    DRIVER_MIN="$variant_cuda12_driver_min"
    ;;
  cuda13)
    CUDA="$variant_cuda13_cuda"
    ARCHS="$variant_cuda13_archs"
    CUDART_SO="$variant_cuda13_cudart_so"
    CUBLAS_SO="$variant_cuda13_cublas_so"
    CUBLASLT_SO="$variant_cuda13_cublaslt_so"
    DRIVER_MIN="$variant_cuda13_driver_min"
    ;;
  *)
    echo "Unknown variant: $VARIANT" >&2
    exit 2
    ;;
esac

case "$CUDA" in
  13.2*|13.3*)
    echo "CUDA $CUDA is forbidden (Unsloth GGUF corruption)." >&2
    exit 1
    ;;
esac

echo "== build-variant: $VARIANT tag=$TAG bundle=$BUNDLE_ID cuda=$CUDA archs=$ARCHS =="

# ── Toolchain (Rocky 8 + EPEL) ───────────────────────────────────────────────
set -euxo pipefail
dnf -y install dnf-plugins-core epel-release git
/usr/bin/crb enable 2>/dev/null \
  || dnf config-manager --set-enabled crb 2>/dev/null \
  || dnf config-manager --set-enabled powertools 2>/dev/null \
  || true
dnf clean expire-cache
dnf -y install \
  cmake ninja-build gcc-toolset-12 \
  binutils patchelf tar gzip findutils which ccache

test -f /usr/local/cuda/lib64/stubs/libcuda.so \
  || { echo "CUDA stubs/libcuda.so missing" >&2; exit 1; }
nvcc --version

ln -sfv /usr/local/cuda/lib64/stubs/libcuda.so /usr/lib64/libcuda.so
ln -sfv /usr/local/cuda/lib64/stubs/libcuda.so /usr/lib64/libcuda.so.1
ldconfig -n /usr/lib64 || true

# ── llama.cpp source ─────────────────────────────────────────────────────────
LLAMA_DIR="$WORK/.build/llama.cpp-$TAG"
rm -rf "$LLAMA_DIR"
git clone --depth 1 --branch "$TAG" https://github.com/ggml-org/llama.cpp.git "$LLAMA_DIR"

export CCACHE_DIR="${CCACHE_DIR:-$WORK/.ccache}"
export CCACHE_MAXSIZE="${CCACHE_MAXSIZE:-5G}"
mkdir -p "$CCACHE_DIR"

# ── Compile ──────────────────────────────────────────────────────────────────
# The toolset's enable script exists only inside the Rocky 8 build image.
# shellcheck disable=SC1091
source /opt/rh/gcc-toolset-12/enable
ccache -z || true

# LLAMA_BUILD_UI / LLAMA_USE_PREBUILT_UI = OFF: llama-server links a stub
# llama-ui with zero assets — LMForge only uses the headless API. With them ON
# (b9861+ default), the build downloads prebuilt web-UI assets from HF keyed
# by build number; our --depth 1 clone makes that number 1 → bucket "b1"
# missing → "latest" fallback → asset-manifest mismatch (missing loading.html)
# → hard build failure. Harmless no-ops on tags that predate tools/ui.
#
# LLAMA_OPENSSL=OFF: llama-server's own model downloader (vendored
# cpp-httplib) would link the build container's OpenSSL 1.1, which current
# distros no longer ship. LMForge downloads models itself and never passes
# -hf/--hf-repo, so the downloader is dead weight. LLAMA_CURL is deprecated
# upstream (a no-op since the cpp-httplib switch) and is not set.

cmake -S "$LLAMA_DIR" -B "$LLAMA_DIR/build" -G Ninja \
  -DGGML_CUDA=ON \
  -DGGML_NATIVE=OFF \
  -DLLAMA_BUILD_UI=OFF \
  -DLLAMA_USE_PREBUILT_UI=OFF \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
  -DLLAMA_OPENSSL=OFF \
  -DGGML_CUDA_FA_ALL_QUANTS=ON \
  -DCMAKE_CUDA_ARCHITECTURES="$ARCHS" \
  -DCMAKE_EXE_LINKER_FLAGS="-Wl,-rpath,'\$ORIGIN/lib'" \
  -DCMAKE_C_COMPILER_LAUNCHER=ccache \
  -DCMAKE_CXX_COMPILER_LAUNCHER=ccache \
  -DCMAKE_CUDA_COMPILER_LAUNCHER=ccache

# 16 GB hosts: cap parallelism to reduce OOM during nvcc.
JOBS="${LMFORGE_BUILD_JOBS:-$(nproc)}"
cmake --build "$LLAMA_DIR/build" -j"$JOBS" \
  --target llama-server llama-cli llama-bench llama-quantize
ccache -s || true

# ── Stage tarball ────────────────────────────────────────────────────────────
name="lmforge-llamacpp-${BUNDLE_ID}-${VARIANT}-linux-x64"
out="$WORK/dist/llamacpp/${name}"
mkdir -p "$out/lib" "$WORK/dist/llamacpp"

for bin in llama-server llama-cli llama-bench llama-quantize; do
  cp "$LLAMA_DIR/build/bin/${bin}" "$out/${bin}"
done

# -P keeps CMake's version symlinks (libggml.so -> .so.0 -> .so.0.15.3) as
# links; -L stored every library three times (~318 MB per cuda12 bundle).
for so in "$LLAMA_DIR/build/bin"/*.so "$LLAMA_DIR/build/bin"/*.so.*; do
  [ -e "$so" ] || continue
  cp -P "$so" "$out/lib/$(basename "$so")"
done

# Regular files only: some binutils versions replace a symlink with a
# stripped copy, which would undo the -P above.
find "$out" -maxdepth 2 -type f \( -name 'llama-*' -o -name '*.so*' \) \
  -exec strip {} + 2>/dev/null || true

for so in "$CUDART_SO" "$CUBLAS_SO" "$CUBLASLT_SO"; do
  src="$(find -L \
    /usr/local/cuda /usr/local/cuda-*/ /usr/lib64 /usr/lib \
    -name "${so}*" -type f 2>/dev/null | head -n 1 || true)"
  if [ -z "$src" ]; then
    echo "missing ${so} in CUDA toolkit paths" >&2
    exit 1
  fi
  echo "Bundling $(basename "$src") (from $src)"
  cp -L "$src" "$out/lib/$(basename "$src")"
  base="$(basename "$src")"
  if [ "$base" != "$so" ] && [ ! -e "$out/lib/$so" ]; then
    ln -s "$base" "$out/lib/$so"
  fi
done

nccl_src="$(find -L \
  /usr/local/cuda /usr/local/cuda-*/ /usr/lib64 /usr/lib \
  -name 'libnccl.so.2' -type f 2>/dev/null | head -n 1 || true)"
if [ -n "$nccl_src" ]; then
  echo "Bundling $(basename "$nccl_src") (from $nccl_src)"
  cp -L "$nccl_src" "$out/lib/$(basename "$nccl_src")"
elif grep -q 'libnccl.so.2' < <(ldd "$LLAMA_DIR/build/bin/llama-server" 2>/dev/null); then
  echo "llama-server links libnccl.so.2 but no libnccl found" >&2
  exit 1
fi

# Host-system libraries the build links but a minimal target lacks (Ubuntu
# server/cloud images ship no libgomp1). Copied from wherever the build's own
# objects resolve them, so the bundled file is the one they linked against.
# Redistribution: GCC Runtime Library Exception.
resolve_from_build() {
  local so path
  for so in "$LLAMA_DIR/build/bin"/*.so*; do
    path="$(ldd "$so" 2>/dev/null | awk -v l="$1" '$1 == l && $3 ~ /^\// { print $3; exit }')" || true
    if [ -n "$path" ]; then echo "$path"; return 0; fi
  done
  return 1
}
bundled_system_libs=(libgomp.so.1)
for sys_so in "${bundled_system_libs[@]}"; do
  src="$(resolve_from_build "$sys_so")" \
    || { echo "no build object resolves ${sys_so}; update the bundle list" >&2; exit 1; }
  echo "Bundling ${sys_so} (from $src)"
  cp -L "$src" "$out/lib/${sys_so}"
done

# '$ORIGIN' is a literal for the dynamic loader, not a shell variable.
for bin in llama-server llama-cli llama-bench llama-quantize; do
  # shellcheck disable=SC2016
  patchelf --set-rpath '$ORIGIN/lib' "$out/$bin"
done
for so in "$out"/lib/*.so "$out"/lib/*.so.*; do
  [[ -f "$so" && ! -L "$so" ]] || continue
  # shellcheck disable=SC2016
  patchelf --set-rpath '$ORIGIN' "$so" 2>/dev/null || true
done

cat > "$out/VERSION" <<EOF
llamacpp_tag=${TAG}
bundle_revision=${BUNDLE_REVISION}
cuda=${CUDA}
archs=${ARCHS}
driver_min=${DRIVER_MIN}
variant=${VARIANT}
EOF

# Self-containment gate (ADR-004): every NEEDED entry bundled or allowlisted.
bash "$WORK/scripts/llamacpp-cuda/check-bundle-deps.sh" "$out"

if LD_LIBRARY_PATH="$out/lib" ldd "$out/llama-server" \
    | grep -E '/(usr|opt)/.*lib(cublas|cudart)' >/dev/null; then
  echo "llama-server resolves cudart/cublas via system paths" >&2
  exit 1
fi

tar -czf "${out}.tar.gz" -C "$WORK/dist/llamacpp" "${name}"
sha256sum "${out}.tar.gz" | tee "${out}.tar.gz.sha256"

size_mb="$(du -m "${out}.tar.gz" | cut -f1)"
echo "tarball size = ${size_mb} MB"
if [ "$size_mb" -ge 1500 ]; then
  echo "tarball exceeds 1500 MB budget" >&2
  exit 1
fi

echo "== done: ${out}.tar.gz =="
