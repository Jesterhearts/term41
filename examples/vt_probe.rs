//! Local adapter for scripts/vt_diff.mjs. Read one generated JSON case per
//! line.
use std::io;
use std::io::BufRead;

use font41::attrs::CellAttrs;
use input_encoding41::Key;
use input_encoding41::KeyLocation;
use input_encoding41::KittyInput;
use input_encoding41::KittyKeyEventType;
use input_encoding41::Modifiers;
use input_encoding41::NamedKey;
use input_encoding41::PhysicalKey;
use input_encoding41::encode_key_event;
use serde_json::Value;
use serde_json::json;
use terminal41::ColorSource;
use terminal41::HostInput;
use terminal41::HostMouse;
use terminal41::KittyKeys;
use terminal41::MouseButton;
use terminal41::MouseEventKind;
use terminal41::MouseModifiers;
use terminal41::Row;
use terminal41::apply_host_input;
use terminal41::test_support::TestTerm;
use terminal41::view;

fn key_bytes(
    term: &TestTerm,
    name: &str,
    bits: u64,
) -> Vec<u8> {
    let (named, code) = match name {
        "ARROW_UP" => (NamedKey::ArrowUp, PhysicalKey::ArrowUp),
        "HOME" => (NamedKey::Home, PhysicalKey::Home),
        "F1" => (NamedKey::F1, PhysicalKey::F1),
        "F6" => (NamedKey::F6, PhysicalKey::F6),
        "DELETE" => (NamedKey::Delete, PhysicalKey::Delete),
        _ => panic!("unknown probe key {name}"),
    };
    let mut modifiers = Modifiers::empty();
    modifiers.set(Modifiers::SHIFT, bits & 1 != 0);
    modifiers.set(Modifiers::CONTROL, bits & 2 != 0);
    modifiers.set(Modifiers::ALT, bits & 4 != 0);
    let key = Key::Named(named);
    let input = KittyInput {
        key,
        key_without_modifiers: key,
        text: None,
        location: KeyLocation::Standard,
        physical: code,
        modifiers,
        lock_keys: KittyKeys::empty(),
        event_type: KittyKeyEventType::Press,
    };
    encode_key_event(input, &term.keyboard_modes())
        .unwrap_or_default()
        .to_vec()
}

fn mouse_bytes(
    term: &mut TestTerm,
    name: &str,
    bits: u64,
    position: &Value,
) -> Vec<u8> {
    let kind = match name {
        "PRESS" => MouseEventKind::Press,
        "RELEASE" => MouseEventKind::Release,
        "MOTION" => MouseEventKind::Motion,
        _ => panic!("unknown probe mouse action {name}"),
    };
    let pixel_x = dimension(&position[0]);
    let pixel_y = dimension(&position[1]);
    let event = HostMouse {
        kind,
        button: MouseButton::Left,
        col: pixel_x / 6,
        row: pixel_y / 13,
        pixel_x,
        pixel_y,
        mods: MouseModifiers {
            shift: bits & 1 != 0,
            ctrl: bits & 2 != 0,
            alt: bits & 4 != 0,
        },
    };
    apply_host_input(term, HostInput::Mouse(event)).host_bytes
}

fn flag_names(attrs: CellAttrs) -> Vec<&'static str> {
    [
        (CellAttrs::BOLD, "bold"),
        (CellAttrs::DIM, "faint"),
        (CellAttrs::ITALIC, "italic"),
        (CellAttrs::REVERSE, "inverse"),
        (CellAttrs::HIDDEN, "invisible"),
        (CellAttrs::BLINK, "blink"),
        (CellAttrs::STRIKETHROUGH, "strikethrough"),
        (CellAttrs::OVERLINE, "overline"),
        (CellAttrs::PROTECTED, "protected"),
    ]
    .into_iter()
    .filter_map(|(flag, name)| attrs.contains(flag).then_some(name))
    .collect()
}

fn cells(row: &Row) -> Vec<Value> {
    let mut cells = Vec::with_capacity(row.cells().len());
    for (i, text) in row.cells().iter().enumerate() {
        let attrs = row.cell_metadata()[i].attrs;
        let underline = (1..=5)
            .find(|&n| attrs.contains(CellAttrs::underline_from_sgr(n)))
            .unwrap_or(0);
        let fg = row.cell_metadata()[i].fg;
        let bg = row.cell_metadata()[i].bg;
        cells.push(json!({
            "text": text.as_str(), "flags": flag_names(attrs), "underline": underline,
            "fg": (row.cell_metadata()[i].fg_index() != ColorSource::Default).then_some([fg.red,fg.green,fg.blue]),
            "bg": (row.cell_metadata()[i].bg_index() != ColorSource::Default).then_some([bg.red,bg.green,bg.blue]),
            "ul": row.cell_metadata()[i].underline_color.map(|c| [c.red,c.green,c.blue]),
            "link": row.cell_metadata()[i].link.is_some(),
        }));
    }
    cells
}

fn dimension(value: &Value) -> u32 {
    u32::try_from(value.as_u64().expect("integer dimension")).expect("dimension fits u32")
}

