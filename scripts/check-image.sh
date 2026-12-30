#!/usr/bin/env bash
# Starts a server image as the README's quick start does and checks it as its user would: it becomes ready, names its
# revision, gives the README's first example its answers (scripts/verify), and another container on its volume has the data.
#
#   scripts/check-image.sh IMAGE PLATFORM REVISION     e.g. nrese linux/amd64 "$(git rev-parse HEAD)"
#
# Needs Docker, curl and Python 3.11; one at a time in a checkout. Another platform than the host's runs where Docker can emulate it.
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=lib/ns.sh
. scripts/lib/ns.sh
# shellcheck source=lib/smoke.sh
. scripts/lib/smoke.sh
[ $# -eq 3 ] || { sed -n '5p' "$0" >&2; exit 2; }
image=$1 platform=$2 revision=$3

name=$(ns_name "image-${platform##*/}" "$PWD")
trap 'ns_clean "$PWD" check-image > /dev/null' EXIT
ns_volume create "$name" "$PWD" check-image > /dev/null
ns_run_args "$name" "$PWD" check-image

# A new container on the volume, ready within three minutes: an emulated server takes longer.
start() {
  id=$(ns_docker run -d "${NS_ARGS[@]}" --platform "$platform" -p 127.0.0.1::8080 -v "$name:/var/lib/nrese/data" \
    -e NRESE_REASONING_MODE=owl2-dl -e NRESE_SHACL_GATE=enforce "$image")
  url=http://$(ns_docker port "$id" 8080/tcp) || { ns_docker logs "$id" >&2; fail "it ended"; }
  local until=$((SECONDS + 180))
  until curl -sf --max-time 5 -o /dev/null "$url/readyz"; do
    [ "$(ns_docker inspect -f '{{.State.Running}}' "$id")" = true ] || { ns_docker logs "$id" >&2; fail "it ended"; }
    [ "$SECONDS" -lt "$until" ] || { ns_docker logs "$id" >&2; fail "not ready within three minutes"; }
    sleep 1
  done
}

say "it starts"
start
say "it names its revision"
said=$(ns_docker exec "$id" nrese-server --version)
[[ $said == *"$revision"* ]] || fail "it says '$said', not $revision"
say "it answers the README's first example"
python3 scripts/verify/verify.py run --url "$url" scripts/verify/scenarios/first-example.toml || fail "the first example"
say "another container on its volume has the data"
ns_docker stop "$id" > /dev/null
ns_docker rm "$id" > /dev/null
start
rows=$(curl -sf --max-time 60 -H 'Accept: text/csv' "$url/dataset/query" \
  --data-urlencode 'query=SELECT ?x WHERE { ?x a <http://example.org/Animal> }' | tr -d '\r')
[ "$rows" = $'x\nhttp://example.org/oscar' ] || fail "it answers '$rows', not the one animal the example leaves"
echo "$image ($platform) is good"
