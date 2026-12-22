#!/bin/sh
# Get a released ferrixd binary (x86_64 Linux) into a directory:
#   ci/upgrade/fetch-release.sh v1.9.1 old    →  old/ferrixd
# Downloads and verifies the published one (static musl). A release whose
# binaries are not up (yet) is built from its tag instead, so the checks that
# need it do not wait for them.
# Needs `gh` with a token (GH_TOKEN) and sha256sum; to build, git and cargo.
set -eu
tag="$1"
dest="$2"
repo="${GITHUB_REPOSITORY:-ferrixd/ferrixd}"
asset=ferrixd-x86_64-unknown-linux-musl.tar.gz
mkdir -p "$dest"
assets="$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')"
if printf '%s\n' "$assets" | grep -qx "$asset.sha256"; then
  gh release download "$tag" --repo "$repo" \
    --pattern "$asset" --pattern "$asset.sha256" --dir "$dest" --clobber
  (cd "$dest" && sha256sum -c "$asset.sha256" && tar xzf "$asset")
else
  echo "$tag has no $asset: building it from the tag"
  src="$(mktemp -d)"
  trap 'rm -rf "$src"' EXIT
  git clone --quiet --depth 1 --branch "$tag" "https://github.com/$repo" "$src"
  (cd "$src" && RUSTFLAGS="" cargo build --release --locked -p ferrixd)
  cp "$src/target/release/ferrixd" "$dest/ferrixd"
fi
"$dest/ferrixd" --version
