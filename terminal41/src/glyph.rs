//! APC 25a1. Only validated hex fields can be echoed to the host.
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use font41::glyph::Format;
use font41::glyph::Glyph;
use font41::glyph::Placement;
use font41::glyph::Slot;

use crate::Terminal;
use crate::conformance::write_apc;

const MALFORMED: &str = "malformed_payload";

#[cfg(test)]
mod tests;

pub(crate) fn handle(
    data: &[u8],
    terminal: &mut Terminal,
    out: &mut Vec<u8>,
) {
    let mode = terminal.modes.c1_mode;
    let Some((&verb, rest)) = data.split_first() else {
        return;
    };
    let fields = match rest {
        [] => &[][..],
        [b';', fields @ ..] => fields,
        _ => return,
    };
    if verb == b's' {
        // A host may echo replies back. Never answer an advertisement.
        if !fields.split(|b| *b == b';').any(|f| f.starts_with(b"fmt=")) {
            write_apc(out, mode, format_args!("25a1;s;fmt=glyf,colrv0,colrv1"));
        }
        return;
    }
    if verb == b'q' {
        if let Some(response) = query(fields, terminal) {
            write_apc(out, mode, format_args!("25a1;q;{response}"));
        }
        return;
    }
    if !matches!(verb, b'r' | b'c') {
        return;
    }
    // Base64 padding can look like a parameter. Split by position first.
    let (header, payload) = if verb == b'r' {
        let mut parts = fields.rsplitn(2, |b| *b == b';');
        let payload = parts.next().unwrap_or_default();
        (parts.next().unwrap_or_default(), payload)
    } else {
        (fields, &[][..])
    };
    // A registration reply may end with status instead of a payload.
    if is_reply_field(payload) {
        return;
    }
    let mut params = Params::default();
    for field in header.split(|b| *b == b';') {
        if is_reply_field(field) {
            return;
        }
        params.add(field, verb);
    }
    let result = params.apply(verb, payload, terminal);
    if params.reply == Some("0") || params.reply == Some("2") && result.is_ok() {
        return;
    }
    let cp = params
        .cp
        .filter(|cp| valid_hex(cp))
        .map_or_else(String::new, |cp| format!("cp={cp};"));
    let verb = verb as char;
    match result {
        Ok(()) => write_apc(out, mode, format_args!("25a1;{verb};{cp}status=0")),
        Err(reason) => write_apc(
            out,
            mode,
            format_args!("25a1;{verb};{cp}status=1;reason={reason}"),
        ),
    }
}

fn is_reply_field(field: &[u8]) -> bool {
    field.starts_with(b"status=") || field.starts_with(b"reason=")
}

fn valid_hex(value: &str) -> bool {
    (1..=6).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn scalar(value: &str) -> Option<char> {
    if !valid_hex(value) {
        return None;
    }
    char::from_u32(u32::from_str_radix(value, 16).ok()?)
}

fn query(
    fields: &[u8],
    terminal: &Terminal,
) -> Option<String> {
    let mut target = None;
    for field in fields.split(|b| *b == b';').filter(|f| !f.is_empty()) {
        let field = std::str::from_utf8(field).unwrap_or_default();
        match field.split_once('=') {
            Some(("status" | "reason", _)) => return None,
            Some(("cp" | "grapheme", _)) if target.is_none() => target = Some(field),
            Some(("cp" | "grapheme", _)) | None => return Some("reason=malformed_query".into()),
            _ => {}
        }
    }
    Some(coverage(target.unwrap_or_default(), terminal))
}

fn coverage(
    field: &str,
    terminal: &Terminal,
) -> String {
    if let Some(cp) = field.strip_prefix("cp=").and_then(scalar) {
        let registered = Slot::new(cp).is_some_and(|slot| {
            terminal
                .protocol
                .drcs
                .render_glyphs()
                .registration(slot)
                .is_some()
        });
        let system = terminal
            .metrics
            .grapheme_widths
            .as_ref()
            .and_then(|fonts| fonts.covers(cp));
        let status = match (system, registered) {
            (Some(true), true) => "system,glossary",
            (_, true) => "glossary",
            (Some(true), false) => "system",
            (Some(false), false) => "",
            (None, false) => return format!("{field};reason=unknown"),
        };
        return format!("{field};status={status}");
    }
    if let Some(list) = field.strip_prefix("grapheme=")
        && list.len() < 32 * 7
        && list.split(',').count() <= 32
        && list.split(',').all(|s| scalar(s).is_some())
    {
        return format!("{field};reason=unsupported");
    }
    "reason=malformed_query".into()
}

#[derive(Default)]
struct Params<'a> {
    cp: Option<&'a str>,
    reply: Option<&'a str>,
    format: Option<&'a str>,
    placement: Placement,
    invalid: bool,
    placement_keys: Vec<&'a str>,
}

impl<'a> Params<'a> {
    fn add(
        &mut self,
        field: &'a [u8],
        verb: u8,
    ) {
        if field.is_empty() {
            return;
        }
        let Some((key, value)) = std::str::from_utf8(field)
            .ok()
            .and_then(|s| s.split_once('='))
        else {
            self.invalid = true;
            return;
        };
        self.invalid |= match key {
            "cp" => self.cp.replace(value).is_some(),
            "reply" => self.reply.replace(value).is_some(),
            "fmt" if verb == b'r' => self.format.replace(value).is_some(),
            _ if verb == b'r' => match self.placement.set(key, value) {
                Ok(false) => false,
                Ok(true) if !self.placement_keys.contains(&key) => {
                    self.placement_keys.push(key);
                    false
                }
                _ => true,
            },
            _ => false,
        };
    }

    fn apply(
        &self,
        verb: u8,
        payload: &[u8],
        terminal: &mut Terminal,
    ) -> Result<(), &'static str> {
        let slot = || {
            self.cp
                .and_then(scalar)
                .and_then(Slot::new)
                .ok_or("out_of_namespace")
        };
        let store = &mut terminal.protocol.drcs;
        if verb == b'c' {
            let target = self.cp.map(|_| slot()).transpose()?;
            if self.invalid {
                return Err(MALFORMED);
            }
            store.clear_registration(target);
            return Ok(());
        }
        let slot = slot()?;
        let format = match self.format.unwrap_or("glyf") {
            "glyf" => Format::Glyf,
            "colrv0" => Format::ColrV0,
            "colrv1" => Format::ColrV1,
            _ => return Err("unsupported_format"),
        };
        if self.invalid {
            return Err(MALFORMED);
        }
        let max_encoded = Glyph::MAX_BYTES.div_ceil(3) * 4;
        if payload.len() > max_encoded || payload.len() == max_encoded && !payload.ends_with(b"=") {
            return Err("payload_too_large");
        }
        let bytes = STANDARD.decode(payload).map_err(|_| MALFORMED)?;
        let glyph = Glyph::decode_format(&bytes, self.placement, format)?;
        store.register(slot, glyph, terminal.protocol.limits.glyph_storage_bytes)
    }
}
