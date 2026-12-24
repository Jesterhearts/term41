//! Encode clipboard replies in the terminal's selected C1 mode.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clip41::ClipboardKind;
use clip41::mime::Formats;
use clip41::mime::{
    self,
};
use vte_mode41::C1Mode;

use crate::conformance::write_osc;
use crate::conformance::{
    self,
};

#[derive(Debug, Clone)]
pub(crate) struct KittyReply {
    pub(crate) mode: C1Mode,
    pub(crate) id: String,
    pub(crate) operation: &'static str,
    pub(crate) primary: bool,
}

impl KittyReply {
    pub(crate) fn status(
        &self,
        out: &mut Vec<u8>,
        status: &str,
    ) {
        write_osc(
            out,
            self.mode,
            format_args!("5522;type={}:status={status}{}", self.operation, self.id),
        );
    }

    pub(crate) fn read(
        &self,
        out: &mut Vec<u8>,
        parts: &Formats,
    ) {
        self.status(out, if self.primary { "OK:loc=primary" } else { "OK" });
        self.data(out, parts);
    }

    fn data(
        &self,
        out: &mut Vec<u8>,
        parts: &Formats,
    ) {
        for (name, data) in parts {
            let mime = STANDARD.encode(name);
            for chunk in data.chunks(4096) {
                write_osc(
                    out,
                    self.mode,
                    format_args!(
                        "5522;type=read:status=DATA{}:mime={mime};{}",
                        self.id,
                        STANDARD.encode(chunk)
                    ),
                );
            }
        }
        self.status(out, "DONE");
    }
}

/// Announce the text representation without disclosing its contents.
pub fn paste_event(
    mode: C1Mode,
    kind: ClipboardKind,
) -> Vec<u8> {
    announce(mode, kind, mime::TEXT.as_bytes(), None)
}

pub(crate) fn announce(
    mode: C1Mode,
    kind: ClipboardKind,
    types: &[u8],
    password: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let reply = KittyReply {
        mode,
        id: String::new(),
        operation: "read",
        primary: kind == ClipboardKind::Primary,
    };
    let mut status = String::from(if reply.primary {
        "OK:loc=primary"
    } else {
        "OK"
    });
    if let Some(password) = password {
        status.push_str(":pw=");
        status.push_str(password);
    }
    reply.status(&mut out, &status);
    reply.data(&mut out, &vec![(".".into(), types.into())]);
    out
}

pub(super) fn append_osc52_response(
    output: &mut Vec<u8>,
    text: &str,
    response_selector: &[u8],
    c1_mode: C1Mode,
) {
    let encoded_len = base64::encoded_len(text.len(), true).expect("OSC 52 response fits");
    output.reserve(encoded_len + response_selector.len() + 8);
    conformance::push_osc_prefix(output, c1_mode);
    output.extend_from_slice(b"52;");
    output.extend_from_slice(response_selector);
    output.push(b';');
    let start = output.len();
    output.resize(start + encoded_len, 0);
    STANDARD
        .encode_slice(text.as_bytes(), &mut output[start..])
        .expect("reserved space for the base64 response");
    conformance::push_st(output, c1_mode);
}
