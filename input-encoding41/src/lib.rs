//! Encode keyboard events and IME commits for terminal applications.

mod keypad;
mod kitty;
mod legacy;
mod shortcuts;

pub use keypad::legacy_encode_keypad;
pub use kitty::KittyInput;
pub use kitty::KittyKeyEventType;
pub use kitty::KittyKeyIdentity;
pub use kitty::kitty_encode_ime_commit;
pub use kitty::kitty_encode_input;
pub use kitty::kitty_encode_press;
pub use legacy::function_key_tilde_code;
pub use legacy::legacy_encode_named;
pub use legacy::modify_other_key;
pub use shortcuts::ctrl_byte;
pub use shortcuts::latin_shortcut_letter;
use terminal41::C1Mode;

fn encode_csi_bytes(
    args: std::fmt::Arguments<'_>,
    c1_mode: C1Mode,
) -> Vec<u8> {
    let mut out = Vec::new();
    if c1_mode == C1Mode::EightBit {
        out.push(0x9B);
    } else {
        out.extend_from_slice(b"\x1b[");
    }
    use std::io::Write as _;
    out.write_fmt(args).expect("write to Vec is infallible");
    out
}

fn encode_ss3_bytes(
    final_byte: char,
    c1_mode: C1Mode,
) -> Vec<u8> {
    let mut out = Vec::new();
    if c1_mode == C1Mode::EightBit {
        out.push(0x8F);
    } else {
        out.extend_from_slice(b"\x1bO");
    }
    out.push(final_byte as u8);
    out
}
