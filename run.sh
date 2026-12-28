#!/bin/sh
# Build Tanks Manager if need be, and run it straight from the source tree.
SRC="$(cd "$(dirname "$0")" && pwd)" || exit 1
exec cargo run --release --quiet --manifest-path "$SRC/Cargo.toml" -- "$@"
