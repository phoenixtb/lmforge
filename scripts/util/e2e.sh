#!/usr/bin/env bash
# =============================================================================
#  LMForge — unified E2E runner (macOS / Linux)
#
#  One runner for every install source. Composes the shared lifecycle
#  (scripts/lib/e2e-lifecycle.sh) with optional UI install, asset verification,
#  and multi-model inference.
#
#  Full pre-release cycle (default for --source local):
#    clean (keep models) → build from current code → install locally (core + UI) →
#    install lifecycle → multi-model inference → uninstall (keep models),
#    unless --keep-install. Models are preserved by default; --purge-models wipes them.
#
#  Usage:
#    scripts/util/e2e.sh --source local                 # full pre-release cycle
#    scripts/util/e2e.sh --source release:v0.1.5 --keep-install
#    scripts/util/e2e.sh --source release:v0.1.5 --verify-assets --no-inference   # release smoke
#
#  Flags:
#    --source local|release[:TAG]   Install source (default: infer from env, else release:latest)
#    --inference | --no-inference   Run tests/multi_model_e2e.sh (default: on)
#    --thinking | --no-thinking     Run think_bench.py --assert reasoning gate after
#                                   inference (default: on). Validates ADR-007 fixes.
#    --no-burst | --burst           Low-memory inference mode: skip parallel /
#                                   co-resident probes, check all capabilities
#                                   sequentially. Default: auto — burst when total
#                                   RAM >= LMFORGE_E2E_BURST_MIN_GB (default 12),
#                                   else no-burst. An explicit flag disables auto.
#    --with-ui | --no-ui            Install + verify the desktop UI (default: on)
#    --verify-assets                Release only: check published assets + scripts match this checkout
#    --no-build                     Local only: reuse target/release binary (skip cargo build)
#    --keep-install                 Skip teardown — leave core (+UI) + models installed
#    --purge-models                 Wipe ~/.lmforge/models on clean AND teardown
#                                   (default: models are preserved across runs)
#    -h | --help
#
#  Teardown removes the binary/service/UI/autostart but KEEPS ~/.lmforge/models
#  unless --purge-models. --keep-install skips teardown entirely.
#  Exit code 0 = all steps passed.
# =============================================================================
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

SOURCE=""
INFERENCE=1
THINKING=1          # run the think_bench --assert regression gate after inference
WITH_UI=""          # empty = auto (on)
VERIFY_ASSETS=0
KEEP_INSTALL=0
PURGE_MODELS=0      # default: preserve ~/.lmforge/models across runs (avoid re-download)
DO_BUILD=1
NO_BURST="${NO_BURST:-0}"
BURST_EXPLICIT=0     # set when the user passes --burst/--no-burst (disables RAM auto-detect)
[[ -n "${NO_BURST_SET:-}" ]] && BURST_EXPLICIT=1

while (($#)); do
    case "$1" in
        --source)        SOURCE="${2:?--source requires local|release[:TAG]}"; shift ;;
        --source=*)      SOURCE="${1#*=}" ;;
        --inference)     INFERENCE=1 ;;
        --no-inference)  INFERENCE=0 ;;
        --thinking)      THINKING=1 ;;
        --no-thinking)   THINKING=0 ;;
        --no-burst)      NO_BURST=1; BURST_EXPLICIT=1 ;;
        --burst)         NO_BURST=0; BURST_EXPLICIT=1 ;;
        --with-ui)       WITH_UI=1 ;;
        --no-ui)         WITH_UI=0 ;;
        --verify-assets) VERIFY_ASSETS=1 ;;
        --no-build)      DO_BUILD=0 ;;
        --keep-install)  KEEP_INSTALL=1 ;;
        --purge-models)  PURGE_MODELS=1 ;;
        -h|--help)       sed -n '2,/^# ===/p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "Unknown flag: $1 (try --help)" >&2; exit 1 ;;
    esac
    shift
done

# ── Resolve install source → export LMFORGE_LOCAL_BIN or LMFORGE_VERSION ─────
KIND=""   # local | release
if [[ -z "$SOURCE" ]]; then
    if [[ -n "${LMFORGE_LOCAL_BIN:-}" ]]; then SOURCE="local"
    elif [[ -n "${LMFORGE_VERSION:-}" ]]; then SOURCE="release:${LMFORGE_VERSION}"
    else SOURCE="release:latest"; fi
fi

