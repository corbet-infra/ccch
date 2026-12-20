#!/usr/bin/env bash
# Offline self-test of contrib/wasm-pack-seed:
#   1. siphash13.py reproduces the two binary-install 0.4.1 reference hashes.
#   2. A loopback HTTP mirror seeds wasm-bindgen and wasm-opt into the exact hashed
#      directories, ignores unrelated tarball members, and forwards args to wasm-pack.
#   3. Without a Cargo.lock, wasm-pack still runs and nothing is seeded.
#   4. With an unreachable mirror or unset WASM_PACK_SEED_GH_BASE, wasm-pack still runs
#      and no broken empty cache directory is left behind.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
wrapper=$here/wasm-pack-seed
sip=$here/siphash13.py

t=$(mktemp -d)
srv_pid=""
cleanup() {
  if [ -n "$srv_pid" ]; then
    kill "$srv_pid" 2>/dev/null || true
    wait "$srv_pid" 2>/dev/null || true
  fi
  python3 -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$t"
}
trap cleanup EXIT
trap 'rc=$?; [ "$rc" = 0 ] || echo "FAIL at line $LINENO (rc=$rc)" >&2; exit "$rc"' ERR

bindgen_url='https://github.com/wasm-bindgen/wasm-bindgen/releases/download/0.2.129/wasm-bindgen-0.2.129-x86_64-unknown-linux-musl.tar.gz'
binaryen_url='https://github.com/WebAssembly/binaryen/releases/download/version_117/binaryen-version_117-x86_64-linux.tar.gz'
want_bindgen='9411bdb1a3e2bbb9'
want_binaryen='1ceaaea8b7b5f7e0'

# 1. SipHash-1-3 reference vectors.
got_bindgen=$(python3 "$sip" "$bindgen_url")
got_binaryen=$(python3 "$sip" "$binaryen_url")
[ "$got_bindgen" = "$want_bindgen" ] || { echo "FAIL: wasm-bindgen hash $got_bindgen != $want_bindgen" >&2; exit 1; }
[ "$got_binaryen" = "$want_binaryen" ] || { echo "FAIL: binaryen hash $got_binaryen != $want_binaryen" >&2; exit 1; }
echo "ok: siphash13 vectors match"

# Build synthetic tarballs under $t/mirror matching the GitHub URL paths.
bindgen_path=${bindgen_url#https://github.com/}
binaryen_path=${binaryen_url#https://github.com/}
mkdir -p \
  "$t/stage-bindgen/pkg" \
  "$t/stage-binaryen/binaryen-version_117/bin" \
  "$t/mirror/$(dirname "$bindgen_path")" \
  "$t/mirror/$(dirname "$binaryen_path")" \
  "$t/ws" \
  "$t/empty-ws"

printf '#!/bin/sh\necho wasm-bindgen-stub\n' > "$t/stage-bindgen/pkg/wasm-bindgen"
printf '#!/bin/sh\necho wasm-bindgen-test-runner-stub\n' > "$t/stage-bindgen/pkg/wasm-bindgen-test-runner"
printf 'ignored readme\n' > "$t/stage-bindgen/pkg/README.md"
chmod 0755 "$t/stage-bindgen/pkg/wasm-bindgen" "$t/stage-bindgen/pkg/wasm-bindgen-test-runner"
tar czf "$t/mirror/$bindgen_path" -C "$t/stage-bindgen" pkg

printf '#!/bin/sh\necho wasm-opt-stub\n' > "$t/stage-binaryen/binaryen-version_117/bin/wasm-opt"
printf 'ignored readme\n' > "$t/stage-binaryen/binaryen-version_117/README.md"
chmod 0755 "$t/stage-binaryen/binaryen-version_117/bin/wasm-opt"
tar czf "$t/mirror/$binaryen_path" -C "$t/stage-binaryen" binaryen-version_117

cat > "$t/ws/Cargo.lock" <<'EOF'
[[package]]
name = "wasm-bindgen"
version = "0.2.129"
EOF

cat > "$t/fake-wasm-pack" <<'EOF'
#!/usr/bin/env bash
# binaryen/releases/download/version_117/
printf 'fake-wasm-pack:%s\n' "$*"
EOF
chmod 0755 "$t/fake-wasm-pack"

# Start loopback Python HTTP server on an ephemeral port.
python3 - "$t/mirror" "$t/port" <<'PY' >/dev/null 2>&1 &
import functools, http.server, os, sys
root, port_file = sys.argv[1], sys.argv[2]
class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
h = functools.partial(QuietHandler, directory=root)
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), h)
tmp = port_file + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    f.write(str(srv.server_address[1]))
os.replace(tmp, port_file)
srv.serve_forever()
PY
srv_pid=$!

for _ in $(seq 1 100); do
  [ -s "$t/port" ] && break
  sleep 0.05
