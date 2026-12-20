#!/usr/bin/env bash
# Offline test of contrib/kache/kache-corbet and contrib/kache/kache-toolchain-reset.
# Uses a stub kache executable and temporary store directories; no network access.
set -euo pipefail

dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
kache_corbet="$dir/kache-corbet"
kache_reset="$dir/kache-toolchain-reset"

t=$(mktemp -d)
trap 'find "$t" -depth -delete 2>/dev/null || true' EXIT
trap 'rc=$?; [ "$rc" = 0 ] || echo "--- failed at line $LINENO" >&2; exit $rc' ERR

mkdir -p "$t/bin" "$t/tmp" "$t/xdg"
cat > "$t/bin/kache" <<'STUB'
#!/usr/bin/env bash
for k in \
  AWS_CONFIG_FILE \
  CARGO_BUILD_TARGET_DIR \
  CARGO_TARGET_DIR \
  GITHUB_ACTIONS \
  GITLAB_CI \
  KACHE_CONFIG \
  KACHE_RUNTIME_DIR \
  KACHE_RUSTC_PATH_NORMALIZE
do
  if [ "${!k+x}" = x ]; then
    printf '%s=%s\n' "$k" "${!k}"
  else
    printf '%s=<UNSET>\n' "$k"
  fi
done
if [ -n "${KACHE_RUNTIME_DIR:-}" ] && [ -d "$KACHE_RUNTIME_DIR" ]; then
  printf 'KACHE_RUNTIME_DIR_EXISTS=yes\n'
else
  printf 'KACHE_RUNTIME_DIR_EXISTS=no\n'
fi
printf 'ARGC=%s\n' "$#"
i=1
for a in "$@"; do
  printf 'ARG[%s]=%s\n' "$i" "$a"
  i=$((i + 1))
done
STUB
chmod +x "$t/bin/kache"

# Run kache-corbet with every relevant environment variable scrubbed first.
run_corbet() {
  local vars=()
  while [ "$#" -gt 0 ] && [ "$1" != -- ]; do
    vars+=("$1")
    shift
  done
  shift
  env \
    -u CARGO_TARGET_DIR \
    -u CARGO_BUILD_TARGET_DIR \
    -u RUSTFLAGS \
    -u CARGO_ENCODED_RUSTFLAGS \
    -u CARGO_LLVM_COV \
    -u KACHE_RUNTIME_DIR \
    -u KACHE_RUSTC_PATH_NORMALIZE \
    -u GITHUB_RUN_ID \
    -u GITHUB_JOB \
    -u GITHUB_RUN_ATTEMPT \
    -u GITHUB_ACTIONS \
    -u GITLAB_CI \
    -u XDG_RUNTIME_DIR \
    -u TMPDIR \
    -u KACHE_CORBET_WRITE \
    -u KACHE_CONFIG \
    -u KACHE_CORBET_CONFIG \
    -u AWS_CONFIG_FILE \
    -u KACHE_CORBET_AWS_CONFIG \
    KACHE_BIN="$t/bin/kache" \
    "${vars[@]}" \
    bash "$kache_corbet" "$@"
}

assert_eq() {
  local name=$1 expected=$2 actual=$3
  diff -u "$expected" "$actual" || { echo "FAIL: $name" >&2; exit 1; }
  echo "ok: $name"
}

# 1. CI job: CARGO_TARGET_DIR and CARGO_BUILD_TARGET_DIR unset, job-scoped KACHE_RUNTIME_DIR created.
run_corbet \
  TMPDIR="$t/tmp" \
  GITHUB_RUN_ID=42 \
  GITHUB_JOB=build \
  GITHUB_RUN_ATTEMPT=2 \
  CARGO_TARGET_DIR=/tmp/x \
  CARGO_BUILD_TARGET_DIR=/tmp/y \
  -- rustc --crate-name demo src/lib.rs > "$t/out1"
cat > "$t/exp1" <<EOF
AWS_CONFIG_FILE=<UNSET>
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=<UNSET>
KACHE_RUNTIME_DIR=$t/tmp/kache-run/42-build-2
KACHE_RUSTC_PATH_NORMALIZE=<UNSET>
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=4
ARG[1]=rustc
ARG[2]=--crate-name
ARG[3]=demo
ARG[4]=src/lib.rs
EOF
assert_eq "CI job strips CARGO_* target vars and creates job runtime dir" "$t/exp1" "$t/out1"

# 2. KACHE_CORBET_WRITE=1 unsets GITHUB_ACTIONS and GITLAB_CI; without it both are preserved.
run_corbet \
  TMPDIR="$t/tmp" \
  GITHUB_RUN_ID=42 \
  GITHUB_JOB=build \
  GITHUB_RUN_ATTEMPT=2 \
  GITHUB_ACTIONS=true \
  GITLAB_CI=true \
  KACHE_CORBET_WRITE=1 \
  -- rustc -vV > "$t/out2a"
