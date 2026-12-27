# shellcheck shell=bash
# What the smoke scripts (scripts/smoke-*.sh) share: the step counter, the failure line, a URL encoder.
step=0
say() { step=$((step + 1)); printf '%2d. %s\n' "$step" "$1"; }
fail() { printf 'FAILED: %s\n' "$1" >&2; exit 1; }
urlencode() {
  local text=$1 out="" i c
  for ((i = 0; i < ${#text}; i++)); do
    c=${text:i:1}
    case $c in
      [a-zA-Z0-9.~_-]) out+=$c ;;
      *) out+=$(printf '%%%02X' "'$c") ;;
    esac
  done
  printf '%s' "$out"
}
