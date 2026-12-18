#![forbid(unsafe_code)]

use std::io;

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let disposable = match args.next().as_deref() {
        None => false,
        Some(arg) if arg == "--disposable-terminal" && args.next().is_none() => true,
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: selftest41 [--disposable-terminal]",
            ));
        }
    };
    selftest41::run(disposable)
}
