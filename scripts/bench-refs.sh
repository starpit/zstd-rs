#!/usr/bin/env bash
# Times decoding at several commits against each other and against libzstd, in alternating
# rounds (best run per case over all rounds), with the harness of this checkout. Needs no
# special privileges: wall clock times only.
#
#   RUZSTD_BENCH_MACHINE=<name> scripts/bench-refs.sh <base ref> <ref> [<ref>...]
#
# Environment: ROUNDS (default 3), RUZSTD_BENCH_INPUTS (default: a set of Silesia files and
# decodecorpus). Results: bench-data/<machine>/refs/<commit>-r<round>.json and a table on stdout
# with each ref's speed relative to the base ref.
set -euo pipefail
repo=$(git rev-parse --show-toplevel)
machine=${RUZSTD_BENCH_MACHINE:?set RUZSTD_BENCH_MACHINE}
rounds=${ROUNDS:-3}
[ $# -ge 2 ] || { echo "usage: $0 <base ref> <ref> [<ref>...]"; exit 1; }
harness="$repo/ruzstd/benches/suite.rs"
out="$repo/bench-data/$machine/refs"
scratch=${TMPDIR:-/tmp}/ruzstd-bench-refs
mkdir -p "$out" "$scratch"
export RUZSTD_BENCH_MACHINE="$machine"
export RUZSTD_BENCH_INPUTS=${RUZSTD_BENCH_INPUTS:-decodecorpus,dickens,mozilla,mr,samba,sao,x-ray,xml}
export RUZSTD_BENCH_OPERATIONS=decompress
export RUZSTD_BENCH_CORPUS=${RUZSTD_BENCH_CORPUS:-$repo/bench-data/corpus}

commits=()
for ref in "$@"; do
    commit=$(git -C "$repo" rev-parse --short=12 "$ref^{commit}")
    commits+=("$commit")
    worktree="$scratch/$commit"
    if [ ! -d "$worktree" ]; then
        git -C "$repo" worktree add --detach "$worktree" "$commit" >/dev/null
    fi
    cp "$harness" "$worktree/ruzstd/benches/suite.rs"
    manifest="$worktree/ruzstd/Cargo.toml"
    sed -i.bak -E 's/^zstd = "([0-9.]+)"$/zstd = { version = "\1", features = ["zstdmt"] }/' "$manifest" && rm -f "$manifest.bak"
    grep -q 'name = "suite"' "$manifest" || printf '\n[[bench]]\nname = "suite"\nharness = false\n' >> "$manifest"
    echo "== building $ref ($commit)"
    flags="--cfg ruzstd_no_release"
    grep -rq "pub fn compress_to_vec_parallel" "$worktree/ruzstd/src" || flags="$flags --cfg ruzstd_no_parallel"
    echo "$flags" > "$scratch/$commit.flags"
    (cd "$worktree/ruzstd" && RUSTFLAGS="$flags" CARGO_TARGET_DIR="$scratch/target-$commit" \
        cargo bench -q --bench suite --no-run 2>&1 | tail -n 1)
done

for round in $(seq 1 "$rounds"); do
    for i in "${!commits[@]}"; do
        commit=${commits[$i]}
        # libzstd only with the base, as the yardstick
        implementations=ruzstd; [ "$i" = 0 ] && implementations=ruzstd,zstd
        echo "== round $round: $commit"
        (cd "$scratch/$commit/ruzstd" && RUZSTD_BENCH_IMPLEMENTATIONS=$implementations \
            RUZSTD_BENCH_OUT="$out/$commit-r$round.json" RUZSTD_BENCH_COMMIT=$commit \
            RUSTFLAGS="$(cat "$scratch/$commit.flags")" CARGO_TARGET_DIR="$scratch/target-$commit" \
            cargo bench -q --bench suite 2>&1 | tail -n 1)
    done
done

python3 - "$out" "$rounds" "${commits[@]}" <<'PY'
import json, math, sys
out, rounds, commits = sys.argv[1], int(sys.argv[2]), sys.argv[3:]
def best(commit):
    b = {}
    for r in range(1, rounds + 1):
        with open(f"{out}/{commit}-r{r}.json") as f:
            for x in json.load(f)["results"]:
                if x["status"] == "ok":
                    k = (x["implementation"], x["input"], x["frame"])
                    b[k] = max(b.get(k, 0), x["mb_per_s_best"])
    return b
runs = [best(c) for c in commits]
base = runs[0]
gm = lambda xs: math.exp(sum(map(math.log, xs)) / len(xs)) if xs else float("nan")
print(f"\nbest MB/s over {rounds} rounds; first column the base ref against libzstd, then each ref against the base ref")
print(f"{'input':<16} {'frame':<15} {'base/zstd':>9} " + " ".join(f"{c[:9]:>9}" for c in commits[1:]))
cols = [[] for _ in commits]
for (impl, inp, frame), v in sorted(base.items()):
    if impl != "ruzstd":
        continue
    z = base.get(("zstd", inp, frame))
    row = [v / z if z else None] + [r.get((impl, inp, frame), float("nan")) / v for r in runs[1:]]
    for col, x in zip(cols, row):
        if x and x == x: col.append(x)
    print(f"{inp:<16} {frame:<15} " + " ".join(f"{x:>9.3f}" if x else f"{'-':>9}" for x in row))
print(f"{'geomean':<32} " + " ".join(f"{gm(c):>9.3f}" for c in cols))
PY
