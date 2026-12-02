#![allow(clippy::too_many_arguments)]

use std::collections::HashSet;
use std::time::Instant;

use config41::ColorPalette;
use config41::PermissionPolicy;
use vte_mode41::C1Mode;

use crate::PlacedImage;
use crate::Screen;
use crate::TerminalLimits;
use crate::Viewport;
use crate::conformance;
use crate::lifecycle_ops;
use crate::screen;

mod animation;

pub(crate) fn handle_kitty_graphics(
    data: &[u8],
    store: &mut image41::kitty::KittyImageStore,
    chunked: &mut image41::kitty::ChunkedTransmission,
    file_requests: &mut Vec<KittyFileRequest>,
    file_permission: PermissionPolicy,
    limits: TerminalLimits,
    screen: &mut Screen,
    viewport: &Viewport,
    palette: &ColorPalette,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    if data.first() != Some(&b'G') {
        return;
    }

    let parsed = image41::kitty::parse_command(&data[1..]);
    if parsed.action != b'd'
        && chunked.payload.len().saturating_add(parsed.payload.len())
            > limits.kitty_graphics_payload_bytes
    {
        let response = chunked.cmd.as_ref().unwrap_or(&parsed);
        send_kitty_response(
            response,
            response_image_id(response),
            false,
            "ENOSPC",
            c1_mode,
            pending_output,
        );
        chunked.clear();
        return;
    }
    let cmd = if parsed.action == b'd' {
        chunked.clear();
        parsed
    } else {
        match chunked.feed(parsed, limits.kitty_graphics_payload_bytes) {
            Ok(Some(cmd)) => cmd,
            Ok(None) => return,
            Err(_) => {
                chunked.clear();
                return;
            }
        }
    };

    if command_has_conflicting_ids(&cmd) {
        send_kitty_response(
            &cmd,
            response_image_id(&cmd),
            false,
            "EINVAL",
            c1_mode,
            pending_output,
        );
        return;
    }

    match cmd.action {
        b'q' => handle_kitty_query(
            &cmd,
            store,
            screen,
            viewport,
            next_image_id,
            cell_height,
            cell_width,
            c1_mode,
            pending_output,
            limits,
            file_requests,
            file_permission,
            palette,
        ),
        b'T' => handle_kitty_transmit_display(
            &cmd,
            store,
            screen,
            viewport,
            next_image_id,
            cell_height,
            cell_width,
            c1_mode,
            pending_output,
            limits,
            file_requests,
            file_permission,
            palette,
        ),
        b't' => handle_kitty_transmit(
            &cmd,
            store,
            screen,
            viewport,
            next_image_id,
            cell_height,
            cell_width,
            c1_mode,
            pending_output,
            limits,
            file_requests,
            file_permission,
            palette,
        ),
        b'p' => handle_kitty_place(
            &cmd,
            store,
            screen,
            viewport,
            next_image_id,
            cell_height,
            cell_width,
            c1_mode,
            pending_output,
        ),
        b'd' => handle_kitty_delete(
            &cmd,
            screen,
            viewport,
            store,
            chunked,
            cell_height,
            cell_width,
        ),
        b'f' => animation::handle_frame(
            &cmd,
            store,
            screen,
            viewport,
            next_image_id,
            cell_height,
            cell_width,
            c1_mode,
            pending_output,
            limits,
            file_requests,
            file_permission,
            palette,
        ),
        b'a' | b'c' => animation::handle_control(&cmd, store, c1_mode, pending_output),
        _ => {}
    }
}

#[derive(Debug, Clone)]
pub struct KittyFileRequest {
    cmd: image41::kitty::KittyCommand,
    path: std::path::PathBuf,
    delete: bool,
    action: KittyFileAction,
    c1_mode: C1Mode,
    limits: TerminalLimits,
}

impl KittyFileRequest {
    pub fn permission_feature(&self) -> String {
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file");
        format!("kitty file {file_name} ({})", self.path.display())
    }
}

#[derive(Debug, Clone)]
enum KittyFileAction {
    Query,
    Transmit,
    Frame {
        image_id: u32,
        generation: u64,
        target: Option<image41::kitty::KittyFrameIdentity>,
        base: Option<image41::kitty::KittyFrameIdentity>,
    },
    TransmitDisplay {
        row: usize,
        col: u32,
        move_cursor: bool,
    },
}

fn decode_kitty_image(
    cmd: &image41::kitty::KittyCommand,
    limits: TerminalLimits,
) -> Option<image41::DecodedImage> {
    match cmd.transmission {
        b'f' => image41::kitty::decode_file_payload(
            cmd,
            &cmd.payload,
            false,
            limits.kitty_graphics_storage_bytes,
        ),
        b't' => image41::kitty::decode_file_payload(
            cmd,
            &cmd.payload,
            true,
            limits.kitty_graphics_storage_bytes,
        ),
        _ => image41::kitty::decode_payload_bounded(
            cmd,
            &cmd.payload,
            limits.kitty_graphics_storage_bytes,
        ),
    }
}

fn make_file_request(
    cmd: &image41::kitty::KittyCommand,
    action: KittyFileAction,
    c1_mode: C1Mode,
    limits: TerminalLimits,
) -> Result<Option<KittyFileRequest>, &'static str> {
    let delete = match cmd.transmission {
        b'f' => false,
        b't' => true,
        _ => return Ok(None),
    };
    let Some(path) = image41::kitty::file_payload_path(&cmd.payload) else {
        return Err("EINVAL");
    };
    if !image41::kitty::file_payload_path_allowed(&path, delete) {
        return Err("EINVAL");
    }
    Ok(Some(KittyFileRequest {
        cmd: cmd.clone(),
        path,
        delete,
        action,
        c1_mode,
        limits,
    }))
}

