use std::sync::Arc;

use config41::ColorPalette;
use osc41::color::ColorTarget;
use palette::Srgb;
use palette::Srgba;

use crate::DecColorState;
use crate::Screen;
use crate::Terminal;
use crate::control::TerminalColors;
use crate::dec::color::effective_palette;
use crate::dec::color::rebase_all_indexed_entries;
use crate::dec::color::rebase_default_entries;
use crate::dec::color::rebase_indexed_entry;
use crate::dec::color::restore_color_table;
use crate::screen::palette_sync::apply_palette_to_screens;

pub(crate) fn restore_dec_color_table(
    terminal: &mut Terminal,
    payload: &[u8],
) -> crate::snapshot_dirty::DirtyHint {
    let old_table = terminal.colors.dec_color.table;
    if !restore_color_table(
        std::sync::Arc::make_mut(&mut terminal.colors.dec_color),
        payload,
    ) {
        return crate::snapshot_dirty::DirtyHint::NONE;
    }
    if old_table == terminal.colors.dec_color.table {
        return crate::snapshot_dirty::DirtyHint::NONE;
    }
    let palette = effective_runtime_palette(
        &terminal.colors.base_palette,
        &terminal.colors.runtime_colors,
        &terminal.colors.dec_color,
    );
    sync_effective_palette(
        [&mut terminal.active, &mut terminal.stash],
        &mut terminal.colors.palette,
        &terminal.colors.dec_color,
        palette,
        true,
    );
    crate::snapshot_dirty::DirtyHint::MARKS
}

pub(crate) fn assign_dec_color(
    colors: TerminalColors<'_>,
    screens: [&mut Screen; 2],
    (item, fg, bg): (u16, u16, u16),
) {
    use crate::dec::color::TEXT_COLOR_ASSIGNMENT_CLASS;
    use crate::dec::color::assign_color;

    if assign_color(Arc::make_mut(colors.dec), item, fg, bg) && item == TEXT_COLOR_ASSIGNMENT_CLASS
    {
        let updated = effective_runtime_palette(colors.base, colors.overrides, colors.dec);
        sync_effective_palette(screens, colors.palette, colors.dec, updated, false);
    }
}

