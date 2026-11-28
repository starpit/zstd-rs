//! The benchmark suite: compression and decompression at every level against libzstd and the
//! latest release of ruzstd, written as JSON into the bench data directory so results from
//! different machines and commits can be compared (see `bench-data/README.md`).
//!
//! Run with `cargo bench --bench suite`. Configuration through environment variables:
//! * `RUZSTD_BENCH_PROFILE`: `full` (default) or `quick` (fewer inputs, shorter runs, no libzstd
//!   and no release)
//! * `RUZSTD_BENCH_MACHINE`: a name for this machine, used for the output directory.
//!   Defaults to a name derived from the CPU and OS (the hostname is not used).
//! * `RUZSTD_BENCH_CORPUS`: a directory with more input files (default: `bench-data/corpus`)
//! * `RUZSTD_BENCH_DIR`: the bench data directory (default: `bench-data` in the repository)
//! * `RUZSTD_BENCH_KIND`: `runs` (default) or `stack` (used by `scripts/bench-stack.sh`)
//! * `RUZSTD_BENCH_OUT`: where to write the JSON instead of
//!   `<bench data directory>/<machine>/<kind>/<commit>-<profile>.json`
//! * `RUZSTD_BENCH_REFERENCE`: `0` to skip libzstd and the release
//! * `RUZSTD_BENCH_THREADS`: threads for the multithreaded cases (default: all cores)
//! * `RUZSTD_BENCH_COMMIT`: the commit being measured (default: `HEAD` of the checkout)
//! * `RUZSTD_BENCH_INPUTS`: only measure the inputs whose names contain one of these
//!   comma separated words (default: all of the profile)
//! * `RUZSTD_BENCH_OPERATIONS`: only measure these comma separated operations, `compress` and
//!   `decompress` (default: both), e.g. to profile decoding alone
//! * `RUZSTD_BENCH_IMPLEMENTATIONS`: only measure these comma separated implementations,
//!   `ruzstd`, `ruzstd-release` and `zstd` (default: all)
//!
//! The harness only uses API that exists on every commit it is meant to measure, so the same file
//! can be copied into older checkouts (see `scripts/bench-stack.sh`). Levels that are not
//! implemented there are recorded as such. `compress_to_vec_parallel` is measured unless compiled
//! with `--cfg ruzstd_no_parallel` (for commits that don't have it). The release (the
//! `ruzstd_release` dev-dependency) is measured unless compiled with `--cfg ruzstd_no_release`
//! (for commits whose manifest doesn't have it).

use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ruzstd::decoding::FrameDecoder;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};

struct Profile {
    name: &'static str,
    /// Each case runs at least this long and at least `min_runs` times
    min_seconds: f64,
    min_runs: usize,
    max_runs: usize,
    reference: bool,
    all_inputs: bool,
}

const FULL: Profile = Profile {
    name: "full",
    min_seconds: 1.0,
    min_runs: 5,
    max_runs: 50,
    reference: true,
    all_inputs: true,
};

const QUICK: Profile = Profile {
    name: "quick",
    min_seconds: 0.2,
    min_runs: 3,
    max_runs: 20,
    reference: false,
    all_inputs: false,
};

/// The levels of ruzstd and the libzstd levels they correspond to
const LEVELS: [(&str, i32); 4] = [("Fastest", 1), ("Default", 3), ("Better", 7), ("Best", 11)];

fn ruzstd_level(name: &str) -> CompressionLevel {
    match name {
        "Fastest" => CompressionLevel::Fastest,
        "Default" => CompressionLevel::Default,
        "Better" => CompressionLevel::Better,
        "Best" => CompressionLevel::Best,
        _ => unreachable!(),
    }
}

struct Input {
    name: String,
    source: String,
    data: Vec<u8>,
}

/// Counters of the instructions and cycles executed in user space: process wide on macOS, of
/// the measuring thread on Linux (see [`COUNTERS_PER_THREAD`])
#[derive(Clone, Copy)]
struct Counters {
    instructions: u64,
    cycles: u64,
}

