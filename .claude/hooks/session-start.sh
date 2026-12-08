#!/bin/bash
# Compiles the workspace's tests in the background when a Claude Code session
# starts, so the first cargo command is fast. It runs only where the session's
# environment sets BUILDPOOL_PREBUILD=1 (the buildpool cloud environment), and
# does nothing elsewhere, such as on the owner's machines or the EC2 worker.
set -euo pipefail

if [ "${BUILDPOOL_PREBUILD:-}" != "1" ]; then
  exit 0
fi

# Run in the background: the session starts without waiting for the build.
echo '{"async": true, "asyncTimeout": 1200000}'

cd "${CLAUDE_PROJECT_DIR:-.}"
mkdir -p target
# Cargo's own fingerprints skip what is already built, so a rerun on resume
# finishes in seconds. A cargo command started meanwhile waits for the lock.
cargo test --workspace --all-features --locked --no-run \
  > target/session-start-prebuild.log 2>&1
