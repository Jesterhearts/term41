//! Shared window and pane overlay scene assembly for hardware and software
//! rendering backends.

use std::sync::Arc;

use command_data41::CommandLineView;
use config41::ColorPalette;
use font41::FontSystem;
use palette::Srgba;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use utils41::Instant;
use view41::ViewRect;

use crate::GutterPopupLayout;
use crate::PreeditState;
use crate::ResolvedChrome;
use crate::ResolvedOverlays;
use crate::TabMenuLayout;
use crate::card::CardStyle;
use crate::consent::ConsentGeometry;
use crate::frame_state::FrameChrome;
use crate::frame_state::bell_flash_alpha;
use crate::layout::ClipRect;
use crate::layout::FrameLayout;
use crate::overlay::CompletionPaint;
use crate::overlay::ImeAnchor;
use crate::overlay::Label;
use crate::overlay::Overlay;
use crate::paint::TabBarPlan;
use crate::paint::bell_color;
use crate::paint::build_tab_bar_plan;

/// Inputs needed to assemble window-level chrome and overlays for one frame.
pub struct WindowSceneInput<'a, 'b> {
    pub surface: (u32, u32),
    pub gutter: u32,
    pub focused_snap: &'a TermSnapshot,
    pub focused_frozen: bool,
    pub focused_editor: Option<&'a CommandLineView>,
    pub chrome: &'b FrameChrome<'a>,
    pub overlays: &'b ResolvedOverlays<'a>,
    pub now: Instant,
}

/// Built window-level overlays, ready for a backend to paint in its own pass
/// order.
pub struct WindowOverlays {
    pub tab_menu: Option<Overlay>,
    pub gutter_popup: Option<Overlay>,
    pub toast: Option<Overlay>,
    pub dialog: Option<Overlay>,
    /// Dialog IME anchor captured before the backend consumes `dialog`, so a
    /// backend can pin dialog glyphs before panes while resolving the final
    /// IME anchor after panes finish.
    pub dialog_ime_anchor: Option<ImeAnchor>,
}

impl WindowOverlays {
    pub fn ime_anchor(
        &self,
        overlays: &ResolvedOverlays<'_>,
        focused_pane_anchor: Option<ImeAnchor>,
    ) -> Option<ImeAnchor> {
        overlays.ime_anchor(self.dialog_ime_anchor, focused_pane_anchor)
    }
}

/// Shared window-level layout, chrome plans, bell state, and overlays.
pub struct WindowScene<'a> {
    pub surface: (f32, f32),
    pub chrome_layout: FrameLayout,
    pub card_style: CardStyle,
    pub consent_geometry: ConsentGeometry,
    pub resolved_chrome: ResolvedChrome<'a, (f32, Option<usize>)>,
    pub tab_bar: Option<TabBarPlan>,
    pub tab_spark_animates: bool,
    pub bell: Option<Srgba<u8>>,
    pub overlays: WindowOverlays,
}

/// Inputs needed to assemble pane-local overlays for one pane.
pub struct PaneLocalOverlaysInput<'a> {
    pub pane_rect: ViewRect,
    pub snap: &'a TermSnapshot,
    pub rows: &'a [Arc<RowSnapshot>],
    pub layout: &'a FrameLayout,
    pub card_style: &'a CardStyle,
    pub preedit: Option<&'a PreeditState>,
    pub completion_editor: Option<&'a CommandLineView>,
}

/// Pane-local overlay geometry separated into terminal overlay, leading ghost
/// completion labels, remaining completion paint, and window-space IME anchor.
pub struct PaneLocalOverlays {
    pub terminal_overlay: Overlay,
    pub terminal_ghost: Vec<Label>,
    pub completion: Vec<CompletionPaint>,
    pub ime_anchor: Option<ImeAnchor>,
}

