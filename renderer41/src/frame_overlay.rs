use std::sync::Arc;

use command_data41::CommandLineView;
use font41::FontSystem;
use palette::Srgba;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;
use utils41::Instant;

use crate::ResolvedOverlays;
use crate::card::CardStyle;
use crate::consent::ConsentGeometry;
use crate::frame_state::FrameChrome;
use crate::frame_state::TerminalFrameMode;
use crate::layout::FrameLayout;
use crate::overlay::CompletionPaint;
use crate::overlay::ImeAnchor;
use crate::overlay::Overlay;
use crate::paint::TabBarPlan;

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum OverlayLayer {
    Terminal,
    Overlay,
    Top,
    Toast,
    Dialog,
}

impl OverlayLayer {
    pub const COUNT: usize = 5;
    pub const ORDER: [Self; Self::COUNT] = [
        Self::Terminal,
        Self::Overlay,
        Self::Top,
        Self::Toast,
        Self::Dialog,
    ];
}

/// Paint over the terminal and base tab bar in this back-to-front order.
#[derive(Clone, Copy)]
pub enum OverlayPass {
    BellAndStatus,
    Layer(OverlayLayer),
    DraggedTab,
    TabTooltip,
}

impl OverlayPass {
    pub const ORDER: [Self; 8] = [
        Self::BellAndStatus,
        Self::Layer(OverlayLayer::Terminal),
        Self::DraggedTab,
        Self::Layer(OverlayLayer::Overlay),
        Self::TabTooltip,
        Self::Layer(OverlayLayer::Top),
        Self::Layer(OverlayLayer::Toast),
        Self::Layer(OverlayLayer::Dialog),
    ];
}

pub struct FrameOverlayScene<'a> {
    pub chrome_layout: FrameLayout,
    pub card_style: CardStyle,
    pub consent_geometry: ConsentGeometry,
    pub ime_anchor: Option<ImeAnchor>,
    pub tab_spark_animates: bool,
    pub command_editor: Option<&'a CommandLineView>,
    pub tab_bar: Option<TabBarPlan>,
    pub terminal_overlay: Overlay,
    pub terminal_ghost: Vec<crate::overlay::Label>,
    pub overlay: FramePopups,
    pub top_overlay: TopPopups,
    pub toast: Option<Overlay>,
    pub dialog: Option<Overlay>,
    pub status_line: bool,
    pub bell: Option<Srgba<u8>>,
}

pub struct FramePopups {
    pub completion: Vec<CompletionPaint>,
    pub tab_menu: Option<Overlay>,
}

pub struct TopPopups {
    pub tab_tooltip: bool,
    pub image_tooltip: Option<Overlay>,
    pub gutter_popup: Option<Overlay>,
}

pub fn build_frame_overlay_scene<'a>(
    snap: &TermSnapshot,
    images: &[VisibleImage],
    mode: TerminalFrameMode,
    rows: &[Arc<RowSnapshot>],
    chrome: FrameChrome<'a>,
    overlays: &ResolvedOverlays<'_>,
    layout: &FrameLayout,
    gutter: u32,
    surface: (f32, f32),
    fonts: &mut FontSystem,
    now: Instant,
    bell_started: &mut Option<Instant>,
) -> FrameOverlayScene<'a> {
    let FrameChrome {
        tabs,
        new_tab_text,
        hovered_button,
        maximized,
        focused: _,
        tab_menu,
        gutter_popup,
        command_editor,
    } = chrome;
    let chrome = overlays.resolve_chrome(
        snap,
        mode.is_frozen(),
        tab_menu,
        gutter_popup,
        command_editor,
    );
    let chrome_layout = layout.chrome_layout(fonts, gutter);
    let card_style = CardStyle::new(&snap.palette, chrome_layout.cell_h);
    let consent_geometry = ConsentGeometry::from_layout(&chrome_layout, surface);
    let tab_bar = (layout.tab_bar_h > 0.0).then(|| {
        crate::paint::build_tab_bar_plan(
            tabs,
            &snap.palette,
            new_tab_text,
            hovered_button,
            maximized,
            surface.0,
            fonts,
        )
    });
    let tab_spark_animates = tab_bar
        .as_ref()
        .is_some_and(|plan| plan.spark_animates(surface, layout.tab_bar_h));
    let terminal_overlay = crate::overlay::terminal_overlay(
        snap,
        layout,
        surface.0,
        overlays.terminal_preedit(),
        fonts,
    );
    let mut terminal_ghost = Vec::new();
    let completion = chrome.completion_editor.map_or_else(Vec::new, |editor| {
        let mut paint =
            crate::overlay::command_completion(snap, rows, editor, layout, &card_style, fonts);
        let ghosts = paint
            .iter()
            .take_while(|paint| matches!(paint, CompletionPaint::Label { ghost: true, .. }))
            .count();
        terminal_ghost.extend(paint.drain(..ghosts).filter_map(|paint| match paint {
            CompletionPaint::Label { label, .. } => Some(label),
            CompletionPaint::Rects(_) => None,
        }));
        paint
    });
    let tab_menu = chrome.tab_menu.map(|(x, hovered)| {
        crate::TabMenuLayout::new(x, consent_geometry.cell, chrome_layout.tab_bar_h, surface)
            .to_overlay(hovered, &card_style, fonts)
    });
    let image_tooltip = chrome.image_tooltip_pointer.and_then(|pointer| {
        crate::overlay::image_tooltip(
            images,
            pointer,
            layout,
            &snap.palette,
            surface,
            layout.terminal_image_clip(snap, surface.0, surface.1),
            fonts,
        )
    });
    let gutter_popup = chrome
        .gutter_popup
        .filter(|_| chrome_layout.gutter_px > 0.0)
        .map(|popup| {
            crate::GutterPopupLayout::new(
                popup,
                consent_geometry.cell,
                chrome_layout.tab_bar_h,
                chrome_layout.gutter_px,
                surface,
            )
            .to_overlay(&card_style, fonts)
        });
    let toast = overlays
        .toast
        .map(|toast| crate::overlay::toast(toast, &chrome_layout, &card_style, surface, fonts));
    let dialog = overlays.dialog_overlay(&chrome_layout, &card_style, surface, fonts);
    let ime_anchor = overlays.ime_anchor(
        dialog.as_ref().and_then(|dialog| dialog.ime_anchor),
        terminal_overlay.ime_anchor,
    );
    let bell = bell_started.and_then(|start| {
        crate::frame_state::bell_flash_alpha(now.saturating_duration_since(start))
            .map(|alpha| crate::paint::bell_color(snap, alpha))
    });
    if bell.is_none() {
        *bell_started = None;
    }

    FrameOverlayScene {
        chrome_layout,
        card_style,
        consent_geometry,
        ime_anchor,
        tab_spark_animates,
        command_editor: chrome.command_editor,
        tab_bar,
        terminal_overlay,
        terminal_ghost,
        overlay: FramePopups {
            completion,
            tab_menu,
        },
        top_overlay: TopPopups {
            tab_tooltip: chrome.show_tab_tooltip,
            image_tooltip,
            gutter_popup,
        },
        toast,
        dialog,
        status_line: snap.status_line_row.is_some(),
        bell,
    }
}