cat > "$t/exp2a" <<EOF
AWS_CONFIG_FILE=<UNSET>
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=<UNSET>
KACHE_RUNTIME_DIR=$t/tmp/kache-run/42-build-2
KACHE_RUSTC_PATH_NORMALIZE=<UNSET>
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=2
ARG[1]=rustc
ARG[2]=-vV
EOF
assert_eq "KACHE_CORBET_WRITE=1 unsets GITHUB_ACTIONS and GITLAB_CI" "$t/exp2a" "$t/out2a"

run_corbet \
  TMPDIR="$t/tmp" \
  GITHUB_RUN_ID=42 \
  GITHUB_JOB=build \
  GITHUB_RUN_ATTEMPT=2 \
  GITHUB_ACTIONS=true \
  GITLAB_CI=true \
  -- rustc -vV > "$t/out2b"
cat > "$t/exp2b" <<EOF
AWS_CONFIG_FILE=<UNSET>
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=true
GITLAB_CI=true
KACHE_CONFIG=<UNSET>
KACHE_RUNTIME_DIR=$t/tmp/kache-run/42-build-2
KACHE_RUSTC_PATH_NORMALIZE=<UNSET>
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=2
ARG[1]=rustc
ARG[2]=-vV
EOF
assert_eq "without KACHE_CORBET_WRITE=1 GITHUB_ACTIONS and GITLAB_CI are preserved" "$t/exp2b" "$t/out2b"

# 3. Coverage via arg -C instrument-coverage: sets KACHE_RUSTC_PATH_NORMALIZE=0 and appends -cov once.
run_corbet \
  TMPDIR="$t/tmp" \
  GITHUB_RUN_ID=42 \
  GITHUB_JOB=build \
  GITHUB_RUN_ATTEMPT=2 \
  -- rustc -C instrument-coverage src/lib.rs > "$t/out3a"
cat > "$t/exp3a" <<EOF
AWS_CONFIG_FILE=<UNSET>
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=<UNSET>
KACHE_RUNTIME_DIR=$t/tmp/kache-run/42-build-2-cov
KACHE_RUSTC_PATH_NORMALIZE=0
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=4
ARG[1]=rustc
ARG[2]=-C
ARG[3]=instrument-coverage
ARG[4]=src/lib.rs
EOF
assert_eq "coverage via arg appends -cov and sets KACHE_RUSTC_PATH_NORMALIZE=0" "$t/exp3a" "$t/out3a"

run_corbet \
  KACHE_RUNTIME_DIR="$t/tmp/custom-cov" \
  -- rustc -C instrument-coverage src/lib.rs > "$t/out3b"
cat > "$t/exp3b" <<EOF
AWS_CONFIG_FILE=<UNSET>
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=<UNSET>
KACHE_RUNTIME_DIR=$t/tmp/custom-cov
KACHE_RUSTC_PATH_NORMALIZE=0
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=4
ARG[1]=rustc
ARG[2]=-C
ARG[3]=instrument-coverage
ARG[4]=src/lib.rs
EOF
assert_eq "KACHE_RUNTIME_DIR ending in -cov does not get double -cov-cov" "$t/exp3b" "$t/out3b"

# 4. Coverage via CARGO_LLVM_COV=1 and via RUSTFLAGS="-C profile-generate".
run_corbet \
  TMPDIR="$t/tmp" \
  GITHUB_RUN_ID=42 \
  GITHUB_JOB=build \
  GITHUB_RUN_ATTEMPT=2 \
  CARGO_LLVM_COV=1 \
  -- rustc src/lib.rs > "$t/out4a"
cat > "$t/exp4a" <<EOF
AWS_CONFIG_FILE=<UNSET>
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=<UNSET>
KACHE_RUNTIME_DIR=$t/tmp/kache-run/42-build-2-cov
KACHE_RUSTC_PATH_NORMALIZE=0
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=2
ARG[1]=rustc
ARG[2]=src/lib.rs
EOF
assert_eq "coverage via CARGO_LLVM_COV=1 triggers -cov and KACHE_RUSTC_PATH_NORMALIZE=0" "$t/exp4a" "$t/out4a"

run_corbet \
  TMPDIR="$t/tmp" \
  GITHUB_RUN_ID=42 \
  GITHUB_JOB=build \
  GITHUB_RUN_ATTEMPT=2 \
  RUSTFLAGS="-C profile-generate" \
  -- rustc src/lib.rs > "$t/out4b"
assert_eq "coverage via RUSTFLAGS=-C profile-generate triggers -cov and KACHE_RUSTC_PATH_NORMALIZE=0" "$t/exp4a" "$t/out4b"

# 5. Workstation interactive fallback: GITHUB_RUN_ID unset, XDG_RUNTIME_DIR=$t/xdg.
uid=$(id -u)
run_corbet \
  XDG_RUNTIME_DIR="$t/xdg" \
  -- rustc -vV > "$t/out5"
