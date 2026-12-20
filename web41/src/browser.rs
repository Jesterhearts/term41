use input_encoding41::KittyInput;
use input_encoding41::KittyKeyEventType;
use input_encoding41::kitty_encode_input;
use input_encoding41::legacy_encode_keypad;
use input_encoding41::legacy_encode_named;
use terminal41::HostInput;
use terminal41::HostMouse;
use terminal41::KittyKeys;
use terminal41::MouseButton;
use terminal41::MouseEventKind;
use terminal41::MouseModifiers;
use terminal41::selection;
use terminal41::selection::SelectionMode;
use utils41::Instant;
use wasm_bindgen::Clamped;
use wasm_bindgen::prelude::*;
use web_sys::CanvasRenderingContext2d;
use web_sys::HtmlCanvasElement;
use web_sys::ImageData;
use web_sys::KeyboardEvent;
use winit::keyboard::Key;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use crate::app::App;

#[wasm_bindgen]
pub struct BrowserTerminal {
    app: App,
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    rgba: Vec<u8>,
}
#[wasm_bindgen]
impl BrowserTerminal {
    #[wasm_bindgen(constructor)]
    pub fn new(
        canvas: HtmlCanvasElement,
        scale: f32,
    ) -> Result<BrowserTerminal, JsValue> {
        let ctx = canvas
            .get_context("2d")?
            .ok_or("Canvas 2D unavailable")?
            .dyn_into()?;
        Ok(Self {
            app: App::with_scale(Instant::now(), scale)?,
            canvas,
            ctx,
            rgba: vec![],
        })
    }

    pub fn resize(
        &mut self,
        w: u32,
        h: u32,
        scale: f32,
    ) {
        self.app.resize(w, h, scale)
    }

    pub fn mouse_active(&self) -> bool {
        self.app.mouse_active()
    }

    pub fn selected_text(&self) -> Option<String> {
        let term = &self.app.terminal;
        selection::selection_text(term.selection(), term.active())
    }

    pub fn has_selection(&self) -> bool {
        self.app.terminal.selection().is_some_and(|s| !s.is_empty())
    }

    // A zero click count extends the original drag, including reverse drags.
    pub fn select(
        &mut self,
        x: u32,
        y: u32,
        clicks: u32,
        extend: bool,
    ) {
        let term = &mut self.app.terminal;
        let col = x / term.cell_width();
        let row = y / term.cell_height();
        let screen = term.active();
        let viewport = term.viewport();
        let alt = term.on_alt_screen();
        let next = if clicks == 0 || (extend && term.selection().is_some()) {
            let Some(current) = term.selection() else {
                return;
            };
            let anchor = extend.then(|| current.restart_at_ordered_start());
            let current = anchor.as_ref().unwrap_or(current);
            let Some(next) =
                selection::extend_rendered_selection(current, screen, viewport, alt, col, row)
            else {
                return;
            };
            Some(next)
        } else {
            let mode = match clicks {
                1 => SelectionMode::Char,
                2 => SelectionMode::Word,
                _ => SelectionMode::Line,
            };
            selection::start_rendered_selection(screen, viewport, alt, col, row, mode)
        };
        term.set_selection(next);
    }

    pub fn state(&self) -> String {
        self.app.status.clone()
    }

    pub fn text(
        &mut self,
        text: &str,
    ) {
        if text.len() <= 128 && text.chars().all(|c| !c.is_control()) {
            self.app.input(text.as_bytes(), Instant::now())
        }
    }

    pub fn focus(
        &mut self,
        focused: bool,
    ) {
        self.app
            .host(HostInput::FocusChanged { focused }, Instant::now())
    }

    pub fn hidden(
        &mut self,
        hidden: bool,
    ) {
        self.app.terminal.set_view_hidden(hidden);
    }

    pub fn key(
        &mut self,
        event: KeyboardEvent,
    ) -> bool {
        let Some(bytes) = encode(&event, &self.app.terminal) else {
            return false;
        };
        self.app.input(&bytes, Instant::now());
        true
    }

    pub fn pointer(
        &mut self,
        action: &str,
        button: i16,
        x: u32,
        y: u32,
        shift: bool,
        alt: bool,
        ctrl: bool,
    ) {
        if !self.app.mouse_active() || x >= self.app.width || y >= self.app.height {
            return;
        }
        let kind = match action {
            "pointerdown" | "wheel" => MouseEventKind::Press,
            "pointerup" => MouseEventKind::Release,
            _ => MouseEventKind::Motion,
        };
        let button = match button {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            3 => MouseButton::WheelUp,
            4 => MouseButton::WheelDown,
            _ => MouseButton::None,
        };
        let report = HostMouse {
            kind,
            button,
            col: x / self.app.terminal.cell_width(),
            row: y / self.app.terminal.cell_height(),
            pixel_x: x,
            pixel_y: y,
            mods: MouseModifiers { shift, alt, ctrl },
        };
        self.app.host(HostInput::Mouse(report), Instant::now())
    }