#[cfg(target_os = "macos")]
fn counters() -> Option<Counters> {
    // `struct rusage_info_v4` from <sys/resource.h>: a 16 byte uuid followed by 64 bit fields,
    // of which ri_instructions and ri_cycles are the 30th and 31st. The buffer is larger than
    // the struct, in case it grows.
    #[repr(C)]
    struct RusageInfo {
        uuid: [u8; 16],
        fields: [u64; 64],
    }
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut RusageInfo) -> i32;
    }
    const RUSAGE_INFO_V4: i32 = 4;
    let mut info = RusageInfo {
        uuid: [0; 16],
        fields: [0; 64],
    };
    // SAFETY: the buffer is valid for writes and larger than `struct rusage_info_v4`
    let result = unsafe { proc_pid_rusage(std::process::id() as i32, RUSAGE_INFO_V4, &mut info) };
    (result == 0).then(|| Counters {
        instructions: info.fields[29],
        cycles: info.fields[30],
    })
}

/// Whether the counters only count the measuring thread, which leaves out the work of other
/// threads in the multithreaded cases (they get no counts then)
const COUNTERS_PER_THREAD: bool = cfg!(target_os = "linux");

/// The thread's hardware counters through `perf_event_open`, opened on first use. None where
/// the kernel doesn't allow it (`kernel.perf_event_paranoid` above 2, or a container that
/// blocks the system call), or on other architectures.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn counters() -> Option<Counters> {
    use std::sync::OnceLock;
    extern "C" {
        fn syscall(number: i64, ...) -> i64;
        fn read(fd: i32, buffer: *mut std::ffi::c_void, count: usize) -> isize;
    }
    #[cfg(target_arch = "x86_64")]
    const SYS_PERF_EVENT_OPEN: i64 = 298;
    #[cfg(target_arch = "aarch64")]
    const SYS_PERF_EVENT_OPEN: i64 = 241;
    const PERF_TYPE_HARDWARE: u64 = 0;
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;

    fn open(config: u64) -> Option<i32> {
        // `struct perf_event_attr` in its first version (PERF_ATTR_SIZE_VER0, 64 bytes): type
        // and size, config, sample period, sample type, read format, then the flags, of which
        // bit 5 is exclude_kernel and bit 6 exclude_hv. Counting starts when it is opened.
        let mut attr = [0u64; 8];
        attr[0] = PERF_TYPE_HARDWARE | (64 << 32);
        attr[1] = config;
        attr[5] = (1 << 5) | (1 << 6);
        // SAFETY: attr is a valid perf_event_attr of the size it gives; pid 0 and cpu -1 count
        // the calling thread on any CPU, without a group (-1) and flags
        let fd = unsafe { syscall(SYS_PERF_EVENT_OPEN, attr.as_ptr(), 0i32, -1i32, -1i32, 0u64) };
        if fd < 0 {
            eprintln!(
                "no instruction and cycle counts: perf_event_open failed ({}); it needs \
                 kernel.perf_event_paranoid at 2 or lower, and containers must allow it (for \
                 Docker: --security-opt seccomp=unconfined and --cap-add PERFMON)",
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(fd as i32)
    }
    fn value(fd: i32) -> Option<u64> {
        let mut value = 0u64;
        // SAFETY: the buffer is valid for writes of 8 bytes
        let read = unsafe { read(fd, (&mut value as *mut u64).cast(), 8) };
        (read == 8).then_some(value)
    }
    // Opened by the thread that measures, which is the main thread
    static FDS: OnceLock<Option<(i32, i32)>> = OnceLock::new();
    let (instructions, cycles) = (*FDS.get_or_init(|| {
        Some((
            open(PERF_COUNT_HW_INSTRUCTIONS)?,
            open(PERF_COUNT_HW_CPU_CYCLES)?,
        ))
    }))?;
    Some(Counters {
        instructions: value(instructions)?,
        cycles: value(cycles)?,
    })
}

#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
)))]
fn counters() -> Option<Counters> {
    None
}

struct Measurement {
    seconds: Vec<f64>,
    instructions: Vec<u64>,
    cycles: Vec<u64>,
    output_len: usize,
}

