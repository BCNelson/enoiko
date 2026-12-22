#!/usr/bin/env bash
# Rebuild the committed plugin .wasm fixtures used by the plugin-runtime tests
# (src/infrastructure/services/plugins/runtime_test.rs).
#
# The generated artifacts ARE committed — like the vendored BLAKE3 module — so
# regular builds and `cargo test --features plugins` never need the wasm
# toolchain. Re-run this only when wasm/enoiko-plugin-hello/ changes, and
# commit the regenerated files. CI rebuilds them and fails on any diff.
#
# Requirements (one-time):
#   - the wasm32-unknown-unknown target. In the devenv this is provided by
#     `languages.rust.targets` in devenv.nix; otherwise:
#         rustup target add wasm32-unknown-unknown

set -euo pipefail
cd "$(dirname "$0")/.."

CRATE=wasm/enoiko-plugin-hello
OUT=tests/fixtures/plugins
# Pin the wasm build to the crate-local target dir. The devenv sets a global
# CARGO_TARGET_DIR (outside the repo) which would otherwise relocate the
# artifact away from the path below.
export CARGO_TARGET_DIR="$PWD/$CRATE/target"
ARTIFACT="$CRATE/target/wasm32-unknown-unknown/release/oxicloud_plugin_hello.wasm"

# Reproducibility: rebuilding these fixtures on any machine, on the pinned
# toolchain, must produce byte-identical output. Nothing enforces that yet —
# the `plugins` job in `.github/workflows/ci.yml` rebuilds them and says so
# explicitly ("no `git diff --exit-code` staleness check"). It CAN now, which
# it could not before 2026-12-18, because three things were wrong:
#
#   * only the crate directory was remapped, so `~/.cargo/registry` and the
#     rustup sysroot leaked into panic-location strings. The committed
#     fixtures carried `/Users/<name>/.cargo/...` — unreproducible anywhere
#     else by construction;
#   * the pin below was referenced by this comment and by ci.yml while the
#     file did not exist, so every local build used whatever rustc happened
#     to be default;
#   * cargo ran from the repo root, where rustup resolves the toolchain, so
#     even once the file existed it was ignored (see `build()`).
#
# The three remaps together leave zero machine-specific strings in the output
# — verify with `strings … | grep -cE '/Users/|/home/|\.rustup|\.cargo'`,
# which must print 0.
#
#   * `--remap-path-prefix` ×4 — crate dir, the SDK it depends on, cargo
#     registry, rustup sysroot.
#   * `CARGO_INCREMENTAL=0` — incremental artifacts are not bit-reproducible
#     across cache states.
#
# The Rust version is pinned in `wasm/enoiko-plugin-hello/rust-toolchain.toml`;
# keep it in sync with the action tag in ci.yml's `plugins` job. Bump both
# together, and regenerate the fixtures in the same commit — a toolchain bump
# changes every byte.
export CARGO_INCREMENTAL=0
SYSROOT="$(cd "$CRATE" && rustc --print sysroot)"
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$PWD/$CRATE=. --remap-path-prefix=$PWD/wasm/enoiko-plugin-sdk=../enoiko-plugin-sdk --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry=/registry --remap-path-prefix=$SYSROOT=/sysroot"

# Needs the wasm32-unknown-unknown target's std. In the devenv this comes from
# `languages.rust.targets` in devenv.nix; otherwise run
# `rustup target add wasm32-unknown-unknown`. cargo emits a clear "can't find
# crate for `std`" error below if it is missing.

mkdir -p "$OUT"

build() {
    local variant="$1"; shift
    echo "building $variant.wasm ${*:+(features: ${*#--features })}"
    # Run cargo FROM the crate directory, in a subshell. Rustup picks the
    # toolchain from the CURRENT DIRECTORY, not from `--manifest-path`, so
    # building from the repo root silently used the root's rustc and ignored
    # `$CRATE/rust-toolchain.toml` — which is the pin these fixtures'
    # reproducibility depends on. That cost six "modified" binaries with no
    # source change (1.96.1 → 1.100.1 grew each by 1–3 KB).
    #
    # Nothing moves: CARGO_TARGET_DIR is absolute, and $ARTIFACT / $OUT stay
    # repo-root-relative because the cd is scoped to the subshell.
    ( cd "$CRATE" && cargo build --target wasm32-unknown-unknown --release "$@" )
    cp "$ARTIFACT" "$OUT/$variant.wasm"
}

build hello
build panic      --features panic
build sleep      --features sleep
build net        --features net
build wrong_abi  --features wrong_abi
build omit_login --features omit_login
build calls      --features calls

echo "Built fixtures:"
ls -la "$OUT"/*.wasm | awk '{print "  " $9 " (" $5 " bytes)"}'
