#!/usr/bin/env bash
# celler-fleet-sync: keep a Celler cache complete for a signed deployment set and bounded to what is retained.
# The retained roots: every store target the signed stable set names (wherever it sits in the set), the sets promoted before
# it (up to RETAIN_SETS sets with stable, from the publisher's promotion journal) and the package pins. A changed root set is
# realized and pushed (upstream-signed paths too: the cache must hold the WHOLE closure); an unchanged one is pushed again once
# a day, which refreshes the cache's retention clock. Then every path of every closure of stable and the pins must be served by
# the cache, else the run fails; an older set that no longer realizes is only a note.
#
# Environment:
#   STATE        state directory (also HOME): the retained lists, the last pushed id
#   CELLER_URL   the Celler API, e.g. http://127.0.0.1:8080
#   CELLER_NAME  the name the server gets in the client's login
#   CACHE        the cache to push to and check
#   ORIGIN       the publisher's origin: channels/stable.json, promotions/<generation>-<hex>.json, releases/<hex>.json
#   PINS         directory of pin files, each holding one store path in its first line
#   RETAIN_SETS  how many signed sets are retained, stable included
#   CREDENTIALS_DIRECTORY  holds push-token (as systemd gives it)
# Commands used from PATH: celler, jq, curl, nix-store, nix, find, sort, comm, sha256sum, stat, date.
set -euo pipefail
: "${STATE:?}" "${CELLER_URL:?}" "${CELLER_NAME:?}" "${CACHE:?}" "${ORIGIN:?}" "${PINS:?}" "${RETAIN_SETS:?}"

state=$STATE
export HOME=$state
# the API may still be coming up (the unit starts beside a restart of celler.service): wait up to 60 s before the first request
wait_api() {
  for _ in $(seq 1 30); do
    if curl -fsS --max-time 5 -o /dev/null "$1/$CACHE/nix-cache-info"; then return 0; fi
    sleep 2
  done
  echo "$2: the Celler API does not answer on $1" >&2
  return 1
}
# every store target a signed set names, wherever it sits (planes, boot roles); $2 limits it to these hosts (a JSON array, empty = all)
set_targets() {
  jq -r --argjson hosts "${2:-[]}" '.payload | @base64d | fromjson | .deploymentSet.hosts
    | to_entries | map(select(($hosts | length) == 0 or (.key as $h | $hosts | index($h)))) | map(.value)
    | [.. | objects | .target? | strings | select(startswith("/nix/store/"))] | unique | .[]' "$1"
}
set_id() { jq -r '.payload | @base64d | fromjson | .deploymentSetId' "$1"; }
wait_api "$CELLER_URL" celler-fleet-sync || exit 1
celler login "$CELLER_NAME" "$CELLER_URL" "$(cat "$CREDENTIALS_DIRECTORY/push-token")" >/dev/null
stable=$ORIGIN/channels/stable.json
stable_id=$(set_id "$stable")
[ -n "$stable_id" ] || { echo "celler-fleet-sync: the stable set has no id" >&2; exit 1; }
: > "$state/required.next"
: > "$state/history.next"
set_targets "$stable" >> "$state/required.next"
[ -s "$state/required.next" ] || { echo "celler-fleet-sync: the stable set names no artifact" >&2; exit 1; }
for pin in "$PINS"/*; do
  [ -f "$pin" ] || continue
  IFS= read -r p < "$pin" || continue
  case "$p" in /nix/store/*) printf '%s\n' "$p" >> "$state/required.next" ;; *) echo "celler-fleet-sync: pin $pin is not a store path" >&2 ;; esac
done
# the promotion journal (promotions/<20-digit generation>-<set hex>.json, newest first): the sets promoted before stable, distinct, up to RETAIN_SETS sets with stable
# (a file, not a process substitution: a failing listing must fail the unit, not read as an empty journal)
find "$ORIGIN"/promotions -maxdepth 1 -name '*.json' -printf '%f\n' | LC_ALL=C sort -r > "$state/journal"
kept=1
seen=" $stable_id "
while IFS= read -r record && [ "$kept" -lt "$RETAIN_SETS" ]; do
  hex=${record#*-}; hex=${hex%.json}
  case "$seen" in *" sha256:$hex "*) continue ;; esac
  seen="$seen sha256:$hex "
  release=$ORIGIN/releases/$hex.json
  [ -r "$release" ] || { echo "celler-fleet-sync: note: the promoted set $hex has no release file" >&2; continue; }
  set_targets "$release" >> "$state/history.next"
  kept=$((kept + 1))
done < "$state/journal"
sort -u -o "$state/required.next" "$state/required.next"
sort -u "$state/history.next" | comm -23 - "$state/required.next" > "$state/history.sorted"
mv -f "$state/required.next" "$state/required"
mv -f "$state/history.sorted" "$state/history"
rm -f "$state/history.next"

id=$(cat "$state/required" "$state/history" | sha256sum | cut -d' ' -f1)
last=$(cat "$state/last-id" 2>/dev/null || true)
stamp=$(stat -c %Y "$state/last-id" 2>/dev/null || echo 0)
age=$(( $(date +%s) - stamp ))
if [ "$id" != "$last" ] || [ "$age" -gt 86400 ]; then
  mapfile -t required < "$state/required"
  for r in "${required[@]}"; do nix-store -r "$r" >/dev/null; done
  roots=("${required[@]}")
  # an older set is best effort: a path this store no longer holds and cannot substitute is dropped with a note
  while IFS= read -r r; do
    if nix-store -r "$r" >/dev/null 2>&1; then roots+=("$r"); else echo "celler-fleet-sync: note: the older set's $r does not realize; not pushed" >&2; fi
  done < "$state/history"
  celler push -j 3 --ignore-upstream-cache-filter "$CELLER_NAME:$CACHE" "${roots[@]}"
  printf '%s' "$id" > "$state/last-id"
  echo "celler-fleet-sync: pushed ${#roots[@]} roots (stable $stable_id, $(wc -l < "$state/history") from older sets)"
else
  echo "celler-fleet-sync: the retained set is unchanged (stable $stable_id) and was pushed ${age}s ago"
fi

# completeness of stable and the pins, as the cache serves them
missing=0
: > "$state/missing"
while IFS= read -r r; do
  nix-store -qR "$r" | sort > "$state/want"
  nix --extra-experimental-features nix-command path-info -r --store "$CELLER_URL/$CACHE" "$r" 2>/dev/null | sort > "$state/have" || true
  n=$(comm -23 "$state/want" "$state/have" | tee -a "$state/missing" | wc -l)
  if [ "$n" -gt 0 ]; then echo "celler-fleet-sync: $n paths of $r are missing from the cache" >&2; missing=$((missing + n)); fi
done < "$state/required"
[ "$missing" -eq 0 ] || exit 1
echo "celler-fleet-sync: all roots complete"