fn handle_file_request(
    request: KittyFileRequest,
    permission: PermissionPolicy,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    pending_output: &mut Vec<u8>,
    file_requests: &mut Vec<KittyFileRequest>,
    palette: &ColorPalette,
) {
    match permission {
        PermissionPolicy::Allow => apply_kitty_file_request(
            request,
            store,
            screen,
            viewport,
            palette,
            next_image_id,
            cell_height,
            cell_width,
            pending_output,
        ),
        PermissionPolicy::Ask => file_requests.push(request),
        PermissionPolicy::Deny => send_kitty_response(
            &request.cmd,
            response_image_id(&request.cmd),
            false,
            "EPERM",
            request.c1_mode,
            pending_output,
        ),
    }
}

fn unsupported_transmission(cmd: &image41::kitty::KittyCommand) -> Option<&'static str> {
    if cmd.transmission == b's' {
        Some("ENOTSUP")
    } else {
        None
    }
}

fn command_has_conflicting_ids(cmd: &image41::kitty::KittyCommand) -> bool {
    cmd.image_id != 0 && cmd.image_number != 0
}

fn response_image_id(cmd: &image41::kitty::KittyCommand) -> u32 {
    cmd.image_id
}

fn store_kitty_image(
    store: &mut image41::kitty::KittyImageStore,
    id: u32,
    image: image41::DecodedImage,
    limits: TerminalLimits,
    screen: &Screen,
    palette: &ColorPalette,
) -> Result<(), &'static str> {
    if id == 0 {
        return Ok(());
    }
    if !store.can_store(id, &image, limits.kitty_graphics_storage_bytes) {
        let mut referenced = lifecycle_ops::referenced_kitty_image_ids(screen, store, palette);
        referenced.insert(id);
        store.remove_unreferenced(&referenced);

        let retained = HashSet::from([id]);
        while !store.can_store(id, &image, limits.kitty_graphics_storage_bytes)
            && store.remove_oldest_except(&retained)
        {}
    }
    store
        .store(id, image, limits.kitty_graphics_storage_bytes)
        .map_err(|error| match error {
            image41::kitty::KittyStoreError::StorageLimitExceeded => "ENOSPC",
            image41::kitty::KittyStoreError::InvalidImage => "EINVAL",
        })
}

pub(crate) fn apply_kitty_file_request(
    request: KittyFileRequest,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    palette: &ColorPalette,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    pending_output: &mut Vec<u8>,
) {
    let cmd = request.cmd;
    let decoded = image41::kitty::decode_file_payload_from_path(
        &cmd,
        &request.path,
        request.delete,
        request.limits.kitty_graphics_storage_bytes,
    );
    match (request.action, decoded) {
        (
            KittyFileAction::Frame {
                image_id,
                generation,
                target,
                base,
            },
            decoded,
        ) => {
            let current_base = if target.is_none() {
                store.frame_identity(image_id, cmd.columns)
            } else {
                None
            };
            if store.image_generation(image_id) != generation
                || store.get(image_id).is_none()
                || store.frame_identity(image_id, cmd.rows) != target
                || current_base != base
            {
                send_kitty_response(
                    &cmd,
                    image_id,
                    false,
                    "ENOENT",
                    request.c1_mode,
                    pending_output,
                );
            } else {
                animation::finish_frame(
                    &cmd,
                    image_id,
                    decoded,
                    store,
                    request.limits,
                    request.c1_mode,
                    pending_output,
                );
            }
        }
        (KittyFileAction::Query, Some(_)) => {
            send_kitty_response(
                &cmd,
                response_image_id(&cmd),
                true,
                "",
                request.c1_mode,
                pending_output,
            );
        }
        (KittyFileAction::Query, None) => {
            send_kitty_response(
                &cmd,
                response_image_id(&cmd),
                false,
                "EINVAL",
                request.c1_mode,
                pending_output,
            );
        }
        (KittyFileAction::Transmit, Some(image)) => {
            let id = store.resolve_transmission_id(&cmd);
            match store_kitty_image(store, id, image, request.limits, screen, palette) {
                Ok(()) => send_kitty_response(&cmd, id, true, "", request.c1_mode, pending_output),
                Err(message) => {
                    send_kitty_response(&cmd, id, false, message, request.c1_mode, pending_output)
                }
            }
        }
        (KittyFileAction::Transmit, None) => {
            let id = store.resolve_transmission_id(&cmd);
            send_kitty_response(&cmd, id, false, "EINVAL", request.c1_mode, pending_output);
        }
        (
            KittyFileAction::TransmitDisplay {
                row,
                col,
                move_cursor,
            },
            Some(image),
        ) => {
            let id = store.resolve_transmission_id(&cmd);
            if let Err(message) =
                store_kitty_image(store, id, image.clone(), request.limits, screen, palette)
            {
                send_kitty_response(&cmd, id, false, message, request.c1_mode, pending_output);
                return;
            }
            if cmd.virtual_placement {
                match store_kitty_virtual_placement(
                    store,
                    screen,
                    &cmd,
                    id,
                    (cell_width, cell_height),
                ) {
                    Ok(()) => {
                        send_kitty_response(&cmd, id, true, "", request.c1_mode, pending_output)
                    }
                    Err(message) => send_kitty_response(
                        &cmd,
                        id,
                        false,
                        message,
                        request.c1_mode,
                        pending_output,
                    ),
                }
                return;
            }
            match place_kitty_image_at(
                image,
                &cmd,
                id,
                store,
                screen,
                viewport,
                next_image_id,
                cell_height,
                cell_width,
                row,
                col,
                move_cursor,
            ) {
                Ok(()) => send_kitty_response(&cmd, id, true, "", request.c1_mode, pending_output),
                Err(message) => {
                    send_kitty_response(&cmd, id, false, message, request.c1_mode, pending_output)
                }
            }
        }
        (KittyFileAction::TransmitDisplay { .. }, None) => {
            let id = store.resolve_transmission_id(&cmd);
            send_kitty_response(&cmd, id, false, "EINVAL", request.c1_mode, pending_output);
        }
    }
}

