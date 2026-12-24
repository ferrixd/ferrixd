#!/bin/sh
# Run every fuzz target for some seconds each, or minimize their corpora.
#
#   ci/fuzz/run.sh 40        # 40 seconds per target
#   ci/fuzz/run.sh minimize
#
# Needs nightly and cargo-fuzz. A crash is kept in fuzz/artifacts/<target>.
set -eu
cd "$(dirname "$0")/../.."
for target in $(cargo fuzz list); do
	corpus="fuzz/corpus/$target"
	mkdir -p "$corpus"
	if [ "$1" = minimize ]; then
		cargo fuzz cmin "$target" "$corpus"
	else
		echo "== $target"
		cargo fuzz run "$target" "$corpus" "fuzz/seeds/$target" -- -max_total_time="$1"
	fi
done
