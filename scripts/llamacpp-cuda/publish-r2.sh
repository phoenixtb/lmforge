#!/usr/bin/env bash
# Upload llama.cpp CUDA tarballs to Cloudflare R2 and update variants-manifest.json.
#
# Prerequisites:
#   - aws CLI v2 (`apt install awscli` or pip install awscli)
#   - scripts/llamacpp-cuda/config.env with R2 credentials + CDN base
#
# Usage:
#   scripts/llamacpp-cuda/publish-r2.sh dist/llamacpp/lmforge-llamacpp-b9861r2-cuda12-linux-x64.tar.gz
#
# Refuses to replace an existing object: released lmforge binaries pin each
# object's sha256, so a rebuild publishes under a new bundle id (bundle-id.sh).
#   scripts/llamacpp-cuda/publish-r2.sh dist/llamacpp/*.tar.gz
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CONFIG="$ROOT/scripts/llamacpp-cuda/config.env"
if [[ -f "$CONFIG" ]]; then
  # shellcheck disable=SC1090
  source "$CONFIG"
fi

command -v aws >/dev/null || { echo "aws CLI required (S3-compatible upload to R2)" >&2; exit 1; }

: "${R2_ACCESS_KEY_ID:?Set R2_ACCESS_KEY_ID in config.env}"
: "${R2_SECRET_ACCESS_KEY:?Set R2_SECRET_ACCESS_KEY in config.env}"
: "${R2_BUCKET:?Set R2_BUCKET in config.env}"
: "${R2_ENDPOINT:?Set R2_ENDPOINT in config.env}"
: "${LMFORGE_ENGINE_CDN_BASE:?Set LMFORGE_ENGINE_CDN_BASE in config.env}"

export AWS_ACCESS_KEY_ID="$R2_ACCESS_KEY_ID"
export AWS_SECRET_ACCESS_KEY="$R2_SECRET_ACCESS_KEY"
export AWS_DEFAULT_REGION=auto

verify_r2_write_access() {
  local probe_key="llamacpp/_lmforge_upload_probe_$$"
  if ! echo "lmforge-r2-probe" | aws s3 cp - "s3://${R2_BUCKET}/${probe_key}" \
      --endpoint-url "$R2_ENDPOINT" >/dev/null 2>&1; then
    cat >&2 <<EOF
R2 upload preflight failed (AccessDenied on PutObject).

Your token can reach the bucket but cannot write. Fix in Cloudflare:

  R2 → Manage R2 API Tokens → Create API token
    Permission:  Object Read & Write  (NOT read-only)
    Scope:       Apply to specific buckets → lmforge-engine-assets

Paste the new Access Key ID + Secret into scripts/llamacpp-cuda/config.env
(R2_ACCESS_KEY_ID / R2_SECRET_ACCESS_KEY), then re-run this script.

Docs: docs/engineering/R2-ENGINE-ASSETS.md § "R2 API token"
EOF
    exit 1
  fi
  aws s3 rm "s3://${R2_BUCKET}/${probe_key}" --endpoint-url "$R2_ENDPOINT" >/dev/null 2>&1 || true
}

verify_r2_write_access

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <tarball> [tarball ...]" >&2
  exit 2
fi

for tarball in "$@"; do
  [[ -f "$tarball" ]] || { echo "missing: $tarball" >&2; exit 1; }
  base="$(basename "$tarball" .tar.gz)"
  if [[ ! "$base" =~ ^lmforge-llamacpp-(b[0-9]+(r[0-9]+)?)-(cuda12|cuda13)-linux-x64$ ]]; then
    echo "unexpected tarball name: $base" >&2
    exit 2
  fi
  bundle_id="${BASH_REMATCH[1]}"
  object_key="llamacpp/${bundle_id}/${base}.tar.gz"
  expected="$("$ROOT/scripts/llamacpp-cuda/bundle-id.sh" "${bundle_id%r*}")"
  if [[ "$bundle_id" != "$expected" ]]; then
    echo "$base is bundle $bundle_id, but variants.conf builds $expected: stale tarball?" >&2
    exit 2
  fi

  if aws s3api head-object --bucket "$R2_BUCKET" --key "$object_key" \
      --endpoint-url "$R2_ENDPOINT" >/dev/null 2>&1; then
    echo "refusing to overwrite s3://${R2_BUCKET}/${object_key}: released binaries pin its sha256." >&2
    echo "Bump bundle_revision in scripts/llamacpp-cuda/variants.conf and rebuild." >&2
    exit 1
  fi

  echo ""
  echo "Uploading $(basename "$tarball") → s3://${R2_BUCKET}/${object_key}"

  aws s3 cp "$tarball" "s3://${R2_BUCKET}/${object_key}" \
    --endpoint-url "$R2_ENDPOINT" \
    --content-type application/gzip \
    --cache-control "public, max-age=31536000, immutable"

  sha_file="${tarball}.sha256"
  if [[ -f "$sha_file" ]]; then
    aws s3 cp "$sha_file" "s3://${R2_BUCKET}/${object_key}.sha256" \
      --endpoint-url "$R2_ENDPOINT" \
      --content-type text/plain \
      --cache-control "public, max-age=31536000, immutable"
  fi

  public_url="${LMFORGE_ENGINE_CDN_BASE%/}/${object_key}"
  echo "  Public URL (after CDN setup): $public_url"
done

"$ROOT/scripts/llamacpp-cuda/update-manifest.sh" "$@"
echo ""
echo "Smoke-test download (after CDN is live):"
printf '  curl -fsSL -o /dev/null -w %%{http_code} "%s"\n' "${LMFORGE_ENGINE_CDN_BASE%/}/llamacpp/${bundle_id}/$(basename "$1")"
