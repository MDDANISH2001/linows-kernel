#!/usr/bin/env bash
# Track B (customos-kernel) workstation setup. Run INSIDE WSL2 Ubuntu, not native
# Windows — see docs/architecture/m0-setup-guide.md (in the customOS repo) for why.
# Idempotent: safe to re-run. Deliberately separate from customOS's setup script
# per ADR-0006 — don't merge these even though they overlap.
set -euo pipefail

sudo apt-get update
sudo apt-get install -y build-essential clang llvm nasm gdb qemu-system-x86 ovmf mtools curl git

if ! command -v rustup >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none
fi
# shellcheck disable=SC1090
source "$HOME/.cargo/env"

cd "$(dirname "$0")/../.."
rustup show
rustup target add x86_64-unknown-uefi

cargo install cargo-deny --locked

echo "Track B dev environment ready. Run: cargo xtask check && cargo xtask qemu"
