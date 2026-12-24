# Escape sequence parsing

`vtepp` assembles strings across reads. Use `osc41::command_limit(prefix)` for OSC strings in the
callback passed to `Parser::with_command_limit`. Choose APC limits in the caller; `terminal41` sets
its APC limits for graphics and glyphs. `osc41` parses the arguments of OSC 0, 1, 2, 7, 8 and the
metadata and queries in 1337. `sized-text41` takes the complete OSC 66 payload, including `66;`.
Neither parser changes terminal state.

The terminal reads up to 4096 bytes per slice. Its worker checks the batch deadline after each
completed OSC or APC and yields when the budget expires. This is cooperative: one action can run
past the deadline. Even a discarded string must be scanned for its terminator.

## Tests and measurements

From the workspace root:

```sh
cargo test -p osc41 -p sized-text41 -p vtepp -p terminal41
cargo bench -p osc41 --bench parsing
```

The benchmark reports average elapsed time per input, peak live heap bytes and allocation counts.
Inputs are built before measurement. The overflow cases include parser construction, framing,
discard and recovery. Compare those rows at the same chunk size as input grows. Time should grow
roughly in proportion to input size and peak heap use should stay flat. Allocation tracking uses a
test allocator and can affect timings. It excludes stack space and other threads. The tests enforce
heap and recovery checks without machine-specific timing thresholds.

## Fuzzing

Install nightly Rust and `cargo-fuzz`, then run from `osc41`. The first command seeds the local
corpus with OSC and APC strings at and just above the 16 KiB threshold for command-specific limits.

```sh
cargo run --example seed_corpus
cargo +nightly fuzz run escape_sequences -- -dict=fuzz/escape.dict -max_len=65536 -timeout=2 -rss_limit_mb=512 -runs=100000
```

The target exercises raw fields and compares OSC and APC events from whole, 4096-byte and bytewise
input. The timeout is per input. The memory limit covers the fuzz process, including the sanitizer
and corpus. Replay a saved failure with `cargo +nightly fuzz run escape_sequences <artifact-path>`.
