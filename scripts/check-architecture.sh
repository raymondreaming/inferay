#!/usr/bin/env bash
set -euo pipefail
bun run format:check
bash scripts/check-native-boundaries.sh
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path native/rune/Cargo.toml --all-targets -- -D warnings
cargo test --workspace
bun run test:tear
cargo test --manifest-path native/rune/Cargo.toml