/// Clamp a pane rectangle to the surface bounds, returning `None` when no
/// drawable area remains.
pub fn clamp_pane_rect(
    rect: ViewRect,
    surface_w: u32,
    surface_h: u32,
) -> Option<ViewRect> {
    let x = rect.x.min(surface_w);
    let y = rect.y.min(surface_h);
    let width = rect.width.min(surface_w.saturating_sub(x));
    let height = rect.height.min(surface_h.saturating_sub(y));
    (width > 0 && height > 0).then_some(ViewRect::new(x, y, width, height))
}

/// Compute the visual bell color for `now` and clear `bell_started` once the
/// flash has expired.
pub fn resolve_bell(
    bell_started: &mut Option<Instant>,
    now: Instant,
    snap: &TermSnapshot,
) -> Option<Srgba<u8>> {
    let bell = bell_started.and_then(|start| {
        bell_flash_alpha(now.saturating_duration_since(start)).map(|alpha| bell_color(snap, alpha))
    });
    if bell.is_none() {
        *bell_started = None;
    }
    bell
}

/// Build the shared window-level chrome and overlay scene for a frame.
pub fn build_window_scene<'a>(
    input: WindowSceneInput<'a, '_>,
    bell_started: &mut Option<Instant>,
    font_system: &mut FontSystem,
) -> WindowScene<'a> {
    let surface_h = input.surface.1.max(1);
    let chrome_layout = FrameLayout::new(
        font_system,
        input.gutter,
        !input.chrome.tabs.is_empty(),
        surface_h,
    )
    .chrome_layout(font_system, input.gutter);
    let bell = resolve_bell(bell_started, input.now, input.focused_snap);
    build_window_scene_with_layout(chrome_layout, input, bell, font_system)
}

/// Build a window-level scene using an explicit `chrome_layout` and resolved
/// bell color.
pub fn build_window_scene_with_layout<'a>(
    chrome_layout: FrameLayout,
    input: WindowSceneInput<'a, '_>,
    bell: Option<Srgba<u8>>,
    font_system: &mut FontSystem,
) -> WindowScene<'a> {
    let surface = (input.surface.0.max(1) as f32, input.surface.1.max(1) as f32);
    let card_style = CardStyle::new(&input.focused_snap.palette, chrome_layout.cell_h);
    let consent_geometry = ConsentGeometry::from_layout(&chrome_layout, surface);
    let resolved_chrome = input.overlays.resolve_chrome(
        input.focused_snap,
        input.focused_frozen,
        input.chrome.tab_menu,
        input.chrome.gutter_popup,
        input.focused_editor,
    );
    let tab_bar = (chrome_layout.tab_bar_h > 0.0 && !input.chrome.tabs.is_empty()).then(|| {
        build_tab_bar_plan(
            input.chrome.tabs,
            &input.focused_snap.palette,
            input.chrome.new_tab_text.clone(),
            input.chrome.hovered_button,
            input.chrome.maximized,
            surface.0,
            font_system,
        )
    });
    let tab_spark_animates = tab_bar
        .as_ref()
        .is_some_and(|plan| plan.spark_animates(surface, chrome_layout.tab_bar_h));
    let overlays = build_window_overlays(
        &resolved_chrome,
        &chrome_layout,
        &card_style,
        consent_geometry,
        surface,
        input.overlays,
        font_system,
    );

    WindowScene {
        surface,
        chrome_layout,
        card_style,
        consent_geometry,
        resolved_chrome,
        tab_bar,
        tab_spark_animates,
        bell,
        overlays,
    }
}

