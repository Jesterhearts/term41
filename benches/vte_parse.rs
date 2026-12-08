//! VTE parser throughput benchmarks.
//!
//! Two built-in corpora and focused terminal workloads:
//!
//! * `parse_ascii_heavy` - mostly printable ASCII with newlines, approximating
//!   the output of `cat bigfile.txt`.
//! * `parse_mixed` - ASCII plus CSI colour runs, occasional UTF-8, and an OSC
//!   title to model an interactive shell session.
//!
//! Set `TERM41_BENCH_CORPUS=<path>` to benchmark against an arbitrary file
//! (e.g. captured output of `ls -laR ~`).

use std::hint::black_box;

use config41::ColorPalette;
use config41::FeaturePermissions;
use config41::StatusLineMode;
use config41::TerminalLimits;
use criterion::BatchSize;
use criterion::BenchmarkId;
use criterion::Criterion;
use criterion::Throughput;
use criterion::criterion_group;
use criterion::criterion_main;
use terminal41::Terminal;
use terminal41::TerminalProcessor;
use vtepp::Parser;

fn ascii_heavy_corpus() -> Vec<u8> {
    // Deterministic: repeat a fixed paragraph until we exceed a PTY read-sized
    // buffer so the SIMD loop has many full-width chunks to grind on.
    let line = b"The quick brown fox jumps over the lazy dog. \
                 Pack my box with five dozen liquor jugs. \
                 Sphinx of black quartz, judge my vow. \
                 How vexingly quick daft zebras jump!\n";
    let mut out = Vec::with_capacity(256 * 1024);
    while out.len() < 256 * 1024 {
        out.extend_from_slice(line);
    }
    out
}

fn mixed_corpus() -> Vec<u8> {
    let mut out = Vec::with_capacity(256 * 1024);
    out.extend_from_slice(b"\x1b]0;bench session\x07");
    while out.len() < 256 * 1024 {
        out.extend_from_slice(b"\x1b[2m$\x1b[0m ls -la\n");
        out.extend_from_slice(b"total 42\n");
        out.extend_from_slice(
            b"\x1b[34mdrwxr-xr-x\x1b[0m  5 user user  4096 Apr 13 21:15 \x1b[1;34msrc\x1b[0m\n",
        );
        out.extend_from_slice(b"-rw-r--r--  1 user user  1024 Apr 13 21:15 README.md\n");
        out.extend_from_slice("café résumé naïve ☃ 🦀\n".as_bytes());
        out.extend_from_slice("👩‍❤️‍💋‍👩 👩‍💻".repeat(5).as_bytes());
    }
    out
}

fn load_external_corpus() -> Option<(std::path::PathBuf, Vec<u8>)> {
    let path = std::path::PathBuf::from(std::env::var_os("TERM41_BENCH_CORPUS")?);
    let bytes = std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "could not read TERM41_BENCH_CORPUS {}: {error}",
            path.display()
        )
    });
    Some((path, bytes))
}

fn bench_corpus(
    c: &mut Criterion,
    name: &str,
    data: &[u8],
) {
    let mut group = c.benchmark_group("vte_parse");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_with_input(BenchmarkId::new(name, data.len()), data, |b, data| {
        b.iter(|| {
            let mut parser = Parser::new();
            for action in parser.parse(black_box(data)) {
                black_box(action);
            }
        });
    });
    group.finish();
}

fn new_terminal() -> Terminal {
    Terminal::new(
        120,
        40,
        1000,
        StatusLineMode::Off,
        FeaturePermissions::default(),
        TerminalLimits::default(),
        16,
        8,
        ColorPalette::default(),
    )
}

fn bench_terminal_corpus(
    c: &mut Criterion,
    name: &str,
    data: &[u8],
) {
    let mut group = c.benchmark_group("terminal_process");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_with_input(BenchmarkId::new(name, data.len()), data, |b, data| {
        b.iter_batched(
            || (TerminalProcessor::new(), new_terminal()),
            |(mut processor, mut terminal)| {
                black_box(processor.process_bytes(&mut terminal, black_box(data)));
            },
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

fn bench_all(c: &mut Criterion) {
    let external = load_external_corpus();
    let ascii = ascii_heavy_corpus();
    bench_corpus(c, "ascii_heavy", &ascii);
    bench_terminal_corpus(c, "ascii_heavy", &ascii);

    let mixed = mixed_corpus();
    bench_corpus(c, "mixed", &mixed);
    bench_terminal_corpus(c, "mixed", &mixed);
    bench_slow_states(c);

    if let Some((path, bytes)) = external {
        eprintln!(
            "bench corpus from TERM41_BENCH_CORPUS={} ({} bytes)",
            path.display(),
            bytes.len()
        );
        bench_corpus(c, "external", &bytes);
        bench_terminal_corpus(c, "external", &bytes);
    }
}

fn bench_slow_states(c: &mut Criterion) {
    let escapes = b"\x1b[31m\x1b[0m".repeat(4096);
    bench_terminal_corpus(c, "blank_screen", &escapes);
    bench_terminal_corpus(c, "repeat", &b"x\x1b[4096b".repeat(16));
    c.bench_function("terminal_process/many_command_blocks", |b| {
        b.iter_batched_ref(
            || {
                let mut terminal = new_terminal();
                let mut processor = TerminalProcessor::new();
                let blocks =
                    b"\x1b]133;A\x07$ \x1b]133;B\x07echo x\r\n\x1b]133;C\x07x\r\n\x1b]133;D;0\x07"
                        .repeat(300);
                processor.process_bytes(&mut terminal, &blocks);
                (processor, terminal)
            },
            |(processor, terminal)| {
                black_box(processor.process_bytes(terminal, black_box(&escapes)));
            },
            BatchSize::PerIteration,
        );
    });
    c.bench_function("terminal_process/narrow_full_scrollback", |b| {
        b.iter_batched_ref(
            || {
                let mut terminal = new_terminal();
                let mut processor = TerminalProcessor::new();
                let mut line = vec![b'x'; 120];
                line.extend_from_slice(b"\r\n");
                processor.process_bytes(&mut terminal, &line.repeat(1100));
                terminal
            },
            |terminal| terminal.resize(black_box(20), 40),
            BatchSize::PerIteration,
        );
    });
}

criterion_group!(benches, bench_all);
criterion_main!(benches);
