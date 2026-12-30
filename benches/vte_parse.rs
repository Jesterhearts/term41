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
//!
//! On Unix, `cargo bench --bench vte_parse -- pty_stream` measures 6 MiB
//! from `awk` startup through PTY delivery, parsing and scrollback, without
//! rendering. Both workloads have 65,536 lines of 94 text bytes plus CRLF.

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
use terminal41::publish_terminal_snapshot;
use terminal41::terminal_snapshot_buffer;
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

fn external_corpus_name(bytes: &[u8]) -> String {
    // FNV-1a keeps the name stable across runs and toolchain versions.
    let fingerprint = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("external-{fingerprint:016x}")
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
            let mut actions = parser.parse(black_box(data));
            while let Some(action) = actions.next_action() {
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
        b.iter_batched_ref(
            || (TerminalProcessor::new(), new_terminal()),
            |(processor, terminal)| {
                black_box(processor.process_bytes(terminal, black_box(data)));
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn bench_all(c: &mut Criterion) {
    #[cfg(unix)]
    bench_pty_stream(c);

    let external = load_external_corpus();
    let ascii = ascii_heavy_corpus();
    bench_corpus(c, "ascii_heavy", &ascii);
    bench_terminal_corpus(c, "ascii_heavy", &ascii);

    let mixed = mixed_corpus();
    bench_corpus(c, "mixed", &mixed);
    bench_terminal_corpus(c, "mixed", &mixed);
    bench_slow_states(c);
    bench_snapshot_updates(c);

    if let Some((path, bytes)) = external {
        eprintln!(
            "bench corpus from TERM41_BENCH_CORPUS={} ({} bytes)",
            path.display(),
            bytes.len()
        );
        let name = external_corpus_name(&bytes);
        bench_corpus(c, &name, &bytes);
        bench_terminal_corpus(c, &name, &bytes);
    }
}

#[cfg(unix)]
fn bench_pty_stream(c: &mut Criterion) {
    const LINES: usize = 65_536;
    const TEXT_BYTES: usize = 94;
    // The PTY expands each LF to CRLF. Both lines fit within 120 columns.
    const BYTES: usize = LINES * (TEXT_BYTES + 2);

    let mut group = c.benchmark_group("pty_stream");
    group.sample_size(10);
    group.throughput(Throughput::Bytes(BYTES as u64));
    for (name, text) in [
        ("ascii", "INFO request completed: cafe Tokyo crab "),
        ("mixed_utf8", "INFO request completed: café 東京 🦀 "),
    ] {
        let mut line = text.repeat(2);
        line.push_str(&".".repeat(TEXT_BYTES - line.len()));
        let program = format!(r#"BEGIN {{ for (i = 0; i < {LINES}; i++) print "{line}" }}"#);
        group.bench_function(name, |b| {
            b.iter_batched_ref(
                || (TerminalProcessor::new(), new_terminal()),
                |(processor, terminal)| {
                    let received = process_pty_stream(&program, processor, terminal);
                    assert_eq!(received, BYTES, "unexpected PTY output size");
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

#[cfg(unix)]
fn process_pty_stream(
    program: &str,
    processor: &mut TerminalProcessor,
    terminal: &mut Terminal,
) -> usize {
    use std::sync::Arc;
    use std::sync::OnceLock;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use pty_pipe41::LaunchCommand;
    use pty_pipe41::MAX_READ_CHUNK;
    use pty_pipe41::Pty;
    use pty_pipe41::PtyGeometry;
    use pty_pipe41::PtyLaunchOptions;
    use pty_pipe41::PtyOutputEnd;

    let (_pty, _writer, mut reader) = Pty::spawn_with_options(
        1u64,
        PtyGeometry {
            cols: 120,
            rows: 40,
            cell_width: 8,
            cell_height: 16,
        },
        PtyLaunchOptions {
            command: Some(LaunchCommand::Argv(vec!["awk".into(), program.into()])),
            ..PtyLaunchOptions::default()
        },
        Arc::new(OnceLock::from(thread::current())),
        |_, _| {},
    )
    .expect("spawn awk on a PTY");

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut buffer = [0; MAX_READ_CHUNK];
    let mut received = 0;
    loop {
        reader.clear_pending();
        // Check before reading so EOF cannot hide a final buffered chunk.
        let end = reader.output_end();
        let len = reader.read(&mut buffer);
        if len != 0 {
            black_box(processor.process_bytes(terminal, &buffer[..len]));
            received += len;
        } else if let Some(end) = end {
            assert_eq!(end, PtyOutputEnd::Eof);
            break;
        } else {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "PTY stalled after {received} bytes");
            thread::park_timeout(remaining);
        }
    }
    black_box(processor.finish_input(terminal));
    received
}

fn bench_snapshot_updates(c: &mut Criterion) {
    let mut group = c.benchmark_group("snapshot_updates");
    for (name, bytes) in [
        ("styled_line", b"\r\x1b[31mstatus\x1b[0m".to_vec()),
        ("scroll", b"log line\r\n".repeat(256)),
    ] {
        for rows in [40, 160] {
            let mut terminal = new_terminal();
            terminal.resize(120, rows);
            let mut processor = TerminalProcessor::new();
            // The alternate screen keeps the published height fixed across
            // updates.
            processor.process_bytes(&mut terminal, b"\x1b[?1049h");
            let (mut publisher, _output) = terminal_snapshot_buffer(&mut terminal);
            group.bench_function(BenchmarkId::new(name, rows), |b| {
                b.iter(|| {
                    black_box(processor.process_bytes(&mut terminal, black_box(&bytes)));
                    publish_terminal_snapshot(&mut terminal, &mut publisher);
                });
            });
        }
    }
    group.finish();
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