fn build_window_overlays(
    resolved_chrome: &ResolvedChrome<'_, (f32, Option<usize>)>,
    chrome_layout: &FrameLayout,
    card_style: &CardStyle,
    consent_geometry: ConsentGeometry,
    surface: (f32, f32),
    overlays: &ResolvedOverlays<'_>,
    font_system: &mut FontSystem,
) -> WindowOverlays {
    let dialog = overlays.dialog_overlay(chrome_layout, card_style, surface, font_system);
    let dialog_ime_anchor = dialog.as_ref().and_then(|dialog| dialog.ime_anchor);
    let tab_menu =
        resolved_chrome.tab_menu.map(|(x, hovered)| {
            TabMenuLayout::new(x, consent_geometry.cell, chrome_layout.tab_bar_h, surface)
                .to_overlay(hovered, card_style, font_system)
        });
    let gutter_popup = resolved_chrome
        .gutter_popup
        .filter(|_| chrome_layout.gutter_px > 0.0)
        .map(|popup| {
            GutterPopupLayout::new(
                popup,
                consent_geometry.cell,
                chrome_layout.tab_bar_h,
                chrome_layout.gutter_px,
                surface,
            )
            .to_overlay(card_style, font_system)
        });
    let toast = overlays
        .toast
        .map(|toast| crate::overlay::toast(toast, chrome_layout, card_style, surface, font_system));

    WindowOverlays {
        tab_menu,
        gutter_popup,
        toast,
        dialog,
        dialog_ime_anchor,
    }
}

/// Build pane-local overlays (terminal overlay, split command-completion ghost
/// and popup items, and window-space IME anchor).
pub fn build_pane_local_overlays(
    input: PaneLocalOverlaysInput<'_>,
    font_system: &mut FontSystem,
) -> PaneLocalOverlays {
    let terminal_overlay = crate::overlay::terminal_overlay(
        input.snap,
        input.layout,
        input.pane_rect.width as f32,
        input.preedit,
        font_system,
    );
    let ime_anchor = terminal_overlay.ime_anchor.map(|(x, y, w, h)| {
        (
            x + input.pane_rect.x as f32,
            y + input.pane_rect.y as f32,
            w,
            h,
        )
    });

    let mut terminal_ghost = Vec::new();
    let completion = input.completion_editor.map_or_else(Vec::new, |editor| {
        let mut paint = crate::overlay::command_completion(
            input.snap,
            input.rows,
            editor,
            input.layout,
            input.card_style,
            font_system,
        );
        let ghosts = paint
            .iter()
            .take_while(|item| matches!(item, CompletionPaint::Label { ghost: true, .. }))
            .count();
        terminal_ghost.extend(paint.drain(..ghosts).filter_map(|item| match item {
            CompletionPaint::Label { label, .. } => Some(label),
            CompletionPaint::Rects(_) => None,
        }));
        paint
    });

    PaneLocalOverlays {
        terminal_overlay,
        terminal_ghost,
        completion,
        ime_anchor,
    }
}

