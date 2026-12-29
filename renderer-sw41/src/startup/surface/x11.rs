use linux_handles41::x11 as x11_handles;
use raw_window_handle::HasDisplayHandle;
use raw_window_handle::HasWindowHandle;
use winit::window::Window;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::xproto::VisualClass;

/// Return whether `window` is an X11 window backed by a 32-bit ARGB TrueColor
/// or DirectColor visual on a screen with an active compositing manager.
///
/// Without an active compositor (`_NET_WM_CM_S<screen>`), the X server displays
/// a 32-bit window's RGB channels directly as opaque pixels, so premultiplied
/// alpha would darken the background instead of blending with what is behind.
pub(super) fn window_supports_alpha(window: &Window) -> bool {
    let Ok(display) = window.display_handle() else {
        return false;
    };
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let Some((window_id, visual_hint)) = x11_handles::window_id_and_visual(handle.as_raw()) else {
        return false;
    };

    // SAFETY: `display` (and `window`) outlives `connection` within this
    // function call.
    #[allow(unsafe_code)]
    let Some(connection) = (unsafe { x11_handles::connection_from_display(display.as_raw()) })
    else {
        return false;
    };
    let Some(geometry) = connection
        .get_geometry(window_id)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    if geometry.depth != 32 {
        return false;
    }

    let Some((screen_index, screen)) = connection
        .setup()
        .roots
        .iter()
        .enumerate()
        .find(|(_, screen)| screen.root == geometry.root)
    else {
        return false;
    };

    let visual_id = match visual_hint {
        Some(visual) => visual,
        None => match connection
            .get_window_attributes(window_id)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            Some(attrs) => attrs.visual,
            None => return false,
        },
    };

    let has_argb32_visual = screen
        .allowed_depths
        .iter()
        .filter(|depth| depth.depth == 32)
        .flat_map(|depth| depth.visuals.iter())
        .any(|visual| {
            visual.visual_id == visual_id
                && matches!(
                    visual.class,
                    VisualClass::TRUE_COLOR | VisualClass::DIRECT_COLOR
                )
                && (visual.red_mask, visual.green_mask, visual.blue_mask)
                    == (0x00ff_0000, 0x0000_ff00, 0x0000_00ff)
        });
    has_argb32_visual && screen_has_compositor(&connection, screen_index)
}

fn screen_has_compositor(
    connection: &x11rb::xcb_ffi::XCBConnection,
    screen_index: usize,
) -> bool {
    let atom_name = format!("_NET_WM_CM_S{screen_index}");
    let Some(atom) = connection
        .intern_atom(true, atom_name.as_bytes())
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
        .filter(|&atom| atom != x11rb::NONE)
    else {
        return false;
    };
    connection
        .get_selection_owner(atom)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|reply| reply.owner != x11rb::NONE)
}