pub(crate) fn deny_kitty_file_request(
    request: KittyFileRequest,
    pending_output: &mut Vec<u8>,
) {
    send_kitty_response(
        &request.cmd,
        response_image_id(&request.cmd),
        false,
        "EPERM",
        request.c1_mode,
        pending_output,
    );
}

fn place_kitty_image(
    image: image41::DecodedImage,
    cmd: &image41::kitty::KittyCommand,
    kitty_image_id: u32,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
) -> Result<(), &'static str> {
    let (row, col, move_cursor) = placement_anchor(cmd, screen, viewport)?;
    place_kitty_image_at(
        image,
        cmd,
        kitty_image_id,
        store,
        screen,
        viewport,
        next_image_id,
        cell_height,
        cell_width,
        row,
        col,
        move_cursor && !cmd.no_move_cursor,
    )
}

#[allow(clippy::too_many_arguments)]
fn place_kitty_image_at(
    image: image41::DecodedImage,
    cmd: &image41::kitty::KittyCommand,
    kitty_image_id: u32,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    row: usize,
    col: u32,
    move_cursor: bool,
) -> Result<(), &'static str> {
    if cmd.virtual_placement {
        return Err("EINVAL");
    }

    let source_rect = [cmd.src_x, cmd.src_y, cmd.src_w, cmd.src_h];
    let [_, _, width, height] = image41::kitty::source_rect(&image, source_rect);
    let layout = crate::image::kitty_image_layout(
        (width, height),
        (cmd.columns, cmd.rows),
        (cell_width, cell_height),
        (cmd.cell_x_offset, cmd.cell_y_offset),
    )
    .ok_or("EINVAL")?;

    let image = if kitty_image_id == 0 {
        crate::image::PlacedImageData::Inline(image41::kitty::crop_source_rect(image, cmd))
    } else {
        crate::image::PlacedImageData::Kitty {
            generation: store.image_generation(kitty_image_id),
            source_rect,
        }
    };

    if kitty_image_id != 0 && cmd.placement_id != 0 {
        remove_kitty_physical_placement(screen, kitty_image_id, cmd.placement_id);
        store.remove_virtual_placements(kitty_image_id, Some(cmd.placement_id));
    }

    let id = *next_image_id;
    *next_image_id += 1;
    screen.images.insert(
        id,
        PlacedImage {
            image,
            id,
            kitty_image_id: (kitty_image_id != 0).then_some(kitty_image_id),
            kitty_placement_id: (kitty_image_id != 0 && cmd.placement_id != 0)
                .then_some(cmd.placement_id),
            row,
            col,
            display_width: layout.width,
            display_height: layout.height,
            cell_x_offset: layout.x,
            cell_y_offset: layout.y,
            z_index: cmd.z_index,
            placed_at: Instant::now(),
        },
    );

    if move_cursor && screen::active_row_index(screen, viewport) == row && screen.cursor.col == col
    {
        crate::image::advance_cursor_after_inline_image(screen, viewport, layout.rows);
    }

    Ok(())
}

fn store_kitty_virtual_placement(
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    cmd: &image41::kitty::KittyCommand,
    kitty_image_id: u32,
    cell_size: (u32, u32),
) -> Result<(), &'static str> {
    if kitty_image_id == 0 {
        return Err("EINVAL");
    }
    let image = store.get(kitty_image_id).ok_or("ENOENT")?;
    let [_, _, width, height] =
        image41::kitty::source_rect(image, [cmd.src_x, cmd.src_y, cmd.src_w, cmd.src_h]);
    crate::image::kitty_image_layout(
        (width, height),
        (cmd.columns, cmd.rows),
        cell_size,
        (cmd.cell_x_offset, cmd.cell_y_offset),
    )
    .ok_or("EINVAL")?;
    if cmd.placement_id != 0 {
        remove_kitty_physical_placement(screen, kitty_image_id, cmd.placement_id);
    }
    store.store_virtual_placement(kitty_image_id, cmd, Instant::now());
    Ok(())
}

fn remove_kitty_physical_placement(
    screen: &mut Screen,
    image_id: u32,
    placement_id: u32,
) {
    let keep = |_: &u64, img: &mut PlacedImage| {
        img.kitty_image_id != Some(image_id) || img.kitty_placement_id != Some(placement_id)
    };
    screen.images.retain(keep);
    for block in &mut screen.scrollback_blocks {
        block.images.retain(keep);
    }
}

fn placement_anchor(
    cmd: &image41::kitty::KittyCommand,
    screen: &Screen,
    viewport: &Viewport,
) -> Result<(usize, u32, bool), &'static str> {
    if cmd.parent_image_id == 0 && cmd.parent_placement_id == 0 {
        return Ok((
            screen::active_row_index(screen, viewport),
            screen.cursor.col,
            true,
        ));
    }
    let Some(parent) = screen.images.values().find(|img| {
        img.kitty_image_id == Some(cmd.parent_image_id)
            && img.kitty_placement_id.unwrap_or(0) == cmd.parent_placement_id
    }) else {
        return Err("ENOPARENT");
    };

    let row = parent
        .row
        .checked_add_signed(cmd.relative_row_offset as isize)
        .filter(|&row| row < screen.grid.rows.len())
        .ok_or("EINVAL")?;
    let col = parent
        .col
        .checked_add_signed(cmd.relative_col_offset)
        .filter(|&col| col < viewport.cols)
        .ok_or("EINVAL")?;
    Ok((row, col, false))
}