/// Build a window-space image hover tooltip when `pointer` falls inside
/// `pane_rect` and hits a visible image.
pub fn build_pane_image_tooltip(
    images: &[VisibleImage],
    pointer: Option<(f32, f32)>,
    pane_rect: ViewRect,
    layout: &FrameLayout,
    palette: &ColorPalette,
    image_clip: ClipRect,
    font_system: &mut FontSystem,
) -> Option<Overlay> {
    let (px, py) = pointer?;
    if !pane_rect.contains_point(f64::from(px), f64::from(py)) {
        return None;
    }
    let mut tooltip = crate::overlay::image_tooltip(
        images,
        (px - pane_rect.x as f32, py - pane_rect.y as f32),
        layout,
        palette,
        (pane_rect.width as f32, pane_rect.height as f32),
        image_clip,
        font_system,
    )?;
    tooltip.translate(pane_rect.x as f32, pane_rect.y as f32);
    Some(tooltip)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use super::*;
    use crate::CommandPaletteView;
    use crate::Dialog;
    use crate::Overlays;
    use crate::Toast;
    use crate::frame_state::BELL_FLASH_DURATION;

    #[test]
    fn clamp_pane_rect_clips_to_surface_and_rejects_empty_regions() {
        assert_eq!(
            clamp_pane_rect(ViewRect::new(10, 20, 100, 80), 200, 150),
            Some(ViewRect::new(10, 20, 100, 80))
        );
        assert_eq!(
            clamp_pane_rect(ViewRect::new(150, 120, 100, 80), 200, 150),
            Some(ViewRect::new(150, 120, 50, 30))
        );
        assert_eq!(
            clamp_pane_rect(ViewRect::new(200, 0, 50, 50), 200, 150),
            None
        );
        assert_eq!(
            clamp_pane_rect(ViewRect::new(10, 10, 0, 50), 200, 150),
            None
        );
    }

    #[test]
    fn resolve_bell_clears_expired_timestamp_and_keeps_active_flash() {
        let mut term = TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let started = Instant::now();
        let mut bell_started = Some(started);

        let active = resolve_bell(&mut bell_started, started + Duration::from_millis(10), snap);
        assert!(active.is_some());
        assert_eq!(bell_started, Some(started));

        let expired = resolve_bell(&mut bell_started, started + BELL_FLASH_DURATION, snap);
        assert!(expired.is_none());
        assert_eq!(bell_started, None);
    }

    #[test]
    fn window_scene_preserves_dialog_ime_anchor_after_taking_dialog() {
        let mut font_system = FontSystem::embedded(14.0, 1);
        let mut term = TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let overlays = Overlays {
            dialog: Some(Dialog::Palette(Arc::new(CommandPaletteView {
                query: "help".into(),
                labels: vec!["Help".into()],
                selected: 0,
                show_cursor: true,
            }))),
            toast: Some(Toast {
                text: "Copied".into(),
            }),
            ..Overlays::default()
        };
        let resolved = overlays.resolve();
        let chrome = FrameChrome::default();
        let mut bell_started = None;

        let mut scene = build_window_scene(
            WindowSceneInput {
                surface: (640, 480),
                gutter: 0,
                focused_snap: snap,
                focused_frozen: false,
                focused_editor: None,
                chrome: &chrome,
                overlays: &resolved,
                now: Instant::now(),
            },
            &mut bell_started,
            &mut font_system,
        );

        let taken_dialog = scene.overlays.dialog.take().expect("palette dialog");
        assert!(taken_dialog.ime_anchor.is_some());
        assert_eq!(scene.overlays.dialog_ime_anchor, taken_dialog.ime_anchor);
        assert_eq!(
            scene
                .overlays
                .ime_anchor(&resolved, Some((1.0, 2.0, 3.0, 4.0))),
            taken_dialog.ime_anchor
        );
        assert!(scene.overlays.toast.is_some());
    }

    #[test]
    fn pane_local_overlays_translate_ime_anchor_to_window_space() {
        let mut font_system = FontSystem::embedded(14.0, 1);
        let mut term = TestTerm::new_80x24();
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let layout = FrameLayout::for_snapshot(&font_system, 0, false, 300, snap);
        let card_style = CardStyle::new(&snap.palette, layout.cell_h);
        let preedit = PreeditState {
            text: "ab".into(),
            cursor: Some((2, 2)),
            field: crate::PreeditField::Terminal,
        };

        let at_origin = build_pane_local_overlays(
            PaneLocalOverlaysInput {
                pane_rect: ViewRect::new(0, 0, 400, 300),
                snap,
                rows: &snap.rows,
                layout: &layout,
                card_style: &card_style,
                preedit: Some(&preedit),
                completion_editor: None,
            },
            &mut font_system,
        );
        let shifted = build_pane_local_overlays(
            PaneLocalOverlaysInput {
                pane_rect: ViewRect::new(40, 24, 400, 300),
                snap,
                rows: &snap.rows,
                layout: &layout,
                card_style: &card_style,
                preedit: Some(&preedit),
                completion_editor: None,
            },
            &mut font_system,
        );

        let (ox, oy, ow, oh) = at_origin.ime_anchor.expect("preedit ime anchor");
        assert_eq!(shifted.ime_anchor, Some((ox + 40.0, oy + 24.0, ow, oh)));
    }
}
