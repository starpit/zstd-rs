#!/usr/bin/env bash
# Runs the benchmark suite (quick profile, without libzstd) at BASE and at every commit of
# BASE..TIP, writing the results to bench-data/<machine>/stack/.
#
#   scripts/bench-stack.sh [BASE [TIP]]      (defaults: master and HEAD)
#
# Every commit is checked out in a scratch worktree and measured with the harness of the current
# checkout (ruzstd/benches/suite.rs), so all commits are measured the same way. Commits without
# compress_to_vec_parallel are built with --cfg ruzstd_no_parallel. The release of ruzstd isn't
# measured (--cfg ruzstd_no_release), old manifests don't have it. Commits whose results already
# exist are skipped, so the script can be stopped and started again.
#
# Environment: RUZSTD_BENCH_MACHINE, RUZSTD_BENCH_DIR and RUZSTD_BENCH_THREADS are passed on to the
# suite, RUZSTD_BENCH_PROFILE defaults to quick. BENCH_STACK_SCRATCH is where the worktree and
# build directories go (default: a directory in $TMPDIR).
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
base=${1:-master}
tip=${2:-HEAD}
harness="$repo/ruzstd/benches/suite.rs"
scratch=${BENCH_STACK_SCRATCH:-${TMPDIR:-/tmp}/ruzstd-bench-stack}
worktree="$scratch/worktree"
export RUZSTD_BENCH_DIR=${RUZSTD_BENCH_DIR:-$repo/bench-data}
export RUZSTD_BENCH_PROFILE=${RUZSTD_BENCH_PROFILE:-quick}
export RUZSTD_BENCH_REFERENCE=0
export RUZSTD_BENCH_KIND=stack

commits=$(git -C "$repo" rev-parse "$base"; git -C "$repo" rev-list --reverse "$base..$tip")
total=$(echo "$commits" | wc -l | tr -d ' ')

mkdir -p "$scratch"
if [ ! -d "$worktree" ]; then
    git -C "$repo" worktree add --detach "$worktree" "$base" >/dev/null
fi

n=0
for commit in $commits; do
    n=$((n + 1))
    short=$(git -C "$repo" rev-parse --short=12 "$commit")
    subject=$(git -C "$repo" log -1 --format=%s "$commit")
    if [ -n "$(find "$RUZSTD_BENCH_DIR" -path "*/stack/$short-$RUZSTD_BENCH_PROFILE.json" 2>/dev/null)" ]; then
        echo "[$n/$total] $short already measured, skipping"
        continue
    fi
    echo "[$n/$total] $short $subject"

    git -C "$worktree" checkout --quiet --force --detach "$commit"
    git -C "$worktree" clean --quiet -fd -- ruzstd/benches
    cp "$harness" "$worktree/ruzstd/benches/suite.rs"
    manifest="$worktree/ruzstd/Cargo.toml"
    # The harness uses libzstd's multithreading
    sed -i.bak -E 's/^zstd = "([0-9.]+)"$/zstd = { version = "\1", features = ["zstdmt"] }/' "$manifest"
    rm -f "$manifest.bak"
    if ! grep -q 'name = "suite"' "$manifest"; then
        printf '\n[[bench]]\nname = "suite"\nharness = false\n' >> "$manifest"
    fi

    if grep -rq "pub fn compress_to_vec_parallel" "$worktree/ruzstd/src"; then
        flags="--cfg ruzstd_no_release"
        target="$scratch/target-parallel"
    else
        flags="--cfg ruzstd_no_release --cfg ruzstd_no_parallel"
        target="$scratch/target-no-parallel"
    fi

    # The results belong to the commit, not to the scratch checkout with the copied harness
    if ! (cd "$worktree/ruzstd" && RUSTFLAGS="$flags" CARGO_TARGET_DIR="$target" \
        RUZSTD_BENCH_COMMIT="$commit" cargo bench --quiet --bench suite 2>&1 | tail -n 3); then
        echo "  failed to build or run, skipping"
    fi
    git -C "$worktree" checkout --quiet --force -- .
done
echo "done, results in $RUZSTD_BENCH_DIR"
