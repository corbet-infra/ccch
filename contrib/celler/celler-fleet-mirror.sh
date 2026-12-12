#!/usr/bin/env bash
# celler-fleet-mirror: push to a second Celler (the mirror) the closures of the hosts that read it first.
# Its roots: the store targets the signed stable set names for MIRROR_HOSTS, plus the request file of the last publication
# (SPOOL/request: store paths, best effort). A changed root set is pushed through celler-mirror-push (on PATH; the store paths
# arrive on stdin); an unchanged one is pushed again once a day. A request that replaces the request file during a pass gets
# another pass (three at most). Then every path of every root's closure must be served by the mirror, else the run fails.
#
# Environment:
#   STATE         state directory (also HOME): the last pushed id
#   MIRROR_URL    the mirror's Celler API (without the cache)
#   MIRROR_NAME   the name the mirror gets in the client's login
#   MIRROR_HOSTS  JSON array of the host names whose targets are mirrored; [] = nothing to push
#   CACHE         the cache on the mirror
#   ORIGIN        the publisher's origin (channels/stable.json)
#   SPOOL         directory of the publication's request file
#   CREDENTIALS_DIRECTORY  holds push-token (as systemd gives it)
# Commands used from PATH: celler, celler-mirror-push, jq, curl, nix-store, nix, sort, comm, sha256sum, stat, date, sed.
set -euo pipefail
: "${STATE:?}" "${MIRROR_URL:?}" "${MIRROR_NAME:?}" "${MIRROR_HOSTS:?}" "${CACHE:?}" "${ORIGIN:?}" "${SPOOL:?}"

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
mirror=$MIRROR_URL
hosts=$MIRROR_HOSTS
if [ "$hosts" = "[]" ]; then echo "celler-fleet-mirror: no host reads the mirror (MIRROR_HOSTS is empty): nothing to push"; exit 0; fi
wait_api "$mirror" celler-fleet-mirror || exit 1
celler login "$MIRROR_NAME" "$mirror" "$(cat "$CREDENTIALS_DIRECTORY/push-token")" >/dev/null
request=$SPOOL/request
request_id() { if [ -r "$request" ]; then sha256sum < "$request" | cut -d' ' -f1; fi; }
# a pass per request seen at its start: a publication that replaced the request during the push is picked up by the next pass (three at most; the 30-minute run covers the rest)
for pass in 1 2 3; do
  seen=$(request_id)
  mapfile -t roots < <(set_targets "$ORIGIN"/channels/stable.json "$hosts")
  [ "${#roots[@]}" -gt 0 ] || { echo "celler-fleet-mirror: the stable set names no artifact for $hosts" >&2; exit 1; }
  for r in "${roots[@]}"; do nix-store -r "$r" >/dev/null; done
  # the last publication's request: best effort (a path this store no longer holds and cannot substitute from the local Celler is dropped with a note)
  if [ -r "$request" ]; then
    while IFS= read -r r; do
      case "$r" in /nix/store/*) ;; *) continue ;; esac
      if nix-store -r "$r" >/dev/null 2>&1; then roots+=("$r"); else echo "celler-fleet-mirror: note: the requested $r does not realize; not pushed" >&2; fi
    done < "$request"
  fi
  id=$(printf '%s\n' "${roots[@]}" | sort -u | sha256sum | cut -d' ' -f1)
  last=$(cat "$state/mirror-last-id" 2>/dev/null || true)
  stamp=$(stat -c %Y "$state/mirror-last-id" 2>/dev/null || echo 0)
  age=$(( $(date +%s) - stamp ))
  if [ "$id" != "$last" ] || [ "$age" -gt 86400 ]; then
    printf '%s\n' "${roots[@]}" | sort -u | celler-mirror-push "$MIRROR_NAME:$CACHE"
    printf '%s' "$id" > "$state/mirror-last-id"
    echo "celler-fleet-mirror: pushed ${#roots[@]} roots (pass $pass, $(sed -n 1p "$request" 2>/dev/null || echo 'no request'))"
  else
    echo "celler-fleet-mirror: unchanged and pushed ${age}s ago"
  fi
  [ "$(request_id)" != "$seen" ] || break
  echo "celler-fleet-mirror: a newer mirror request arrived during pass $pass"
done
missing=0
for r in "${roots[@]}"; do
  nix-store -qR "$r" | sort > "$state/mirror-want"
  nix --extra-experimental-features nix-command path-info -r --store "$mirror/$CACHE" "$r" 2>/dev/null | sort > "$state/mirror-have" || true
  n=$(comm -23 "$state/mirror-want" "$state/mirror-have" | wc -l)
  if [ "$n" -gt 0 ]; then echo "celler-fleet-mirror: $n paths of $r are missing from the mirror" >&2; missing=$((missing + n)); fi
done
[ "$missing" -eq 0 ] || exit 1
echo "celler-fleet-mirror: all mirrored roots complete"
