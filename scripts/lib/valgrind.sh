# shellcheck shell=bash
# valgrind_at DIR: valgrind unpacked at DIR, which it makes: one exact package, and no other version stands in for it.
# By its address: a host's own list has its release's only.
# Its program is DIR/usr/bin/valgrind, run with VALGRIND_LIB=DIR/usr/libexec/valgrind. For the counts (benches/count, benches/ask).
VALGRIND=1:3.22.0-0ubuntu3 VALGRIND_SHA256=744e081e5cf3d5c598b499dbb7d2250ea3f2869dde4a4d7b231fe6114f347d7d
valgrind_at() (
  mkdir -p "$1" && cd "$1" && curl -sSfL --max-time 120 -O "http://archive.ubuntu.com/ubuntu/pool/main/v/valgrind/valgrind_${VALGRIND#*:}_amd64.deb" \
    && echo "$VALGRIND_SHA256  $(echo ./*.deb)" | sha256sum -c - && dpkg -x ./*.deb .
)
