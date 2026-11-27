#!/usr/bin/env bash
# Downloads the Silesia corpus (about 210 MB of text, binaries, images and databases, the usual
# corpus for comparing compressors) into bench-data/corpus/silesia, where the full profile of the
# benchmark suite picks it up. The corpus is not committed.
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
dir=${RUZSTD_BENCH_CORPUS:-$repo/bench-data/corpus}/silesia
url=https://sun.aei.polsl.pl/~sdeor/corpus/silesia.zip

if [ -f "$dir/webster" ]; then
    echo "already there: $dir"
    exit 0
fi
mkdir -p "$dir"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "downloading $url"
curl --fail --location --silent --show-error --output "$tmp/silesia.zip" "$url"
unzip -q "$tmp/silesia.zip" -d "$dir"
ls -l "$dir"
