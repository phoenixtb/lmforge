# ADR-004: Linux NVIDIA CUDA variant pipeline

- **Status:** Accepted (2026-05-30); amended 2026-12 (self-containment gate, bundle revisions)
- **Follows:** [plan-v0.2.0-cuda-mtp](../archive/plan-v0.2.0-cuda-mtp.md) Phase C-1

## Context

Linux NVIDIA hosts previously used upstream Vulkan `llama.cpp` builds. Blackwell
(`sm_120`) and MTP speculative decoding need a CUDA path with pinned toolkit
versions and bundled runtime libraries.

## Decision

1. **Tarball delivery, not fat binary in release artifact.** `lmforge` release
   ships naked; `lmforge init` downloads `cuda12` (default) or opt-in `cuda13`
   from `variants-manifest.json` (SHA256-verified).

2. **Bundled libs + RPATH, not static cudart.** Each variant tarball ships
   `libcudart`, `libcublas`, `libcublasLt`, and all `llama.cpp` `.so` files
   under `lib/` with `RUNPATH=$ORIGIN/lib`. Only `libcuda.so.1` comes from the
   host driver.

   *Amendment (2026-12).* The b9861 bundle violated this: `libggml-base` and
   `libggml-cpu` need `libgomp.so.1`, which the build container provides but
   Ubuntu server and cloud images do not, so the engine exited 127 on first
   chat. The old gate ran `ldd` inside the build container, which proves
   "resolvable there", not "self-contained". Now:

   - `libgomp.so.1` is bundled in `lib/`, copied from the path the build's own
     objects resolve (redistribution: GCC Runtime Library Exception).
     `-DGGML_OPENMP=OFF` was rejected as a CPU-threading regression.
   - `scripts/llamacpp-cuda/check-bundle-deps.sh` is the gate. It reads every
     `NEEDED` entry with `readelf` and fails unless the library is shipped in
     `lib/` or is on the base-system allowlist: glibc family (`libc`, `libm`,
     `libdl`, `libpthread`, `librt`, `ld-linux-*`), `libstdc++.so.6`,
     `libgcc_s.so.1` and `libcuda.so.1`. CI self-tests it
     (`test-check-bundle-deps.sh`).
   - CMake's version symlinks (`libggml.so -> .so.0 -> .so.0.15.3`) are kept as
     links (`cp -P`); copying them with `-L` stored every llama.cpp library three
     times (b9861r2 cuda12: 1686 MB installed, r3: 1363 MB). The gate rejects a
     dangling or absolute link in `lib/`. Only regular files are stripped and
     patchelf'd, since some binutils replace a symlink with a copy.
   - `-DLLAMA_OPENSSL=OFF`, and `LLAMA_CURL` is no longer set (deprecated
     upstream). llama-server's built-in downloader would otherwise link the
     container's OpenSSL 1.1; LMForge never uses that downloader.
   - Upstream `cpu`/`vulkan` builds are not ours to bundle. A runtime guard
     (`engine::shared_libs`, Linux) runs `ldd` after every llama.cpp install and
     in `lmforge doctor`, and an engine exit caused by a missing library becomes
     a typed error with the distro package to install (ADR-003 amendment).

3. **Builder base:** `nvidia/cuda:12.8.1-devel-rockylinux8` (glibc 2.28) for
   broad distro compatibility.

4. **Hard ban:** CUDA 13.2 and 13.3 — confirmed GGUF corruption. CI refuses
   those matrix entries.

5. **Driver floors:** cuda12 ≥ r570.26; cuda13 ≥ r590.44.01. Below floor →
   Vulkan fallback, upgrade hint in `lmforge doctor`.

6. **Published objects are immutable; rebuilds get a new bundle id.**
   Released binaries pin each tarball's sha256, so replacing an object breaks
   every install of those releases. A rebuild for the same llama.cpp tag bumps
   `bundle_revision` in `scripts/llamacpp-cuda/variants.conf` and publishes as
   `<tag>r<N>` (e.g. `llamacpp/b9861r2/lmforge-llamacpp-b9861r2-cuda12-linux-x64.tar.gz`);
   `bundle-id.sh` derives the id, and `publish-r2.sh` and the CUDA workflow
   refuse to overwrite an existing key. The manifest's `bundle_revision`
   (absent = 1) is written into the tarball's `VERSION`; `install_variant`
   skips the download only when both `llamacpp_tag` and `bundle_revision`
   match, so an existing install fetches a rebuilt bundle once.

7. **Object storage:** Cloudflare R2 bucket `lmforge-engine-assets`, public via CDN subdomain (`cdn_base` in manifest). Decoupled from LMForge semver. See [R2-ENGINE-ASSETS.md](../engineering/R2-ENGINE-ASSETS.md).

## Consequences

- First `init` on NVIDIA Linux downloads ~1 GB (cuda12). Idempotent on re-run.
- Windows NVIDIA unchanged (upstream CUDA zips).
- macOS unchanged (oMLX only).
