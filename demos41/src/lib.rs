#![forbid(unsafe_code)]
//! Fixed VT samples and reply parsing shared by the native and browser demos.
use std::io;
use std::io::Write;

pub mod capabilities;
pub mod reply_bytes;

pub const DA1: &[u8] = b"\x1b[c";
pub const SIXEL_SAMPLE: &str = include_str!("../resources/icon.six");

pub fn heading(
    out: &mut impl Write,
    title: &str,
) -> io::Result<()> {
    write!(out, "\x1b[1m{}\x1b[0m\r\n\r\n", title)
}

pub fn line(
    out: &mut impl Write,
    text: &str,
) -> io::Result<()> {
    write!(out, "{text}\r\n")
}

pub fn run_sgr_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "SGR Styles")?;
    line(
        out,
        "\x1b[1mBold\x1b[0m  \x1b[2mDim\x1b[0m  \x1b[3mItalic\x1b[0m  \x1b[7mReverse\x1b[0m  \
         \x1b[8mConceal\x1b[0m",
    )?;
    line(out, "\x1b[4mSingle underline\x1b[0m")?;
    line(out, "\x1b[21mDouble underline via SGR 21\x1b[0m")?;
    line(out, "\x1b[4:2mDouble underline via 4:2\x1b[0m")?;
    line(out, "\x1b[4:3mCurly underline\x1b[0m")?;
    line(out, "\x1b[4:4mDotted underline\x1b[0m")?;
    line(out, "\x1b[4:5mDashed underline\x1b[0m")?;
    line(out, "\x1b[9mStrikethrough\x1b[0m  \x1b[53mOverline\x1b[0m")?;
    line(out, "\x1b[38;5;202m256-color foreground\x1b[0m")?;
    line(
        out,
        "\x1b[48;2;20;40;80m\x1b[38;2;240;240;255mTruecolor background\x1b[0m",
    )?;
    line(
        out,
        "\x1b[58;2;255;128;0m\x1b[4mColored underline\x1b[59;24m\x1b[0m",
    )?;
    line(out, "\x1b[5mBlink\x1b[0m  \x1b[6mRapid blink\x1b[0m")?;
    Ok(())
}

pub const STEP_PAUSE: std::time::Duration = std::time::Duration::from_millis(1200);

/// Each step is a complete VT batch. Pause between steps, then let the
/// terminal's image deadlines drive the final playback.
pub const ANIMATION: [&[u8]; 3] = [
    b"\x1b[1mKitty: red, blue, then timed red/blue playback\x1b[0m\r\n\r\n\
      \x1b[4;2H\x1b_Ga=T,i=44,f=32,s=1,v=1,c=10,r=5,C=1,q=2;/wAA/w==\x1b\\\
      \x1b_Ga=f,i=44,s=1,v=1,z=400,q=2;AP8A/w==\x1b\\\
      \x1b_Ga=f,i=44,r=2,s=1,v=1,q=2;AAD//w==\x1b\\\
      \x1b_Ga=f,i=44,s=1,v=1,q=2;AP8A/w==\x1b\\\
      \x1b_Ga=c,i=44,r=2,c=3,w=1,h=1,q=2\x1b\\",
    b"\x1b_Ga=a,i=44,c=3,q=2\x1b\\",
    b"\x1b_Ga=a,i=44,c=1,q=2\x1b\\\
      \x1b_Ga=d,d=f,i=44,r=3,q=2\x1b\\\
      \x1b_Ga=a,i=44,r=1,z=400,s=2,q=2\x1b\\\
      \x1b_Ga=a,i=44,s=3,v=6,q=2\x1b\\\x1b[10;1H",
];
