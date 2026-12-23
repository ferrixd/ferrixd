#!/bin/sh
# Run the irctest conformance suite against a ferrixd binary and report:
#   ci/irctest/run.sh target/release/ferrixd irctest-run [pytest options…]
# The directory (new or empty) gets irctest itself, irctest-results.xml
# (JUnit), irctest-results.json and irctest-results.md. With
# FERRIXD_CASEMAPPING=rfc1459, the server uses that case mapping, and the
# files are called irctest-results-rfc1459.*. Exits 1 if a test
# fails that expected-failures.txt does not list.
# Needs git, python3 with venv, and faketime (without it the time-dependent
# tests wait in real time).
set -eu
casemapping="${FERRIXD_CASEMAPPING:-ascii}"
case "$casemapping" in
  ascii) name=irctest-results ;;
  rfc1459) name=irctest-results-rfc1459 ;;
  *) echo "FERRIXD_CASEMAPPING is ascii or rfc1459, not $casemapping" >&2; exit 2 ;;
esac
# irctest has no releases; this is the version ferrixd is tested with. Move
# it deliberately: a newer one can bring tests of newer specifications.
commit=5eb58072cdc88a9825eeb6e2725d824a85f6123e
here="$(cd "$(dirname "$0")" && pwd)"
bin="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
mkdir -p "$2"
out="$(cd "$2" && pwd)"
shift 2
if [ -n "$(ls -A "$out")" ]; then
  echo "$out is not empty" >&2
  exit 2
fi

git init --quiet "$out/irctest"
cd "$out/irctest"
git fetch --quiet --depth 1 https://github.com/progval/irctest "$commit"
git checkout --quiet FETCH_HEAD
python3 -m venv "$out/venv"
"$out/venv/bin/pip" install --quiet -r requirements.txt pytest-xdist
"$out/venv/bin/pip" install --quiet --require-hashes -r "$here/requirements.txt"
cp "$here/ferrixd.py" irctest/controllers/ferrixd.py

# ServicesLinksTestCase expects a separate services server linked as
# My.Little.Services; ferrixd's services are built in, so that topology
# does not exist.
marks='not implementation-specific and not deprecated'
tests='not ServicesLinksTestCase'
# The WebSocket tests' client would send its connections to a proxy.
unset HTTP_PROXY HTTPS_PROXY http_proxy https_proxy ALL_PROXY all_proxy
selection="-m '$marks' -k '$tests'${*:+ $*}"
set -- --controller irctest.controllers.ferrixd -m "$marks" -k "$tests" -p no:cacheprovider "$@"
# With -n, pytest does not say how many tests the selection leaves out.
"$out/venv/bin/python" -m pytest "$@" -n 0 --collect-only -q > "$out/collected.log" 2>&1 || true
# 1 means that tests failed, which compare.py judges. Anything else (an
# interrupted run, an error in pytest) leaves an incomplete report.
status=0
FERRIXD_BIN="$bin" FERRIXD_CASEMAPPING="$casemapping" "$out/venv/bin/python" -m pytest \
  --junitxml="$out/$name.xml" -q "$@" \
  > "$out/pytest.log" 2>&1 || status=$?
tail -n 5 "$out/pytest.log"
if [ "$status" -gt 1 ]; then
  echo "pytest did not finish (exit status $status)" >&2
  exit "$status"
fi

"$out/venv/bin/python" "$here/compare.py" "$out/$name.xml" \
  --server "$("$bin" --version)" --irctest "$commit" \
  --setting "casemapping = \"$casemapping\"" \
  --selection "$selection" --log "$out/collected.log" \
  --out "$out/$name"
