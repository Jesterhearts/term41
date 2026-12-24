use image41::kitty::AnimationControlParams;
use image41::kitty::FrameComposeParams;
use image41::kitty::FrameTransmitParams;
use image41::kitty::PixelFormat;
use utils41::Instant;

use super::*;
use crate::processing::TerminalAccess;

#[cfg(test)]
mod tests;

pub(super) fn existing_image_id(
    image: ImageIdentity,
    store: &image41::kitty::KittyImageStore,
) -> Result<u32, &'static str> {
    if image.conflicts() || image == ImageIdentity::default() {
        return Err("EINVAL");
    }
    store
        .resolve_existing_id(image)
        .filter(|id| store.get(*id).is_some())
        .ok_or("ENOENT")
}

pub(super) fn handle_frame(
    reply: &KittyReply,
    params: FrameTransmitParams,
    payload: &[u8],
    decoded: KittyDecode,
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut KittyFileRequests<'_>,
    file_policy: KittyFilePolicy,
) {
    let store = &access.terminal().images.kitty_images;
    let id = match existing_image_id(reply.image, store) {
        Ok(id) => id,
        Err(message) => {
            send_kitty_response(
                reply,
                reply.image.image_id,
                false,
                message,
                c1_mode,
                pending_output,
            );
            return;
        }
    };
    if let Some(message) = unsupported_transmission(params.data.medium, file_policy.temporary_media)
    {
        send_kitty_response(reply, id, false, message, c1_mode, pending_output);
        return;
    }
    if params.data.format == PixelFormat::Unsupported
        || params.data.medium == TransmissionMedium::Unsupported
        || params.data.compression == Compression::Unsupported
    {
        send_kitty_response(reply, id, false, "EINVAL", c1_mode, pending_output);
        return;
    }
    let target = store.frame_identity(id, params.frame_number);
    let base = if target.is_none() && params.base_frame != 0 {
        let Some(base) = store.frame_identity(id, params.base_frame) else {
            send_kitty_response(reply, id, false, "EINVAL", c1_mode, pending_output);
            return;
        };
        Some(base)
    } else {
        None
    };
    let action = KittyFileAction::Frame {
        params,
        image_id: id,
        generation: store.image_generation(id),
        target,
        base,
    };
    match make_file_request(
        reply,
        payload,
        action,
        c1_mode,
        limits,
        file_policy.generation,
    ) {
        Ok(Some(request)) => {
            handle_file_request(
                request,
                file_policy.permission,
                pending_output,
                file_requests,
            );
        }
        Ok(None) => finish_frame(
            reply,
            &params,
            id,
            decoded,
            access,
            None,
            c1_mode,
            pending_output,
        ),
        Err(message) => send_kitty_response(reply, id, false, message, c1_mode, pending_output),
    }
}

pub(super) fn finish_frame(
    reply: &KittyReply,
    params: &FrameTransmitParams,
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
                reply,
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
        .plan_transmission(id, params, image, limit);
    match render_and_commit(access, edit, file_generation) {
        Ok(number) => {
            let reply = KittyReply {
                frame_number: Some(number),
                ..*reply
            };
            send_kitty_response(&reply, id, true, "", c1_mode, pending_output);
        }
        Err(message) => send_kitty_response(reply, id, false, message, c1_mode, pending_output),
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
    reply: &KittyReply,
    params: &AnimationControlParams,
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let store = &mut access.terminal().images.kitty_images;
    let id = match existing_image_id(reply.image, store) {
        Ok(id) => id,
        Err(message) => {
            send_kitty_response(
                reply,
                reply.image.image_id,
                false,
                message,
                c1_mode,
                pending_output,
            );
            return;
        }
    };
    if let Err(error) = store.control_animation(id, params, Instant::now()) {
        send_kitty_response(reply, id, false, error.code(), c1_mode, pending_output);
    }
}

pub(super) fn handle_composition(
    reply: &KittyReply,
    params: &FrameComposeParams,
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let store = &access.terminal().images.kitty_images;
    let id = match existing_image_id(reply.image, store) {
        Ok(id) => id,
        Err(message) => {
            send_kitty_response(
                reply,
                reply.image.image_id,
                false,
                message,
                c1_mode,
                pending_output,
            );
            return;
        }
    };
    let edit = store.plan_composition(id, params);
    match render_and_commit(access, edit, None) {
        Ok(_) => send_kitty_response(reply, id, true, "", c1_mode, pending_output),
        Err(message) => send_kitty_response(reply, id, false, message, c1_mode, pending_output),
    }
}
