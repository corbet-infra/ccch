#!/usr/bin/env bash
# Offline test of contrib/sccache/sccache-corbet: a client with no credential in sight (no AWS_SHARED_CREDENTIALS_FILE,
# no AWS_ACCESS_KEY_ID, no SCCACHE_CORBET_CRED_CMD) and without an explicit SCCACHE_S3_NO_CREDENTIALS=true never starts a
# server and runs the compiler directly, even when the cache answers; an already-running server is still used; an explicit
# SCCACHE_S3_NO_CREDENTIALS=true and a visible credential keep the old start-the-server path. A server that is up but never
# answers (the fault of 2026-12-20: sccache 0.18 panics in its request task for a compiler its mount namespace cannot see and
# leaves the client waiting for ever) costs one deadline and a clear message, then the compiler runs directly. A caller inside a sandbox
# (CSANDBOX_ACTIVE=1, or SCCACHE_CORBET_SANDBOXED=1) never starts the shared server, whatever credential it holds, because a server started
# there sees only the sandbox's paths and outlives it (the same fault by another route); it uses a server that answers and otherwise compiles
# directly with one line on stderr. Stubs for sccache
# and curl, a fake compiler, and a loopback listener for the running-server case; nothing leaves the machine.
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
# a server that is up and never answers (a request task that panicked)
[ -e "$T/hang" ] && exec sleep 30
exit 0
S
cat > "$t/bin/fake-cc" <<'S'
#!/usr/bin/env bash
printf 'compiler %s\n' "$*" >> "$T/calls"
S
cp "$t/bin/fake-cc" "$t/bin/fake-rustc"
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH"
# distinct ports per case, so no listener, stamp or server of one case leaks into another
P1=$(( 43400 + $$ % 500 )); P2=$(( P1 + 1 )); P3=$(( P1 + 2 )); P4=$(( P1 + 3 )); P5=$(( P1 + 4 )); P6=$(( P1 + 5 )); P7=$(( P1 + 6 )); P8=$(( P1 + 7 )); P9=$(( P1 + 8 ))
reset() { : > "$t/calls"; rm -f "$t/curl-up" "$t/hang" "$t/run"/sccache-corbet-*; }
runw() { # PORT [ENV=VAL]... -- ARGS...: the wrapper with every credential variable scrubbed, plus the given ones
  local port=$1; shift
  env -u AWS_SHARED_CREDENTIALS_FILE -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY -u SCCACHE_CORBET_CRED_CMD \
      -u SCCACHE_CORBET_PROFILE -u SCCACHE_S3_NO_CREDENTIALS -u CSANDBOX_ACTIVE -u SCCACHE_CORBET_SANDBOXED SCCACHE_SERVER_PORT="$port" "$@" bash "$wrapper" fake-cc -c foo.c -o foo.o
}
runx() { # PORT [ENV=VAL]... -- COMMAND ARGS...: the wrapper on COMMAND ARGS, credentials scrubbed, stderr into $t/err
  local port=$1; shift
  local vars=()
  while [ "$1" != -- ]; do vars+=("$1"); shift; done
  shift
  env -u AWS_SHARED_CREDENTIALS_FILE -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY -u SCCACHE_CORBET_CRED_CMD \
      -u SCCACHE_CORBET_PROFILE -u SCCACHE_S3_NO_CREDENTIALS -u CSANDBOX_ACTIVE -u SCCACHE_CORBET_SANDBOXED SCCACHE_SERVER_PORT="$port" "${vars[@]}" bash "$wrapper" "$@" 2> "$t/err"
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
cat > "$t/exp5" <<E
sccache fake-cc --version
sccache fake-cc -c foo.c -o foo.o
E
check "credential-less client still uses a running server (after one bounded check of the compiler)" "$t/exp5"

# 6. a running server that answers: a version query goes through it and its exit status is the wrapper's; a compile asks the compiler once, then not again for five minutes
reset
start_listener "$P6"
runx "$P6" -- fake-rustc -vV
printf 'sccache fake-rustc -vV\n' > "$t/exp6a"
check "a version query goes through a server that answers" "$t/exp6a"
reset
runx "$P6" -- fake-rustc --crate-name demo src/lib.rs
runx "$P6" -- fake-rustc --crate-name demo src/lib.rs
cat > "$t/exp6b" <<E
sccache fake-rustc -vV
sccache fake-rustc --crate-name demo src/lib.rs
sccache fake-rustc --crate-name demo src/lib.rs
E
check "a compile asks the compiler once, not on every call" "$t/exp6b"

# 7. a running server that never answers (the fault): a version query returns within the deadline, says why on stderr, and the compiler answers it directly;
#    the next calls for that compiler do not wait at all, a compile among them
reset; : > "$t/hang"
SECONDS=0
runx "$P6" SCCACHE_CORBET_PROBE_TIMEOUT=1 -- fake-rustc -vV
[ "$SECONDS" -lt 10 ] || { echo "FAIL: the probe took $SECONDS s against a silent server" >&2; exit 1; }
grep -q "gave no answer for .*fake-rustc within 1 s" "$t/err" || { echo "FAIL: no clear message on stderr:" >&2; cat "$t/err" >&2; exit 1; }
grep -q -- "--stop-server" "$t/err" || { echo "FAIL: the message does not name the way out" >&2; exit 1; }
cat > "$t/exp7a" <<E
sccache fake-rustc -vV
compiler -vV
E
check "a version query to a silent server returns within the deadline and the compiler answers it" "$t/exp7a"
: > "$t/calls"
SECONDS=0
runx "$P6" SCCACHE_CORBET_PROBE_TIMEOUT=1 -- fake-rustc -vV
runx "$P6" SCCACHE_CORBET_PROBE_TIMEOUT=1 -- fake-rustc --crate-name demo src/lib.rs
[ "$SECONDS" -lt 2 ] || { echo "FAIL: a call waited again after the server was found silent ($SECONDS s)" >&2; exit 1; }
cat > "$t/exp7b" <<E
compiler -vV
compiler --crate-name demo src/lib.rs
E
check "a compiler found blind is not asked again for a minute" "$t/exp7b"

# 8. a silent server and a compile with no earlier probe (the stamp gone): one deadline on the check, then the compiler runs directly
reset; : > "$t/hang"
SECONDS=0
runx "$P6" SCCACHE_CORBET_PROBE_TIMEOUT=1 -- fake-rustc --crate-name demo src/lib.rs
[ "$SECONDS" -lt 10 ] || { echo "FAIL: a compile waited $SECONDS s on a silent server" >&2; exit 1; }
cat > "$t/exp8" <<E
sccache fake-rustc -vV
compiler --crate-name demo src/lib.rs
E
check "a compile on a silent server runs directly after one bounded check" "$t/exp8"
grep -q "gave no answer" "$t/err" || { echo "FAIL: no message for the compile" >&2; exit 1; }
stop_listener

# 9. a sandboxed caller with no server on the port starts nothing: no cache probe, no --start-server, not even a call of sccache; the compiler runs directly
#    and the reason is on stderr once, not once per compile. Three routes to the start path in an unsandboxed caller (a credential file, an access key, the
#    explicit anonymous mode: the incident's route) are each closed.
for route in "AWS_ACCESS_KEY_ID=AKID AWS_SECRET_ACCESS_KEY=secret" "AWS_SHARED_CREDENTIALS_FILE=$t/creds" "SCCACHE_S3_NO_CREDENTIALS=true"; do
  reset; : > "$t/curl-up"; : > "$t/creds"
  # shellcheck disable=SC2086
  runx "$P7" CSANDBOX_ACTIVE=1 $route -- fake-cc -c foo.c -o foo.o
  printf 'compiler -c foo.c -o foo.o\n' > "$t/exp9"
  check "a sandboxed caller with no server starts nothing ($route)" "$t/exp9"
  grep -q "sandboxed, and no sccache server answers on port $P7" "$t/err" || { echo "FAIL: no message for the sandboxed caller:" >&2; cat "$t/err" >&2; exit 1; }
  grep -q -- "--start-server" "$t/err" || { echo "FAIL: the message does not name the way out" >&2; exit 1; }
  : > "$t/calls"
  runx "$P7" CSANDBOX_ACTIVE=1 $route -- fake-cc -c bar.c -o bar.o
  [ ! -s "$t/err" ] || { echo "FAIL: the second sandboxed call said it again:" >&2; cat "$t/err" >&2; exit 1; }
  printf 'compiler -c bar.c -o bar.o\n' > "$t/exp9b"
  check "a sandboxed caller says it once ($route)" "$t/exp9b"
done
# the other name of a sandbox, and a version query of a rustc: nothing starts either
reset; : > "$t/curl-up"
runx "$P7" SCCACHE_CORBET_SANDBOXED=1 SCCACHE_S3_NO_CREDENTIALS=true -- fake-rustc -vV
printf 'compiler -vV\n' > "$t/exp9c"
check "SCCACHE_CORBET_SANDBOXED=1 is a sandbox too" "$t/exp9c"

# 10. a sandboxed caller with a live server on the port uses it, as an unsandboxed one does (a server outside sees every path csandbox binds), and says nothing
reset; : > "$t/curl-up"
start_listener "$P8"
runx "$P8" CSANDBOX_ACTIVE=1 -- fake-cc -c foo.c -o foo.o
stop_listener
check "a sandboxed caller uses a server that answers (after one bounded check of the compiler)" "$t/exp5"
[ ! -s "$t/err" ] || { echo "FAIL: a sandboxed caller with a live server said something:" >&2; cat "$t/err" >&2; exit 1; }

# 11. outside a sandbox nothing changed: CSANDBOX_ACTIVE unset or not 1, an access key in sight, no server: probe, start, compile through sccache
for v in "" "CSANDBOX_ACTIVE=0" "SCCACHE_CORBET_SANDBOXED=0"; do
  reset; : > "$t/curl-up"
  runx "$P9" ${v:+"$v"} AWS_ACCESS_KEY_ID=AKID AWS_SECRET_ACCESS_KEY=secret -- fake-cc -c foo.c -o foo.o
  check "an unsandboxed caller still starts the server (${v:-no marker})" "$t/exp2"
  [ ! -s "$t/err" ] || { echo "FAIL: an unsandboxed caller said something:" >&2; cat "$t/err" >&2; exit 1; }
done

# 12. no coreutils `timeout` on the PATH (the macOS build clones have none): the deadline still holds, because the shell keeps it itself
reset; : > "$t/hang"
mkdir -p "$t/nt"
for tool in bash env sleep find cksum cut mkdir id rm cat; do ln -sf "$(command -v "$tool")" "$t/nt/$tool"; done
for stub in sccache curl fake-cc fake-rustc; do ln -sf "$t/bin/$stub" "$t/nt/$stub"; done
PATH="$t/nt" command -v timeout >/dev/null 2>&1 && { echo "FAIL: the reduced PATH still has timeout" >&2; exit 1; }
start_listener "$P6"
SECONDS=0
PATH="$t/nt" runx "$P6" SCCACHE_CORBET_PROBE_TIMEOUT=1 -- fake-rustc -vV
[ "$SECONDS" -lt 10 ] || { echo "FAIL: without timeout the probe took $SECONDS s against a silent server" >&2; exit 1; }
grep -q "gave no answer for .*fake-rustc within 1 s" "$t/err" || { echo "FAIL: no clear message without timeout:" >&2; cat "$t/err" >&2; exit 1; }
check "without timeout on the PATH a version query to a silent server returns within the deadline" "$t/exp7a"
# and a server that answers still gives the version query its own exit status
reset
PATH="$t/nt" runx "$P6" -- fake-rustc -vV
check "without timeout on the PATH a version query goes through a server that answers" "$t/exp6a"

# 13. no XDG_RUNTIME_DIR: the stamps go to a private ${TMPDIR}/sccache-corbet-<uid> created 0700, never to a predictable shared name;
#     a directory of that name that others can write is refused, and then no stamp is kept at all
runt() { # ARGS...: the wrapper without XDG_RUNTIME_DIR, TMPDIR=$t/tmp, a 1 s deadline, port P6, credentials scrubbed, stderr into $t/err
  env -u AWS_SHARED_CREDENTIALS_FILE -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY -u SCCACHE_CORBET_CRED_CMD -u SCCACHE_CORBET_PROFILE \
      -u SCCACHE_S3_NO_CREDENTIALS -u CSANDBOX_ACTIVE -u SCCACHE_CORBET_SANDBOXED -u XDG_RUNTIME_DIR \
      SCCACHE_SERVER_PORT="$P6" SCCACHE_CORBET_PROBE_TIMEOUT=1 TMPDIR="$t/tmp" bash "$wrapper" "$@" 2> "$t/err"
}
reset; : > "$t/hang"
mkdir -p "$t/tmp"
priv="$t/tmp/sccache-corbet-$(id -u)"
start_listener "$P6"
runt fake-rustc -vV
[ -d "$priv" ] || { echo "FAIL: no private stamp directory $priv" >&2; exit 1; }
[ "$(stat -c %a "$priv")" = 700 ] || { echo "FAIL: the stamp directory is $(stat -c %a "$priv"), not 700" >&2; exit 1; }
ls "$priv" | grep -q '^sccache-corbet-blind-' || { echo "FAIL: no blind stamp in the private directory" >&2; exit 1; }
echo "ok: without XDG_RUNTIME_DIR the stamps live in a private 0700 directory"
rm -rf "$priv"; mkdir -p "$priv"; chmod 0777 "$priv"
: > "$t/calls"
runt fake-rustc -vV
[ -z "$(ls -A "$priv")" ] || { echo "FAIL: a stamp was written into a directory others can write" >&2; exit 1; }
: > "$t/calls"
runt fake-rustc -vV
check "a stamp directory others can write is refused (each call pays its own bounded check)" "$t/exp7a"
stop_listener
