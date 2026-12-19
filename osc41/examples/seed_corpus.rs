//! Seed the default fuzz corpus at the point where vtepp selects a command
//! limit.
use std::fs;
use std::path::Path;

fn main() -> std::io::Result<()> {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/escape_sequences");
    fs::create_dir_all(&corpus)?;
    for (name, prefix) in [
        ("title", "]2;"),
        ("path", "]7;file:///"),
        ("link", "]8;;"),
        ("clipboard", "]52;c;"),
        ("sizing", "]66;"),
        ("shell", "]133;"),
        ("transfer", "]5113;"),
        ("image", "]1337;File="),
        ("variable", "]1337;SetUserVar=x="),
        ("graphics", "_G;"),
        ("unknown", "_X"),
    ] {
        for len in [vtepp::STRING_PREFIX_LEN, vtepp::STRING_PREFIX_LEN + 1] {
            let padding = "A".repeat(len - (prefix.len() - 1));
            let stream = format!("\x1b{prefix}{padding}\x1b\\\x1b]2;ok\x07");
            fs::write(corpus.join(format!("{name}-{len}")), stream)?;
        }
    }
    Ok(())
}
