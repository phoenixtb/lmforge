#!/usr/bin/env bash
# Print the bundle id for a llama.cpp tag: "<tag>" for the first build of a
# tag, "<tag>r<N>" for rebuild N (variants.conf `bundle_revision`, which
# applies only to `bundle_revision_tag`). The id names the tarball and its R2
# key, so a rebuild never replaces an object an older lmforge pins (ADR-004).
#
# Usage: scripts/llamacpp-cuda/bundle-id.sh <tag>   →  b9861r2
set -euo pipefail

tag="${1:?usage: bundle-id.sh <llama.cpp tag>}"
# shellcheck source=scripts/llamacpp-cuda/variants.conf
source "$(dirname "$0")/variants.conf"

rev=1
[[ "$tag" == "${bundle_revision_tag:-}" ]] && rev="${bundle_revision:-1}"
[[ "$rev" =~ ^[1-9][0-9]*$ ]] || { echo "bundle_revision must be a positive integer, got '$rev'" >&2; exit 2; }

if ((rev == 1)); then
  echo "$tag"
else
  echo "${tag}r${rev}"
fi
