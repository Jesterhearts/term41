use utils41::Instant;

use super::*;
use crate::processing::TerminalAccess;

#[cfg(test)]
mod tests;

pub(super) fn existing_image_id(
    cmd: &image41::kitty::KittyCommand,
    store: &image41::kitty::KittyImageStore,
) -> Result<u32, &'static str> {
    if command_has_conflicting_ids(cmd) || (cmd.image_id == 0 && cmd.image_number == 0) {
        return Err("EINVAL");
    }
    store
        .resolve_existing_id(cmd)
        .filter(|id| store.get(*id).is_some())
        .ok_or("ENOENT")
}

pub(super) fn handle_frame(
    cmd: &image41::kitty::KittyCommand,
    decoded: KittyDecode,
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut Vec<KittyFileRequest>,
    file_policy: KittyFilePolicy,
) {
    let store = &access.terminal().images.kitty_images;
    let id = match existing_image_id(cmd, store) {
        Ok(id) => id,
        Err(message) => {
            send_kitty_response(
                cmd,
                response_image_id(cmd),
                false,
                message,
                c1_mode,
                pending_output,
            );
            return;
        }
    };
    if let Some(message) = unsupported_transmission(cmd, file_policy.temporary_media) {
        send_kitty_response(cmd, id, false, message, c1_mode, pending_output);
        return;
    }
    if !matches!(cmd.format, 24 | 32 | 100)
        || !matches!(cmd.transmission, b'd' | b'f' | b't' | b's')
        || !matches!(cmd.compression, 0 | b'z')
    {
        send_kitty_response(cmd, id, false, "EINVAL", c1_mode, pending_output);
        return;
    }
    let target = store.frame_identity(id, cmd.rows);
    let base = if target.is_none() && cmd.columns != 0 {
        let Some(base) = store.frame_identity(id, cmd.columns) else {
            send_kitty_response(cmd, id, false, "EINVAL", c1_mode, pending_output);
            return;
        };
        Some(base)
    } else {
        None
    };
    let action = KittyFileAction::Frame {
        image_id: id,
        generation: store.image_generation(id),
        target,
        base,
    };
    match make_file_request(cmd, action, c1_mode, limits, file_policy.generation) {
        Ok(Some(request)) => {
            handle_file_request(
                request,
                file_policy.permission,
                pending_output,
                file_requests,
            );
        }
        Ok(None) => {
            finish_frame(cmd, id, decoded, access, None, c1_mode, pending_output);
        }
        Err(message) => send_kitty_response(cmd, id, false, message, c1_mode, pending_output),
    }
}

pub(super) fn finish_frame(
    cmd: &image41::kitty::KittyCommand,
    id: u32,
    decoded: KittyDecode,
    access: &mut TerminalAccess<'_, '_>,
    file_generation: Option<u64>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let image = match decoded {
        Ok(image) => image,
        Err(error) => {
            send_kitty_response(
                cmd,
                id,
                false,
                kitty_decode_error(error),
                c1_mode,
                pending_output,
            );
            return;
        }
    };
    let terminal = access.terminal();
    let limit = terminal.protocol.limits.kitty_graphics_storage_bytes;
    let edit = terminal
        .images
        .kitty_images
        .plan_transmission(id, cmd, image, limit);
    match render_and_commit(access, edit, file_generation) {
        Ok(number) => {
            super::send_kitty_response_at_frame(cmd, id, true, "", number, c1_mode, pending_output);
        }
        Err(message) => send_kitty_response(cmd, id, false, message, c1_mode, pending_output),
    }
}

fn render_and_commit(
    access: &mut TerminalAccess<'_, '_>,
    edit: Result<image41::kitty::KittyFrameEdit, image41::kitty::KittyAnimationError>,
    file_generation: Option<u64>,
) -> Result<u32, &'static str> {
    let edit = edit.map_err(|error| error.code())?;
    let terminal = access.terminal();
    let _charge = terminal
        .images
        .render_budget
        .reserve(
            edit.output_bytes(),
            terminal.protocol.limits.kitty_graphics_storage_bytes,
        )
        .ok_or("ENOSPC")?;
    let rendered = access.without_lock(|| edit.render());
    let terminal = access.terminal();
    if file_generation
        .is_some_and(|generation| generation != terminal.protocol.kitty_file_policy_generation)
    {
        return Err("EPERM");
    }
    let limit = terminal.protocol.limits.kitty_graphics_storage_bytes;
    terminal
        .images
        .kitty_images
        .commit_frame(rendered, limit, Instant::now())
        .map_err(|error| error.code())
}

pub(super) fn handle_control(
    cmd: &image41::kitty::KittyCommand,
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let store = &mut access.terminal().images.kitty_images;
    let id = match existing_image_id(cmd, store) {
        Ok(id) => id,
        Err(message) => {
            send_kitty_response(
                cmd,
                response_image_id(cmd),
                false,
                message,
                c1_mode,
                pending_output,
            );
            return;
        }
    };
    let result = if cmd.action == b'a' {
        store
            .control_animation(id, cmd, Instant::now())
            .map_err(|error| error.code())
    } else {
        let edit = store.plan_composition(id, cmd);
        render_and_commit(access, edit, None).map(|_| ())
    };
    match result {
        Ok(()) if cmd.action == b'c' => {
            send_kitty_response(cmd, id, true, "", c1_mode, pending_output)
        }
        Ok(()) => {}
        Err(message) => send_kitty_response(cmd, id, false, message, c1_mode, pending_output),
    }
}
