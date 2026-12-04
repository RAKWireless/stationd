#!/bin/sh
# Builds LoRa Basics Station's EU868 duty-cycle code from a checkout of
# xoseperez/basicstation and runs it on stationd's parity case list.
#
#   run.sh <fork-checkout> <commit> [decide|replay|airtime|all]
#
# decide prints the case list with the C station's columns filled in,
# replay checks stationd's sent frames on air, airtime prints the airtime
# table. all (the default) prints the blob hashes and runs all three.
#
# The fork's files are read with git show and built in a temporary folder;
# none of them is copied into this repository.
set -eu

usage="usage: run.sh <fork-checkout> <commit> [decide|replay|airtime|all]"
fork=${1:?$usage}
commit=${2:?$usage}
mode=${3:-all}
here=$(cd "$(dirname "$0")" && pwd)
fixtures=$(dirname "$here")

# The blobs the committed fixtures were made from. A different blob means
# the fixtures may no longer match the C station.
check() {
    actual=$(git -C "$fork" rev-parse "$commit:$1")
    echo "# $1 $actual"
    if [ "$actual" != "$2" ]; then
        echo "error: $1 at $commit is $actual, the fixtures were made from $2" >&2
        exit 1
    fi
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

check src/dutycycle.c e2c1ddd6fdf1d6b634267edec57533d0283a9e3d > "$tmp/hashes"
check src/dutycycle.h 939560025ad9432d6a08e04dd7b78691562cffab >> "$tmp/hashes"
check src/s2e.c 6f26e1c161e13bafd5ec01770c8d120eca7078ed >> "$tmp/hashes"

git -C "$fork" show "$commit:src/dutycycle.c" > "$tmp/dutycycle.c"
git -C "$fork" show "$commit:src/dutycycle.h" > "$tmp/dutycycle.h"
git -C "$fork" show "$commit:src/s2e.c" \
    | sed -n '/^static ustime_t _calcAirTime (/,/^}/p' > "$tmp/airtime.inc"
if [ ! -s "$tmp/airtime.inc" ]; then
    echo "error: _calcAirTime not found in src/s2e.c" >&2
    exit 1
fi

${CC:-cc} -std=c11 -O2 -Wall -Wno-unused-function \
    -I "$here/shim" -I "$tmp" -o "$tmp/driver" "$tmp/dutycycle.c" "$here/driver.c"

case $mode in
    decide)  "$tmp/driver" decide < "$fixtures/parity.tsv" ;;
    replay)  "$tmp/driver" replay < "$fixtures/parity.tsv" ;;
    airtime) "$tmp/driver" airtime ;;
    all)
        cat "$tmp/hashes"
        echo "## decide"
        "$tmp/driver" decide < "$fixtures/parity.tsv"
        echo "## replay"
        "$tmp/driver" replay < "$fixtures/parity.tsv"
        echo "## airtime"
        "$tmp/driver" airtime
        ;;
    *) echo "$usage" >&2; exit 2 ;;
esac
