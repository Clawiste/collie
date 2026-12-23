#!/usr/bin/env bash
# The repo's checks, run by collie.toml's tasks and .githooks/pre-commit: `fmt` checks formatting
# and writes nothing, `format` applies it, `lint` runs every linter (`lint --no-fetch`: cargo-deny
# on its cached advisory database). Each runs all its tools and fails if any did.
# cargo's tools come from rust-toolchain.toml; the rest are pinned in .mise.toml and run through
# `mise exec`.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
export RUST_LOG="${RUST_LOG:-warn}" # taplo logs every file it finds at info

failed=0
check() {
  echo "==> $*"
  "$@" || failed=1
}
tool() {
  check mise exec -- "$@"
}
shells=(scripts/*.sh .githooks/pre-commit src/eco/xcode_launch.sh src/eco/xcode_launch_device.sh
  src/eco/xcode_sim_wide.sh)

case "${1:-}" in
  fmt)
    check cargo fmt --all --check
    tool taplo fmt --check
    tool markdownlint-cli2
    tool shfmt -d "${shells[@]}"
    tool editorconfig-checker
    ;;
  format)
    check cargo fmt --all
    tool taplo fmt
    tool markdownlint-cli2 --fix
    tool shfmt -w "${shells[@]}"
    ;;
  lint)
    deny=(check)
    if [ "${2:-}" = --no-fetch ]; then
      deny=(--offline check)
    fi
    check cargo clippy --all-targets --all-features --locked -- -D warnings
    check env RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features --locked
    tool cargo-deny "${deny[@]}"
    tool typos
    tool cspell --no-progress --no-summary --dot .
    tool shellcheck "${shells[@]}"
    tool actionlint
    tool taplo lint
    tool markdownlint-cli2
    ;;
  *)
    echo "usage: $0 fmt|format|lint [--no-fetch]" >&2
    exit 2
    ;;
esac
exit "$failed"