/// Runs `f` once to warm up, then repeatedly as the profile says. `f` returns the output length.
fn measure(profile: &Profile, mut f: impl FnMut() -> usize) -> Measurement {
    let output_len = f();
    let mut measurement = Measurement {
        seconds: Vec::new(),
        instructions: Vec::new(),
        cycles: Vec::new(),
        output_len,
    };
    let start = Instant::now();
    while measurement.seconds.len() < profile.max_runs
        && (measurement.seconds.len() < profile.min_runs
            || start.elapsed().as_secs_f64() < profile.min_seconds)
    {
        let before = counters();
        let run = Instant::now();
        let len = f();
        let seconds = run.elapsed().as_secs_f64();
        let after = counters();
        assert_eq!(len, output_len, "output changed between runs");
        measurement.seconds.push(seconds);
        if let (Some(before), Some(after)) = (before, after) {
            measurement
                .instructions
                .push(after.instructions - before.instructions);
            measurement.cycles.push(after.cycles - before.cycles);
        }
    }
    measurement
}

/// Results are written to JSON by hand to avoid dependencies
mod json {
    use std::fmt::Write as _;

    pub fn string(value: &str) -> String {
        let mut out = String::from("\"");
        for c in value.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                c if (c as u32) < 0x20 => write!(out, "\\u{:04x}", c as u32).unwrap(),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    pub fn list<T: ToString>(values: &[T]) -> String {
        let items: Vec<String> = values.iter().map(|v| v.to_string()).collect();
        format!("[{}]", items.join(","))
    }
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    sorted[sorted.len() / 2]
}

struct Case<'a> {
    input: &'a Input,
    implementation: &'static str,
    operation: &'static str,
    level: String,
    threads: usize,
    /// What was decompressed, for decompression cases
    frame: Option<String>,
}

fn record(results: &mut Vec<String>, case: Case<'_>, outcome: Result<Measurement, String>) {
    let mut fields = vec![
        format!("\"input\":{}", json::string(&case.input.name)),
        format!("\"implementation\":{}", json::string(case.implementation)),
        format!("\"operation\":{}", json::string(case.operation)),
        format!("\"level\":{}", json::string(&case.level)),
        format!("\"threads\":{}", case.threads),
    ];
    if let Some(frame) = &case.frame {
        fields.push(format!("\"frame\":{}", json::string(frame)));
    }
    let summary = match outcome {
        Ok(m) => {
            let uncompressed = case.input.data.len() as f64;
            let best = m.seconds.iter().cloned().fold(f64::MAX, f64::min);
            let median_seconds = median(&m.seconds);
            fields.push("\"status\":\"ok\"".into());
            if case.operation == "compress" {
                fields.push(format!("\"compressed_bytes\":{}", m.output_len));
            }
            fields.push(format!("\"seconds\":{}", json::list(&m.seconds)));
            fields.push(format!(
                "\"mb_per_s_median\":{:.2}",
                uncompressed / median_seconds / 1e6
            ));
            fields.push(format!(
                "\"mb_per_s_best\":{:.2}",
                uncompressed / best / 1e6
            ));
            if !m.instructions.is_empty() && !(COUNTERS_PER_THREAD && case.threads > 1) {
                let per_byte = |values: &[u64]| {
                    let mut sorted = values.to_vec();
                    sorted.sort_unstable();
                    sorted[sorted.len() / 2] as f64 / uncompressed
                };
                fields.push(format!(
                    "\"instructions_per_byte\":{:.3}",
                    per_byte(&m.instructions)
                ));
                fields.push(format!("\"cycles_per_byte\":{:.3}", per_byte(&m.cycles)));
            }
            format!(
                "{:>9.1} MB/s{}",
                uncompressed / median_seconds / 1e6,
                if case.operation == "compress" {
                    format!("  {:>6.2}%", 100.0 * m.output_len as f64 / uncompressed)
                } else {
                    String::new()
                }
            )
        }
        Err(status) => {
            fields.push(format!("\"status\":{}", json::string(&status)));
            status
        }
    };
    eprintln!(
        "{:<24} {:<14} {:<10} {:<8} {:>3}T {:<14} {}",
        case.input.name,
        case.implementation,
        case.operation,
        case.level,
        case.threads,
        case.frame.as_deref().unwrap_or(""),
        summary
    );
    results.push(format!("{{{}}}", fields.join(",")));
}