cat > "$t/exp5" <<EOF
AWS_CONFIG_FILE=<UNSET>
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=<UNSET>
KACHE_RUNTIME_DIR=$t/xdg/kache-run/user-$uid
KACHE_RUSTC_PATH_NORMALIZE=<UNSET>
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=2
ARG[1]=rustc
ARG[2]=-vV
EOF
assert_eq "interactive fallback uses XDG_RUNTIME_DIR/kache-run/user-<uid>" "$t/exp5" "$t/out5"

# 6. Config indirection: populate when unset, do not overwrite when already set.
run_corbet \
  XDG_RUNTIME_DIR="$t/xdg" \
  KACHE_CORBET_CONFIG="$t/kache.toml" \
  KACHE_CORBET_AWS_CONFIG="$t/aws.ini" \
  -- rustc -vV > "$t/out6a"
cat > "$t/exp6a" <<EOF
AWS_CONFIG_FILE=$t/aws.ini
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=$t/kache.toml
KACHE_RUNTIME_DIR=$t/xdg/kache-run/user-$uid
KACHE_RUSTC_PATH_NORMALIZE=<UNSET>
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=2
ARG[1]=rustc
ARG[2]=-vV
EOF
assert_eq "KACHE_CORBET_CONFIG and KACHE_CORBET_AWS_CONFIG populate when unset" "$t/exp6a" "$t/out6a"

run_corbet \
  XDG_RUNTIME_DIR="$t/xdg" \
  KACHE_CONFIG="$t/explicit-kache.toml" \
  AWS_CONFIG_FILE="$t/explicit-aws.ini" \
  KACHE_CORBET_CONFIG="$t/kache.toml" \
  KACHE_CORBET_AWS_CONFIG="$t/aws.ini" \
  -- rustc -vV > "$t/out6b"
cat > "$t/exp6b" <<EOF
AWS_CONFIG_FILE=$t/explicit-aws.ini
CARGO_BUILD_TARGET_DIR=<UNSET>
CARGO_TARGET_DIR=<UNSET>
GITHUB_ACTIONS=<UNSET>
GITLAB_CI=<UNSET>
KACHE_CONFIG=$t/explicit-kache.toml
KACHE_RUNTIME_DIR=$t/xdg/kache-run/user-$uid
KACHE_RUSTC_PATH_NORMALIZE=<UNSET>
KACHE_RUNTIME_DIR_EXISTS=yes
ARGC=2
ARG[1]=rustc
ARG[2]=-vV
EOF
assert_eq "KACHE_CORBET_CONFIG and KACHE_CORBET_AWS_CONFIG do not overwrite explicit values" "$t/exp6b" "$t/out6b"

# 7. kache-toolchain-reset removes all 5 identity memo globs and preserves tree memos and other store files.
mkdir -p "$t/store/probes" "$t/store/unit-prune" "$t/bare"
for f in \
  rustc-ver-aaaa.txt \
  rustc-sysroot-bbbb.txt \
  rustc-cwd-cccc.txt \
  clippy-ver-dddd.txt \
  linker-ver-eeee.txt \
  tree-ffff.txt \
  tree-digests-gggg.txt \
  oversized-trees-hhhh.txt
do
  printf 'x' > "$t/store/probes/$f"
done
printf 'not a real index' > "$t/store/index.db"
printf 'keep' > "$t/store/unit-prune/stamp"

bash "$kache_reset" "$t/store"

for f in rustc-ver-aaaa.txt rustc-sysroot-bbbb.txt rustc-cwd-cccc.txt clippy-ver-dddd.txt linker-ver-eeee.txt; do
  [ ! -e "$t/store/probes/$f" ] || { echo "FAIL: identity memo left behind: $f" >&2; exit 1; }
done
for f in tree-ffff.txt tree-digests-gggg.txt oversized-trees-hhhh.txt; do
  [ -e "$t/store/probes/$f" ] || { echo "FAIL: tree memo removed: $f" >&2; exit 1; }
done
for f in index.db unit-prune/stamp; do
  [ -e "$t/store/$f" ] || { echo "FAIL: store file removed: $f" >&2; exit 1; }
done
echo "ok: kache-toolchain-reset drops the 5 identity memo globs and preserves tree memos and store files"

# 8. Store directory with no probes/ succeeds with exit 0.
bash "$kache_reset" "$t/bare"
echo "ok: kache-toolchain-reset succeeds on a store without probes/"

# 9. Zero arguments fails with exit code 2 and usage text on stderr.
rc=0
bash "$kache_reset" > "$t/reset-out" 2> "$t/reset-err" || rc=$?
[ "$rc" -eq 2 ] || { echo "FAIL: expected exit 2 with no args, got $rc" >&2; exit 1; }
[ ! -s "$t/reset-out" ] || { echo "FAIL: unexpected stdout on no-arg invocation" >&2; exit 1; }
grep -q '^usage: kache-toolchain-reset ' "$t/reset-err" || { echo "FAIL: missing usage text on stderr: $(cat "$t/reset-err")" >&2; exit 1; }
echo "ok: kache-toolchain-reset exits 2 with usage on stderr when given zero arguments"
