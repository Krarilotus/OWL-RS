# shellcheck shell=bash
# valgrind_at DIR: valgrind unpacked at DIR, which it makes: one exact package, and no other version stands in for it.
# Its program is DIR/usr/bin/valgrind, run with VALGRIND_LIB=DIR/usr/libexec/valgrind. For the counts (benches/count, benches/ask).
VALGRIND=1:3.22.0-0ubuntu3 VALGRIND_SHA256=744e081e5cf3d5c598b499dbb7d2250ea3f2869dde4a4d7b231fe6114f347d7d
valgrind_at() (
  mkdir -p "$1" && cd "$1" && timeout -k 10 120 apt-get download "valgrind=$VALGRIND" \
    && echo "$VALGRIND_SHA256  $(echo ./*.deb)" | sha256sum -c - && dpkg -x ./*.deb .
)
