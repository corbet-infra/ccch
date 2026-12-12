#!/usr/bin/env bash
# The behaviour of celler-fleet-sync.sh and celler-fleet-mirror.sh against a stub `celler`, `celler-mirror-push`, `nix-store`,
# `nix` and `curl` (jq, sort, comm, sha256sum, stat, date and sed are the real ones). The fixtures are a publisher origin with a
# signed stable set, a promotion journal and older releases, pin files and a publication request.
#   usage: celler-fleet.test.sh [SYNC_SCRIPT MIRROR_SCRIPT]       (default: the scripts next to this file)
#   CELLER_TEST_LOCAL, CELLER_TEST_REMOTE: the login names given to the two servers (default local, remote), for running the cases
#   against a script whose names are written in
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
sync=${1:-$here/celler-fleet-sync.sh}
mirror=${2:-$here/celler-fleet-mirror.sh}
local=${CELLER_TEST_LOCAL:-local}
remote=${CELLER_TEST_REMOTE:-remote}
root=$(mktemp -d)
rmtree() { [ ! -e "$1" ] || find "$1" -delete; }
trap 'rmtree "$root"' EXIT
bin=$root/bin
mkdir -p "$bin"

fail() { echo "FAIL: $*" >&2; exit 1; }
# `-F --`: the text is searched literally and can start with a dash
has() { grep -qF -- "$2" "$1" || { echo "--- $1:" >&2; cat "$1" >&2; fail "expected in $1: $2"; }; }
hasnt() { if grep -qF -- "$2" "$1"; then echo "--- $1:" >&2; cat "$1" >&2; fail "unexpected in $1: $2"; fi; }

stub() { printf '#!%s\n' "$BASH" > "$bin/$1"; cat >> "$bin/$1"; chmod +x "$bin/$1"; } # the build sandbox has no /usr/bin/env
stub curl <<'S'
printf 'curl %s\n' "$*" >> "$CALLS"
S
stub celler <<'S'
printf 'celler %s\n' "$*" >> "$CALLS"
S
stub celler-mirror-push <<'S'
printf 'celler-mirror-push %s\n' "$*" >> "$CALLS"
cat > "$FIX/mirror-push.stdin"
S
# nix-store -r P: fails for a path listed in $FIX/unrealizable; nix-store -qR P: P and the lines of $FIX/closure/<name of P>
stub nix-store <<'S'
case $1 in
  -r) printf 'realize %s\n' "$2" >> "$CALLS"; ! grep -qxF -- "$2" "$FIX/unrealizable" ;;
  -qR) printf '%s\n' "$2"; c=$FIX/closure/${2##*/}; [ ! -r "$c" ] || cat "$c" ;;
  *) echo "stub nix-store: unexpected: $*" >&2; exit 2 ;;
esac
S
# nix path-info -r --store URL P: everything the cache serves ($FIX/have)
stub nix <<'S'
printf 'nix %s\n' "$*" >> "$CALLS"
cat "$FIX/have"
S

set_file() { # set_file FILE ID HOSTS_JSON: a signed set whose payload is base64 JSON
  jq -n --arg id "$2" --argjson hosts "$3" '{payload: ({deploymentSetId: $id, deploymentSet: {hosts: $hosts}} | tojson | @base64)}' > "$1"
}
fixture() {
  FIX=$root/fix; rmtree "$FIX"; mkdir -p "$FIX/closure" "$FIX/origin/channels" "$FIX/origin/promotions" "$FIX/origin/releases" \
    "$FIX/pins" "$FIX/spool" "$FIX/state" "$FIX/cred"
  printf 'token\n' > "$FIX/cred/push-token"
  : > "$FIX/unrealizable"
  set_file "$FIX/origin/channels/stable.json" sha256:aaa \
    '{"h1": {"target": "/nix/store/1-h1"}, "h2": {"boot": {"target": "/nix/store/2-h2"}, "note": {"target": "not-a-store-path"}}}'
  : > "$FIX/origin/promotions/00000000000000000003-aaa.json"
  : > "$FIX/origin/promotions/00000000000000000002-bbb.json"
  : > "$FIX/origin/promotions/00000000000000000001-ccc.json"
  set_file "$FIX/origin/releases/bbb.json" sha256:bbb '{"h1": {"target": "/nix/store/3-old"}, "h2": {"target": "/nix/store/2-h2"}}'
  printf '/nix/store/4-pin\n' > "$FIX/pins/a"
  printf 'garbage\n' > "$FIX/pins/b"
  printf '/nix/store/5-dep\n' > "$FIX/closure/1-h1"
  printf '%s\n' /nix/store/1-h1 /nix/store/2-h2 /nix/store/3-old /nix/store/4-pin /nix/store/5-dep /nix/store/9-req > "$FIX/have"
}

n=0
# run SCRIPT [VAR=value...]: leaves $out, $err, $rc and the calls in $calls
run() {
  local script=$1; shift
  n=$((n + 1)); c=$root/case$n; mkdir -p "$c"
  out=$c/out; err=$c/err; calls=$c/calls; : > "$calls"
  set +e
  env PATH="$bin:$PATH" FIX="$FIX" CALLS="$calls" CREDENTIALS_DIRECTORY="$FIX/cred" STATE="$FIX/state" CACHE=fleet \
      CELLER_URL=http://127.0.0.1:8080 CELLER_NAME="$local" ORIGIN="$FIX/origin" PINS="$FIX/pins" RETAIN_SETS=2 \
      MIRROR_URL=https://mirror.example MIRROR_NAME="$remote" MIRROR_HOSTS='["h1"]' SPOOL="$FIX/spool" \
      "$@" bash "$script" > "$out" 2> "$err"
  rc=$?
  set -e
}
expect_rc() { [ "$rc" = "$1" ] || { cat "$err" >&2; fail "case $n: exit $rc, expected $1"; }; }