    pub fn draw(&mut self) -> Result<f64, JsValue> {
        let now = Instant::now();
        let deadline = self.app.frame(now)?;
        let (w, h) = (self.app.width, self.app.height);
        if self.canvas.width() != w {
            self.canvas.set_width(w)
        }
        if self.canvas.height() != h {
            self.canvas.set_height(h)
        }
        self.rgba.resize(self.app.pixels.len() * 4, 0);
        for (dest, pixel) in self
            .rgba
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&self.app.pixels)
        {
            let [_, r, g, b] = pixel.to_be_bytes();
            dest.copy_from_slice(&[r, g, b, 255]);
        }
        let image = ImageData::new_with_u8_clamped_array_and_sh(Clamped(&self.rgba), w, h)?;
        self.ctx.put_image_data(&image, 0., 0.)?;
        Ok(deadline.map_or(-1., |t| {
            t.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.
        }))
    }
}
fn encode(
    e: &KeyboardEvent,
    term: &terminal41::Terminal,
) -> Option<Vec<u8>> {
    let key = e.key();
    let named = match key.as_str() {
        "Enter" => NamedKey::Enter,
        "Insert" => NamedKey::Insert,
        "Clear" => NamedKey::Clear,
        "Shift" => NamedKey::Shift,
        "Control" => NamedKey::Control,
        "Alt" => NamedKey::Alt,
        "Meta" => NamedKey::Meta,
        "F1" => NamedKey::F1,
        "F2" => NamedKey::F2,
        "F3" => NamedKey::F3,
        "F4" => NamedKey::F4,
        "F5" => NamedKey::F5,
        "F6" => NamedKey::F6,
        "F7" => NamedKey::F7,
        "F8" => NamedKey::F8,
        "F9" => NamedKey::F9,
        "F10" => NamedKey::F10,
        "F11" => NamedKey::F11,
        "F12" => NamedKey::F12,
        "Escape" => NamedKey::Escape,
        "Tab" => NamedKey::Tab,
        "Backspace" => NamedKey::Backspace,
        "Delete" => NamedKey::Delete,
        "ArrowUp" => NamedKey::ArrowUp,
        "ArrowDown" => NamedKey::ArrowDown,
        "ArrowLeft" => NamedKey::ArrowLeft,
        "ArrowRight" => NamedKey::ArrowRight,
        "Home" => NamedKey::Home,
        "End" => NamedKey::End,
        "PageUp" => NamedKey::PageUp,
        "PageDown" => NamedKey::PageDown,
        _ => return character(e, term, &key),
    };
    encode_event(e, term, Key::Named(named), Key::Named(named))
}
fn character(
    e: &KeyboardEvent,
    term: &terminal41::Terminal,
    text: &str,
) -> Option<Vec<u8>> {
    if text.chars().count() != 1 {
        return None;
    }
    encode_event(
        e,
        term,
        Key::Character(text.into()),
        Key::Character(text.to_lowercase().into()),
    )
}
fn encode_event(
    e: &KeyboardEvent,
    term: &terminal41::Terminal,
    key: Key,
    base: Key,
) -> Option<Vec<u8>> {
    let physical = PhysicalKey::from_key_code_attribute_value(&e.code());
    let location = match e.location() {
        1 => KeyLocation::Left,
        2 => KeyLocation::Right,
        3 => KeyLocation::Numpad,
        _ => KeyLocation::Standard,
    };
    let mut modifiers = ModifiersState::empty();
    modifiers.set(ModifiersState::SHIFT, e.shift_key());
    modifiers.set(ModifiersState::ALT, e.alt_key());
    modifiers.set(ModifiersState::CONTROL, e.ctrl_key());
    modifiers.set(ModifiersState::SUPER, e.meta_key());
    let mut lock_keys = KittyKeys::empty();
    lock_keys.set(KittyKeys::CAPS_LOCK, e.get_modifier_state("CapsLock"));
    lock_keys.set(KittyKeys::NUM_LOCK, e.get_modifier_state("NumLock"));
    let event_type = if e.type_() == "keyup" {
        KittyKeyEventType::Release
    } else if e.repeat() {
        KittyKeyEventType::Repeat
    } else {
        KittyKeyEventType::Press
    };
    let input = KittyInput {
        key: &key,
        key_without_modifiers: &base,
        text: key.to_text(),
        physical,
        location,
        modifiers,
        lock_keys,
        event_type,
    };
    let c1 = term.modes.c1_mode;
    if let Some(bytes) = kitty_encode_input(input, term.kitty_keyboard.current(), c1) {
        return Some(bytes);
    }
    if event_type == KittyKeyEventType::Release {
        return None;
    }
    if let Some(bytes) = legacy_encode_keypad(
        &key,
        location,
        physical,
        modifiers,
        terminal41::view::app_keypad(term.active()),
        lock_keys.contains(KittyKeys::NUM_LOCK),
        c1,
        term.modes.vt52_mode,
    ) {
        return Some(bytes);
    }
    match key {
        Key::Named(named) => legacy_encode_named(
            named,
            modifiers,
            terminal41::view::app_cursor_keys(term.active()),
            c1,
            term.modes.vt52_mode,
        ),
        Key::Character(ref text) if e.ctrl_key() => {
            let latin =
                input_encoding41::latin_shortcut_letter(&key, physical).map(|ch| ch.to_string());
            input_encoding41::ctrl_byte(latin.as_deref().unwrap_or(text)).map(|b| vec![b])
        }
        Key::Character(text) => Some(text.as_bytes().to_vec()),
        _ => None,
    }
}
