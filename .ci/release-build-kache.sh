#!/usr/bin/env bash
# The files of a kache release, made by the release run (`cidr release build`, product `kache`): the third-party source
# pinned in kache/upstream.toml (one exact commit), the patches of kache/patches applied in file name order, and the two
# programs the fleet runs (`kache`, the client, and `kache-engine`) compiled as static x86_64 Linux executables (musl,
# linked by the toolchain's own rust-lld), named <program>-v<version>-x86_64-unknown-linux-musl. The version and the
# output directory come from the release run; promotion adds SHA256SUMS. Upstream's own test suite is its release gate
# and the patches carry their tests; the fleet's consumer checks the binary it deploys.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)

# The pins: plain `key = "value"` lines.
pin() { sed -n "s/^$2 = \"\\(.*\\)\"\$/\\1/p" "$root/kache/$1" | head -n 1; }
repository=$(pin upstream.toml repository)
commit=$(pin upstream.toml commit)
tag=$(pin upstream.toml tag)
package_version=$(pin pyproject.toml version)
[ -n "$repository" ] && [ -n "$commit" ] && [ -n "$tag" ] && [ -n "$package_version" ] || { echo "kache/upstream.toml or kache/pyproject.toml is incomplete" >&2; exit 1; }
[ "$package_version" = "$CIDR_RELEASE_VERSION" ] || { echo "kache/pyproject.toml says $package_version, the release run says $CIDR_RELEASE_VERSION" >&2; exit 1; }
# The release number is upstream's major.minor plus our patch counter (2.2.2 = upstream 2.2.0, the pinned tag, with patches);
# upstream does publish third digits of its own (v2.0.1, v2.1.1, v2.3.1, v2.5.1), only none for 2.2, so the number alone is
# not unique once the base moves to a minor that upstream patched; the marker in --version names the base and the patch count
# (moving the base is the kache-rebase-upstream record's question).
upstream_base=${tag#v}
[ "${package_version%.*}" = "${upstream_base%.*}" ] || { echo "the release number $package_version does not extend the pinned upstream tag $tag" >&2; exit 1; }
patch_count=$(ls "$root"/kache/patches/*.patch | wc -l)
expected_marker="kache $CIDR_RELEASE_VERSION (corbet build, upstream $upstream_base + $patch_count patches)"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Upstream at exactly the pinned commit: a fetch by commit, then the commit is read back (a branch or a tag is never trusted).
src="$work/src"
git init -q "$src"
git -C "$src" fetch -q --depth 1 "$repository" "$commit"
git -C "$src" checkout -q --detach FETCH_HEAD
[ "$(git -C "$src" rev-parse HEAD)" = "$commit" ] || { echo "the fetched source is not $commit" >&2; exit 1; }
upstream_version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$src/Cargo.toml" | head -n 1)
[ "v$upstream_version" = "$tag" ] || { echo "the pinned source says $upstream_version, kache/upstream.toml pins $tag" >&2; exit 1; }

# Our patches, in order; each one must apply to the tree the previous ones left.
patches=("$root"/kache/patches/*.patch)
[ -e "${patches[0]}" ] || { echo "kache/patches holds no patch" >&2; exit 1; }
for patch in "${patches[@]}"; do
  git -C "$src" apply --whitespace=nowarn "$patch" || { echo "cannot apply $(basename "$patch")" >&2; exit 1; }
done

# Upstream pins one exact compiler for its own CI; a release uses the toolchain of this run (any stable at or above the
# crate's rust-version), and upstream's `warnings = "deny"` must not turn a newer compiler's new lint into a failed release.
rm -f "$src/rust-toolchain.toml"
cd "$src"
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
# C parts of the dependencies (ring, zstd, sqlite, blake3) are compiled by the host's C compiler, with the host's glibc
# headers, into objects that link against musl. So the glibc headers must not ask for anything only glibc has: no
# hardening that needs its runtime (fortify checks, stack protector), the C standard before C23 (whose headers rename
# string-conversion functions), and no large-file renaming (sqlite3 defines _FILE_OFFSET_BITS=64 unless it is already
# set, and the headers then turn `open` into `open64`, `fstat` into `fstat64` and so on: musl has none of those symbols,
# and off_t is 64 bits wide on x86_64 anyway).
export CC_x86_64_unknown_linux_musl=${CC_x86_64_unknown_linux_musl:-cc}
export NIX_HARDENING_ENABLE= # a Nix compiler wrapper adds the same hardening on its own
export CFLAGS_x86_64_unknown_linux_musl="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector -std=gnu17 -D_FILE_OFFSET_BITS=32 ${CFLAGS_x86_64_unknown_linux_musl:-}"
cargo build --locked --release --target "$target" --bin kache --bin kache-engine

for bin in kache kache-engine; do
  out="$CIDR_RELEASE_DIR/$bin-v${CIDR_RELEASE_VERSION}-$target"
  install -m 0755 "$CARGO_TARGET_DIR/$target/release/$bin" "$out"
  # Each release file must be a static binary that runs anywhere, and the client must answer with the released version.
  file -b "$out" | grep -q 'static' || { echo "$bin is not statically linked: $(file -b "$out")" >&2; exit 1; }
  if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in $bin" >&2; exit 1; fi
done
# The client finds the engine beside itself under the plain name: run it from a staged copy of the pair.
mkdir -p "$work/stage/bin"
install -m 0755 "$CIDR_RELEASE_DIR/kache-v${CIDR_RELEASE_VERSION}-$target" "$work/stage/bin/kache"
install -m 0755 "$CIDR_RELEASE_DIR/kache-engine-v${CIDR_RELEASE_VERSION}-$target" "$work/stage/bin/kache-engine"
actual_version=$(env -i "$work/stage/bin/kache" --version | head -n 1)
[ "$actual_version" = "$expected_marker" ] || { echo "kache --version is '$actual_version', expected '$expected_marker'" >&2; exit 1; }
# Every patch must be in the programs that key and upload: one string each patch adds, read from the binary itself
# (0001 .. 0009 in file name order; 0010 only sets the release number; the fleet's own check of the deployed binary looks for the first three).
markers=(
  "rust-lld/rustc"
  "linux-crt-placements-v3"
  "idx_blobs_size"
  "nix_ldflags.v1"
  "reading unsigned, remote writes will be skipped"
  "anonymous here and on the daemon"
  "upload skipped in-process:"
  "file changed size while it was copied"
  "version query: running the compiler directly"
)
engine="$CIDR_RELEASE_DIR/kache-engine-v${CIDR_RELEASE_VERSION}-$target"
client="$CIDR_RELEASE_DIR/kache-v${CIDR_RELEASE_VERSION}-$target"
for marker in "${markers[@]}"; do
  grep -a -q -F -e "$marker" "$engine" "$client" || { echo "no release file carries the patch marker: $marker" >&2; exit 1; }
done
