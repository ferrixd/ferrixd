#!/bin/sh
# Download and verify a released ferrixd binary (x86_64 Linux, musl):
#   ci/upgrade/fetch-release.sh v1.9.1 old    →  old/ferrixd
# Needs `gh` with a token (GH_TOKEN) and sha256sum.
set -eu
tag="$1"
dest="$2"
asset=ferrixd-x86_64-unknown-linux-musl.tar.gz
mkdir -p "$dest"
gh release download "$tag" --repo "${GITHUB_REPOSITORY:-ferrixd/ferrixd}" \
  --pattern "$asset" --pattern "$asset.sha256" --dir "$dest" --clobber
(cd "$dest" && sha256sum -c "$asset.sha256" && tar xzf "$asset" && ./ferrixd --version)
