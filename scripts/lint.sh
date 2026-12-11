#!/bin/sh
# Formatting and lint, as CI checks them. `sh scripts/lint.sh --fix`
# formats the code and applies clippy's fixes first.
set -eu
cd "$(dirname "$0")/.."

if [ "${1:-}" = "--fix" ]; then
  cargo fmt --all
  xcrun swift-format format --in-place --recursive gui
  cargo clippy --release --all-targets -p portal -p portal-proto --fix --allow-dirty --allow-staged
  cargo clippy --release --all-targets -p portal-guest --target aarch64-unknown-linux-musl --fix --allow-dirty --allow-staged
  cargo fmt --all
fi

cargo fmt --all --check
xcrun swift-format lint --strict --recursive gui
cargo clippy --release --all-targets -p portal -p portal-proto -- -D warnings
cargo clippy --release --all-targets -p portal-guest --target aarch64-unknown-linux-musl -- -D warnings
echo "lint: ok"
