#!/usr/bin/env bash
# Times variants of the decoder against each other and against libzstd, decoding only, to find
# where ruzstd spends the time it is behind libzstd. Needs no special privileges: only wall
# clock times (best run), which are repeatable on a quiet machine.
#
#   RUZSTD_BENCH_MACHINE=<name> scripts/bench-experiments.sh
#
# Variants (each built in its own target directory):
#   base                 ruzstd and libzstd as they are
#   skip-literal-copy    ruzstd without copying literals into the output (wrong output, same
#                        length): the most that decoding literals in place could gain
#   skip-match-copy      ruzstd without copying matches: how much of the time the matches take
#   native               ruzstd built for this CPU (-C target-cpu=native): BMI2 throughout,
#                        wider copies where the CPU has AVX
#   zstd-no-asm          libzstd without its hand-written Huffman assembly
#
# Results: bench-data/<machine>/experiments/<commit>-<variant>.json, and a table on stdout.
set -euo pipefail
repo=$(git rev-parse --show-toplevel)
machine=${RUZSTD_BENCH_MACHINE:?set RUZSTD_BENCH_MACHINE}
commit=$(git -C "$repo" rev-parse --short=12 HEAD)
out="$repo/bench-data/$machine/experiments"
scratch=${TMPDIR:-/tmp}/ruzstd-experiments
mkdir -p "$out" "$scratch"
export RUZSTD_BENCH_MACHINE="$machine"
export RUZSTD_BENCH_INPUTS=${RUZSTD_BENCH_INPUTS:-decodecorpus,dickens,mozilla,mr,samba,sao,x-ray,xml}
export RUZSTD_BENCH_OPERATIONS=decompress
export RUZSTD_BENCH_CORPUS=${RUZSTD_BENCH_CORPUS:-$repo/bench-data/corpus}

run() { # variant implementations rustflags [manifest dir]
    local variant=$1 implementations=$2 flags=$3 dir=${4:-$repo/ruzstd}
    echo "== $variant"
    (cd "$dir" && RUZSTD_BENCH_IMPLEMENTATIONS=$implementations RUZSTD_BENCH_OUT="$out/$commit-$variant.json" \
        RUZSTD_BENCH_COMMIT=$(git -C "$repo" rev-parse HEAD) RUSTFLAGS="--cfg ruzstd_no_release $flags" \
        CARGO_TARGET_DIR="$scratch/target-$variant" cargo bench -q --bench suite 2>&1 | tail -n 1)
}

run base ruzstd,zstd ""
run skip-literal-copy ruzstd "--cfg ruzstd_experiment_skip_literal_copy"
run skip-match-copy ruzstd "--cfg ruzstd_experiment_skip_match_copy"
run native ruzstd "-C target-cpu=native"

# libzstd without assembly: a copy of the crate whose zstd dev-dependency has no_asm
copy="$scratch/no-asm"
rm -rf "$copy" && mkdir -p "$copy" && cp -RL "$repo/ruzstd/." "$copy/" && rm -rf "$copy/target"
sed -i.bak -E 's/^zstd = \{ version = "([0-9.]+)", features = \["zstdmt"\] \}/zstd = { version = "\1", features = ["zstdmt", "no_asm"] }/' "$copy/Cargo.toml"
grep -q '"no_asm"' "$copy/Cargo.toml" || { echo "could not set no_asm in the copy's Cargo.toml"; exit 1; }
printf '\n[workspace]\n' >> "$copy/Cargo.toml"
run zstd-no-asm zstd "" "$copy"

python3 - "$out" "$commit" <<'PY'
import json, math, sys
out, commit = sys.argv[1], sys.argv[2]
def load(variant):
    with open(f"{out}/{commit}-{variant}.json") as f:
        return {(r["implementation"], r["input"], r["frame"]): r["mb_per_s_best"]
                for r in json.load(f)["results"] if r["status"] == "ok"}
base = load("base")
variants = {v: load(v) for v in ("skip-literal-copy", "skip-match-copy", "native")}
no_asm = load("zstd-no-asm")
gm = lambda xs: math.exp(sum(map(math.log, xs)) / len(xs)) if xs else float("nan")
print("\nbest MB/s relative to base ruzstd (decode); last column libzstd without asm vs with")
print(f"{'input':<16} {'frame':<15} {'ruzstd/zstd':>11} {'skip-lit':>9} {'skip-match':>10} {'native':>7} {'zstd-noasm':>10}")
cols = {k: [] for k in ("ratio", "skip-literal-copy", "skip-match-copy", "native", "noasm")}
for (impl, inp, frame), v in sorted(base.items()):
    if impl != "ruzstd" or frame not in ("zstd-1", "zstd-3", "zstd-19", "ruzstd-Default"):
        continue
    z = base.get(("zstd", inp, frame))
    row = [v / z if z else None] + [variants[k].get((impl, inp, frame), float("nan")) / v for k in variants]
    zn = no_asm.get(("zstd", inp, frame))
    row.append(zn / z if zn and z else None)
    for key, value in zip(cols, row):
        if value: cols[key].append(value)
    print(f"{inp:<16} {frame:<15} " + " ".join(f"{x:>{w}.3f}" if x else f"{'-':>{w}}" for x, w in zip(row, (11, 9, 10, 7, 10))))
print(f"{'geomean':<32} " + " ".join(f"{gm(cols[k]):>{w}.3f}" for k, w in zip(cols, (11, 9, 10, 7, 10))))
PY