done
[ -s "$t/port" ] || { echo "FAIL: loopback HTTP server did not publish port" >&2; exit 1; }
port=$(cat "$t/port")

# 2. Seed hit via loopback mirror (with trailing slash to verify trimming).
mkdir -p "$t/cache-hit"
out=$(
  cd "$t/ws" &&
  WASM_PACK_REAL="$t/fake-wasm-pack" \
  WASM_PACK_CACHE="$t/cache-hit" \
  WASM_PACK_SEED_GH_BASE="http://127.0.0.1:$port/" \
  "$wrapper" build --dev
)
[ "$out" = "fake-wasm-pack:build --dev" ] || { echo "FAIL: unexpected stub output: $out" >&2; exit 1; }

diff -u "$t/stage-bindgen/pkg/wasm-bindgen" "$t/cache-hit/wasm-bindgen-$want_bindgen/wasm-bindgen"
diff -u "$t/stage-bindgen/pkg/wasm-bindgen-test-runner" "$t/cache-hit/wasm-bindgen-$want_bindgen/wasm-bindgen-test-runner"
diff -u "$t/stage-binaryen/binaryen-version_117/bin/wasm-opt" "$t/cache-hit/wasm-opt-$want_binaryen/bin/wasm-opt"

got_files=$(cd "$t/cache-hit" && find . -mindepth 1 ! -name '.seed.lock' -type f | LC_ALL=C sort)
want_files=$(printf '%s\n' \
  "./wasm-bindgen-$want_bindgen/wasm-bindgen" \
  "./wasm-bindgen-$want_bindgen/wasm-bindgen-test-runner" \
  "./wasm-opt-$want_binaryen/bin/wasm-opt" | LC_ALL=C sort)
[ "$got_files" = "$want_files" ] || {
  echo "FAIL: unexpected seeded files:" >&2
  printf 'got:\n%s\nwant:\n%s\n' "$got_files" "$want_files" >&2
  exit 1
}
echo "ok: loopback mirror seeds expected binaries and skips extra files"

# 3. No Cargo.lock: stub still runs, nothing seeded.
mkdir -p "$t/cache-nolock"
out=$(
  cd "$t/empty-ws" &&
  WASM_PACK_REAL="$t/fake-wasm-pack" \
  WASM_PACK_CACHE="$t/cache-nolock" \
  WASM_PACK_SEED_GH_BASE="http://127.0.0.1:$port" \
  "$wrapper" --version
)
[ "$out" = "fake-wasm-pack:--version" ] || { echo "FAIL: unexpected no-lock output: $out" >&2; exit 1; }
[ -z "$(find "$t/cache-nolock" -mindepth 1 ! -name '.seed.lock' -print -quit)" ] || {
  echo "FAIL: cache was modified without Cargo.lock" >&2
  exit 1
}
echo "ok: no Cargo.lock leaves cache unseeded and execs wasm-pack"

# 4a. Unreachable mirror (closed loopback port): stub still runs, no empty cache dir left behind.
closed_port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); p=s.getsockname()[1]; s.close(); print(p)')
mkdir -p "$t/cache-down"
out=$(
  cd "$t/ws" &&
  WASM_PACK_REAL="$t/fake-wasm-pack" \
  WASM_PACK_CACHE="$t/cache-down" \
  WASM_PACK_SEED_GH_BASE="http://127.0.0.1:$closed_port" \
  "$wrapper" build
)
[ "$out" = "fake-wasm-pack:build" ] || { echo "FAIL: unexpected closed-port output: $out" >&2; exit 1; }
[ -z "$(find "$t/cache-down" -mindepth 1 ! -name '.seed.lock' -print -quit)" ] || {
  echo "FAIL: unreachable mirror left files or directories in cache" >&2
  exit 1
}
echo "ok: unreachable mirror fails open and leaves no empty dir"

# 4b. Unset WASM_PACK_SEED_GH_BASE: stub still runs, no seeding attempted.
mkdir -p "$t/cache-unset"
out=$(
  cd "$t/ws" &&
  env -u WASM_PACK_SEED_GH_BASE \
  WASM_PACK_REAL="$t/fake-wasm-pack" \
  WASM_PACK_CACHE="$t/cache-unset" \
  "$wrapper" build
)
[ "$out" = "fake-wasm-pack:build" ] || { echo "FAIL: unexpected unset-base output: $out" >&2; exit 1; }
[ -z "$(find "$t/cache-unset" -mindepth 1 ! -name '.seed.lock' -print -quit)" ] || {
  echo "FAIL: unset WASM_PACK_SEED_GH_BASE left files or directories in cache" >&2
  exit 1
}
echo "ok: unset WASM_PACK_SEED_GH_BASE skips seeding and execs wasm-pack"
