# Image decoder fuzzing

From `image41`, use nightly Rust and `cargo-fuzz`:

```sh
cargo +nightly fuzz run image_protocols -- -dict=fuzz/image_protocols.dict -max_len=16385
```

The low two bits of the first byte select raw image decoding, sixel, direct Kitty, or inline iTerm2.
Bit 2 selects sixel transparency. The iTerm2 case limits base64 to 4 KiB so larger inputs can reach
the parser's rejection path. Each case caps decoded pixels at 256 KiB and checks that the returned
frames match the reported dimensions. File-backed Kitty requests are outside this target.