case "$SOURCE" in
    local)
        KIND="local"
        if (( ! DO_BUILD )); then
            BIN_PATH="${LMFORGE_LOCAL_BIN:-}"
            if [[ -z "$BIN_PATH" ]]; then
                if   [[ -x "$REPO_ROOT/target/release/lmforge" ]]; then BIN_PATH="$REPO_ROOT/target/release/lmforge"
                elif [[ -x "$REPO_ROOT/target/debug/lmforge"   ]]; then BIN_PATH="$REPO_ROOT/target/debug/lmforge"
                else echo "--no-build set but no binary found. Build: cargo build --release --bin lmforge" >&2; exit 1; fi
            fi
            BIN_PATH="$(cd "$(dirname "$BIN_PATH")" && pwd)/$(basename "$BIN_PATH")"
            export LMFORGE_LOCAL_BIN="$BIN_PATH"
        fi
        unset LMFORGE_VERSION 2>/dev/null || true
        ;;
    release|release:*|latest)
        KIND="release"
        local_tag="${SOURCE#release}"; local_tag="${local_tag#:}"
        [[ "$SOURCE" == "latest" ]] && local_tag="latest"
        [[ -z "$local_tag" ]] && local_tag="latest"
        if [[ "$local_tag" != "latest" ]]; then export LMFORGE_VERSION="$local_tag"; fi
        unset LMFORGE_LOCAL_BIN 2>/dev/null || true
        ;;
    *) echo "Bad --source: $SOURCE (want local|release[:TAG])" >&2; exit 1 ;;
esac

# UI default: on. --source local builds the UI from this checkout (tauri build)
# and installs it; --source release installs the published UI artifact.
[[ -z "$WITH_UI" ]] && WITH_UI=1

# ── Auto-select burst vs sequential from host RAM ────────────────────────────
# Co-residency (chat + embed loaded at once) needs enough free RAM for both
# models plus their KV/prefix caches AND the OS. On memory-tight hosts the
# orchestrator correctly evicts-then-loads (sequential), which would fail the
# burst-mode co-residency assertions — so default to --no-burst there unless the
# user forced a mode. Threshold (total GB) is overridable via env.
BURST_MIN_GB="${LMFORGE_E2E_BURST_MIN_GB:-12}"
detect_total_ram_gb() {
    if [[ -r /proc/meminfo ]]; then
        awk '/^MemTotal:/ { printf "%.1f", $2/1024/1024; exit }' /proc/meminfo
    elif command -v sysctl >/dev/null 2>&1 && sysctl -n hw.memsize >/dev/null 2>&1; then
        awk -v b="$(sysctl -n hw.memsize)" 'BEGIN { printf "%.1f", b/1024/1024/1024 }'
    else
        echo "0"
    fi
}
RAM_AUTO=""
if (( ! BURST_EXPLICIT )); then
    TOTAL_RAM_GB="$(detect_total_ram_gb)"
    if awk -v r="$TOTAL_RAM_GB" -v t="$BURST_MIN_GB" 'BEGIN { exit !(r > 0 && r < t) }'; then
        NO_BURST=1
        RAM_AUTO=" (auto: ${TOTAL_RAM_GB}GB < ${BURST_MIN_GB}GB; pass --burst to override)"
    fi
fi

# shellcheck source=../lib/e2e-lifecycle.sh
source "$REPO_ROOT/scripts/lib/e2e-lifecycle.sh"

echo "LMForge E2E — source=$SOURCE ui=$WITH_UI inference=$INFERENCE thinking=$THINKING burst=$(( ! NO_BURST ))${RAM_AUTO} verify=$VERIFY_ASSETS keep=$KEEP_INSTALL on $E2E_OS/$E2E_ARCH"

# ── Prime sudo for unattended native UI install (Linux) ──────────────────────
# The Linux UI ships as a native package (.rpm/.deb); installing it needs root,
# exactly like `dnf install`. Without priming, sudo would prompt mid-run — after
# the multi-minute build — and time out when nobody is at the keyboard. Cache the
# credential once upfront and keep it warm for the rest of the run.
if (( WITH_UI )) && [[ "$E2E_OS" == "Linux" && "$(id -u)" -ne 0 ]] \
    && command -v sudo >/dev/null 2>&1 && ! sudo -n true 2>/dev/null; then
    echo "  Native UI install needs root — priming sudo (cached for this run)…"
    if sudo -v; then
        ( while kill -0 "$$" 2>/dev/null; do sudo -n true 2>/dev/null; sleep 50; done ) &
        E2E_SUDO_KEEPALIVE=$!
        trap '[[ -n "${E2E_SUDO_KEEPALIVE:-}" ]] && kill "$E2E_SUDO_KEEPALIVE" 2>/dev/null || true' EXIT
    else
        echo "  sudo unavailable — native UI install will be skipped/fail." >&2
    fi