/// Runs `f`, turning a panic (like `unimplemented!()` on older commits) into an error
fn catch<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        if message.contains("not implemented") {
            "unimplemented".to_string()
        } else {
            format!("panic: {}", message)
        }
    })
}

/// The latest release of ruzstd (the `ruzstd_release` dev-dependency), measured like this checkout
#[cfg(not(ruzstd_no_release))]
mod release {
    use ruzstd_release::decoding::FrameDecoder;
    use ruzstd_release::encoding::{compress_to_vec, CompressionLevel};

    pub const AVAILABLE: bool = true;

    pub fn compress(data: &[u8], level: &str) -> Vec<u8> {
        let level = match level {
            "Fastest" => CompressionLevel::Fastest,
            "Default" => CompressionLevel::Default,
            "Better" => CompressionLevel::Better,
            "Best" => CompressionLevel::Best,
            _ => unreachable!(),
        };
        compress_to_vec(data, level)
    }

    pub fn decompress(frame: &[u8], len: usize) -> usize {
        let mut decoder = FrameDecoder::new();
        let mut output = Vec::with_capacity(len);
        decoder.decode_all_to_vec(frame, &mut output).unwrap();
        output.len()
    }

    /// The version in the manifest
    pub fn version() -> String {
        let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
            .unwrap_or_default();
        manifest
            .lines()
            .find(|line| line.starts_with("ruzstd_release"))
            .and_then(|line| line.split("version = \"").nth(1))
            .and_then(|rest| rest.split('"').next())
            .map(|version| version.trim_start_matches('=').to_string())
            .unwrap_or_default()
    }
}

#[cfg(ruzstd_no_release)]
mod release {
    pub const AVAILABLE: bool = false;

    pub fn compress(_: &[u8], _: &str) -> Vec<u8> {
        unreachable!()
    }

    pub fn decompress(_: &[u8], _: usize) -> usize {
        unreachable!()
    }

    pub fn version() -> String {
        String::new()
    }
}

fn ruzstd_decompress(frame: &[u8], len: usize) -> usize {
    let mut decoder = FrameDecoder::new();
    let mut output = Vec::with_capacity(len);
    decoder.decode_all_to_vec(frame, &mut output).unwrap();
    output.len()
}

#[cfg(not(ruzstd_no_parallel))]
fn ruzstd_parallel(data: &[u8], level: CompressionLevel, threads: usize) -> Option<Vec<u8>> {
    Some(ruzstd::encoding::compress_to_vec_parallel(
        data, level, threads,
    ))
}

#[cfg(ruzstd_no_parallel)]
fn ruzstd_parallel(_: &[u8], _: CompressionLevel, _: usize) -> Option<Vec<u8>> {
    None
}

/// Whether `RUZSTD_BENCH_<variable>` (comma separated) includes `value`, or isn't set
fn selected(variable: &str, value: &str) -> bool {
    match std::env::var(format!("RUZSTD_BENCH_{variable}")) {
        Ok(list) => list.split(',').any(|item| item.trim() == value),
        Err(_) => true,
    }
}

/// Whether the case of `implementation` and `operation` is to be measured (see
/// `RUZSTD_BENCH_OPERATIONS` and `RUZSTD_BENCH_IMPLEMENTATIONS`)
fn wanted(implementation: &str, operation: &str) -> bool {
    selected("OPERATIONS", operation) && selected("IMPLEMENTATIONS", implementation)
}

