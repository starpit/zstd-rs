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

# All levels against libzstd at levels 1, 3, 7 and 11, single and multithreaded
RUZSTD_BENCH_MACHINE=my-laptop cargo bench --bench suite

# Every commit of a branch, with the harness of the current checkout
RUZSTD_BENCH_MACHINE=my-laptop scripts/bench-stack.sh master HEAD
```

`RUZSTD_BENCH_MACHINE` names the directory the results go to. Without it a name is derived from
the OS and CPU (the hostname is never recorded). See the top of `ruzstd/benches/suite.rs` for the
other settings.

## What is measured

For every input:

* compression at `Fastest`, `Default`, `Better` and `Best`, on one thread and with
  `compress_to_vec_parallel` on all cores, and libzstd at the matching levels 1, 3, 7 and 11
  (also multithreaded);
* decompression of frames made by libzstd (levels 1, 3 and 19) and by ruzstd at every level,
  with ruzstd's `FrameDecoder::decode_all_to_vec` and with libzstd.

Every case runs once to warm up and then until it ran for a minimum time and a minimum number of
times (full profile: 1 s and 5 runs, quick profile: 0.2 s and 3 runs). The results contain all
run times, the median and best throughput (uncompressed bytes per second) and, on macOS, the
median instructions and cycles per uncompressed byte from the kernel's per process counters.
The counters are much less affected by other load on the machine than the times are.

The quick profile, which `scripts/bench-stack.sh` uses, only measures the `decodecorpus` and
`synthetic-mixed` inputs and skips libzstd.

## Format

```json
{
  "schema": 1, "kind": "runs", "profile": "full", "timestamp": 1795809680,
  "commit": "…", "dirty": false, "subject": "…",
  "machine": {"name": "…", "os": "macos", "arch": "aarch64", "cpu": "Apple M5", "cores": 10},
  "rustc": "…", "threads": 10, "counters": true,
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

`status` is `ok`, `unimplemented` (the level did not exist at that commit) or the panic message.