fi

# ── Asset verification (release only) ────────────────────────────────────────
if (( VERIFY_ASSETS )); then
    if [[ "$KIND" == "release" && "${LMFORGE_VERSION:-latest}" != "latest" ]]; then
        e2e_step "release scripts match repo" e2e_release_scripts_match
        e2e_step "release core binary"        e2e_release_core_binary
        e2e_step "release UI asset"           e2e_release_ui_asset
        e2e_step "ui runtime deps"            e2e_ui_runtime_deps
    else
        echo "  --verify-assets needs --source release:<tag> (skipped)"
    fi
fi

# ── Clean slate (any prior install: git script, dev symlink, …) ──────────────
# Default preserves ~/.lmforge/models so local iteration doesn't re-download GBs;
# --purge-models opts into a full wipe (models + config).
if (( PURGE_MODELS )); then
    e2e_step "full clean (incl. models)" e2e_full_clean
else
    e2e_step "clean (keep models)"       e2e_preclean
fi

# ── Build from current source (local only) ───────────────────────────────────
if [[ "$KIND" == "local" && $DO_BUILD -eq 1 ]]; then
    e2e_step "build (cargo release)" e2e_build_local
fi

# A failed local build must NOT silently fall through to install-core, which
# would then download a *release* binary and report a misleading "install-core
# PASS" for a --source local run. Abort loudly instead.
if [[ "$KIND" == "local" && ( -z "${LMFORGE_LOCAL_BIN:-}" || ! -x "${LMFORGE_LOCAL_BIN:-}" ) ]]; then
    echo ""
    echo "  local build unavailable (LMFORGE_LOCAL_BIN unset/not executable)."
    echo "  Refusing to install a release binary under --source local. Aborting."
    e2e_summary || true
    exit 1
fi

# ── Install + lifecycle ──────────────────────────────────────────────────────
e2e_step "install-core"         e2e_install_core
e2e_step "binary installed"     e2e_binary_installed
[[ "$KIND" == "release" ]] && e2e_step "core version matches tag" e2e_core_version_matches
e2e_step "health"               e2e_health_ok
e2e_step "sysinfo"              e2e_sysinfo_ok
e2e_step "dashboard"            e2e_dashboard_ok
e2e_step "service status"       e2e_service_status_ok
e2e_step "autostart registered" e2e_autostart_registered

if (( WITH_UI )); then
    if [[ "$KIND" == "local" ]]; then
        e2e_step "build+install UI (local)" e2e_install_ui_local
    else
        e2e_step "install-ui" e2e_install_ui
    fi
    e2e_step "ui installed" e2e_ui_installed
    e2e_step "ui launches"  e2e_ui_launches
    e2e_step "health after ui" e2e_health_ok
fi

# ── Inference ────────────────────────────────────────────────────────────────
if (( INFERENCE )); then
    e2e_step "engine preflight"      e2e_engine_preflight
    inf_args=()
    (( NO_BURST )) && inf_args+=(--no-burst)
    e2e_step "multi-model inference" e2e_inference ${inf_args[@]+"${inf_args[@]}"}
    (( THINKING )) && e2e_step "thinking gate" e2e_thinking
fi

# ── Teardown (removes install; models kept unless --purge-models) ────────────
if (( ! KEEP_INSTALL )); then
    (( WITH_UI )) && e2e_step "uninstall-ui" e2e_uninstall_ui
    if (( PURGE_MODELS )); then
        export E2E_PURGE=1
        e2e_step "uninstall-core (purge)" e2e_uninstall_core
    else
        export E2E_PURGE=0
        e2e_step "uninstall-core (keep models)" e2e_uninstall_core
    fi
    e2e_step "binary removed"     e2e_binary_removed
    e2e_step "daemon down"        e2e_daemon_down
    e2e_step "autostart removed"  e2e_autostart_removed
    (( PURGE_MODELS )) && e2e_step "data/models removed" e2e_data_removed
else
    echo ""
    echo "  --keep-install: leaving core (+UI) + models in place."
fi

e2e_summary || exit 1
exit 0
