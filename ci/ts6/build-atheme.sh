#!/bin/sh
# Build the Atheme services that ci/federation/interop.py ts6 links behind
# solanum, and install them under a prefix:
#   ci/ts6/build-atheme.sh "$PWD/atheme"
# The commit is that of the release v7.2.12; docs/reference/server-compatibility.md
# names it. Change both together.
# Needs git, a C compiler, make, pkg-config, gettext and the development files
# of OpenSSL. Atheme refuses to run as root.
set -eu
commit=937b61ee1a3b6117dd447a4922441872ee2d9b9d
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
git -C "$src" fetch --quiet --depth 1 https://github.com/atheme/atheme "$commit"
git -C "$src" checkout --quiet FETCH_HEAD
git -C "$src" submodule update --quiet --init --recursive --depth 1
cd "$src"
./configure --prefix="$prefix" --disable-nls --without-cracklib --without-ldap --without-pcre --without-perl
make -j"$(nproc)"
make install
echo "atheme $commit installed under $prefix"
