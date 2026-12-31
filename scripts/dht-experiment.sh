#!/usr/bin/env bash
# Measures how fast and reliable DHT lookups are over real Tor. This is a throwaway
# experiment: nothing in GitTorrent uses its code, which is in experiments/dht/.
#
#   scripts/dht-experiment.sh                 start 30 nodes, and try 100 lookups
#   scripts/dht-experiment.sh --nodes <number> --lookups <number>  the same, but smaller or larger
#
# It takes 10 to 30 minutes, and deletes the nodes' files at the end.
# docs/dht-experiment.md explains the results.
set -uo pipefail

cd "$(dirname -- "${BASH_SOURCE[0]}")/.." || exit 1
cd "$(pwd -P)" || exit 1
# The program has a folder of its own, so that nobody takes it for a release.
env -u CARGO_BUILD_TARGET cargo build --release --locked \
    --manifest-path experiments/dht/Cargo.toml --target-dir target/dht || exit 1
# What Tor keeps for the nodes takes up several hundred MB, and /tmp is often kept in
# memory. The program can't delete it if Ctrl+C stops it.
temp=$(mktemp -d -p "${TMPDIR:-/var/tmp}") || exit 1
trap 'rm -rf -- "$temp"' EXIT
TMPDIR=$temp target/dht/release/dht-experiment "$@"
