use std::fmt::Write as _;

use crate::reply_bytes::Utf8Boundary;

#[derive(Clone, Debug, Default)]
pub struct CapabilityReport {
    pub raw_reply: Option<Vec<u8>>,
    pub level: Option<u16>,
    pub features: Vec<u16>,
    pub query_ok: bool,
}

pub fn parse_da1_reply(bytes: &[u8]) -> Option<CapabilityReport> {
    let reply = &bytes[da1_reply_range(bytes, Utf8Boundary::default())?];
    let prefix = if reply[0] == 0x9b { 2 } else { 3 };
    let payload = &reply[prefix..reply.len() - 1];
    let payload = std::str::from_utf8(payload).ok()?;
    let mut parts = payload.split(';');
    let level = parts.next()?.parse().ok()?;
    let mut features = Vec::new();
    for part in parts {
        if let Ok(code) = part.parse() {
            features.push(code);
        }
    }
    Some(CapabilityReport {
        raw_reply: Some(reply.to_vec()),
        level: Some(level),
        features,
        query_ok: true,
    })
}

pub fn da1_reply_range(
    bytes: &[u8],
    utf8: Utf8Boundary,
) -> Option<std::ops::Range<usize>> {
    for (start, body) in utf8.control_starts(bytes, *b"\x1b[", 0x9b) {
        if bytes.get(body) != Some(&b'?') {
            continue;
        }
        let payload_start = body + 1;
        let payload = &bytes[payload_start..];
        let Some(payload_end) = payload
            .iter()
            .position(|b| !b.is_ascii_digit() && *b != b';')
        else {
            continue;
        };
        if payload[payload_end] == b'c'
            && payload[..payload_end]
                .split(|&b| b == b';')
                .next()
                .is_some_and(|level| {
                    std::str::from_utf8(level)
                        .ok()
                        .and_then(|level| level.parse::<u16>().ok())
                        .is_some()
                })
        {
            return Some(start..payload_start + payload_end + 1);
        }
    }
    None
}

pub fn fallback_report() -> CapabilityReport {
    CapabilityReport {
        raw_reply: None,
        level: None,
        features: Vec::new(),
        query_ok: false,
    }
}

pub fn format_status(
    report: &CapabilityReport,
    width: usize,
) -> String {
    if width == 0 {
        return String::new();
    }

    if !report.query_ok {
        return truncate("DA1: no reply", width);
    }

    let mut out = match report.level {
        Some(level) => format!(
            "DA1 {}",
            level_label(level).map_or_else(|| level.to_string(), |label| label.short.to_owned())
        ),
        None => "DA1".to_owned(),
    };
    let mut codes = report.features.clone();
    codes.sort_unstable();
    for code in codes {
        let label = match (report.level, code) {
            (Some(1), 2) => "AVO (2)".to_owned(),
            (Some(1), _) => code.to_string(),
            _ => {
                feature_label(code).map_or_else(|| code.to_string(), |label| label.short.to_owned())
            }
        };
        if push_segment(&mut out, &label, width) {
            break;
        }
    }
    truncate(&out, width)
}

pub fn describe(report: &CapabilityReport) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(raw) = &report.raw_reply {
        lines.push(format!("Raw DA1 reply: {}", raw.escape_ascii()));
    } else {
        lines.push(String::from("Raw DA1 reply: unavailable"));
    }

    if let Some(level) = report.level {
        if let Some(label) = level_label(level) {
            lines.push(format!(
                "Reported operating level: {} ({})",
                label.long, level
            ));
        } else {
            lines.push(format!("Reported operating level: {}", level));
        }
    } else {
        lines.push(String::from("Reported operating level: unknown"));
    }

    if report.features.is_empty() {
        lines.push(String::from("Feature bits: none reported"));
    } else {
        let mut feature_text = String::from("Feature bits:");
        for code in &report.features {
            let label = match (report.level, *code) {
                (Some(1), 2) => "Advanced Video Option (2)".to_owned(),
                (Some(1), _) => format!("option-{code}"),
                _ => feature_label(*code)
                    .map(|label| label.long.to_string())
                    .unwrap_or_else(|| unknown_feature_label(*code)),
            };
            let _ = write!(feature_text, " {}", label);
        }
        lines.push(feature_text);
    }

    lines
}

