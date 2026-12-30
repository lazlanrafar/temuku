#!/bin/sh
# Every check before a push. Runs locally; there is no CI on GitHub.
set -eu
cd "$(dirname "$0")/.."
if [ "${SKIP_AUDIT:-}" = 1 ]; then echo "SKIP_AUDIT=1: the dependencies are not checked for known vulnerabilities" >&2; else scripts/audit.sh; fi
(cd web && bun install --frozen-lockfile && bun run check && bun test && bun run build)
(cd site && bun install --frozen-lockfile && bun test && bun run build)
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
for f in install/*.sh scripts/*.sh; do sh -n "$f"; done
docker run --rm -v "$PWD/install:/mnt:ro" koalaman/shellcheck:stable agent.sh hub.sh deployer.sh
echo "all checks passed (changes to the deployer also need scripts/test-deployer.sh)"
