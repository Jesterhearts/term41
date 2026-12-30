use std::hint::black_box;
use std::time::Instant;

use vte_mode41::TextMode;
use vtepp::Parser;

fn measure(
    name: &str,
    input: &[u8],
    parse: impl Fn(&[u8]),
) {
    parse(input);
    let heap = allocation_counter::measure(|| parse(black_box(input)));
    let iterations = (8_388_608 / input.len()).clamp(16, 100_000);
    let start = Instant::now();
    for _ in 0..iterations {
        parse(black_box(input));
    }
    let ns = start.elapsed().as_nanos() / iterations as u128;
    println!(
        "{name:24} {:9} B {ns:10} ns {:8} B peak {:5} allocations",
        input.len(),
        heap.bytes_max,
        heap.count_total
    );
}

fn frame(
    input: &[u8],
    chunk: usize,
) {
    let mut parser = Parser::with_command_limit(TextMode::Utf8, |kind, prefix| match kind {
        vtepp::StringKind::Osc => osc41::command_limit(prefix),
        vtepp::StringKind::Apc => vtepp::MAX_OSC_LEN,
    });
    for bytes in input.chunks(chunk) {
        let mut actions = parser.parse(bytes);
        while let Some(action) = actions.next_action() {
            black_box(action);
        }
    }
}

fn main() {
    measure("hyperlink", b"id=1;https://example.org/", |data| {
        black_box(osc41::hyperlink::parse(data));
    });
    measure(
        "encoded directory",
        format!("file:///{}", "%61".repeat(4095)).as_bytes(),
        |data| {
            black_box(osc41::directory::parse_file_uri(data));
        },
    );
    measure(
        "bad base64",
        format!("SetUserVar=x={}!", "A".repeat(5463)).as_bytes(),
        |data| {
            black_box(osc41::iterm::parse(data));
        },
    );
    measure("sized text", b"66;s=3:n=1:d=2;hello", |data| {
        black_box(osc41::sized_text::parse(data));
    });
    measure(
        "invalid UTF-8",
        &[&b"66;;"[..], &[0xff; 4096]].concat(),
        |data| {
            black_box(osc41::sized_text::parse(data));
        },
    );
    for len in [16384, 65536, 262144, 1048576] {
        let input = format!("\x1b]66;{}\x07\x1b]2;ok\x07", ":".repeat(len));
        measure("overflow, 4 KiB chunks", input.as_bytes(), |data| {
            frame(data, 4096)
        });
        measure("overflow, bytewise", input.as_bytes(), |data| {
            frame(data, 1)
        });
    }
}