#[derive(Clone, Copy)]
struct FeatureLabel {
    short: &'static str,
    long: &'static str,
}

#[derive(Clone, Copy)]
struct LevelLabel {
    short: &'static str,
    long: &'static str,
}

fn level_label(level: u16) -> Option<LevelLabel> {
    match level {
        1 => Some(LevelLabel {
            short: "VT100",
            long: "VT100 family (legacy identity)",
        }),
        61 => Some(LevelLabel {
            short: "VT100-L1",
            long: "VT100 family / level 1",
        }),
        62 => Some(LevelLabel {
            short: "VT200-L2",
            long: "VT200 family / level 2",
        }),
        63 => Some(LevelLabel {
            short: "VT300-L3",
            long: "VT300 family / level 3",
        }),
        64 => Some(LevelLabel {
            short: "VT400-L4",
            long: "VT400 family / level 4",
        }),
        _ => None,
    }
}

fn feature_label(code: u16) -> Option<FeatureLabel> {
    match code {
        1 => Some(FeatureLabel {
            short: "132col",
            long: "132 columns (1)",
        }),
        4 => Some(FeatureLabel {
            short: "Sixel",
            long: "Sixel graphics (4)",
        }),
        6 => Some(FeatureLabel {
            short: "SelErase",
            long: "Selective erase (6)",
        }),
        7 => Some(FeatureLabel {
            short: "DRCS",
            long: "DRCS / soft chars (7)",
        }),
        8 => Some(FeatureLabel {
            short: "UDK",
            long: "User-defined keys (8)",
        }),
        9 => Some(FeatureLabel {
            short: "NRCS",
            long: "National replacement character sets (9)",
        }),
        15 => Some(FeatureLabel {
            short: "Tech",
            long: "DEC Technical characters (15)",
        }),
        21 => Some(FeatureLabel {
            short: "HScroll",
            long: "Horizontal scrolling (21)",
        }),
        22 => Some(FeatureLabel {
            short: "Color",
            long: "ANSI color (22)",
        }),
        28 => Some(FeatureLabel {
            short: "Rect",
            long: "Rectangular ops (28)",
        }),
        29 => Some(FeatureLabel {
            short: "Locator",
            long: "ANSI text locator (29)",
        }),
        32 => Some(FeatureLabel {
            short: "Macros",
            long: "Macros (32)",
        }),
        _ => None,
    }
}

fn unknown_feature_label(code: u16) -> String {
    format!("feature-{}", code)
}

fn push_segment(
    out: &mut String,
    segment: &str,
    width: usize,
) -> bool {
    let candidate = if out.ends_with(' ') {
        format!("{}{}", out, segment)
    } else {
        format!("{} | {}", out, segment)
    };
    if candidate.chars().count() > width {
        return true;
    }
    *out = candidate;
    false
}

fn truncate(
    text: &str,
    width: usize,
) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "…".to_string();
    }
    text.chars().take(width - 1).chain(['…']).collect()
}

#[cfg(test)]
mod tests {
    use super::parse_da1_reply;

    #[test]
    fn summarizes_legacy_and_unknown_parameters() {
        let legacy = parse_da1_reply(b"\x1b[?1;2c").unwrap();
        assert_eq!(super::format_status(&legacy, 80), "DA1 VT100 | AVO (2)");
        let unknown = parse_da1_reply(b"\x9b?82;93c").unwrap();
        assert_eq!(super::format_status(&unknown, 80), "DA1 82 | 93");
    }

    #[test]
    fn parses_seven_bit_da1_reply() {
        let raw = b"\x1b[?64;7;21;22;28;29c";
        let report = parse_da1_reply(raw).unwrap();
        assert_eq!(report.raw_reply.as_deref(), Some(raw.as_slice()));
        assert_eq!(report.level, Some(64));
        assert_eq!(report.features, vec![7, 21, 22, 28, 29]);
    }

    #[test]
    fn parses_eight_bit_da1_reply() {
        let raw = b"\x9b?63;7;21;22;28;29;32c";
        let report = parse_da1_reply(raw).unwrap();
        assert_eq!(report.raw_reply.as_deref(), Some(raw.as_slice()));
        assert_eq!(report.level, Some(63));
        assert_eq!(report.features, vec![7, 21, 22, 28, 29, 32]);
    }
}