pub(crate) fn sync_effective_palette(
    [active, stash]: [&mut Screen; 2],
    palette: &mut Arc<ColorPalette>,
    dec: &DecColorState,
    updated: ColorPalette,
    table_changed: bool,
) {
    let changed = **palette != updated;
    if changed {
        *palette = Arc::new(updated);
    }
    if changed || table_changed {
        apply_palette_to_screens(active, stash, palette, dec);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeColorOverrides {
    indexed: [Option<Srgba<u8>>; 256],
    foreground: Option<Srgba<u8>>,
    background: Option<Srgba<u8>>,
    cursor: CursorColor,
    cursor_text: SpecialColor,
    selection_fg: SpecialColor,
    selection_bg: SpecialColor,
    visual_bell: SpecialColor,
    transparent: [Option<BackgroundColor>; 7],
}

/// A match without an explicit opacity follows the window, even after reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundColor {
    Window(Srgb<u8>),
    Explicit(Srgba<u8>),
}

impl BackgroundColor {
    pub fn rgb(self) -> Srgb<u8> {
        match self {
            Self::Window(rgb) => rgb,
            Self::Explicit(rgba) => rgba.color,
        }
    }

    pub fn resolve(
        self,
        window: u8,
    ) -> Srgba<u8> {
        match self {
            Self::Window(color) => Srgba::new(color.red, color.green, color.blue, window),
            Self::Explicit(color) => color,
        }
    }
}

impl RuntimeColorOverrides {
    pub(crate) fn transparent(
        &self,
        index: usize,
    ) -> Option<BackgroundColor> {
        self.transparent[index]
    }

    pub fn transparent_match(
        &self,
        rgb: Srgb<u8>,
    ) -> Option<BackgroundColor> {
        self.transparent
            .iter()
            .flatten()
            .copied()
            .find(|entry| entry.rgb() == rgb)
    }

    pub fn indexed(
        &self,
        index: u8,
    ) -> Option<Srgba<u8>> {
        self.indexed[usize::from(index)]
    }

    /// DEC reserves two table slots for the default colors. SGR indexed
    /// colors with the same numbers still use their own palette entries.
    pub fn dec(
        &self,
        index: u8,
    ) -> Option<Srgba<u8>> {
        match index {
            crate::dec::color::DEFAULT_TEXT_FG_INDEX => self.foreground,
            crate::dec::color::DEFAULT_TEXT_BG_INDEX => self.background,
            _ => self.indexed(index),
        }
    }

    pub fn cursor(&self) -> Option<Srgba<u8>> {
        match self.cursor {
            CursorColor::Color(color) => Some(color),
            _ => None,
        }
    }

    pub fn cursor_text(&self) -> Option<Srgba<u8>> {
        self.cursor_text.color()
    }

    pub fn selection_fg(&self) -> Option<Srgba<u8>> {
        self.selection_fg.color()
    }

    pub fn selection_bg(&self) -> Option<Srgba<u8>> {
        self.selection_bg.color()
    }

    pub fn visual_bell(&self) -> Option<Srgba<u8>> {
        self.visual_bell.color()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorColor {
    Inherit,
    Dynamic,
    // OSC 112 falls back to the configured foreground, unlike OSC 21.
    Configured,
    Color(Srgba<u8>),
}

impl From<SpecialColor> for CursorColor {
    fn from(color: SpecialColor) -> Self {
        match color {
            SpecialColor::Inherit => Self::Inherit,
            SpecialColor::Dynamic => Self::Dynamic,
            SpecialColor::Color(color) => Self::Color(color),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpecialColor {
    Inherit,
    Dynamic,
    Color(Srgba<u8>),
}

impl SpecialColor {
    fn color(self) -> Option<Srgba<u8>> {
        match self {
            Self::Color(color) => Some(color),
            _ => None,
        }
    }
}

impl Default for RuntimeColorOverrides {
    fn default() -> Self {
        Self {
            indexed: [None; 256],
            foreground: None,
            background: None,
            cursor: CursorColor::Inherit,
            cursor_text: SpecialColor::Inherit,
            selection_fg: SpecialColor::Inherit,
            selection_bg: SpecialColor::Inherit,
            visual_bell: SpecialColor::Inherit,
            transparent: [None; 7],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DynamicColorTarget {
    Foreground,
    Background,
    Cursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorMutation {
    SetIndexed {
        index: u8,
        color: Srgb<u8>,
    },
    ResetIndexed(u8),
    ResetAllIndexed,
    SetDynamic {
        target: DynamicColorTarget,
        color: Srgb<u8>,
    },
    ResetDynamic(DynamicColorTarget),
    Slot {
        target: ColorTarget,
        value: RuntimeSlotValue,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeSlotValue {
    Inherit,
    Dynamic,
    Color { color: Srgb<u8>, alpha: Option<u8> },
}

impl ColorMutation {
    pub(crate) fn color(
        target: ColorTarget,
        color: Srgb<u8>,
        alpha: Option<u8>,
    ) -> Self {
        Self::Slot {
            target,
            value: RuntimeSlotValue::Color { color, alpha },
        }
    }
}

pub(crate) fn apply_mutations(
    colors: TerminalColors<'_>,
    screens: [&mut Screen; 2],
    mutations: impl IntoIterator<Item = ColorMutation>,
) {
    let mut mutations = mutations.into_iter();
    let Some(first) = mutations.next() else {
        return;
    };
    let mut next = (**colors.overrides).clone();
    mutate(&mut next, first);
    for mutation in mutations {
        mutate(&mut next, mutation);
    }
    commit(colors, screens, next);
}

pub(crate) fn commit(
    colors: TerminalColors<'_>,
    screens: [&mut Screen; 2],
    next: RuntimeColorOverrides,
) {
    let TerminalColors {
        palette,
        base,
        dec,
        overrides,
        ..
    } = colors;
    if **overrides == next {
        return;
    }
    let old_table = dec.table;
    let updated = rebase_palette(base, Arc::make_mut(dec), overrides, &next);
    *overrides = Arc::new(next);
    sync_effective_palette(screens, palette, dec, updated, old_table != dec.table);
}

/// Query batches can preview the same DEC resolution on a copy of the table.
pub(crate) fn rebase_palette(
    base_palette: &ColorPalette,
    dec_color: &mut DecColorState,
    overrides: &RuntimeColorOverrides,
    next: &RuntimeColorOverrides,
) -> ColorPalette {
    let old_runtime_palette = runtime_palette(base_palette, overrides);
    let changed_indices: [bool; 256] =
        std::array::from_fn(|i| overrides.indexed[i] != next.indexed[i]);
    let new_runtime_palette = runtime_palette(base_palette, next);
    if changed_indices.iter().all(|changed| *changed) {
        rebase_all_indexed_entries(dec_color, &old_runtime_palette, &new_runtime_palette);
    } else {
        for (index, changed) in changed_indices.into_iter().enumerate() {
            if changed {
                rebase_indexed_entry(
                    dec_color,
                    &old_runtime_palette,
                    &new_runtime_palette,
                    index as u8,
                );
            }
        }
    }
    rebase_default_entries(dec_color, &old_runtime_palette, &new_runtime_palette);

    effective_palette(&new_runtime_palette, dec_color)
}

pub(crate) fn runtime_palette(
    base_palette: &ColorPalette,
    overrides: &RuntimeColorOverrides,
) -> ColorPalette {
    let mut palette = base_palette.clone();
    for (index, color) in overrides.indexed.iter().enumerate() {
        if let Some(color) = color {
            palette.set_indexed_color(index as u8, color.color);
        }
    }
    if let Some(color) = overrides.foreground {
        palette.fg = color.color;
    }
    if let Some(color) = overrides.background {
        palette.bg = color.color;
    }
    palette.cursor = match overrides.cursor {
        CursorColor::Inherit => base_palette.cursor,
        CursorColor::Dynamic => None,
        CursorColor::Configured => Some(base_palette.cursor.unwrap_or(base_palette.fg)),
        CursorColor::Color(color) => Some(color.color),
    };
    for (setting, value) in [
        (overrides.cursor_text, &mut palette.cursor_text),
        (overrides.selection_fg, &mut palette.selection_fg),
        (overrides.selection_bg, &mut palette.selection_bg),
    ] {
        match setting {
            SpecialColor::Inherit => {}
            SpecialColor::Dynamic => *value = None,
            SpecialColor::Color(color) => {
                *value = Some(color.color);
            }
        }
    }
    palette
}

pub(crate) fn effective_runtime_palette(
    base_palette: &ColorPalette,
    overrides: &RuntimeColorOverrides,
    dec_color: &DecColorState,
) -> ColorPalette {
    effective_palette(&runtime_palette(base_palette, overrides), dec_color)
}

pub(crate) fn reset_palette(
    base: &ColorPalette,
    overrides: &mut Arc<RuntimeColorOverrides>,
    dec: &mut Arc<DecColorState>,
    palette: &mut Arc<ColorPalette>,
    screens: [&mut Screen; 2],
) {
    mutate(Arc::make_mut(overrides), ColorMutation::ResetAllIndexed);
    let runtime = runtime_palette(base, overrides);
    *dec = Arc::new(crate::dec_color_state_from_palette(&runtime));
    *palette = Arc::new(effective_palette(&runtime, dec));
    for screen in screens {
        crate::screen::palette_sync::apply_screen_palette(screen, palette, dec);
    }
}

pub(crate) fn mutate(
    overrides: &mut RuntimeColorOverrides,
    mutation: ColorMutation,
) {
    match mutation {
        ColorMutation::SetIndexed { index, color } => {
            overrides.indexed[index as usize] =
                Some(Srgba::new(color.red, color.green, color.blue, 255));
        }
        ColorMutation::ResetIndexed(index) => overrides.indexed[index as usize] = None,
        ColorMutation::ResetAllIndexed => overrides.indexed.fill(None),
        ColorMutation::SetDynamic { target, color } => {
            let color = Srgba::new(color.red, color.green, color.blue, 255);
            match target {
                DynamicColorTarget::Foreground => overrides.foreground = Some(color),
                DynamicColorTarget::Background => overrides.background = Some(color),
                DynamicColorTarget::Cursor => overrides.cursor = CursorColor::Color(color),
            }
        }
        ColorMutation::ResetDynamic(target) => match target {
            DynamicColorTarget::Foreground => overrides.foreground = None,
            DynamicColorTarget::Background => overrides.background = None,
            DynamicColorTarget::Cursor => overrides.cursor = CursorColor::Configured,
        },
        ColorMutation::Slot { target, value } => update_slot(overrides, target, value),
    }
}

fn update_slot(
    overrides: &mut RuntimeColorOverrides,
    target: ColorTarget,
    value: RuntimeSlotValue,
) {
    use ColorTarget::*;
    if let Transparent(index) = target {
        overrides.transparent[index] = match value {
            RuntimeSlotValue::Color { color, alpha: None } => Some(BackgroundColor::Window(color)),
            RuntimeSlotValue::Color {
                color,
                alpha: Some(alpha),
            } => Some(BackgroundColor::Explicit(Srgba::new(
                color.red,
                color.green,
                color.blue,
                alpha,
            ))),
            _ => None,
        };
        return;
    }
    let setting = match value {
        RuntimeSlotValue::Inherit => SpecialColor::Inherit,
        RuntimeSlotValue::Dynamic => SpecialColor::Dynamic,
        RuntimeSlotValue::Color { color, alpha } => SpecialColor::Color(Srgba::new(
            color.red,
            color.green,
            color.blue,
            alpha.unwrap_or(255),
        )),
    };
    match target {
        CursorBackground => overrides.cursor = setting.into(),
        CursorForeground => overrides.cursor_text = setting,
        SelectionForeground => overrides.selection_fg = setting,
        SelectionBackground => overrides.selection_bg = setting,
        Bell => overrides.visual_bell = setting,
        Indexed(index) => overrides.indexed[usize::from(index)] = setting.color(),
        Foreground => overrides.foreground = setting.color(),
        Background => overrides.background = setting.color(),
        Transparent(_) => unreachable!("transparent slots were handled above"),
    }
}

pub(crate) const MAX_COLOR_STACK_SLOTS: usize = 10;

#[derive(Debug, Default)]
pub(crate) struct ColorStack {
    slots: Vec<Option<RuntimeColorOverrides>>,
    depth: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StackAction {
    Push(usize),
    Pop(usize),
    Report,
}

pub(crate) fn apply_stack(
    action: StackAction,
    state: crate::control::ControlState<'_>,
    effects: &mut crate::TerminalEffects,
) {
    let mut colors = state.colors;
    let stack = &mut colors.stack;
    match action {
        StackAction::Report => {
            let depth = stack.depth;
            let index = depth.saturating_sub(1);
            crate::conformance::write_csi(
                &mut effects.host_bytes,
                state.modes.c1_mode,
                format_args!("?{index};{depth}#Q"),
            );
        }
        StackAction::Push(slot) if slot <= MAX_COLOR_STACK_SLOTS => {
            // Numbered slots share storage with pushes but do not move the top.
            let index = if slot == 0 {
                if stack.depth == MAX_COLOR_STACK_SLOTS {
                    stack.slots.rotate_left(1);
                } else {
                    stack.depth += 1;
                }
                stack.depth - 1
            } else {
                slot - 1
            };
            if stack.slots.len() <= index {
                stack.slots.resize_with(index + 1, || None);
            }
            stack.slots[index] = Some((**colors.overrides).clone());
        }
        StackAction::Pop(slot) if slot <= MAX_COLOR_STACK_SLOTS => {
            let saved = if slot == 0 {
                if stack.depth == 0 {
                    return;
                }
                stack.depth -= 1;
                stack.slots[stack.depth].take()
            } else {
                stack.slots.get(slot - 1).cloned().flatten()
            };
            if let Some(saved) = saved {
                commit(colors, [state.screens.active, state.screens.stash], saved);
            }
        }
        StackAction::Push(_) | StackAction::Pop(_) => {}
    }
}