fn probe(case: &Value) -> Value {
    let mut cols = dimension(&case["cols"]);
    let mut rows = dimension(&case["rows"]);
    let mut term = TestTerm::new(cols, rows, 100, 13, 6);
    if let Some(settings) = case.get("compatibility") {
        let mut config = config41::Config::default();
        if let Some(value) = settings.get("emoji") {
            config.compatibility.emoji =
                serde_json::from_value(value.clone()).expect("emoji policy");
        }
        if let Some(value) = settings.get("sgr_pixel_origin") {
            config.compatibility.sgr_pixel_origin =
                serde_json::from_value(value.clone()).expect("pixel origin");
        }
        if let Some(value) = settings.get("kitty_cursor_movement") {
            config.compatibility.kitty_cursor_movement =
                serde_json::from_value(value.clone()).expect("cursor policy");
        }
        term.apply_settings((&config).into());
    }
    if let Some(storage) = case.get("storage") {
        term.with_pane_mut(|pane| {
            pane.protocol.limits.kitty_graphics_storage_bytes = dimension(storage) as usize;
        });
    }
    let mut events = Vec::new();
    for step in case["steps"].as_array().expect("steps") {
        if let Some(text) = step.as_str() {
            let chunk = if case["split"] == true {
                1
            } else {
                text.len().max(1)
            };
            for bytes in text.as_bytes().chunks(chunk) {
                term.process(bytes);
            }
        } else if let Some(size) = step.get("resize") {
            cols = dimension(&size[0]);
            rows = dimension(&size[1]);
            term.resize(cols, rows);
        } else {
            let bits = step["mods"].as_u64().expect("modifiers");
            events.push(if let Some(key) = step["key"].as_str() {
                key_bytes(&term, key, bits)
            } else {
                mouse_bytes(
                    &mut term,
                    step["mouse"].as_str().expect("mouse action"),
                    bits,
                    &step["position"],
                )
            });
        }
    }
    let mut result = json!({"reply": term.take_pending_output(), "events": events});
    if case["grid"] == true {
        result["cursor"] = json!([term.cursor_col().min(cols - 1), term.cursor_row()]);
        result["alt"] = json!(term.on_alt_screen());
        result["screen"] = json!(
            (0..rows)
                .map(|i| cells(&term.visible_row(i)))
                .collect::<Vec<_>>()
        );
        term.set_viewport_offset(u32::MAX);
        let mut history = Vec::new();
        while term.viewport_offset() > 0 {
            history.push(cells(&term.visible_row(0)));
            assert_eq!(term.scroll_viewport_down(1), 1, "history traversal stalled");
        }
        result["history"] = json!(history);
    }
    if let Some(observations) = case.get("observations") {
        for field in observations.as_array().expect("observation list") {
            let field = field.as_str().expect("observation name");
            result[field] = match field {
                "title" => json!(term.pane().metadata.current_title.as_deref().unwrap_or("")),
                "pointer" => json!(term.pane().modes.pointer.to_string()),
                "atPrompt" => json!(matches!(
                    term.pane().metadata.shell_integration_phase,
                    terminal41::ShellIntegrationPhase::Prompt
                        | terminal41::ShellIntegrationPhase::Command
                )),
                _ => panic!("unknown probe observation: {field}"),
            };
        }
    }
    if case["group"] == "graphics" {
        let placements = view::visible_images(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            13,
            6,
            term.kitty_images(),
            term.palette(),
            std::time::Instant::now(),
        )
        .count();
        let pixels = term
            .kitty_images()
            .presentation(1, std::time::Instant::now())
            .map(|frame| &frame.image.frames[0].pixels);
        result["cursor"] = json!([term.cursor_col().min(cols - 1), term.cursor_row()]);
        result["graphics"] = json!({"pixels":pixels,"placements":placements});
    }
    result
}

fn main() -> io::Result<()> {
    for line in io::stdin().lock().lines() {
        let case = serde_json::from_str(&line?)?;
        println!("{}", probe(&case));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vt52_keys_use_vt52_sequences_with_kitty_enabled() {
        let mut case = json!({
            "group": "key",
            "cols": 12,
            "rows": 6,
            "steps": [
                "\x1b[>11u",
                "\x1b[?2l",
                {"key": "ARROW_UP", "mods": 7},
                {"key": "F1", "mods": 0},
            ],
        });
        let expected = json!([[27, 65], [27, 80]]);
        for split in [false, true] {
            case["split"] = json!(split);
            assert_eq!(probe(&case)["events"], expected);
        }
    }

    #[test]
    fn osc_observations_follow_requested_fields() {
        // Prompt start resets the pointer, so request the shape afterward.
        let mut case = json!({
            "group": "osc",
            "name": "renamed",
            "cols": 12,
            "rows": 6,
            "steps": [
                "\x1b]2;alpha\x1b\\",
                "\x1b]133;A\x1b\\$ ",
                "\x1b]22;crosshair\x1b\\",
            ],
            "observations": ["title", "pointer", "atPrompt"],
        });
        let result = probe(&case);
        assert_eq!(result["title"], "alpha");
        assert_eq!(result["pointer"], "crosshair");
        assert_eq!(result["atPrompt"], true);

        case["name"] = json!("pointer");
        case["observations"] = json!(["title"]);
        let result = probe(&case);
        assert_eq!(result["title"], "alpha");
        assert!(result.get("pointer").is_none());
        assert!(result.get("atPrompt").is_none());
    }
}