# ── sync ──
# 1. first pass: stable's targets and the pin are required, bbb (the set before stable) is history, ccc is beyond RETAIN_SETS=2;
#    everything is pushed, and the closures are complete
fixture
run "$sync"; expect_rc 0
has "$calls" "curl -fsS --max-time 5 -o /dev/null http://127.0.0.1:8080/fleet/nix-cache-info"
has "$calls" "celler login $local http://127.0.0.1:8080 token"
has "$calls" "celler push -j 3 --ignore-upstream-cache-filter $local:fleet /nix/store/1-h1 /nix/store/2-h2 /nix/store/4-pin /nix/store/3-old"
has "$out" "celler-fleet-sync: pushed 4 roots (stable sha256:aaa, 1 from older sets)"
has "$out" "celler-fleet-sync: all roots complete"
has "$err" "celler-fleet-sync: pin $FIX/pins/b is not a store path"
hasnt "$calls" "ccc"
[ "$(cat "$FIX/state/required")" = "$(printf '%s\n' /nix/store/1-h1 /nix/store/2-h2 /nix/store/4-pin)" ] || fail "case $n: required"
[ "$(cat "$FIX/state/history")" = "/nix/store/3-old" ] || fail "case $n: history"
has "$calls" "nix --extra-experimental-features nix-command path-info -r --store http://127.0.0.1:8080/fleet /nix/store/1-h1"

# 2. the same set again within a day: no push, still checked
run "$sync"; expect_rc 0
hasnt "$calls" "celler push"
has "$out" "the retained set is unchanged (stable sha256:aaa) and was pushed "
has "$out" "all roots complete"

# 3. RETAIN_SETS=3: ccc has no release file (a note); an older path that does not realize is dropped with a note
fixture
printf '/nix/store/3-old\n' > "$FIX/unrealizable"
run "$sync" RETAIN_SETS=3; expect_rc 0
has "$err" "celler-fleet-sync: note: the promoted set ccc has no release file"
has "$err" "celler-fleet-sync: note: the older set's /nix/store/3-old does not realize; not pushed"
has "$out" "pushed 3 roots (stable sha256:aaa, 1 from older sets)"

# 4. a dependency the cache does not serve: the run fails and names it
fixture
sed -i '/5-dep/d' "$FIX/have"
run "$sync"; expect_rc 1
has "$err" "celler-fleet-sync: 1 paths of /nix/store/1-h1 are missing from the cache"
has "$FIX/state/missing" "/nix/store/5-dep"

# 5. a stable set with an empty id, and one that names no artifact
fixture
# (an id that is missing altogether reads as "null" and passes this check: kept as it was)
set_file "$FIX/origin/channels/stable.json" "" '{"h1": {"target": "/nix/store/1-h1"}}'
run "$sync"; expect_rc 1
has "$err" "celler-fleet-sync: the stable set has no id"
fixture
set_file "$FIX/origin/channels/stable.json" sha256:aaa '{}'
rm "$FIX/pins/a"
run "$sync"; expect_rc 1
has "$err" "celler-fleet-sync: the stable set names no artifact"

# 6. a required path that does not realize fails the run
fixture
printf '/nix/store/2-h2\n' > "$FIX/unrealizable"
run "$sync"; expect_rc 1
hasnt "$calls" "celler push"

# ── mirror ──
# 7. no mirrored host: nothing to push, no login
fixture
run "$mirror" MIRROR_HOSTS='[]'; expect_rc 0
has "$out" "nothing to push"
[ ! -s "$calls" ] || fail "case $n: no call expected"

# 8. the mirrored host's targets and the request's store paths (other lines skipped, one not realizing dropped) are pushed
fixture
printf '%s\n' '/nix/store/9-req' 'rev 1234' '/nix/store/8-gone' > "$FIX/spool/request"
printf '/nix/store/8-gone\n' > "$FIX/unrealizable"
run "$mirror"; expect_rc 0
has "$calls" "curl -fsS --max-time 5 -o /dev/null https://mirror.example/fleet/nix-cache-info"
has "$calls" "celler login $remote https://mirror.example token"
has "$calls" "celler-mirror-push $remote:fleet"
[ "$(cat "$FIX/mirror-push.stdin")" = "$(printf '%s\n' /nix/store/1-h1 /nix/store/9-req)" ] || fail "case $n: pushed roots"
has "$err" "celler-fleet-mirror: note: the requested /nix/store/8-gone does not realize; not pushed"
has "$out" "celler-fleet-mirror: pushed 2 roots (pass 1, /nix/store/9-req)"
has "$out" "celler-fleet-mirror: all mirrored roots complete"
has "$calls" "nix --extra-experimental-features nix-command path-info -r --store https://mirror.example/fleet /nix/store/1-h1"
hasnt "$calls" "2-h2"

# 9. unchanged within a day: no push
run "$mirror"; expect_rc 0
hasnt "$calls" "celler-mirror-push"
has "$out" "celler-fleet-mirror: unchanged and pushed "

# 10. a dependency the mirror does not serve: the run fails
fixture
sed -i '/5-dep/d' "$FIX/have"
run "$mirror"; expect_rc 1
has "$err" "celler-fleet-mirror: 1 paths of /nix/store/1-h1 are missing from the"

# 11. the stable set names nothing for the mirrored hosts
fixture
run "$mirror" MIRROR_HOSTS='["h9"]'; expect_rc 1
has "$err" "celler-fleet-mirror: the stable set names no artifact for [\"h9\"]"

echo "celler-fleet.test.sh: $n cases passed"
