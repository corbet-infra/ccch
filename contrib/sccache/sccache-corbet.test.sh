#!/usr/bin/env bash
# Offline test of contrib/sccache/sccache-corbet: a client with no credential in sight (no AWS_SHARED_CREDENTIALS_FILE,
# no AWS_ACCESS_KEY_ID, no SCCACHE_CORBET_CRED_CMD) and without an explicit SCCACHE_S3_NO_CREDENTIALS=true never starts a
# server and runs the compiler directly, even when the cache answers; an already-running server is still used; an explicit
# SCCACHE_S3_NO_CREDENTIALS=true and a visible credential keep the old start-the-server path. Stubs for sccache and curl, a
# fake compiler, and a loopback listener for the running-server case; nothing leaves the machine.
set -euo pipefail
wrapper=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/sccache-corbet
t=$(mktemp -d)
trap 'listener=${LISTENER:-}; [ -n "$listener" ] && kill "$listener" 2>/dev/null || true; rm -rf -- "$t"' EXIT
trap 'rc=$?; [ "$rc" = 0 ] || { echo "--- failed at line $LINENO; calls so far:"; cat "$t/calls" 2>/dev/null; }; exit $rc' ERR
mkdir -p "$t/bin" "$t/run"
export T="$t" XDG_RUNTIME_DIR="$t/run"
export SCCACHE_ENDPOINT="https://cache.invalid" SCCACHE_BUCKET="cache-test"
cat > "$t/bin/curl" <<'S'
#!/usr/bin/env bash
printf 'curl %s\n' "$*" >> "$T/calls"
[ -e "$T/curl-up" ]
S
cat > "$t/bin/sccache" <<'S'
#!/usr/bin/env bash
printf 'sccache %s\n' "$*" >> "$T/calls"
S
cat > "$t/bin/fake-cc" <<'S'
#!/usr/bin/env bash
printf 'compiler %s\n' "$*" >> "$T/calls"
S
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH"
# distinct ports per case, so no listener, stamp or server of one case leaks into another
P1=$(( 43400 + $$ % 500 )); P2=$(( P1 + 1 )); P3=$(( P1 + 2 )); P4=$(( P1 + 3 )); P5=$(( P1 + 4 ))
reset() { : > "$t/calls"; rm -f "$t/curl-up" "$t/run"/sccache-corbet-down-*; }
runw() { # PORT [ENV=VAL]... -- ARGS...: the wrapper with every credential variable scrubbed, plus the given ones
  local port=$1; shift
  env -u AWS_SHARED_CREDENTIALS_FILE -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY -u SCCACHE_CORBET_CRED_CMD \
      -u SCCACHE_CORBET_PROFILE -u SCCACHE_S3_NO_CREDENTIALS SCCACHE_SERVER_PORT="$port" "$@" bash "$wrapper" fake-cc -c foo.c -o foo.o
}
check() { # NAME EXPECTED_FILE
  diff -u "$2" "$t/calls" || { echo "FAIL: $1" >&2; exit 1; }
  echo "ok: $1"
}
start_listener() { # PORT
  python3 -m http.server "$1" --bind 127.0.0.1 >/dev/null 2>&1 &
  LISTENER=$!
  for _ in $(seq 1 100); do (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0; sleep 0.1; done
  echo "FAIL: listener on $1 never came up" >&2; exit 1
}
stop_listener() { kill "$LISTENER" 2>/dev/null || true; wait "$LISTENER" 2>/dev/null || true; LISTENER=; }

# 1. no credential, no explicit anonymous mode, cache reachable, no server: straight to the compiler, nothing started, not even probed
reset; : > "$t/curl-up"
runw "$P1"
printf 'compiler -c foo.c -o foo.o\n' > "$t/exp1"
check "credential-less client runs the compiler directly" "$t/exp1"

# 2. no credential but an explicit SCCACHE_S3_NO_CREDENTIALS=true: the old anonymous-reader path (probe, start, compile through sccache)
reset; : > "$t/curl-up"
runw "$P2" SCCACHE_S3_NO_CREDENTIALS=true
cat > "$t/exp2" <<E
curl -s -o /dev/null --max-time 3 -I https://cache.invalid/cache-test/.sccache_check
sccache --start-server
sccache fake-cc -c foo.c -o foo.o
E
check "explicit anonymous mode still starts a server" "$t/exp2"

# 3. a visible credential file: the normal path (probe, start, compile through sccache)
reset; : > "$t/curl-up"; : > "$t/creds"
runw "$P3" AWS_SHARED_CREDENTIALS_FILE="$t/creds"
check "credential-file client starts a server" "$t/exp2"

# 4. a visible access key id: the normal path as well
reset; : > "$t/curl-up"
runw "$P4" AWS_ACCESS_KEY_ID=AKID AWS_SECRET_ACCESS_KEY=secret
check "access-key client starts a server" "$t/exp2"

# 5. no credential, no explicit anonymous mode, but a server is already running: the hot path still uses it
reset; : > "$t/curl-up"
start_listener "$P5"
runw "$P5"
stop_listener
printf 'sccache fake-cc -c foo.c -o foo.o\n' > "$t/exp5"
check "credential-less client still uses a running server" "$t/exp5"
