#!/bin/sh
# Build the solanum the TS6 bridge is tested against (ci/federation/interop.py
# ts6) and install it under a prefix:
#   ci/ts6/build-solanum.sh "$PWD/solanum"
# solanum has no releases; the commit is pinned here and named in
# docs/reference/server-compatibility.md. Change both together.
# Needs git, a C compiler, meson, ninja, flex, bison and the development
# files of OpenSSL, SQLite and libltdl. solanum refuses to run as root.
set -eu
commit=62bd42a18d9b72fecce0bc7140467cb9ee1ed0fe
prefix="$1"
case "$prefix" in
/*) ;;
*)
  echo "the prefix must be an absolute path" >&2
  exit 2
  ;;
esac
src="$(mktemp -d)"
trap 'rm -rf "$src"' EXIT
git -C "$src" init --quiet
git -C "$src" fetch --quiet --depth 1 https://github.com/solanum-ircd/solanum "$commit"
git -C "$src" checkout --quiet FETCH_HEAD
meson setup "$src/build" "$src" --prefix="$prefix" \
  -Dopenssl=enabled -Dmbedtls=disabled -Dgnutls=disabled
meson compile -C "$src/build"
meson install -C "$src/build" --quiet
echo "solanum $commit installed under $prefix"
