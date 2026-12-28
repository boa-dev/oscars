#!/usr/bin/env bash
# Run the oscars lib tests under Miri with nextest for one feature set.
# Arguments after the set go to nextest.
#
# The two sets together cover every lib test, and each runs in full: they
# build different code (`all-features` puts `windowed` on immix and turns
# `std` on; `windowed` keeps mempool3 and drops `std`), so a test
# shared by both exercises different paths in each.
set -euo pipefail

set_name=${1:-}
shift || true

case $set_name in
windowed)
	exec cargo +nightly miri nextest run -p oscars --lib --features windowed "$@"
	;;
all-features)
	exec cargo +nightly miri nextest run -p oscars --lib --all-features "$@"
	;;
*)
	echo "usage: $0 <windowed|all-features> [nextest args...]" >&2
	exit 2
	;;
esac
