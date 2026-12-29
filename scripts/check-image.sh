#!/usr/bin/env bash
# Starts a server image as the README's quick start does and checks it as its user would: it becomes ready, names its
# revision, gives the README's first example its answers (scripts/verify), and has the data after a restart.
#
#   scripts/check-image.sh IMAGE PLATFORM REVISION     e.g. nrese linux/amd64 "$(git rev-parse HEAD)"
#
# Needs Docker, curl and Python 3.11. Another platform than the host's runs where Docker can emulate it.
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=lib/ns.sh
. scripts/lib/ns.sh
# shellcheck source=lib/smoke.sh
. scripts/lib/smoke.sh
[ $# -eq 3 ] || { sed -n '5p' "$0" >&2; exit 2; }
image=$1 platform=$2 revision=$3

ns_run_args "$(ns_name "image-${platform##*/}" "$PWD")" "$PWD" check-image
id=$(ns_docker run -d "${NS_ARGS[@]}" --platform "$platform" -p 127.0.0.1::8080 \
  -e NRESE_REASONING_MODE=owl2-dl -e NRESE_SHACL_GATE=enforce "$image")
trap 'ns_docker rm -f -v "$id" > /dev/null' EXIT

# Its port changes with a restart. An emulated server takes longer.
ready() {
  for _ in $(seq 180); do
    url=http://$(ns_docker port "$id" 8080/tcp 2> /dev/null | head -n 1)
    ! curl -sf --max-time 5 -o /dev/null "$url/readyz" || return 0
    sleep 1
  done
  ns_docker logs "$id" >&2
  fail "$1"
}

say "it starts"
ready "not ready within three minutes"
say "it names its revision"
said=$(ns_docker exec "$id" nrese-server --version)
[[ $said == *"$revision"* ]] || fail "it says '$said', not $revision"
say "it answers the README's first example"
python3 scripts/verify/verify.py run --url "$url" scripts/verify/scenarios/first-example.toml || fail "the first example"
say "it has the data after a restart"
ns_docker restart "$id" > /dev/null
ready "not ready again after a restart"
rows=$(curl -sf --max-time 60 -H 'Accept: text/csv' "$url/dataset/query" \
  --data-urlencode 'query=SELECT ?x WHERE { ?x a <http://example.org/Animal> }' | tr -d '\r')
[ "$rows" = $'x\nhttp://example.org/oscar' ] || fail "it answers '$rows', not the one animal the example leaves"
echo "$image ($platform) is good"