fn send_kitty_response(
    cmd: &image41::kitty::KittyCommand,
    image_id: u32,
    ok: bool,
    message: &str,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    if cmd.quiet >= 2 {
        return;
    }
    if cmd.quiet >= 1 && ok {
        return;
    }
    let status = if ok { "OK" } else { message };
    let image_number = if cmd.image_number != 0 {
        format!(",I={}", cmd.image_number)
    } else {
        String::new()
    };
    let placement = if cmd.placement_id != 0 && image_id != 0 {
        format!(",p={}", cmd.placement_id)
    } else {
        String::new()
    };
    let frame = if matches!(cmd.action, b'f' | b'a') && cmd.rows != 0 {
        format!(",r={}", cmd.rows)
    } else {
        String::new()
    };
    conformance::write_apc(
        pending_output,
        c1_mode,
        format_args!("Gi={image_id}{image_number}{placement}{frame};{status}"),
    );
}

fn handle_kitty_query(
    cmd: &image41::kitty::KittyCommand,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut Vec<KittyFileRequest>,
    file_permission: PermissionPolicy,
    palette: &ColorPalette,
) {
    if command_has_conflicting_ids(cmd) {
        send_kitty_response(
            cmd,
            response_image_id(cmd),
            false,
            "EINVAL",
            c1_mode,
            pending_output,
        );
        return;
    }
    let id = response_image_id(cmd);
    if let Some(message) = unsupported_transmission(cmd) {
        send_kitty_response(cmd, id, false, message, c1_mode, pending_output);
        return;
    }
    match make_file_request(cmd, KittyFileAction::Query, c1_mode, limits) {
        Ok(Some(request)) => {
            handle_file_request(
                request,
                file_permission,
                store,
                screen,
                viewport,
                next_image_id,
                cell_height,
                cell_width,
                pending_output,
                file_requests,
                palette,
            );
            return;
        }
        Ok(None) => {}
        Err(message) => {
            send_kitty_response(cmd, id, false, message, c1_mode, pending_output);
            return;
        }
    }
    match decode_kitty_image(cmd, limits) {
        Some(_) => send_kitty_response(cmd, id, true, "", c1_mode, pending_output),
        None => send_kitty_response(cmd, id, false, "EINVAL", c1_mode, pending_output),
    }
}

