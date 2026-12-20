#!/usr/bin/env bash
# The file of a ccch release, made by the release run (`cidr release build`, product `ccch`): this repository's own
# crate (edge, play, sweep), compiled from the checked-out source as one static x86_64 Linux executable (musl, linked
# by the toolchain's own rust-lld), named ccch-v<version>-x86_64-unknown-linux-musl. The version and the output
# directory come from the release run; promotion adds SHA256SUMS. The consumer checks the binary it deploys.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)

package_version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
[ -n "$package_version" ] || { echo "Cargo.toml holds no version" >&2; exit 1; }
[ "$package_version" = "$CIDR_RELEASE_VERSION" ] || { echo "Cargo.toml says $package_version, the release run says $CIDR_RELEASE_VERSION" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cd "$root"
export CARGO_TARGET_DIR="$work/target"

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages: map every local prefix to a neutral one, so the binaries name no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for dir in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$dir" ] && remap+=(--remap-path-prefix="${dir%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols --cap-lints=warn ${remap[*]}"
# C parts of the dependencies (ring, the TLS library under rustls) are compiled by the host's C compiler, with the host's glibc
# headers, into objects that link against musl. So the glibc headers must not ask for anything only glibc has: no
# hardening that needs its runtime (fortify checks, stack protector), the C standard before C23 (whose headers rename
# string-conversion functions), and no large-file renaming (musl has no open64/fstat64 symbols, and off_t is 64 bits
# wide on x86_64 anyway).
export CC_x86_64_unknown_linux_musl=${CC_x86_64_unknown_linux_musl:-cc}
export NIX_HARDENING_ENABLE= # a Nix compiler wrapper adds the same hardening on its own
export CFLAGS_x86_64_unknown_linux_musl="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector -std=gnu17 -D_FILE_OFFSET_BITS=32 ${CFLAGS_x86_64_unknown_linux_musl:-}"
cargo build --locked --release --target "$target" --bin ccch

out="$CIDR_RELEASE_DIR/ccch-v${CIDR_RELEASE_VERSION}-$target"
install -m 0755 "$CARGO_TARGET_DIR/$target/release/ccch" "$out"
# The release file must be a static binary that runs anywhere, and answer with the released version.
file -b "$out" | grep -q 'static' || { echo "ccch is not statically linked: $(file -b "$out")" >&2; exit 1; }
if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in ccch" >&2; exit 1; fi
[ "$(env -i "$out" --version)" = "ccch $CIDR_RELEASE_VERSION" ] || { echo "ccch --version does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
