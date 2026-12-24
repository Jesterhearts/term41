use std::collections::HashMap;

use input_encoding41::KittyInput;
use input_encoding41::KittyKeyEventType;
use input_encoding41::KittyKeyIdentity;
use input_encoding41::encode_tracked_key_event;
use input_encoding41::kitty_encode_release;
use input_encoding41::legacy_control_byte;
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
use crate::canvas_pixels::CanvasPixels;

#[wasm_bindgen]
pub struct BrowserTerminal {
    app: App,
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    pixels: CanvasPixels,
    kitty_presses: HashMap<String, KittyKeyIdentity>,
    lock_keys: KittyKeys,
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
            pixels: CanvasPixels::default(),
            kitty_presses: HashMap::new(),
            lock_keys: KittyKeys::empty(),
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

    pub fn context_restored(&mut self) {
        self.pixels.invalidate();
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
    ) -> bool {
        let term = &mut self.app.terminal;
        let col = x / term.cell_width();
        let row = y / term.cell_height();
        let screen = term.active();
        let viewport = term.viewport();
        let alt = term.on_alt_screen();
        let next = if clicks == 0 || (extend && term.selection().is_some()) {
            let Some(current) = term.selection() else {
                return false;
            };
            let anchor = extend.then(|| current.restart_at_ordered_start());
            let current = anchor.as_ref().unwrap_or(current);
            let Some(next) =
                selection::extend_rendered_selection(current, screen, viewport, alt, col, row)
            else {
                return false;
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
        if next.as_ref() == term.selection() {
            return false;
        }
        term.set_selection(next);
        true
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
        let now = Instant::now();
        if !focused {
            let modes = self.app.terminal.keyboard_modes();
            for (_, press) in self.kitty_presses.drain() {
                if let Some(bytes) =
                    kitty_encode_release(press, ModifiersState::empty(), self.lock_keys, &modes)
                {
                    self.app.input(&bytes, now);
                }
            }
        }
        self.app.host(HostInput::FocusChanged { focused }, now)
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
        let code = event.code();
        let physical = PhysicalKey::from_key_code_attribute_value(&code);
        self.lock_keys
            .set(KittyKeys::CAPS_LOCK, event.get_modifier_state("CapsLock"));
        self.lock_keys
            .set(KittyKeys::NUM_LOCK, event.get_modifier_state("NumLock"));
        let mut press = self.kitty_presses.remove(&code);
        let bytes = encode(
            &event,
            &self.app.terminal,
            physical,
            self.lock_keys,
            &mut press,
        );
        if let Some(press) = press {
            self.kitty_presses.insert(code, press);
        }
        let Some(bytes) = bytes else {
            return false;
        };
        self.app.input(&bytes, Instant::now());
        true
    }

    pub fn control_byte(
        &self,
        event: &KeyboardEvent,
    ) -> Option<u8> {
        let key = character_key(&event.key())?;
        legacy_control_byte(
            &key,
            PhysicalKey::from_key_code_attribute_value(&event.code()),
        )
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
            self.canvas.set_width(w);
            self.pixels.invalidate();
        }
        if self.canvas.height() != h {
            self.canvas.set_height(h);
            self.pixels.invalidate();
        }
        if let Some(region) = self.pixels.prepare(&self.app.pixels, w, h) {
            let image = ImageData::new_with_u8_clamped_array_and_sh(
                Clamped(self.pixels.rgba()),
                region.x.len() as u32,
                region.y.len() as u32,
            )?;
            self.ctx
                .put_image_data(&image, region.x.start as f64, region.y.start as f64)?;
            self.pixels.presented(&self.app.pixels, w, h, region);
        }
        Ok(deadline.map_or(-1., |t| {
            t.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.
        }))
    }
}
fn encode(
    e: &KeyboardEvent,
    term: &terminal41::Terminal,
    physical: PhysicalKey,
    lock_keys: KittyKeys,
    press: &mut Option<KittyKeyIdentity>,
) -> Option<Vec<u8>> {
    let mut modifiers = ModifiersState::empty();
    modifiers.set(ModifiersState::SHIFT, e.shift_key());
    modifiers.set(ModifiersState::ALT, e.alt_key());
    modifiers.set(ModifiersState::CONTROL, e.ctrl_key());
    modifiers.set(ModifiersState::SUPER, e.meta_key());
    let modes = term.keyboard_modes();
    if e.type_() == "keyup" {
        return kitty_encode_release(press.take()?, modifiers, lock_keys, &modes);
    }
    let (key, base) = logical_keys(e)?;
    let location = match e.location() {
        1 => KeyLocation::Left,
        2 => KeyLocation::Right,
        3 => KeyLocation::Numpad,
        _ => KeyLocation::Standard,
    };
    let event_type = if e.repeat() {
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
    encode_tracked_key_event(input, &modes, press)
}

fn logical_keys(e: &KeyboardEvent) -> Option<(Key, Key)> {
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
        _ => {
            let character = character_key(&key)?;
            return Some((character, Key::Character(key.to_lowercase().into())));
        }
    };
    Some((Key::Named(named), Key::Named(named)))
}
fn character_key(text: &str) -> Option<Key> {
    (text.chars().count() == 1).then(|| Key::Character(text.into()))
}
