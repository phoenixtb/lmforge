#!/usr/bin/env bash
# Prints the text of a GitHub release: docs/releases/<version>.md, with relative
# links turned into links to the tag. A pre-release (v1.2.3-rc.1) uses the text
# of its version. Fails when the text or one of its commands is missing.
set -euo pipefail
cd "$(dirname "$0")/../.."

tag="${1:?usage: release-notes.sh <tag>}"
notes="docs/releases/${tag%%-*}.md"
[ -f "$notes" ] || { echo "Missing $notes: write it before the tag" >&2; exit 1; }

for script in {install,uninstall}-{core,ui}.{sh,ps1}; do
    grep -q "releases/latest/download/$script" "$notes" ||
        { echo "$notes has no command for $script" >&2; exit 1; }
done
grep -q LMFORGE_UPGRADE "$notes" || { echo "$notes has no upgrade command" >&2; exit 1; }

tree="https://github.com/phoenixtb/lmforge/blob/$tag"
sed -E -e "s#\]\(\.\./\.\./#](${tree}/#g" \
       -e "s#\]\(\.\./#](${tree}/docs/#g" \
       -e "s#\]\(\./#](${tree}/docs/releases/#g" "$notes"
