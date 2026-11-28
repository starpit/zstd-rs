# Benchmark data

Results of the benchmark suite (`ruzstd/benches/suite.rs`), one JSON file per machine, commit and
profile. The site in `site/` renders them.

```
bench-data/
  corpus/                     inputs for the full profile, not committed (scripts/fetch-corpus.sh)
  <machine>/runs/<commit>-<profile>.json     cargo bench --bench suite
  <machine>/stack/<commit>-quick.json        scripts/bench-stack.sh
```

## Running

```sh
# Optional: the Silesia corpus as additional inputs for the full profile
scripts/fetch-corpus.sh

# All levels against libzstd at levels 1, 3, 7 and 11 (single and multithreaded) and against the
# latest release of ruzstd. Run from ruzstd/, on any OS.
RUZSTD_BENCH_MACHINE=my-laptop cargo bench --bench suite

# Only some inputs, for example the Silesia files
RUZSTD_BENCH_INPUTS=silesia cargo bench --bench suite

# Profile decoding alone (Linux), ruzstd next to libzstd
RUZSTD_BENCH_INPUTS=dickens RUZSTD_BENCH_OPERATIONS=decompress RUZSTD_BENCH_IMPLEMENTATIONS=ruzstd,zstd \
  perf record -F 10000 -g -o /tmp/perf.data cargo bench --bench suite
perf report -i /tmp/perf.data --no-children --sort dso,symbol

# Every commit of a branch, with the harness of the current checkout
RUZSTD_BENCH_MACHINE=my-laptop scripts/bench-stack.sh master HEAD
```

`RUZSTD_BENCH_MACHINE` names the directory the results go to. Without it a name is derived from
the OS and CPU (the hostname is never recorded). See the top of `ruzstd/benches/suite.rs` for the
other settings.

## Contributing results

Results from other machines and operating systems are welcome. You need Rust 1.87 or newer and
a C compiler (the `zstd` crate builds libzstd); the scripts need bash, and `fetch-corpus.sh`
curl and unzip.

1. `scripts/fetch-corpus.sh`, then from `ruzstd/`:
   `RUZSTD_BENCH_MACHINE=<name> cargo bench --bench suite`. Choose a short name for the machine
   (like `linux-ryzen-7950x`) and keep it for later runs. Close what you can while it runs.
2. Optionally `RUZSTD_BENCH_MACHINE=<name> scripts/bench-stack.sh master HEAD` for the commit by
   commit charts (an hour or more).
3. `scripts/build-site.py` and `python3 -m http.server -d site 8000` to look at the result.
4. Commit `bench-data/<name>/` and open a pull request against the branch the site is built
   from.

The result files contain the machine name you chose, the OS, architecture, CPU model, number of
cores, the Rust version, the commit and the measurements, but no hostname, user name or paths.

## What is measured

For every input:

* compression at `Fastest`, `Default`, `Better` and `Best`, on one thread and with
  `compress_to_vec_parallel` on all cores, and libzstd at the matching levels 1, 3, 7 and 11
  (also multithreaded);
* the same levels with the latest release of ruzstd from crates.io (the `ruzstd_release`
  dev-dependency, single threaded), where it implements them;
* decompression of frames made by libzstd (levels 1, 3 and 19) and by ruzstd at every level,
  with ruzstd's `FrameDecoder::decode_all_to_vec`, with the release's and with libzstd.

To compare with a newer release, change the version of `ruzstd_release` in `ruzstd/Cargo.toml`;
the results record which version was measured.

Every case runs once to warm up and then until it ran for a minimum time and a minimum number of
times (full profile: 1 s and 5 runs, quick profile: 0.2 s and 3 runs). The results contain all
run times, the median and best throughput (uncompressed bytes per second) and, on macOS and
Linux, the median instructions and cycles per uncompressed byte from the kernel's counters (per
process on macOS, of the measuring thread on Linux through `perf_event_open`, so multithreaded
cases get none there). The counters are much less affected by other load on the machine than
the times are. On Linux they need `kernel.perf_event_paranoid` at 2 or lower (the default on most
distributions), and containers have to allow the system call (Docker blocks it by default:
run with `--security-opt seccomp=unconfined --cap-add PERFMON`); otherwise the run records none
and says why.

The quick profile, which `scripts/bench-stack.sh` uses, only measures the `decodecorpus` and
`synthetic-mixed` inputs and skips libzstd and the release.

## Format

```json
{
  "schema": 1, "kind": "runs", "profile": "full", "timestamp": 1795809680,
  "commit": "…", "dirty": false, "subject": "…",
  "machine": {"name": "…", "os": "macos", "arch": "aarch64", "cpu": "Apple M5", "cores": 10},
  "rustc": "…", "threads": 10, "counters": true, "release": "0.9.1",
  "inputs": [{"name": "decodecorpus", "bytes": 11537163, "source": "…"}],
  "results": [
    {"input": "decodecorpus", "implementation": "ruzstd", "operation": "compress",
     "level": "Default", "threads": 1, "status": "ok", "compressed_bytes": 4761442,
     "seconds": [0.041, …], "mb_per_s_median": 280.1, "mb_per_s_best": 290.3,
     "instructions_per_byte": 26.3, "cycles_per_byte": 7.9},
    {"input": "decodecorpus", "implementation": "ruzstd", "operation": "decompress",
     "level": "", "threads": 1, "frame": "zstd-3", "status": "ok", …}
  ]
}
```

`implementation` is `ruzstd` (the commit measured), `ruzstd-release` (the version in `release`,
`null` if it wasn't measured) or `zstd` (libzstd). `status` is `ok`, `unimplemented` (the level
did not exist at that commit or in the release) or the panic message.