fn bench_input(input: &Input, profile: &Profile, threads: usize, results: &mut Vec<String>) {
    let data = input.data.as_slice();
    let case = |implementation, operation, level: &str, threads, frame: Option<&str>| Case {
        input,
        implementation,
        operation,
        level: level.to_string(),
        threads,
        frame: frame.map(str::to_string),
    };

    for (level_name, zstd_level) in LEVELS {
        let level = ruzstd_level(level_name);
        // Single threaded
        if wanted("ruzstd", "compress") {
            let outcome = catch(|| compress_to_vec(data, level)).and_then(|frame| {
                let roundtrip = catch(|| ruzstd_decompress(&frame, data.len()))?;
                assert_eq!(roundtrip, data.len());
                Ok(measure(profile, || compress_to_vec(data, level).len()))
            });
            record(
                results,
                case("ruzstd", "compress", level_name, 1, None),
                outcome,
            );
        }

        // The release, single threaded (it has no multithreaded compression). Levels it doesn't
        // implement are recorded as such.
        if profile.reference && release::AVAILABLE && wanted("ruzstd-release", "compress") {
            let outcome = catch(|| release::compress(data, level_name)).and_then(|frame| {
                let roundtrip = catch(|| ruzstd_decompress(&frame, data.len()))?;
                assert_eq!(roundtrip, data.len());
                Ok(measure(profile, || {
                    release::compress(data, level_name).len()
                }))
            });
            record(
                results,
                case("ruzstd-release", "compress", level_name, 1, None),
                outcome,
            );
        }

        // Multithreaded
        if threads > 1 && wanted("ruzstd", "compress") {
            if let Some(frame) = catch(|| ruzstd_parallel(data, level, threads))
                .ok()
                .flatten()
            {
                assert_eq!(ruzstd_decompress(&frame, data.len()), data.len());
                let outcome = Ok(measure(profile, || {
                    ruzstd_parallel(data, level, threads).unwrap().len()
                }));
                record(
                    results,
                    case("ruzstd", "compress", level_name, threads, None),
                    outcome,
                );
            }
        }

        if profile.reference && wanted("zstd", "compress") {
            let outcome = Ok(measure(profile, || {
                zstd::bulk::compress(data, zstd_level).unwrap().len()
            }));
            record(
                results,
                case("zstd", "compress", &zstd_level.to_string(), 1, None),
                outcome,
            );
            if threads > 1 {
                let mut compressor = zstd::bulk::Compressor::new(zstd_level).unwrap();
                compressor.multithread(threads as u32).unwrap();
                let outcome = Ok(measure(profile, || {
                    compressor.compress(data).unwrap().len()
                }));
                record(
                    results,
                    case("zstd", "compress", &zstd_level.to_string(), threads, None),
                    outcome,
                );
            }
        }
    }

    // Decompression of frames made by libzstd and by ruzstd itself
    let mut frames: Vec<(String, Vec<u8>)> = Vec::new();
    for level in [1, 3, 19] {
        if profile.all_inputs || level != 19 {
            frames.push((
                format!("zstd-{}", level),
                zstd::bulk::compress(data, level).unwrap(),
            ));
        }
    }
    for (level_name, _) in LEVELS {
        if let Ok(frame) = catch(|| compress_to_vec(data, ruzstd_level(level_name))) {
            frames.push((format!("ruzstd-{}", level_name), frame));
        }
    }
    for (frame_name, frame) in &frames {
        if wanted("ruzstd", "decompress") {
            let outcome = catch(|| ruzstd_decompress(frame, data.len()))
                .map(|_| measure(profile, || ruzstd_decompress(frame, data.len())));
            record(
                results,
                case("ruzstd", "decompress", "", 1, Some(frame_name)),
                outcome,
            );
        }
        if profile.reference && release::AVAILABLE && wanted("ruzstd-release", "decompress") {
            let outcome = catch(|| release::decompress(frame, data.len()))
                .map(|_| measure(profile, || release::decompress(frame, data.len())));
            record(
                results,
                case("ruzstd-release", "decompress", "", 1, Some(frame_name)),
                outcome,
            );
        }
        if profile.reference && wanted("zstd", "decompress") {
            let outcome = Ok(measure(profile, || {
                zstd::bulk::decompress(frame, data.len()).unwrap().len()
            }));
            record(
                results,
                case("zstd", "decompress", "", 1, Some(frame_name)),
                outcome,
            );
        }
    }
}

fn collect_files(dir: &Path, extension: Option<&str>, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_files(&path, extension, out);
        } else if extension.is_none_or(|ext| path.extension().is_some_and(|e| e == ext)) {
            out.push(path);
        }
    }
}

/// Deterministic pseudo random bytes
fn xorshift(len: usize, mut state: u64) -> Vec<u8> {
    let mut data = Vec::with_capacity(len + 8);
    while data.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(&state.to_le_bytes());
    }
    data.truncate(len);
    data
}

