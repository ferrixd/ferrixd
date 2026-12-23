#!/bin/sh
# Fetch the Rust SDK into vendor/, from its GitHub release. Run once after
# copying the template, and again after changing the version.
#
# Why not a normal dependency: ferrixd-plugin is not on crates.io, and cargo
# cannot use its repository directly (it has the SHA-256 object format).
set -eu
cd "$(dirname "$0")"
version=1.0.0
sha256=840a1ac069b236a8af8d4ddd794f3482afe55f1505ab2f1eaad6cdbe24374af2
url="https://github.com/ferrixd/ferrixd-plugin-sdk/releases/download/v$version/ferrixd-plugin-sdk-rust.crate"

mkdir -p vendor
curl -fsSL -o vendor/sdk.crate "$url"
if command -v sha256sum >/dev/null; then
  actual="$(sha256sum vendor/sdk.crate | cut -d' ' -f1)"
else
  actual="$(shasum -a 256 vendor/sdk.crate | cut -d' ' -f1)"
fi
if [ "$actual" != "$sha256" ]; then
  echo "setup.sh: the checksum of $url is $actual, expected $sha256" >&2
  rm vendor/sdk.crate
  exit 1
fi
tar xzf vendor/sdk.crate -C vendor
rm vendor/sdk.crate
echo "ferrixd-plugin $version is in vendor/"