fn handle_kitty_transmit(
    cmd: &image41::kitty::KittyCommand,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut Vec<KittyFileRequest>,
    file_permission: PermissionPolicy,
    palette: &ColorPalette,
) {
    if command_has_conflicting_ids(cmd) {
        send_kitty_response(
            cmd,
            response_image_id(cmd),
            false,
            "EINVAL",
            c1_mode,
            pending_output,
        );
        return;
    }
    if let Some(message) = unsupported_transmission(cmd) {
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
    match make_file_request(cmd, KittyFileAction::Transmit, c1_mode, limits) {
        Ok(Some(request)) => {
            handle_file_request(
                request,
                file_permission,
                store,
                screen,
                viewport,
                next_image_id,
                cell_height,
                cell_width,
                pending_output,
                file_requests,
                palette,
            );
            return;
        }
        Ok(None) => {}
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
    }
    let id = store.resolve_transmission_id(cmd);
    match decode_kitty_image(cmd, limits) {
        Some(image) => {
            if let Err(message) = store_kitty_image(store, id, image, limits, screen, palette) {
                send_kitty_response(cmd, id, false, message, c1_mode, pending_output);
                return;
            }
            send_kitty_response(cmd, id, true, "", c1_mode, pending_output);
        }
        None => send_kitty_response(cmd, id, false, "EINVAL", c1_mode, pending_output),
    }
}

fn handle_kitty_transmit_display(
    cmd: &image41::kitty::KittyCommand,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut Vec<KittyFileRequest>,
    file_permission: PermissionPolicy,
    palette: &ColorPalette,
) {
    if command_has_conflicting_ids(cmd) {
        send_kitty_response(
            cmd,
            response_image_id(cmd),
            false,
            "EINVAL",
            c1_mode,
            pending_output,
        );
        return;
    }
    if let Some(message) = unsupported_transmission(cmd) {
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
    match placement_anchor(cmd, screen, viewport).and_then(|(row, col, move_cursor)| {
        make_file_request(
            cmd,
            KittyFileAction::TransmitDisplay {
                row,
                col,
                move_cursor: move_cursor && !cmd.no_move_cursor,
            },
            c1_mode,
            limits,
        )
    }) {
        Ok(Some(request)) => {
            handle_file_request(
                request,
                file_permission,
                store,
                screen,
                viewport,
                next_image_id,
                cell_height,
                cell_width,
                pending_output,
                file_requests,
                palette,
            );
            return;
        }
        Ok(None) => {}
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
    }
    let id = store.resolve_transmission_id(cmd);
    match decode_kitty_image(cmd, limits) {
        Some(image) => {
            if let Err(message) =
                store_kitty_image(store, id, image.clone(), limits, screen, palette)
            {
                send_kitty_response(cmd, id, false, message, c1_mode, pending_output);
                return;
            }
            if cmd.virtual_placement {
                match store_kitty_virtual_placement(
                    store,
                    screen,
                    cmd,
                    id,
                    (cell_width, cell_height),
                ) {
                    Ok(()) => send_kitty_response(cmd, id, true, "", c1_mode, pending_output),
                    Err(message) => {
                        send_kitty_response(cmd, id, false, message, c1_mode, pending_output)
                    }
                }
                return;
            }
            let placed = place_kitty_image(
                image,
                cmd,
                id,
                store,
                screen,
                viewport,
                next_image_id,
                cell_height,
                cell_width,
            );
            match placed {
                Ok(()) => send_kitty_response(cmd, id, true, "", c1_mode, pending_output),
                Err(message) => {
                    send_kitty_response(cmd, id, false, message, c1_mode, pending_output)
                }
            }
        }
        None => send_kitty_response(cmd, id, false, "EINVAL", c1_mode, pending_output),
    }
}

fn handle_kitty_place(
    cmd: &image41::kitty::KittyCommand,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    if command_has_conflicting_ids(cmd) {
        send_kitty_response(
            cmd,
            response_image_id(cmd),
            false,
            "EINVAL",
            c1_mode,
            pending_output,
        );
        return;
    }
    let Some(id) = store.resolve_existing_id(cmd) else {
        send_kitty_response(
            cmd,
            response_image_id(cmd),
            false,
            "ENOENT",
            c1_mode,
            pending_output,
        );
        return;
    };
    match store.get(id) {
        Some(image) => {
            if cmd.virtual_placement {
                match store_kitty_virtual_placement(
                    store,
                    screen,
                    cmd,
                    id,
                    (cell_width, cell_height),
                ) {
                    Ok(()) => send_kitty_response(cmd, id, true, "", c1_mode, pending_output),
                    Err(message) => {
                        send_kitty_response(cmd, id, false, message, c1_mode, pending_output)
                    }
                }
                return;
            }
            let image = image.clone();
            let placed = place_kitty_image(
                image,
                cmd,
                id,
                store,
                screen,
                viewport,
                next_image_id,
                cell_height,
                cell_width,
            );
            match placed {
                Ok(()) => send_kitty_response(cmd, id, true, "", c1_mode, pending_output),
                Err(message) => {
                    send_kitty_response(cmd, id, false, message, c1_mode, pending_output)
                }
            }
        }
        None => send_kitty_response(cmd, id, false, "ENOENT", c1_mode, pending_output),
    }
}

fn handle_kitty_delete(
    cmd: &image41::kitty::KittyCommand,
    screen: &mut Screen,
    viewport: &Viewport,
    store: &mut image41::kitty::KittyImageStore,
    chunked: &mut image41::kitty::ChunkedTransmission,
    cell_height: u32,
    cell_width: u32,
) {
    chunked.clear();
    let uppercase = cmd.delete.is_ascii_uppercase();
    match cmd.delete.to_ascii_lowercase() {
        b'f' => {
            if let Ok(id) = animation::existing_image_id(cmd, store) {
                let _ = store.delete_frame(id, cmd.rows, uppercase, Instant::now());
                if store.get(id).is_none() {
                    crate::screen::retain_images(screen, |img| img.kitty_image_id != Some(id));
                }
            }
        }
        b'a' | 0 => {
            crate::screen::clear_images(screen);
            if uppercase {
                store.clear();
            }
        }
        b'i' => {
            let id = cmd.image_id;
            if cmd.placement_id != 0 {
                crate::screen::retain_images(screen, |img| {
                    !(img.kitty_image_id == Some(id)
                        && img.kitty_placement_id == Some(cmd.placement_id))
                });
                store.remove_virtual_placements(id, Some(cmd.placement_id));
            } else {
                crate::screen::retain_images(screen, |img| img.kitty_image_id != Some(id));
                store.remove_virtual_placements(id, None);
            }
            if uppercase {
                store.remove(id);
            }
        }
        b'n' => {
            let Some(id) = store.resolve_existing_id(cmd) else {
                return;
            };
            if cmd.placement_id != 0 {
                crate::screen::retain_images(screen, |img| {
                    !(img.kitty_image_id == Some(id)
                        && img.kitty_placement_id == Some(cmd.placement_id))
                });
                store.remove_virtual_placements(id, Some(cmd.placement_id));
            } else {
                crate::screen::retain_images(screen, |img| img.kitty_image_id != Some(id));
                store.remove_virtual_placements(id, None);
            }
            if uppercase {
                store.remove(id);
            }
        }
        b'c' => {
            let cursor_row = screen::active_row_index(screen, viewport);
            let cursor_col = screen.cursor.col;
            screen.images.retain(|_, img| {
                !placement_intersects_cell(img, cursor_row, cursor_col, cell_height, cell_width)
            });
        }
        b'p' => {
            let row = viewport.top + cmd.src_y.saturating_sub(1) as usize;
            let col = cmd.src_x.saturating_sub(1);
            screen.images.retain(|_, img| {
                !placement_intersects_cell(img, row, col, cell_height, cell_width)
            });
        }
        b'q' => {
            let row = viewport.top + cmd.src_y.saturating_sub(1) as usize;
            let col = cmd.src_x.saturating_sub(1);
            screen.images.retain(|_, img| {
                img.z_index != cmd.z_index
                    || !placement_intersects_cell(img, row, col, cell_height, cell_width)
            });
        }
        b'r' => {
            let lo = cmd.src_x;
            let hi = cmd.src_y;
            crate::screen::retain_images(screen, |img| {
                img.kitty_image_id
                    .map(|id| id < lo || id > hi)
                    .unwrap_or(true)
            });
            store.remove_virtual_placements_range(lo, hi);
            if uppercase {
                store.remove_range(lo, hi);
            }
        }
        b'x' => {
            let col = cmd.src_x.saturating_sub(1);
            screen
                .images
                .retain(|_, img| !placement_intersects_col(img, col, cell_width));
        }
        b'y' => {
            let row = viewport.top + cmd.src_y.saturating_sub(1) as usize;
            screen
                .images
                .retain(|_, img| !placement_intersects_row(img, row, cell_height));
        }
        b'z' => {
            crate::screen::retain_images(screen, |img| img.z_index != cmd.z_index);
        }
        _ => {}
    }
}

fn placement_intersects_cell(
    img: &PlacedImage,
    row: usize,
    col: u32,
    cell_height: u32,
    cell_width: u32,
) -> bool {
    placement_intersects_row(img, row, cell_height)
        && placement_intersects_col(img, col, cell_width)
}

fn placement_intersects_row(
    img: &PlacedImage,
    row: usize,
    cell_height: u32,
) -> bool {
    let top = img.row as u64 * cell_height as u64 + img.cell_y_offset as u64;
    let bottom = top + img.display_height as u64;
    let cell_top = row as u64 * cell_height as u64;
    let cell_bottom = cell_top + cell_height as u64;
    top < cell_bottom && bottom > cell_top
}

fn placement_intersects_col(
    img: &PlacedImage,
    col: u32,
    cell_width: u32,
) -> bool {
    let left = img.col as u64 * cell_width as u64 + img.cell_x_offset as u64;
    let right = left + img.display_width as u64;
    let cell_left = col as u64 * cell_width as u64;
    let cell_right = cell_left + cell_width as u64;
    left < cell_right && right > cell_left
}

pub(crate) fn is_iterm_image_cmd(rest: &[u8]) -> bool {
    rest.starts_with(b"File=")
        || rest.starts_with(b"MultipartFile=")
        || rest.starts_with(b"FilePart=")
        || rest == b"FileEnd"
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_iterm_graphics(
    rest: &[u8],
    chunked: &mut image41::iterm::ChunkedTransmission,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    limits: config41::TerminalLimits,
) {
    let payload_limit = limits.inline_graphics_payload_bytes;
    let cmd = if let Some(chunk) = image41::iterm::parse_file_part(rest) {
        chunked.push(chunk, payload_limit);
        None
    } else if image41::iterm::is_file_end(rest) {
        chunked.finish(payload_limit)
    } else if rest.starts_with(b"MultipartFile=") {
        if let Some(header) = image41::iterm::parse_multipart_start(rest) {
            chunked.begin(header);
        } else {
            chunked.cancel();
        }
        None
    } else {
        image41::iterm::parse_file(rest, payload_limit)
    };
    if let Some(cmd) = cmd
        && let Some(image) =
            image41::decode_image_bounded(&cmd.payload, limits.inline_graphics_decoded_bytes)
    {
        place_iterm_image(
            cmd,
            image,
            screen,
            viewport,
            next_image_id,
            cell_height,
            cell_width,
        );
    }
}

fn place_iterm_image(
    cmd: image41::iterm::ItermCommand,
    image: image41::DecodedImage,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
) {
    let Some(layout) = iterm_image_layout(&cmd, &image, viewport, cell_width, cell_height) else {
        return;
    };

    let id = *next_image_id;
    *next_image_id += 1;

    let row = screen::active_row_index(screen, viewport);

    crate::image::remove_overlapping(
        &mut screen.images,
        row,
        layout.rows as usize,
        screen.cursor.col,
        cell_height,
    );

    screen.images.insert(
        id,
        PlacedImage {
            image: crate::PlacedImageData::Inline(image),
            id,
            kitty_image_id: None,
            kitty_placement_id: None,
            row,
            col: screen.cursor.col,
            display_width: layout.width,
            display_height: layout.height,
            cell_x_offset: 0,
            cell_y_offset: 0,
            z_index: 0,
            placed_at: Instant::now(),
        },
    );

    if !cmd.do_not_move_cursor {
        crate::image::advance_cursor_after_inline_image(screen, viewport, layout.rows);
    }
}

fn iterm_image_layout(
    cmd: &image41::iterm::ItermCommand,
    image: &image41::DecodedImage,
    viewport: &Viewport,
    cell_width: u32,
    cell_height: u32,
) -> Option<crate::image::ImageLayout> {
    use image41::iterm::Dimension;

    let bound = |dimension: Dimension, cell: u32, cells: u32| {
        if dimension == Dimension::Auto {
            Some(None)
        } else {
            Some(Some(dimension.to_pixels(cell, cells.checked_mul(cell)?)?))
        }
    };
    let width = bound(cmd.width, cell_width, viewport.cols)?;
    let height = bound(cmd.height, cell_height, viewport.rows)?;
    crate::image::image_layout(
        (image.width, image.height),
        (width, height),
        cmd.preserve_aspect_ratio && (width.is_some() != height.is_some()),
        (cell_width, cell_height),
        (0, 0),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use config41::PermissionPolicy;
    use config41::TerminalLimits;

    use crate::settings;
    use crate::test_support::TestTerm;

    fn write_temp_payload(
        name: &str,
        bytes: &[u8],
    ) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("term41-kitty-test-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).expect("write test payload");
        path
    }

    fn kitty_file_query(path: &std::path::Path) -> Vec<u8> {
        let encoded_path = BASE64.encode(path.to_string_lossy().as_bytes());
        format!("\x1b_Ga=q,t=f,f=32,s=1,v=1,i=7;{encoded_path}\x1b\\").into_bytes()
    }

    fn kitty_virtual_rgba(
        image_id: u32,
        rgba: &[u8],
    ) -> Vec<u8> {
        let payload = BASE64.encode(rgba);
        format!("\x1b_Ga=T,f=32,s=2,v=1,i={image_id},U=1,c=1,r=1;{payload}\x1b\\").into_bytes()
    }

    fn kitty_placeholder(image_id: u8) -> String {
        format!("\x1b[38;5;{image_id}m\u{10EEEE}\u{0305}\u{0305}\x1b[39m")
    }

    fn visible_images(term: &TestTerm) -> Vec<crate::VisibleImage> {
        crate::view::visible_images(
            &term.inner.active,
            &term.inner.viewport,
            term.inner.cell_height(),
            term.inner.cell_width(),
            &term.inner.images.kitty_images,
            &term.inner.palette,
            Instant::now(),
        )
        .collect()
    }

    #[test]
    fn kitty_shared_memory_query_is_explicitly_unsupported() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b_Ga=q,t=s,i=7;AAAA\x1b\\");

        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOTSUP\x1b\\");
    }

    #[test]
    fn kitty_shared_memory_transmit_does_not_allocate_image_number() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b_Ga=t,t=s,I=13;AAAA\x1b\\");
        term.process(b"\x1b_Ga=p,I=13\x1b\\");

        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=0,I=13;ENOTSUP\x1b\\\x1b_Gi=0,I=13;ENOENT\x1b\\"
        );
    }

    #[test]
    fn kitty_payload_limit_reports_no_space() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                kitty_graphics_payload_bytes: 3,
                ..TerminalLimits::default()
            },
        );

        term.process(b"\x1b_Ga=t,i=7;AAAA\x1b\\");

        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOSPC\x1b\\");
    }

    #[test]
    fn sixel_checks_wire_bytes_and_decoded_size_independently() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                inline_graphics_payload_bytes: 4,
                inline_graphics_decoded_bytes: 48,
                ..TerminalLimits::default()
            },
        );

        term.process(b"\x1bPq~~~~~\x1b\\");
        term.process(b"\x1bPq!3~\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.active.cursor.row, 0);

        term.process(b"\x1bPq!2~\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].display_width, images[0].display_height), (2, 6));
    }

    #[test]
    fn iterm_discards_over_budget_multipart_and_accepts_a_new_transfer() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                inline_graphics_payload_bytes: PNG.len(),
                inline_graphics_decoded_bytes: 4,
                ..TerminalLimits::default()
            },
        );
        let (first, last) = PNG.split_at(37);
        let parts = format!("\x1b]1337;FilePart={first}\x07\x1b]1337;FilePart={last}\x07");
        let start = b"\x1b]1337;MultipartFile=inline=1\x07";
        let finish = b"\x1b]1337;FileEnd\x07";

        term.process(start);
        term.process(parts.as_bytes());
        term.process(b"\x1b]1337;FilePart= \x07");
        term.process(finish);
        assert!(visible_images(&term).is_empty());

        term.process(format!("\x1b]1337;File=inline=1;height=50000px:{PNG}\x07").as_bytes());
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.active.cursor.row, 0);

        term.process(start);
        term.process(parts.as_bytes());
        term.process(finish);
        assert_eq!(visible_images(&term).len(), 1);
    }

    #[test]
    fn kitty_named_physical_placement_replaces_only_its_previous_copy() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=42,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=8,C=1,q=2\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=p,i=42,p=9,c=2,r=2,C=1,q=2\x1b\\");
        term.process(b"\x1b[4;3H\x1b_Ga=p,i=42,p=9,c=2,r=2,C=1,q=2\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=9,c=4294967295,r=2\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=42,p=9;EINVAL\x1b\\");
        assert_eq!(term.active.cursor.row, 3);

        let images = visible_images(&term);
        assert_eq!(images.len(), 2);
        assert_eq!((images[0].screen_row, images[0].screen_col), (0, 0));
        assert_eq!((images[1].screen_row, images[1].screen_col), (3, 2));
        assert_eq!(
            (images[1].display_width, images[1].display_height),
            (16, 16)
        );
        assert_eq!(images[1].cell_y_offset, 8);
    }

    #[test]
    fn kitty_letterboxed_image_stays_visible_when_its_anchor_scrolls_above_the_view() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,c=2,r=2,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b[24;1H\n");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].screen_row, -1);
        assert_eq!(images[0].cell_y_offset, 8);
    }

    #[test]
    fn kitty_cursor_advance_moves_the_view_then_scrolls_at_the_end_of_a_dec_page() {
        let with_page = || {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            term.process(b"\x1b[72tAAA");
            term.process("\x1bE".repeat(66).as_bytes());
            term.process(b"BBB\r\nCCC\r\nDDD\r\nEEE\r\nFFF\x1b[3;1H");
            assert_eq!(term.active.page_memory.as_ref().unwrap().display_top, 68);
            term
        };
        let mut kitty = with_page();
        kitty.process(b"\x1b_Ga=T,f=32,s=1,v=1,c=1,r=4,q=2;/wAA/w==\x1b\\");
        let mut rows = with_page();
        rows.process(b"\x1bE\x1bE\x1bE\x1bE");

        assert_eq!(kitty.active.cursor.row, 2);
        assert_eq!(kitty.active.cursor.col, 0);
        assert_eq!(kitty.active.page_memory.as_ref().unwrap().display_top, 69);
        assert!(kitty.active.grid.rows.iter().any(|row| row.cells[0] == "A"));
        let cell_rows = |term: &TestTerm| {
            term.active
                .grid
                .rows
                .iter()
                .map(|row| row.cells.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(cell_rows(&kitty), cell_rows(&rows));
    }

    #[test]
    fn kitty_named_placement_keeps_one_copy_when_changing_between_physical_and_virtual() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=9,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b_Ga=p,i=42,p=9,U=1,c=1,r=1,q=2\x1b\\");
        assert!(visible_images(&term).is_empty());
        term.process(kitty_placeholder(42).as_bytes());
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].clip_cell, Some((0, 0)));
        term.process(b"\x1b[3;3H\x1b_Ga=p,i=42,p=9,C=1,q=2\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].clip_cell, None);
        assert_eq!((images[0].screen_row, images[0].screen_col), (2, 2));
    }

    #[test]
    fn kitty_unicode_placeholder_renders_virtual_placement_from_text() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=2,r=2;/wAA/w==\x1b\\");
        term.process(
            concat!(
                "\x1b[38;5;42m",
                "\u{10EEEE}\u{0305}\u{0305}",
                "\u{10EEEE}\u{0305}\u{030D}",
                "\r\n",
                "\u{10EEEE}\u{030D}\u{0305}",
                "\u{10EEEE}\u{030D}\u{030D}",
                "\x1b[39m",
            )
            .as_bytes(),
        );

        assert_eq!(term.take_pending_output(), b"\x1b_Gi=42;OK\x1b\\");
        let images = visible_images(&term);
        assert_eq!(
            images
                .iter()
                .map(|image| image.clip_cell.unwrap())
                .collect::<Vec<_>>(),
            [(0, 0), (0, 1), (1, 0), (1, 1)],
        );
        for image in images {
            assert_eq!(image.kitty_image_id, Some(42));
            assert_eq!((image.screen_row, image.screen_col), (0, 0));
            assert_eq!((image.display_width, image.display_height), (16, 16));
            assert_eq!(image.cell_y_offset, 8);
        }
    }

    #[test]
    fn kitty_unicode_placeholder_inherits_columns_left_to_right() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=3,r=2;/wAA/w==\x1b\\");
        term.process(
            concat!(
                "\x1b[38;5;42m",
                "\u{10EEEE}\u{0305}",
                "\u{10EEEE}",
                "\u{10EEEE}",
                "\r\n",
                "\u{10EEEE}\u{030D}",
                "\u{10EEEE}",
                "\u{10EEEE}",
                "\x1b[39m",
            )
            .as_bytes(),
        );

        let images = visible_images(&term);
        assert_eq!(
            images
                .iter()
                .map(|image| image.clip_cell.unwrap())
                .collect::<Vec<_>>(),
            [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2)],
        );
        for image in images {
            assert_eq!((image.screen_row, image.screen_col), (0, 0));
            assert_eq!((image.display_width, image.display_height), (24, 24));
        }
    }

    #[test]
    fn kitty_storage_prunes_unreferenced_placeholder_images_before_rejecting_new_image() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                kitty_graphics_storage_bytes: 8,
                ..TerminalLimits::default()
            },
        );

        term.process(&kitty_virtual_rgba(1, &[255, 0, 0, 255, 0, 0, 255, 255]));
        term.process(kitty_placeholder(1).as_bytes());
        assert_eq!(visible_images(&term).len(), 1);

        term.process(b"\r \r");
        term.process(&kitty_virtual_rgba(2, &[0, 255, 0, 255, 0, 255, 0, 255]));
        term.process(kitty_placeholder(2).as_bytes());

        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=1;OK\x1b\\\x1b_Gi=2;OK\x1b\\"
        );
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(2));
    }

    #[test]
    fn kitty_storage_evicts_old_placeholder_images_when_repaint_transmits_before_clearing() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                kitty_graphics_storage_bytes: 8,
                ..TerminalLimits::default()
            },
        );

        term.process(&kitty_virtual_rgba(1, &[255, 0, 0, 255, 0, 0, 255, 255]));
        term.process(kitty_placeholder(1).as_bytes());

        term.process(&kitty_virtual_rgba(2, &[0, 255, 0, 255, 0, 255, 0, 255]));
        term.process(format!("\r{}", kitty_placeholder(2)).as_bytes());

        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=1;OK\x1b\\\x1b_Gi=2;OK\x1b\\"
        );
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(2));
    }

    #[test]
    fn kitty_file_payload_default_asks_for_permission() {
        let path = write_temp_payload("ask.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();

        term.process(&kitty_file_query(&path));

        assert!(term.take_pending_output().is_empty());
        assert_eq!(term.effects.kitty_file_requests.len(), 1);
        assert!(
            term.effects.kitty_file_requests[0]
                .permission_feature()
                .contains("ask.rgba")
        );

        let request = term.effects.kitty_file_requests.pop().expect("request");
        let effects = term.inner.apply_kitty_file_request(request);
        term.effects.extend(effects);
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;OK\x1b\\");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn kitty_file_payload_allow_reads_without_prompt() {
        let path = write_temp_payload("allow.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();
        let mut permissions = term.inner.protocol.feature_permissions.clone();
        permissions.kitty_graphics_files = PermissionPolicy::Allow;
        settings::set_feature_permissions(&mut term.inner.protocol, permissions);

        term.process(&kitty_file_query(&path));

        assert!(term.effects.kitty_file_requests.is_empty());
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;OK\x1b\\");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn kitty_file_payload_deny_replies_permission_error() {
        let path = write_temp_payload("deny.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();
        let mut permissions = term.inner.protocol.feature_permissions.clone();
        permissions.kitty_graphics_files = PermissionPolicy::Deny;
        settings::set_feature_permissions(&mut term.inner.protocol, permissions);

        term.process(&kitty_file_query(&path));

        assert!(term.effects.kitty_file_requests.is_empty());
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;EPERM\x1b\\");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn kitty_file_payload_prompt_denial_replies_permission_error() {
        let path = write_temp_payload("modal-deny.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();

        term.process(&kitty_file_query(&path));
        let request = term.effects.kitty_file_requests.pop().expect("request");
        let effects = term.inner.deny_kitty_file_request(request);
        term.effects.extend(effects);

        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;EPERM\x1b\\");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn kitty_file_payload_obeys_payload_byte_limit_after_approval() {
        let path = write_temp_payload("limit.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                kitty_graphics_storage_bytes: 3,
                ..TerminalLimits::default()
            },
        );

        term.process(&kitty_file_query(&path));
        let request = term.effects.kitty_file_requests.pop().expect("request");
        let effects = term.inner.apply_kitty_file_request(request);
        term.effects.extend(effects);

        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;EINVAL\x1b\\");

        let _ = std::fs::remove_file(path);
    }
}