/// Deterministic text made of words, with some longer repeated passages
fn text(len: usize, seed: u64) -> Vec<u8> {
    const WORDS: &[&str] = &[
        "the",
        "of",
        "and",
        "to",
        "in",
        "a",
        "is",
        "that",
        "for",
        "it",
        "as",
        "was",
        "with",
        "be",
        "by",
        "on",
        "not",
        "he",
        "this",
        "are",
        "or",
        "his",
        "from",
        "at",
        "which",
        "but",
        "have",
        "an",
        "had",
        "they",
        "you",
        "were",
        "their",
        "one",
        "all",
        "we",
        "can",
        "her",
        "has",
        "there",
        "been",
        "if",
        "more",
        "when",
        "will",
        "would",
        "who",
        "so",
        "no",
        "compression",
        "window",
        "offset",
        "literal",
        "sequence",
        "entropy",
        "huffman",
    ];
    let random = xorshift(len, seed);
    let mut data = Vec::with_capacity(len + 64);
    let mut idx = 0;
    while data.len() < len {
        let r = random[idx % random.len()] as usize;
        idx += 1;
        if r < 4 && data.len() > 10_000 {
            // Repeat an earlier passage
            let start = (random[(idx * 7) % random.len()] as usize * 37) % (data.len() - 2000);
            let passage = data[start..start + 200 + r * 300].to_vec();
            data.extend_from_slice(&passage);
        } else {
            data.extend_from_slice(WORDS[r % WORDS.len()].as_bytes());
            data.push(if r.is_multiple_of(13) { b'\n' } else { b' ' });
        }
    }
    data.truncate(len);
    data
}

fn inputs(profile: &Profile, corpus: &Path) -> Vec<Input> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut inputs = Vec::new();

    let mut files = Vec::new();
    collect_files(&manifest.join("decodecorpus_files"), None, &mut files);
    let mut decodecorpus = Vec::new();
    for file in files
        .iter()
        .filter(|f| f.extension().is_none_or(|e| e != "zst"))
    {
        decodecorpus.extend(std::fs::read(file).unwrap());
    }
    inputs.push(Input {
        name: "decodecorpus".into(),
        source: "the decodecorpus_files of the repository, concatenated".into(),
        data: decodecorpus,
    });

    let mut mixed = Vec::new();
    for round in 0..24u64 {
        mixed.extend(text(300_000 + round as usize * 10_000, round + 1));
        mixed.extend(xorshift(100_000, round + 100));
        mixed.extend(std::iter::repeat_n(round as u8, 20_000));
    }
    inputs.push(Input {
        name: "synthetic-mixed".into(),
        source: "generated: text, random data and runs of one byte".into(),
        data: mixed,
    });

    if profile.all_inputs {
        let mut sources = Vec::new();
        collect_files(&manifest.join("src"), Some("rs"), &mut sources);
        let mut rust = Vec::new();
        for file in &sources {
            rust.extend(std::fs::read(file).unwrap());
        }
        inputs.push(Input {
            name: "rust-source".into(),
            source: "the .rs files of the crate, concatenated".into(),
            data: rust,
        });
        inputs.push(Input {
            name: "synthetic-text".into(),
            source: "generated text".into(),
            data: text(16 << 20, 7),
        });
        let mut corpus_files = Vec::new();
        collect_files(corpus, None, &mut corpus_files);
        for file in corpus_files {
            let name = file
                .strip_prefix(corpus)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            inputs.push(Input {
                data: std::fs::read(&file).unwrap(),
                source: format!("corpus file {}", name),
                name,
            });
        }
    }
    inputs
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn cpu_name() -> String {
    if cfg!(target_os = "macos") {
        if let Some(name) = command_output("sysctl", &["-n", "machdep.cpu.brand_string"]) {
            return name;
        }
    }
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
        if let Some(line) = cpuinfo.lines().find(|l| l.starts_with("model name")) {
            return line.split(':').nth(1).unwrap_or("").trim().to_string();
        }
    }
    "unknown".into()
}

