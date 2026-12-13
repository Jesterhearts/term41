use config41::FeaturePermissions;
use config41::TerminalLimits;

use crate::ColorPalette;
use crate::DrcsStore;
use crate::Screen;
use crate::StatusDisplayKind;
use crate::Viewport;
use crate::dec::r#macro::MacroEncoding;
use crate::dec::r#macro::MacroStore;
use crate::dec::udk::DecModifierKey;
use crate::dec::udk::LocalFunctionKeyControl;
use crate::dec::udk::ModifierKeyControl;
use crate::dec::udk::UdkState;
use crate::screen;

pub(crate) fn macro_feature_enabled(permissions: &FeaturePermissions) -> bool {
    permissions.macros.allow()
}

pub(crate) fn udk_feature_enabled(permissions: &FeaturePermissions) -> bool {
    permissions.udks.allow()
}

pub(crate) fn define_macro(
    enabled: bool,
    macros: &mut MacroStore,
    params: vtepp::Params,
    payload: &[u8],
    limits: TerminalLimits,
) {
    if !enabled {
        return;
    }
    let Some(id) = params
        .iter()
        .next()
        .and_then(|group| group.first().copied())
    else {
        return;
    };
    let delete_existing = match params
        .iter()
        .nth(1)
        .and_then(|group| group.first().copied())
    {
        Some(1) => true,
        Some(0) | None => false,
        _ => return,
    };
    let Some(encoding) = params
        .iter()
        .nth(2)
        .and_then(|group| group.first().copied())
        .and_then(MacroEncoding::from_param)
    else {
        return;
    };
    macros.define(
        id,
        delete_existing,
        encoding,
        payload,
        limits.macro_storage_bytes,
    );
}

pub(crate) fn drcs_render_glyphs(drcs: &DrcsStore) -> font41::DrcsGlyphMap {
    drcs.render_glyphs()
}

pub(crate) fn define_udk(
    enabled: bool,
    udks: &mut UdkState,
    params: vtepp::Params,
    payload: &[u8],
    limits: TerminalLimits,
) {
    if enabled {
        udks.define(params, payload, limits.udk_storage_bytes);
    }
}

pub(crate) fn lookup_udk(
    enabled: bool,
    udks: &UdkState,
    selector: u16,
) -> Option<Vec<u8>> {
    enabled
        .then(|| udks.definition(selector).map(ToOwned::to_owned))
        .flatten()
}

pub(crate) fn local_function_key_control(
    enabled: bool,
    udks: &UdkState,
    selector: u16,
) -> Option<LocalFunctionKeyControl> {
    enabled.then(|| udks.local_function_key(selector)).flatten()
}

pub(crate) fn modifier_key_control(
    enabled: bool,
    udks: &UdkState,
    key: DecModifierKey,
) -> ModifierKeyControl {
    if enabled {
        udks.modifier_key(key)
    } else {
        ModifierKeyControl::Modifier
    }
}

pub(crate) fn apply_status_display_mode(
    screen: &mut Screen,
    total_rows: u32,
    cols: u32,
    status_display: StatusDisplayKind,
    palette: &ColorPalette,
) -> u32 {
    let old_rows = total_rows.saturating_sub(screen::status_line_rows(screen));
    let new_rows = screen::set_status_display(
        screen,
        total_rows,
        cols,
        status_display,
        palette.status_line_fg(),
        palette.status_line_bg(),
    );
    if new_rows != old_rows {
        screen::resize_screen(screen, cols, old_rows, cols, new_rows, None);
        if screen::page_memory_active(screen)
            && let Some(page_rows) = screen::page_rows(screen)
        {
            screen::resize_page_memory(
                screen,
                &Viewport {
                    rows: new_rows,
                    cols,
                    top: 0,
                },
                page_rows,
            );
        }
    }
    new_rows
}

pub(crate) fn apply_scrollback_limit(
    screen: &mut Screen,
    viewport: &Viewport,
    limit: u32,
) {
    screen.grid.scrollback_limit = limit;

    if screen::page_memory_active(screen) {
        return;
    }

    let max_rows = viewport.rows as usize + limit as usize;
    let grid = &mut screen.grid;
    let popped_before = grid.rows.len();
    while grid.rows.len() > max_rows {
        grid.pop_front_row();
    }
    let popped = popped_before - grid.rows.len();
    if popped > 0 {
        crate::image::rebase_images_after_front_trim(&mut screen.images, popped);
    }
    screen::trim_scrollback_blocks(screen, viewport);
    if screen.offset != 0 {
        screen.offset = screen
            .offset
            .min(screen::rendered_scrollback_len(screen, viewport));
    }
}
