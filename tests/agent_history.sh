#!/bin/sh
# Run only the pinned comparison, independent of the caller's working directory.
set -eu
cd "$(dirname "$0")/.."
exec cargo test --locked --test agent_history -- --nocapture