fn main() {
    // The harness can be run by `cargo bench` with extra arguments, which are ignored
    let profile = match std::env::var("RUZSTD_BENCH_PROFILE").as_deref() {
        Ok("quick") => &QUICK,
        _ => &FULL,
    };
    let mut reference = profile.reference;
    if std::env::var("RUZSTD_BENCH_REFERENCE").as_deref() == Ok("0") {
        reference = false;
    }
    let profile = Profile {
        reference,
        ..*profile
    };
    let threads = std::env::var("RUZSTD_BENCH_THREADS")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo = manifest.parent().unwrap();
    let cpu = cpu_name();
    let machine = std::env::var("RUZSTD_BENCH_MACHINE").unwrap_or_else(|_| {
        format!("{}-{}", std::env::consts::OS, cpu)
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .split('-')
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("-")
    });
    let git = |args: &[&str]| {
        let mut full = vec!["-C", repo.to_str().unwrap()];
        full.extend_from_slice(args);
        command_output("git", &full).unwrap_or_default()
    };
    // scripts/bench-stack.sh measures commits with a copy of the current harness
    let (commit, dirty) = match std::env::var("RUZSTD_BENCH_COMMIT") {
        Ok(commit) => (commit, false),
        Err(_) => (
            git(&["rev-parse", "HEAD"]),
            !git(&["status", "--porcelain", "--untracked-files=no"]).is_empty(),
        ),
    };
    let bench_dir = std::env::var_os("RUZSTD_BENCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join("bench-data"));
    let kind = std::env::var("RUZSTD_BENCH_KIND").unwrap_or_else(|_| "runs".into());
    let corpus = std::env::var_os("RUZSTD_BENCH_CORPUS")
        .map(PathBuf::from)
        .unwrap_or_else(|| bench_dir.join("corpus"));
    let out = std::env::var_os("RUZSTD_BENCH_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            bench_dir.join(&machine).join(&kind).join(format!(
                "{}-{}.json",
                &commit[..commit.len().min(12)],
                profile.name
            ))
        });

    // Unimplemented levels of older commits panic, which is reported in the results instead
    std::panic::set_hook(Box::new(|_| {}));

    let mut inputs = inputs(&profile, &corpus);
    if let Ok(filter) = std::env::var("RUZSTD_BENCH_INPUTS") {
        let words: Vec<&str> = filter.split(',').filter(|w| !w.is_empty()).collect();
        inputs.retain(|input| words.iter().any(|w| input.name.contains(w)));
    }
    eprintln!(
        "{} profile, {} threads, commit {}{}, {} inputs",
        profile.name,
        threads,
        &commit[..commit.len().min(12)],
        if dirty { " (dirty)" } else { "" },
        inputs.len()
    );
    let mut results = Vec::new();
    for input in &inputs {
        bench_input(input, &profile, threads, &mut results);
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let input_list: Vec<String> = inputs
        .iter()
        .map(|i| {
            format!(
                "{{\"name\":{},\"bytes\":{},\"source\":{}}}",
                json::string(&i.name),
                i.data.len(),
                json::string(&i.source)
            )
        })
        .collect();
    let json = format!(
        "{{\"schema\":1,\"kind\":{},\"profile\":{},\"timestamp\":{},\"commit\":{},\"dirty\":{},\"subject\":{},\
         \"machine\":{{\"name\":{},\"os\":{},\"arch\":{},\"cpu\":{},\"cores\":{}}},\
         \"rustc\":{},\"threads\":{},\"counters\":{},\"release\":{},\"inputs\":[{}],\"results\":[\n{}\n]}}\n",
        json::string(&kind),
        json::string(profile.name),
        timestamp,
        json::string(&commit),
        dirty,
        json::string(&git(&["log", "-1", "--format=%s"])),
        json::string(&machine),
        json::string(std::env::consts::OS),
        json::string(std::env::consts::ARCH),
        json::string(&cpu),
        std::thread::available_parallelism().map_or(1, |n| n.get()),
        json::string(&command_output("rustc", &["--version"]).unwrap_or_default()),
        threads,
        counters().is_some(),
        if profile.reference && release::AVAILABLE {
            json::string(&release::version())
        } else {
            "null".to_string()
        },
        input_list.join(","),
        results.join(",\n")
    );
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, json).unwrap();
    eprintln!("wrote {}", out.display());
}
