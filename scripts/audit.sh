#!/bin/sh
# Fails on a known vulnerability in a dependency of the programs, the web app or the site, as the lock files have them.
# scripts/audit-ignore.txt holds the ones that are accepted, each until a day. Part of scripts/check.sh.
set -eu
cd "$(dirname "$0")/.."
version=0.23.0
tools=$HOME/.cache/temuku-tools
# The advisories come from GitHub for Rust and from npm for the web.
for url in https://github.com/rustsec/advisory-db https://registry.npmjs.org/-/ping; do
  if ! curl -fsSL -o /dev/null --max-time 20 "$url"; then
    echo "The audit of the dependencies did not run: $url does not answer. Connect to the network, or leave the audit out with SKIP_AUDIT=1." >&2
    exit 1
  fi
done
# One that ended counts again.
ignored=$(awk -v today="$(date +%F)" '!/^#/ && NF && $2 >= today { print "--ignore=" $1 }' scripts/audit-ignore.txt)
if [ "$("$tools/bin/cargo-audit" --version 2>/dev/null)" != "cargo-audit $version" ]; then
  cargo install --quiet --locked --root "$tools" "cargo-audit@$version"
fi
# shellcheck disable=SC2046
"$tools/bin/cargo-audit" audit $(echo "$ignored" | grep 'RUSTSEC-')
for dir in web site; do
  echo "$dir:"
  # shellcheck disable=SC2046
  (cd "$dir" && bun audit $(echo "$ignored" | grep 'GHSA-'))
done
