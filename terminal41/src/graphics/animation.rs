use image41::kitty::AnimationControlParams;
use image41::kitty::FrameComposeParams;
use image41::kitty::FrameTransmitParams;
use image41::kitty::KittyAnimationError;
use image41::kitty::KittyFrameEdit;
use image41::kitty::PixelFormat;
use image41::kitty::RenderedKittyFrame;
use utils41::Instant;

use super::*;
use crate::PaneCore;
use crate::offload::OffloadJob;
use crate::processing::TerminalAccess;
use crate::screen::placement::budget::RenderCharge;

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

pub(crate) struct KittyFrameRenderOffload {
    edit: KittyFrameEdit,
    charge: RenderCharge,
    reply: KittyReply,
    id: u32,
    include_frame_number: bool,
    file_generation: Option<u64>,
    c1_mode: C1Mode,
}

pub(crate) struct CompletedKittyFrameRenderOffload {
    rendered: RenderedKittyFrame,
    charge: RenderCharge,
    reply: KittyReply,
    id: u32,
    include_frame_number: bool,
    file_generation: Option<u64>,
    c1_mode: C1Mode,
}

impl KittyFrameRenderOffload {
    pub(crate) fn run(self) -> CompletedKittyFrameRenderOffload {
        let rendered = self.edit.render();
        CompletedKittyFrameRenderOffload {
            rendered,
            charge: self.charge,
            reply: self.reply,
            id: self.id,
            include_frame_number: self.include_frame_number,
            file_generation: self.file_generation,
            c1_mode: self.c1_mode,
        }
    }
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
) -> Option<Box<OffloadJob>> {
    let store = &access.pane().images.kitty_images;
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
            return None;
        }
    };
    if let Some(message) = unsupported_transmission(params.data.medium, file_policy.temporary_media)
    {
        send_kitty_response(reply, id, false, message, c1_mode, pending_output);
        return None;
    }
    if params.data.format == PixelFormat::Unsupported
        || params.data.medium == TransmissionMedium::Unsupported
        || params.data.compression == Compression::Unsupported
    {
        send_kitty_response(reply, id, false, "EINVAL", c1_mode, pending_output);
        return None;
    }
    let target = store.frame_identity(id, params.frame_number);
    let base = if target.is_none() && params.base_frame != 0 {
        let Some(base) = store.frame_identity(id, params.base_frame) else {
            send_kitty_response(reply, id, false, "EINVAL", c1_mode, pending_output);
            return None;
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
            None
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
        )
        .map(|offload| Box::new(OffloadJob::KittyFrameRender(offload))),
        Err(message) => {
            send_kitty_response(reply, id, false, message, c1_mode, pending_output);
            None
        }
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
) -> Option<KittyFrameRenderOffload> {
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
            return None;
        }
    };
    let terminal = access.pane();
    let limit = terminal.protocol.limits.kitty_graphics_storage_bytes;
    let edit = terminal
        .images
        .kitty_images
        .plan_transmission(id, params, image, limit);
    prepare_render(
        access.pane(),
        edit,
        *reply,
        id,
        true,
        file_generation,
        c1_mode,
        pending_output,
    )
}

fn prepare_render(
    terminal: &PaneCore,
    edit: Result<KittyFrameEdit, KittyAnimationError>,
    reply: KittyReply,
    id: u32,
    include_frame_number: bool,
    file_generation: Option<u64>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) -> Option<KittyFrameRenderOffload> {
    let edit = match edit {
        Ok(edit) => edit,
        Err(error) => {
            send_kitty_response(&reply, id, false, error.code(), c1_mode, pending_output);
            return None;
        }
    };
    let Some(charge) = terminal.images.render_budget.reserve(
        edit.output_bytes(),
        terminal.protocol.limits.kitty_graphics_storage_bytes,
    ) else {
        send_kitty_response(&reply, id, false, "ENOSPC", c1_mode, pending_output);
        return None;
    };
    Some(KittyFrameRenderOffload {
        edit,
        charge,
        reply,
        id,
        include_frame_number,
        file_generation,
        c1_mode,
    })
}

pub(crate) fn commit_rendered_frame(
    access: &mut TerminalAccess<'_, '_>,
    completed: CompletedKittyFrameRenderOffload,
    pending_output: &mut Vec<u8>,
) {
    let CompletedKittyFrameRenderOffload {
        rendered,
        charge,
        reply,
        id,
        include_frame_number,
        file_generation,
        c1_mode,
    } = completed;
    let result = {
        let terminal = access.pane();
        if file_generation.is_some_and(|generation| {
            generation != terminal.protocol.kitty_file_policy_generation()
        }) {
            Err("EPERM")
        } else {
            let limit = terminal.protocol.limits.kitty_graphics_storage_bytes;
            terminal
                .images
                .kitty_images
                .commit_frame(rendered, limit, Instant::now())
                .map_err(|error| error.code())
        }
    };
    drop(charge);
    match result {
        Ok(number) => {
            let reply = if include_frame_number {
                KittyReply {
                    frame_number: Some(number),
                    ..reply
                }
            } else {
                reply
            };
            send_kitty_response(&reply, id, true, "", c1_mode, pending_output);
        }
        Err(message) => send_kitty_response(&reply, id, false, message, c1_mode, pending_output),
    }
}

pub(super) fn handle_control(
    reply: &KittyReply,
    params: &AnimationControlParams,
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let store = &mut access.pane().images.kitty_images;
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
) -> Option<Box<OffloadJob>> {
    let store = &access.pane().images.kitty_images;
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
            return None;
        }
    };
    let edit = store.plan_composition(id, params);
    prepare_render(
        access.pane(),
        edit,
        *reply,
        id,
        false,
        None,
        c1_mode,
        pending_output,
    )
    .map(|offload| Box::new(OffloadJob::KittyFrameRender(offload)))
}
