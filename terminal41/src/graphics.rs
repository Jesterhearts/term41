#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::time::Instant;

use config41::PermissionPolicy;
use vte_mode41::C1Mode;

use crate::PlacedImage;
use crate::Screen;
use crate::TerminalLimits;
use crate::Viewport;
use crate::conformance;
use crate::image::PlacementAnchor;
use crate::image::PlacementParent;
use crate::image::RelativePlacement;
use crate::image::VirtualAnchors;
use crate::image::kitty_placement_is_current;
use crate::image::positioned_anchor;
use crate::image::resolve_placement_anchor;
use crate::lifecycle_ops;
use crate::screen;

mod animation;

pub(crate) fn handle_kitty_graphics(
    data: &[u8],
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut crate::TerminalEffects,
) {
    if data.first() != Some(&b'G') {
        return;
    }

    let parsed = image41::kitty::parse_command(&data[1..]);
    let terminal = access.terminal();
    let limits = terminal.protocol.limits;
    let chunked = &mut terminal.images.kitty_chunked;
    let c1_mode = terminal.modes.c1_mode;
    let pending_output = &mut effects.host_bytes;
    if parsed.action == b'q'
        && let Some(action) = parsed.feature_query
    {
        send_kitty_feature_reply(&parsed, action, c1_mode, pending_output);
        return;
    }
    chunked.discard_interrupted_transmission(&parsed);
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

    if command_has_conflicting_ids(&cmd)
        || (matches!(cmd.action, b'q' | b't' | b'T' | b'f') && !matches!(cmd.compression, 0 | b'z'))
    {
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

    let decoded = if cmd.transmission == b'd'
        && match cmd.action {
            b'q' | b't' => true,
            b'T' => placement_anchor(
                &cmd,
                &terminal.active,
                &terminal.viewport,
                &terminal.images.kitty_images,
            )
            .is_ok(),
            b'f' => animation::existing_image_id(&cmd, &terminal.images.kitty_images).is_ok(),
            _ => false,
        } {
        access.without_lock(|| {
            image41::kitty::decode_payload_with_limits(
                &cmd,
                &cmd.payload,
                limits.kitty_graphics_payload_bytes,
                kitty_decode_limit(&cmd, limits),
            )
        })
    } else {
        None
    };
    let terminal = access.terminal();
    let screen_epoch = terminal.images.screen_epoch;
    let store = &mut terminal.images.kitty_images;
    let chunked = &mut terminal.images.kitty_chunked;
    let next_image_id = &mut terminal.images.next_image_id;
    let screen = &mut terminal.active;
    let stash = &mut terminal.stash;
    let viewport = &terminal.viewport;
    let reading_position = screen::reading_position(screen, viewport);
    let (cell_width, cell_height) = (terminal.cell_width, terminal.cell_height);
    let limits = terminal.protocol.limits;
    let file_permission = terminal.protocol.feature_permissions.kitty_graphics_files;
    let mut auto_approved = Vec::new();
    let file_requests = if file_permission == PermissionPolicy::Allow {
        &mut auto_approved
    } else {
        &mut effects.kitty_file_requests
    };
    let request_start = file_requests.len();
    let root = replacement_id(&cmd);
    let previous_identity = root.and_then(|_| root_identity(store, &cmd));
    let replaced_virtual = (cmd.action == b'p' && !cmd.virtual_placement && cmd.placement_id != 0)
        .then(|| store.resolve_existing_id(&cmd))
        .flatten()
        .filter(|&id| store.virtual_placement(id, cmd.placement_id).is_some());
    if cmd.action == b'd' {
        let pending = &mut terminal.images.pending_kitty_roots;
        match cmd.delete.to_ascii_lowercase() {
            b'i' if cmd.placement_id == 0 && cmd.image_id != 0 => {
                pending.remove(&cmd.image_id);
            }
            b'n' if cmd.placement_id == 0 && cmd.image_number != 0 => {
                if let Some(id) = store.resolve_existing_id(&cmd) {
                    pending.remove(&id);
                }
            }
            b'r' if cmd.delete == b'R' => {
                pending.retain(|id, _| !(cmd.src_x..=cmd.src_y).contains(id));
            }
            _ => {}
        }
    }
    match cmd.action {
        b'q' => handle_kitty_query(
            &cmd,
            decoded,
            c1_mode,
            pending_output,
            limits,
            file_requests,
            file_permission,
        ),
        b't' | b'T' => handle_kitty_transmit(
            &cmd,
            decoded,
            store,
            screen,
            stash,
            viewport,
            next_image_id,
            (cell_width, cell_height),
            c1_mode,
            pending_output,
            limits,
            file_requests,
            file_permission,
            screen_epoch,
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
            limits.inline_graphics_decoded_bytes,
        ),
        b'd' => handle_kitty_delete(
            &cmd,
            screen,
            stash,
            viewport,
            store,
            chunked,
            cell_height,
            cell_width,
        ),
        b'f' => animation::handle_frame(
            &cmd,
            decoded,
            store,
            c1_mode,
            pending_output,
            limits,
            file_requests,
            file_permission,
        ),
        b'a' | b'c' => animation::handle_control(&cmd, store, c1_mode, pending_output),
        _ => {}
    }
    for request in &mut file_requests[request_start..] {
        request.policy_generation = terminal.protocol.kitty_file_policy_generation;
        if let Some(key) = root {
            let pending = &mut terminal.images.pending_kitty_roots;
            pending.retain(|_, ticket| ticket.strong_count() > 0);
            let ticket = std::sync::Arc::new(());
            pending.insert(key, std::sync::Arc::downgrade(&ticket));
            request.root = Some(KittyRootRevision {
                ticket,
                image: previous_identity,
            });
        }
    }
    if let Some(key) = root
        && root_identity(store, &cmd) != previous_identity
    {
        terminal.images.pending_kitty_roots.remove(&key);
    }
    if replaced_virtual.is_some_and(|id| store.virtual_placement(id, cmd.placement_id).is_none()) {
        remove_detached_screen_placements(stash, store);
    }
    screen::restore_reading_position(screen, viewport, reading_position);
    for request in auto_approved {
        let decoded = access.without_lock(|| decode_kitty_file_request(&request));
        let terminal = access.terminal();
        apply_decoded_kitty_file_request(terminal, request, decoded, pending_output);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyFileRequest {
    cmd: image41::kitty::KittyCommand,
    path: std::path::PathBuf,
    action: KittyFileAction,
    c1_mode: C1Mode,
    limits: TerminalLimits,
    policy_generation: u64,
    root: Option<KittyRootRevision>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KittyRootRevision {
    ticket: std::sync::Arc<()>,
    image: Option<(u32, u64)>,
}

impl KittyFileRequest {
    /// Whether the policy that admitted this request is still current.
    pub fn allowed_by(
        &self,
        terminal: &crate::Terminal,
    ) -> bool {
        self.policy_generation == terminal.protocol.kitty_file_policy_generation
            && terminal.protocol.feature_permissions.kitty_graphics_files != PermissionPolicy::Deny
    }

    /// Load the approved file without borrowing the terminal.
    pub fn prepare(self) -> PreparedKittyFile {
        let image = decode_kitty_file_request(&self);
        PreparedKittyFile {
            request: self,
            image,
            denied: false,
        }
    }

    /// Read using the current budget, obtained just before the worker runs.
    pub fn prepare_with_limits(
        mut self,
        limits: TerminalLimits,
    ) -> PreparedKittyFile {
        self.limits = limits;
        self.prepare()
    }

    /// Complete the request with a permission error without opening the file.
    pub fn reject(self) -> PreparedKittyFile {
        PreparedKittyFile {
            request: self,
            image: None,
            denied: true,
        }
    }

    pub fn coalesces_with(
        &self,
        other: &Self,
    ) -> bool {
        matches!(self.action, KittyFileAction::Query) && self == other
    }

    pub fn permission_feature(&self) -> String {
        let mut path = String::new();
        for chunk in self.path.as_os_str().as_encoded_bytes().utf8_chunks() {
            path.extend(chunk.valid().chars().flat_map(char::escape_debug));
            path.extend(
                chunk
                    .invalid()
                    .iter()
                    .flat_map(|&byte| std::ascii::escape_default(byte))
                    .map(char::from),
            );
        }
        format!("Read image file\n{path}")
    }
}

fn replacement_id(cmd: &image41::kitty::KittyCommand) -> Option<u32> {
    // A number labels a new image. Only explicit IDs can replace an image.
    (matches!(cmd.action, b't' | b'T') && cmd.image_id != 0).then_some(cmd.image_id)
}

fn root_identity(
    store: &image41::kitty::KittyImageStore,
    cmd: &image41::kitty::KittyCommand,
) -> Option<(u32, u64)> {
    let id = store.resolve_existing_id(cmd)?;
    Some((id, store.image_update_generation(id)))
}

/// The result of reading an approved file, ready to apply to the terminal.
pub struct PreparedKittyFile {
    pub(crate) request: KittyFileRequest,
    pub(crate) image: Option<image41::DecodedImage>,
    pub(crate) denied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KittyFileAction {
    Query,
    Transmit {
        target: Option<KittyDisplayTarget>,
    },
    Frame {
        image_id: u32,
        generation: u64,
        target: Option<image41::kitty::KittyFrameIdentity>,
        base: Option<image41::kitty::KittyFrameIdentity>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KittyDisplayTarget {
    screen_epoch: u64,
    document_base: u64,
    grid_size: (u32, u32),
    anchor: (usize, u32, bool),
    parent: Option<PlacementParent>,
}

fn display_target(
    screen_epoch: u64,
    cmd: &image41::kitty::KittyCommand,
    screen: &Screen,
    viewport: &Viewport,
    store: &image41::kitty::KittyImageStore,
) -> Result<KittyDisplayTarget, &'static str> {
    Ok(KittyDisplayTarget {
        screen_epoch,
        document_base: screen::active_block_document_base(screen),
        grid_size: (viewport.cols, viewport.rows),
        anchor: placement_anchor(cmd, screen, viewport, store)?,
        parent: relative_placement(cmd, screen, store)?.map(|placement| placement.parent),
    })
}

fn make_file_request(
    cmd: &image41::kitty::KittyCommand,
    action: KittyFileAction,
    c1_mode: C1Mode,
    limits: TerminalLimits,
) -> Result<Option<KittyFileRequest>, &'static str> {
    if cmd.transmission != b'f' {
        return Ok(None);
    }
    let Some(path) = image41::kitty::file_payload_path(&cmd.payload) else {
        return Err("EINVAL");
    };
    let path = image41::kitty::resolve_file_payload_path(&path, false).ok_or("EINVAL")?;
    Ok(Some(KittyFileRequest {
        cmd: cmd.clone(),
        path,
        action,
        c1_mode,
        limits,
        policy_generation: 0,
        root: None,
    }))
}

fn handle_file_request(
    request: KittyFileRequest,
    permission: PermissionPolicy,
    pending_output: &mut Vec<u8>,
    file_requests: &mut Vec<KittyFileRequest>,
) {
    match permission {
        PermissionPolicy::Allow => file_requests.push(request),
        PermissionPolicy::Ask
            if file_requests
                .iter()
                .any(|pending| pending.coalesces_with(&request)) => {}
        PermissionPolicy::Ask if file_requests.len() < crate::effects::MAX_PERMISSION_REQUESTS => {
            file_requests.push(request);
        }
        PermissionPolicy::Ask | PermissionPolicy::Deny => send_kitty_response(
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
    if cmd.transmission == b's'
        || cmd.transmission == b't' && !image41::kitty::TEMPORARY_FILE_TRANSMISSION_SUPPORTED
    {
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
    cmd: &image41::kitty::KittyCommand,
    id: u32,
    image: image41::DecodedImage,
    limits: TerminalLimits,
    screen: &mut Screen,
    stash: &mut Screen,
    mut protected: HashSet<u32>,
) -> Result<(), &'static str> {
    if id == 0 {
        return Ok(());
    }
    let replaces_image = store.image_generation(id) != 0;
    let needs_space = !store.can_store(id, &image, limits.kitty_graphics_storage_bytes);
    let result = if needs_space {
        let mut referenced = lifecycle_ops::referenced_kitty_image_ids(screen, store);
        referenced.extend(lifecycle_ops::referenced_kitty_image_ids(stash, store));
        protected.extend(store.resolve_existing_id(cmd));
        store.store_with_eviction(
            id,
            image,
            limits.kitty_graphics_storage_bytes,
            &referenced,
            &protected,
        )
    } else {
        store.store(id, image, limits.kitty_graphics_storage_bytes)
    };
    let result = result.map_err(|error| match error {
        image41::kitty::KittyStoreError::StorageLimitExceeded => "ENOSPC",
        image41::kitty::KittyStoreError::InvalidImage => "EINVAL",
    });
    if result.is_ok() && (needs_space || replaces_image) {
        let affected = remove_detached_screen_placements(screen, store)
            .into_iter()
            .chain(remove_detached_screen_placements(stash, store))
            .collect();
        reclaim_kitty_images(affected, [screen, stash], store);
    }
    if result.is_ok() {
        store.publish_transmission_number(cmd, id);
    }
    result
}

fn decode_kitty_file_request(request: &KittyFileRequest) -> Option<image41::DecodedImage> {
    image41::kitty::decode_file_payload_with_limits(
        &request.cmd,
        &request.path,
        false,
        request.limits.kitty_graphics_payload_bytes,
        kitty_decode_limit(&request.cmd, request.limits),
    )
}

fn kitty_decode_limit(
    cmd: &image41::kitty::KittyCommand,
    limits: TerminalLimits,
) -> usize {
    if cmd.action == b'T' && cmd.image_id == 0 && cmd.image_number == 0 && !cmd.virtual_placement {
        limits.inline_graphics_decoded_bytes
    } else {
        limits.kitty_graphics_storage_bytes
    }
}

pub(crate) fn apply_decoded_kitty_file_request(
    terminal: &mut crate::Terminal,
    request: KittyFileRequest,
    decoded: Option<image41::DecodedImage>,
    pending_output: &mut Vec<u8>,
) {
    if !request.allowed_by(terminal) {
        deny_kitty_file_request(request, pending_output);
        return;
    }
    if let Some(revision) = &request.root {
        let cmd = &request.cmd;
        let key = replacement_id(cmd).expect("root transmission has an explicit ID");
        let current = terminal.images.pending_kitty_roots.get(&key);
        if current.is_none_or(|current| {
            !std::sync::Weak::ptr_eq(current, &std::sync::Arc::downgrade(&revision.ticket))
        }) || root_identity(&terminal.images.kitty_images, cmd) != revision.image
        {
            send_kitty_response(
                cmd,
                response_image_id(cmd),
                false,
                "ENOENT",
                request.c1_mode,
                pending_output,
            );
            return;
        }
        terminal.images.pending_kitty_roots.remove(&key);
    }
    let limits = terminal.protocol.limits;
    if decoded.as_ref().is_some_and(|image| {
        crate::image::decoded_bytes(image)
            .is_none_or(|bytes| bytes > kitty_decode_limit(&request.cmd, limits))
    }) {
        send_kitty_response(
            &request.cmd,
            response_image_id(&request.cmd),
            false,
            "ENOSPC",
            request.c1_mode,
            pending_output,
        );
        return;
    }
    let screen = &mut terminal.active;
    let stash = &mut terminal.stash;
    let viewport = &terminal.viewport;
    let reading_position = screen::reading_position(screen, viewport);
    let store = &mut terminal.images.kitty_images;
    let next_image_id = &mut terminal.images.next_image_id;
    let (cell_width, cell_height) = (terminal.cell_width, terminal.cell_height);
    let cmd = request.cmd;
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
                    limits,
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
        (KittyFileAction::Transmit { target }, decoded) => {
            if decoded.is_some()
                && let Some(target) = &target
                && display_target(terminal.images.screen_epoch, &cmd, screen, viewport, store)
                    .as_ref()
                    != Ok(target)
            {
                send_kitty_response(
                    &cmd,
                    response_image_id(&cmd),
                    false,
                    "ENOENT",
                    request.c1_mode,
                    pending_output,
                );
                return;
            }
            finish_kitty_transmission(
                &cmd,
                decoded,
                target.map(|target| target.anchor),
                store,
                screen,
                stash,
                viewport,
                next_image_id,
                (cell_width, cell_height),
                limits,
                request.c1_mode,
                pending_output,
            );
        }
    }
    screen::restore_reading_position(screen, viewport, reading_position);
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
    inline_limit: usize,
) -> Result<(), &'static str> {
    let (row, col, move_cursor) = placement_anchor(cmd, screen, viewport, store)?;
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
        inline_limit,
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
    inline_limit: usize,
) -> Result<(), &'static str> {
    let prepared = prepare_kitty_placement(
        image,
        cmd,
        kitty_image_id,
        store,
        screen,
        (cell_width, cell_height),
        row,
        col,
        inline_limit,
        None,
    )?;
    commit_kitty_placement(
        prepared,
        store,
        screen,
        viewport,
        next_image_id,
        move_cursor,
    );
    Ok(())
}

struct PreparedKittyPlacement {
    placement: PlacedImage,
    existing: Option<u64>,
    rows: u32,
    cols: u32,
}

fn prepare_kitty_placement(
    image: image41::DecodedImage,
    cmd: &image41::kitty::KittyCommand,
    kitty_image_id: u32,
    store: &image41::kitty::KittyImageStore,
    screen: &mut Screen,
    cell_size: (u32, u32),
    row: usize,
    col: u32,
    inline_limit: usize,
    replacement_stash: Option<&Screen>,
) -> Result<PreparedKittyPlacement, &'static str> {
    if cmd.virtual_placement {
        return Err("EINVAL");
    }

    // A second placement command for the same image generation moves the
    // placement. A new transmission with the same image ID has a new identity.
    let previous_slot = if kitty_image_id != 0 && cmd.placement_id != 0 {
        find_physical_placement(&screen.images, store, kitty_image_id, cmd.placement_id).or_else(
            || {
                screen.scrollback_blocks.iter().rev().find_map(|block| {
                    find_physical_placement(&block.images, store, kitty_image_id, cmd.placement_id)
                })
            },
        )
    } else {
        None
    };
    let replace_root = replacement_stash.is_some();
    let existing = previous_slot
        .filter(|_| !replace_root)
        .map(|image| image.id);
    let relative_to = relative_placement(cmd, screen, store)?;
    if relative_to.is_none()
        && screen
            .images
            .values()
            .filter(|placement| {
                placement.is_kitty
                    && placement.relative_to.is_none()
                    && placement.row == row
                    && placement.col == col
                    && Some(placement.id) != existing
                    && !(replace_root && placement.kitty_image_id == Some(kitty_image_id))
            })
            .nth(15)
            .is_some()
    {
        return Err("ENOSPC");
    }
    let virtual_parent = relative_to
        .map(|relative| {
            resolve_placement_anchor(&screen.images, &store.placement_index(), relative, existing)
        })
        .transpose()?;
    if let Some(PlacementAnchor::Virtual(parent, ..)) = virtual_parent {
        if parent.image_id == kitty_image_id
            && parent.placement_id == cmd.placement_id
            && cmd.placement_id != 0
        {
            return Err("ECYCLE");
        }
        if virtual_descendants_after_placement(screen, store, existing)
            >= crate::image::MAX_VIRTUAL_DESCENDANTS_PER_SCREEN
        {
            return Err("ENOSPC");
        }
    }

    let source_rect = [cmd.src_x, cmd.src_y, cmd.src_w, cmd.src_h];
    let [_, _, width, height] = image41::kitty::source_rect(&image, source_rect);
    let geometry = crate::image::KittyPlacementGeometry {
        source_size: (width, height),
        cell_span: (cmd.columns, cmd.rows),
        offsets: (cmd.cell_x_offset, cmd.cell_y_offset),
        cell_size,
        clipped_rows: 0,
        clipped_pixels: 0,
        crop: 0.0,
    };
    let layout = geometry.layout(cell_size).ok_or("EINVAL")?;

    let (image, placement_charge) = if kitty_image_id == 0 {
        crate::image::retain_inline_kitty(
            screen,
            image41::kitty::crop_source_rect(image, cmd),
            inline_limit,
        )
        .ok_or("ENOSPC")?
    } else {
        let placement_charge = previous_slot
            .and_then(|placement| placement.placement_charge.clone())
            .or_else(|| {
                let stash = replacement_stash?;
                // Both screens share this budget, and replacing a root
                // removes all its old placements from either screen.
                [&*screen, stash]
                    .into_iter()
                    .flat_map(|screen| {
                        let archived = screen
                            .scrollback_blocks
                            .iter()
                            .flat_map(|block| block.images.values());
                        screen.images.values().chain(archived)
                    })
                    .filter(|placement| placement.kitty_image_id == Some(kitty_image_id))
                    .find_map(|placement| placement.placement_charge.clone())
            })
            .or_else(|| {
                screen
                    .inline_image_budget
                    .reserve_kitty_placement(inline_limit)
            })
            .ok_or("ENOSPC")?;
        let image = crate::image::PlacedImageData::Kitty {
            generation: store.image_generation(kitty_image_id),
            source_rect,
        };
        (image, placement_charge)
    };

    Ok(PreparedKittyPlacement {
        existing,
        rows: layout.rows,
        cols: layout.cols,
        placement: PlacedImage {
            image,
            placement_charge: Some(placement_charge),
            kitty_geometry: Some(geometry),
            sixel_geometry: None,
            iterm_geometry: None,
            name: None,
            id: 0,
            kitty_image_id: (kitty_image_id != 0).then_some(kitty_image_id),
            is_kitty: true,
            kitty_placement_id: (kitty_image_id != 0 && cmd.placement_id != 0)
                .then_some(cmd.placement_id),
            relative_to,
            row,
            col,
            display_width: layout.width,
            display_height: layout.height,
            cell_x_offset: layout.x,
            cell_y_offset: layout.y,
            z_index: cmd.z_index,
            placed_at: Instant::now(),
        },
    })
}

fn commit_kitty_placement(
    prepared: PreparedKittyPlacement,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    move_cursor: bool,
) {
    let PreparedKittyPlacement {
        mut placement,
        existing,
        rows,
        cols,
    } = prepared;
    if let Some(kitty_image_id) = placement.kitty_image_id
        && let Some(placement_id) = placement.kitty_placement_id
    {
        if let Some(parent) = existing
            && let Some(block) = screen
                .scrollback_blocks
                .iter_mut()
                .rev()
                .find(|block| block.images.contains_key(&parent))
        {
            crate::image::move_relative_descendants(&mut block.images, &mut screen.images, parent);
        }
        remove_kitty_physical_placement(screen, kitty_image_id, placement_id);
        if store
            .virtual_placement(kitty_image_id, placement_id)
            .is_some()
        {
            store.remove_virtual_placements(kitty_image_id, Some(placement_id));
            remove_detached_screen_placements(screen, store);
        }
    }

    placement.id = existing.unwrap_or_else(|| {
        let id = *next_image_id;
        *next_image_id += 1;
        id
    });
    if let Some(kitty_image_id) = placement.kitty_image_id {
        if let crate::image::PlacedImageData::Kitty { generation, .. } = &mut placement.image {
            *generation = store.image_generation(kitty_image_id);
        }
        store.mark_image_updated(kitty_image_id);
    }
    let (row, col) = (placement.row, placement.col);
    screen.images.insert(placement.id, placement);

    if move_cursor
        && screen::active_row_index(screen, viewport) == row
        && crate::parser::visible_cursor_column(screen, viewport) == col
    {
        crate::image::advance_cursor_after_inline_image(screen, viewport, rows);
        let right = crate::parser::current_row_display_cols(screen, viewport) - 1;
        screen.cursor.col = col.saturating_add(cols).min(right);
    }
}

fn virtual_descendants_after_placement(
    screen: &Screen,
    store: &image41::kitty::KittyImageStore,
    replaced: Option<u64>,
) -> usize {
    let index = store.placement_index();
    let from_block = replaced.and_then(|id| {
        screen
            .scrollback_blocks
            .iter()
            .rev()
            .find(|block| block.images.contains_key(&id))
            .map(|block| &block.images)
    });
    std::iter::once(&screen.images)
        .chain(from_block)
        .flat_map(|images| {
            images.values().filter(|image| {
                Some(image.id) != replaced
                    && image.relative_to.is_some_and(|relative| {
                        // In another placement's parent chain, reaching the
                        // replaced placement means it will inherit the
                        // replacement's anchor.
                        matches!(
                            resolve_placement_anchor(images, &index, relative, replaced),
                            Ok(PlacementAnchor::Virtual(..)) | Err("ECYCLE")
                        )
                    })
            })
        })
        .count()
}

fn store_kitty_virtual_placement(
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    cmd: &image41::kitty::KittyCommand,
    kitty_image_id: u32,
    cell_size: (u32, u32),
) -> Result<(), &'static str> {
    let image = store.get(kitty_image_id).ok_or("ENOENT")?;
    validate_virtual_placement(image, cmd, kitty_image_id, cell_size)?;
    store
        .store_virtual_placement(kitty_image_id, cmd)
        .map_err(|_| "ENOSPC")?;
    if cmd.placement_id != 0 {
        remove_kitty_physical_placement(screen, kitty_image_id, cmd.placement_id);
        remove_detached_screen_placements(screen, store);
    }
    Ok(())
}

fn validate_virtual_placement(
    image: &image41::DecodedImage,
    cmd: &image41::kitty::KittyCommand,
    image_id: u32,
    cell_size: (u32, u32),
) -> Result<(), &'static str> {
    if image_id == 0 || cmd.parent_image_id != 0 || cmd.parent_placement_id != 0 {
        return Err("EINVAL");
    }
    let [_, _, width, height] =
        image41::kitty::source_rect(image, [cmd.src_x, cmd.src_y, cmd.src_w, cmd.src_h]);
    crate::image::kitty_image_layout(
        (width, height),
        (cmd.columns, cmd.rows),
        cell_size,
        (cmd.cell_x_offset, cmd.cell_y_offset),
    )
    .ok_or("EINVAL")?;
    Ok(())
}

fn transmit_kitty_placement(
    image: image41::DecodedImage,
    cmd: &image41::kitty::KittyCommand,
    id: u32,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_size: (u32, u32),
    row: usize,
    col: u32,
    move_cursor: bool,
    limits: TerminalLimits,
) -> Result<(), &'static str> {
    if cmd.virtual_placement {
        validate_virtual_placement(&image, cmd, id, cell_size)?;
        if !store.can_add_virtual_after_transmit(id) {
            return Err("ENOSPC");
        }
        store_kitty_image(store, cmd, id, image, limits, screen, stash, HashSet::new())?;
        // The store holds fewer placements after replacing the old root.
        return store.store_virtual_placement(id, cmd).map_err(|_| "ENOSPC");
    }

    let prepared = prepare_kitty_placement(
        image.clone(),
        cmd,
        id,
        store,
        screen,
        cell_size,
        row,
        col,
        limits.inline_graphics_decoded_bytes,
        (id != 0).then_some(&*stash),
    )?;
    let protected = placement_parent_images(screen, prepared.placement.relative_to)?;
    if id != 0 && protected.contains(&id) {
        return Err("ENOPARENT");
    }
    store_kitty_image(store, cmd, id, image, limits, screen, stash, protected)?;
    commit_kitty_placement(
        prepared,
        store,
        screen,
        viewport,
        next_image_id,
        move_cursor,
    );
    Ok(())
}

fn placement_parent_images(
    screen: &Screen,
    mut relative: Option<RelativePlacement>,
) -> Result<HashSet<u32>, &'static str> {
    let mut images = HashSet::new();
    // The placement was already checked for cycles and depth.
    while let Some(anchor) = relative {
        match anchor.parent {
            PlacementParent::Physical(id) => {
                let parent = screen.images.get(&id).ok_or("ENOPARENT")?;
                images.extend(parent.kitty_image_id);
                relative = parent.relative_to;
            }
            PlacementParent::Virtual(parent) => {
                images.insert(parent.image_id);
                break;
            }
        }
    }
    Ok(images)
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
    store: &image41::kitty::KittyImageStore,
) -> Result<(usize, u32, bool), &'static str> {
    let Some(relative) = relative_placement(cmd, screen, store)? else {
        return Ok((
            screen::active_row_index(screen, viewport),
            crate::parser::visible_cursor_column(screen, viewport),
            true,
        ));
    };
    let PlacementAnchor::Grid(row, col) =
        resolve_placement_anchor(&screen.images, &store.placement_index(), relative, None)?
    else {
        // A virtual parent can exist without any placeholder cells yet.
        return Ok((0, 0, false));
    };
    let row = usize::try_from(row).map_err(|_| "EINVAL")?;
    let col = u32::try_from(col).map_err(|_| "EINVAL")?;
    if row >= screen.grid.rows.len() || col >= viewport.cols {
        return Err("EINVAL");
    }
    Ok((row, col, false))
}

fn relative_placement(
    cmd: &image41::kitty::KittyCommand,
    screen: &Screen,
    store: &image41::kitty::KittyImageStore,
) -> Result<Option<RelativePlacement>, &'static str> {
    if cmd.parent_image_id == 0 && cmd.parent_placement_id == 0 {
        return Ok(None);
    }
    if cmd.virtual_placement {
        return Err("EINVAL");
    }
    let parent = find_physical_placement(
        &screen.images,
        store,
        cmd.parent_image_id,
        cmd.parent_placement_id,
    )
    .map(|image| PlacementParent::Physical(image.id))
    .or_else(|| {
        store
            .placement_index()
            .virtual_placement(cmd.parent_image_id, cmd.parent_placement_id)
            .map(|placement| PlacementParent::Virtual(placement.into()))
    })
    .ok_or("ENOPARENT")?;

    Ok(Some(RelativePlacement {
        parent,
        row_offset: cmd.relative_row_offset,
        col_offset: cmd.relative_col_offset,
    }))
}

fn find_physical_placement<'a>(
    images: &'a BTreeMap<u64, PlacedImage>,
    store: &image41::kitty::KittyImageStore,
    image_id: u32,
    placement_id: u32,
) -> Option<&'a PlacedImage> {
    let index = store.placement_index();
    images.values().find(|image| {
        image.kitty_image_id == Some(image_id)
            && image.kitty_placement_id.unwrap_or(0) == placement_id
            && kitty_placement_is_current(image, &index)
    })
}

fn send_kitty_response(
    cmd: &image41::kitty::KittyCommand,
    image_id: u32,
    ok: bool,
    message: &str,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    send_kitty_response_at_frame(
        cmd,
        image_id,
        ok,
        message,
        cmd.rows,
        c1_mode,
        pending_output,
    );
}

fn send_kitty_response_at_frame(
    cmd: &image41::kitty::KittyCommand,
    image_id: u32,
    ok: bool,
    message: &str,
    frame_number: u32,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    if cmd.quiet >= 2 || (cmd.image_id == 0 && cmd.image_number == 0) {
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
    let frame = if matches!(cmd.action, b'f' | b'a') && frame_number != 0 {
        format!(",r={frame_number}")
    } else {
        String::new()
    };
    conformance::write_apc(
        pending_output,
        c1_mode,
        format_args!("Gi={image_id}{image_number}{placement}{frame};{status}"),
    );
}

fn send_kitty_feature_reply(
    cmd: &image41::kitty::KittyCommand,
    action: u8,
    c1_mode: C1Mode,
    output: &mut Vec<u8>,
) {
    use std::fmt::Write as _;
    if cmd.image_id == 0 || cmd.image_number != 0 || cmd.quiet != 0 {
        return;
    }
    let mut options = format!("Gi={}", cmd.image_id);
    if matches!(action, b'T' | b't' | b'p' | b'd' | b'f' | b'a' | b'c') {
        let _ = write!(options, ",e={}", char::from(action));
        if action == b'd' && kitty_delete_selector_supported(cmd.delete) && cmd.delete != 0 {
            let _ = write!(options, ",d={}", char::from(cmd.delete));
        }
        if matches!(action, b'T' | b't' | b'f') {
            if matches!(cmd.format, 24 | 100) {
                let _ = write!(options, ",f={}", cmd.format);
            }
            if matches!(cmd.transmission, b't' | b'f') && unsupported_transmission(cmd).is_none() {
                let _ = write!(options, ",t={}", char::from(cmd.transmission));
            }
            if cmd.compression == b'z' {
                options.push_str(",o=z");
            }
        }
        if matches!(action, b'T' | b'p') {
            for (key, value) in [
                ('C', u32::from(cmd.no_move_cursor)),
                ('U', u32::from(cmd.virtual_placement)),
                ('p', cmd.placement_id),
                ('P', cmd.parent_image_id),
                ('Q', cmd.parent_placement_id),
                ('c', cmd.columns),
                ('r', cmd.rows),
                ('x', cmd.src_x),
                ('y', cmd.src_y),
                ('w', cmd.src_w),
                ('h', cmd.src_h),
                ('X', cmd.cell_x_offset),
                ('Y', cmd.cell_y_offset),
            ] {
                if value != 0 {
                    let _ = write!(options, ",{key}={value}");
                }
            }
            for (key, value) in [
                ('z', cmd.z_index),
                ('H', cmd.relative_col_offset),
                ('V', cmd.relative_row_offset),
            ] {
                if value != 0 {
                    let _ = write!(options, ",{key}={value}");
                }
            }
        }
        if action == b'f' {
            if cmd.rows != 0 {
                let _ = write!(options, ",r={}", cmd.rows);
            }
            if cmd.cell_x_offset == 1 {
                options.push_str(",X=1");
            }
        }
    }
    conformance::write_apc(output, c1_mode, format_args!("{options};OK"));
}

fn handle_kitty_query(
    cmd: &image41::kitty::KittyCommand,
    decoded: Option<image41::DecodedImage>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut Vec<KittyFileRequest>,
    file_permission: PermissionPolicy,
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
            handle_file_request(request, file_permission, pending_output, file_requests);
            return;
        }
        Ok(None) => {}
        Err(message) => {
            send_kitty_response(cmd, id, false, message, c1_mode, pending_output);
            return;
        }
    }
    match decoded {
        Some(_) => send_kitty_response(cmd, id, true, "", c1_mode, pending_output),
        None => send_kitty_response(cmd, id, false, "EINVAL", c1_mode, pending_output),
    }
}

fn handle_kitty_transmit(
    cmd: &image41::kitty::KittyCommand,
    decoded: Option<image41::DecodedImage>,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_size: (u32, u32),
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut Vec<KittyFileRequest>,
    file_permission: PermissionPolicy,
    screen_epoch: u64,
) {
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
    let target = (cmd.action == b'T')
        .then(|| display_target(screen_epoch, cmd, screen, viewport, store))
        .transpose();
    let anchor = match target.and_then(|target| {
        let anchor = target.as_ref().map(|target| target.anchor);
        let action = KittyFileAction::Transmit { target };
        Ok((make_file_request(cmd, action, c1_mode, limits)?, anchor))
    }) {
        Ok((Some(request), _)) => {
            handle_file_request(request, file_permission, pending_output, file_requests);
            return;
        }
        Ok((None, anchor)) => anchor,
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
    finish_kitty_transmission(
        cmd,
        decoded,
        anchor,
        store,
        screen,
        stash,
        viewport,
        next_image_id,
        cell_size,
        limits,
        c1_mode,
        pending_output,
    );
}

fn finish_kitty_transmission(
    cmd: &image41::kitty::KittyCommand,
    decoded: Option<image41::DecodedImage>,
    anchor: Option<(usize, u32, bool)>,
    store: &mut image41::kitty::KittyImageStore,
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_size: (u32, u32),
    limits: TerminalLimits,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let id = store.resolve_transmission_id(cmd);
    let result = match (decoded, anchor) {
        (Some(image), Some((row, col, move_cursor))) => transmit_kitty_placement(
            image,
            cmd,
            id,
            store,
            screen,
            stash,
            viewport,
            next_image_id,
            cell_size,
            row,
            col,
            move_cursor && !cmd.no_move_cursor,
            limits,
        ),
        (Some(image), None) => {
            store_kitty_image(store, cmd, id, image, limits, screen, stash, HashSet::new())
        }
        (None, _) => Err("EINVAL"),
    };
    match result {
        Ok(()) => send_kitty_response(cmd, id, true, "", c1_mode, pending_output),
        Err(message) => send_kitty_response(cmd, id, false, message, c1_mode, pending_output),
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
    inline_limit: usize,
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
                inline_limit,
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

fn kitty_delete_selector_supported(selector: u8) -> bool {
    matches!(
        selector.to_ascii_lowercase(),
        0 | b'a' | b'c' | b'f' | b'i' | b'n' | b'p' | b'q' | b'r' | b'x' | b'y' | b'z'
    )
}

fn handle_kitty_delete(
    cmd: &image41::kitty::KittyCommand,
    screen: &mut Screen,
    stash: &mut Screen,
    viewport: &Viewport,
    store: &mut image41::kitty::KittyImageStore,
    chunked: &mut image41::kitty::ChunkedTransmission,
    cell_height: u32,
    cell_width: u32,
) {
    chunked.clear();
    if !kitty_delete_selector_supported(cmd.delete) {
        return;
    }
    let uppercase = cmd.delete.is_ascii_uppercase();
    let selector = cmd.delete.to_ascii_lowercase();
    let mut affected = HashSet::new();
    if uppercase && selector != b'f' {
        for screen in [&*screen, &*stash] {
            affected.extend(lifecycle_ops::referenced_kitty_image_ids(screen, store));
        }
    }
    let virtual_anchors = if matches!(selector, 0 | b'a' | b'c' | b'p' | b'q' | b'x' | b'y') {
        lifecycle_ops::virtual_placement_anchors(screen, viewport.cols, &store.placement_index())
    } else {
        VirtualAnchors::new()
    };
    let rendered_base = lifecycle_ops::image_active_rendered_base(screen);
    match selector {
        b'f' => {
            if let Ok(id) = animation::existing_image_id(cmd, store) {
                let _ = store.delete_frame(id, cmd.rows, uppercase, Instant::now());
                if store.get(id).is_none() {
                    crate::screen::retain_images(screen, |img| img.kitty_image_id != Some(id));
                }
            }
        }
        b'a' | 0 => {
            delete_visible_kitty_placements(
                screen,
                viewport,
                store,
                cell_height,
                &virtual_anchors,
                rendered_base,
            );
        }
        b'i' | b'n' => {
            let Some(id) = store.resolve_existing_id(cmd) else {
                return;
            };
            if uppercase
                && (cmd.placement_id == 0
                    || store.virtual_placement(id, cmd.placement_id).is_some())
            {
                affected.insert(id);
            }
            if cmd.placement_id != 0 {
                crate::screen::retain_images(screen, |img| {
                    !(img.kitty_image_id == Some(id)
                        && img.kitty_placement_id == Some(cmd.placement_id))
                });
                store.remove_virtual_placements(id, Some(cmd.placement_id));
            } else {
                crate::screen::retain_images(screen, |img| img.kitty_image_id != Some(id));
                if uppercase {
                    crate::screen::retain_images(stash, |img| img.kitty_image_id != Some(id));
                }
                store.remove_virtual_placements(id, None);
            }
        }
        b'c' => {
            let cursor_row = screen::active_row_index(screen, viewport);
            let cursor_col = crate::parser::visible_cursor_column(screen, viewport);
            remove_positioned_kitty(
                &mut screen.images,
                store,
                &virtual_anchors,
                rendered_base,
                |img, (row, col)| {
                    placement_intersects_row(img, row, cursor_row, cell_height)
                        && placement_intersects_col(img, col, cursor_col, cell_width)
                },
            );
        }
        b'p' | b'q' => {
            let view = screen::screen_viewport(screen, viewport);
            let target_row =
                view.top_index(screen.grid.rows.len()) + cmd.src_y.saturating_sub(1) as usize;
            let target_col = cmd.src_x.saturating_sub(1);
            remove_positioned_kitty(
                &mut screen.images,
                store,
                &virtual_anchors,
                rendered_base,
                |img, (row, col)| {
                    (cmd.delete.eq_ignore_ascii_case(&b'p') || img.z_index == cmd.z_index)
                        && placement_intersects_row(img, row, target_row, cell_height)
                        && placement_intersects_col(img, col, target_col, cell_width)
                },
            );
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
                affected.extend(store.image_ids().filter(|id| (lo..=hi).contains(id)));
            }
        }
        b'x' => {
            let target_col = cmd.src_x.saturating_sub(1);
            remove_positioned_kitty(
                &mut screen.images,
                store,
                &virtual_anchors,
                rendered_base,
                |img, (_, col)| placement_intersects_col(img, col, target_col, cell_width),
            );
        }
        b'y' => {
            let view = screen::screen_viewport(screen, viewport);
            let target_row =
                view.top_index(screen.grid.rows.len()) + cmd.src_y.saturating_sub(1) as usize;
            remove_positioned_kitty(
                &mut screen.images,
                store,
                &virtual_anchors,
                rendered_base,
                |img, (row, _)| placement_intersects_row(img, row, target_row, cell_height),
            );
        }
        b'z' => {
            crate::screen::retain_images(screen, |img| !img.is_kitty || img.z_index != cmd.z_index);
        }
        _ => unreachable!("validated Kitty delete selector"),
    }
    affected.extend(remove_detached_screen_placements(screen, store));
    affected.extend(remove_detached_screen_placements(stash, store));
    reclaim_kitty_images(affected, [screen, stash], store);
}

fn reclaim_kitty_images(
    mut affected: HashSet<u32>,
    screens: [&Screen; 2],
    store: &mut image41::kitty::KittyImageStore,
) {
    if affected.is_empty() {
        return;
    }
    for screen in screens {
        let referenced = lifecycle_ops::referenced_kitty_image_ids(screen, store);
        affected.retain(|id| !referenced.contains(id));
    }
    for id in affected {
        if store.virtual_placement(id, 0).is_none() {
            store.remove(id);
        }
    }
}

fn remove_detached_screen_placements(
    screen: &mut Screen,
    store: &image41::kitty::KittyImageStore,
) -> Vec<u32> {
    std::iter::once(&mut screen.images)
        .chain(
            screen
                .scrollback_blocks
                .iter_mut()
                .map(|block| &mut block.images),
        )
        .flat_map(|images| remove_detached_placements(images, store))
        .collect()
}

fn remove_detached_placements(
    images: &mut BTreeMap<u64, PlacedImage>,
    store: &image41::kitty::KittyImageStore,
) -> impl Iterator<Item = u32> {
    let index = store.placement_index();
    images.retain(|_, image| kitty_placement_is_current(image, &index));
    let removed: Vec<_> = images
        .values()
        .filter_map(|image| {
            let relative = image.relative_to?;
            resolve_placement_anchor(images, &index, relative, None)
                .is_err()
                .then_some(image.id)
        })
        .collect();
    removed
        .into_iter()
        .filter_map(|id| images.remove(&id)?.kitty_image_id)
        .collect::<Vec<_>>()
        .into_iter()
}

fn remove_positioned_kitty(
    images: &mut BTreeMap<u64, PlacedImage>,
    store: &image41::kitty::KittyImageStore,
    virtual_anchors: &VirtualAnchors,
    rendered_base: usize,
    mut matches: impl FnMut(&PlacedImage, (i64, i64)) -> bool,
) {
    let index = store.placement_index();
    let removed: Vec<_> = images
        .values()
        .filter_map(|image| {
            let anchor = positioned_anchor(
                image,
                images,
                &index,
                || Some(virtual_anchors),
                rendered_base,
            )?;
            (image.is_kitty && matches(image, anchor)).then_some(image.id)
        })
        .collect();
    for id in removed {
        images.remove(&id);
    }
}

fn delete_visible_kitty_placements(
    screen: &mut Screen,
    viewport: &Viewport,
    store: &mut image41::kitty::KittyImageStore,
    cell_height: u32,
    virtual_anchors: &VirtualAnchors,
    rendered_base: usize,
) {
    let view = screen::screen_viewport(screen, viewport);
    let top = view.top_index(screen.grid.rows.len()) as i64;
    let bottom = top + i64::from(view.rows);
    remove_positioned_kitty(
        &mut screen.images,
        store,
        virtual_anchors,
        rendered_base,
        |image, (row, _)| row < bottom && top < row + image.rows_from_anchor(cell_height) as i64,
    );
}

pub(crate) fn erase_visible_kitty_placements(terminal: &mut crate::Terminal) {
    let screen = &mut terminal.active;
    if !screen.images.values().any(|image| image.is_kitty) {
        return;
    }
    let store = &mut terminal.images.kitty_images;
    let virtual_anchors = lifecycle_ops::virtual_placement_anchors(
        screen,
        terminal.viewport.cols,
        &store.placement_index(),
    );
    let rendered_base = lifecycle_ops::image_active_rendered_base(screen);
    delete_visible_kitty_placements(
        screen,
        &terminal.viewport,
        store,
        terminal.cell_height,
        &virtual_anchors,
        rendered_base,
    );
    remove_detached_screen_placements(screen, store);
}

fn placement_intersects_row(
    img: &PlacedImage,
    anchor_row: i64,
    row: usize,
    cell_height: u32,
) -> bool {
    let top = i128::from(anchor_row) * i128::from(cell_height) + i128::from(img.cell_y_offset);
    let bottom = top + i128::from(img.display_height);
    let cell_top = row as i128 * i128::from(cell_height);
    let cell_bottom = cell_top + i128::from(cell_height);
    top < cell_bottom && bottom > cell_top
}

fn placement_intersects_col(
    img: &PlacedImage,
    anchor_col: i64,
    col: u32,
    cell_width: u32,
) -> bool {
    let left = i128::from(anchor_col) * i128::from(cell_width) + i128::from(img.cell_x_offset);
    let right = left + i128::from(img.display_width);
    let cell_left = i128::from(col) * i128::from(cell_width);
    let cell_right = cell_left + i128::from(cell_width);
    left < cell_right && right > cell_left
}

pub(crate) fn is_iterm_image_cmd(rest: &[u8]) -> bool {
    rest.starts_with(b"File=")
        || rest.starts_with(b"MultipartFile=")
        || rest.starts_with(b"FilePart=")
        || rest == b"FileEnd"
}

pub(crate) fn handle_iterm_graphics(
    rest: &[u8],
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut crate::TerminalEffects,
) {
    let terminal = access.terminal();
    let limits = terminal.protocol.limits;
    let chunked = &mut terminal.images.iterm_chunked;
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
    let Some(cmd) = cmd else {
        return;
    };
    if !cmd.inline {
        effects.offer_download(crate::ItermDownload {
            suggested_name: cmd.name,
            bytes: cmd.payload,
        });
        return;
    }
    if let Some(image) = access.without_lock(|| {
        image41::decode_image_bounded(&cmd.payload, limits.inline_graphics_decoded_bytes)
    }) {
        let terminal = access.terminal();
        let reading_position = screen::reading_position(&terminal.active, &terminal.viewport);
        place_iterm_image(
            cmd,
            image,
            &mut terminal.active,
            &terminal.viewport,
            &mut terminal.images.next_image_id,
            terminal.cell_height,
            terminal.cell_width,
            terminal.protocol.limits.inline_graphics_decoded_bytes,
        );
        screen::restore_reading_position(
            &mut terminal.active,
            &terminal.viewport,
            reading_position,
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
    inline_limit: usize,
) {
    let row = screen::active_row_index(screen, viewport);
    let col = crate::parser::visible_cursor_column(screen, viewport);
    let columns = crate::parser::current_row_display_cols(screen, viewport);
    let remaining = columns.saturating_sub(col);
    use image41::iterm::Dimension;
    let available_width = if matches!(cmd.width, Dimension::Pixels(_)) {
        Dimension::Pixels(remaining.saturating_mul(cell_width))
    } else {
        Dimension::Cells(remaining)
    };
    let geometry = crate::image::ItermPlacementGeometry {
        width: cmd.width,
        height: cmd.height,
        viewport_size: (viewport.cols, viewport.rows),
        available_width,
        preserve_aspect: cmd.preserve_aspect_ratio,
        trimmed_rows: 0,
        crop: None,
    };
    let Some(layout) = geometry.layout((image.width, image.height), (cell_width, cell_height))
    else {
        return;
    };
    let Some(image) = crate::image::retain_iterm_replacement(
        screen,
        image,
        inline_limit,
        (row, col),
        layout.rows as usize,
        cell_height,
    ) else {
        return;
    };

    let id = *next_image_id;
    *next_image_id += 1;

    screen.images.insert(
        id,
        PlacedImage {
            image,
            placement_charge: None,
            kitty_geometry: None,
            sixel_geometry: None,
            iterm_geometry: geometry.uses_cell_units().then_some(geometry),
            name: cmd
                .name
                .as_deref()
                .map(|name| crate::osc::bounded_metadata(name, 1024).into()),
            id,
            kitty_image_id: None,
            is_kitty: false,
            kitty_placement_id: None,
            relative_to: None,
            row,
            col,
            display_width: layout.width,
            display_height: layout.height,
            cell_x_offset: layout.x,
            cell_y_offset: layout.y,
            z_index: 0,
            placed_at: Instant::now(),
        },
    );

    if !cmd.do_not_move_cursor {
        crate::image::advance_cursor_after_inline_image(screen, viewport, layout.rows - 1);
        screen.last_char = None;
        screen.cursor.col =
            (col + layout.cols).min(crate::parser::current_row_display_cols(screen, viewport));
    }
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

    fn submit_kitty_transmission(
        term: &mut TestTerm,
        options: &str,
        pixels: &[u8],
        file: Option<&std::path::Path>,
    ) -> Vec<u8> {
        if let Some(path) = file {
            let payload = BASE64.encode(path.to_string_lossy().as_bytes());
            term.process(format!("\x1b_G{options},t=f;{payload}\x1b\\").as_bytes());
            assert!(term.take_pending_output().is_empty());
            let request = term.effects.kitty_file_requests.pop().unwrap();
            term.inner
                .apply_prepared_kitty_file(request.prepare())
                .host_bytes
        } else {
            let payload = BASE64.encode(pixels);
            term.process(format!("\x1b_G{options};{payload}\x1b\\").as_bytes());
            assert!(term.effects.kitty_file_requests.is_empty());
            term.take_pending_output()
        }
    }

    #[test]
    fn text_after_apc_bell_stays_in_the_string_until_st() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_unknown\x07hidden");
        assert_eq!(term.active.cursor.col, 0);
        term.process(b"\x1b");
        term.process(b"\\X");
        assert_eq!(term.active.cursor.col, 1);
    }

    #[test]
    fn interrupted_kitty_chunk_does_not_capture_the_next_upload() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=11,m=1;/wAA\x1b\\");
        term.process(b"\x1b_Gm=0;/w==\x18");
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=12,m=1;AP8A\x1b\\");
        term.process(b"\x1b_Gm=0;/w==\x1b\\");
        assert!(term.kitty_images().get(11).is_none());
        assert_eq!(
            term.kitty_images().get(12).unwrap().frames[0].pixels,
            [0, 255, 0, 255]
        );
    }

    #[test]
    fn a_new_upload_replaces_an_unfinished_transmission_before_checking_size() {
        let mut term = TestTerm::new_80x24();
        term.protocol.limits.kitty_graphics_payload_bytes = 8;
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\");
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=8;AP8A/w==\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8;OK\x1b\\");
        assert!(term.kitty_images().get(7).is_none());
        term.process(b"\x1b_Ga=p,i=8,C=1\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
    }

    #[test]
    fn physical_kitty_placements_scale_and_share_a_frame_revision() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,p=1,c=2,r=1,C=1;AP8A/w==\x1b\\");
        term.process(b"\x1b[1;10H\x1b_Ga=p,i=47,p=2,c=2,r=1,C=1\x1b\\");
        let old = visible_images(&term);
        assert_eq!(old.len(), 2);
        assert_ne!(old[0].id, old[1].id);
        assert_eq!(old[0].kitty_pixel_revision, old[1].kitty_pixel_revision);
        term.set_cell_dimensions(16, 32);
        let zoomed = visible_images(&term);
        assert_eq!(zoomed.len(), 2);
        for (old, new) in old.iter().zip(zoomed) {
            assert_eq!(new.display_width, old.display_width * 2);
            assert_eq!(new.display_height, old.display_height * 2);
            assert_eq!(new.kitty_pixel_revision, old.kitty_pixel_revision);
        }
    }

    #[test]
    fn kitty_placement_moves_right_and_down_unless_cursor_is_preserved() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,i=1,f=32,s=1,v=1;/wAA/w==\x1b\\");
        term.take_pending_output();
        for (columns, cursor_policy, reply) in [
            (1, 0, &b"\x1b[3;6R"[..]),
            (5, 0, &b"\x1b[3;10R"[..]),
            (1, 1, &b"\x1b[2;5R"[..]),
        ] {
            term.process(
                format!(
                    "\x1b[2;5H\x1b_Ga=p,i=1,c={columns},r=1,C={cursor_policy},q=2\x1b\\\x1b[6n"
                )
                .as_bytes(),
            );
            assert_eq!(term.take_pending_output(), reply);
        }
    }

    #[test]
    fn direct_and_deferred_kitty_transmissions_store_or_display_and_reply() {
        let pixels = [0, 255, 0, 255];
        let path = write_temp_payload("successful-transmission", &pixels);
        for file in [None, Some(path.as_path())] {
            for (action, visible_count, cursor_reply) in
                [('t', 0, &b"\x1b[2;5R"[..]), ('T', 1, &b"\x1b[3;6R"[..])]
            {
                let mut term = TestTerm::new_80x24();
                term.process(b"\x1b[2;5H");
                let options = format!("a={action},I=9,f=32,s=1,v=1,c=1,r=1,p=7");
                let response = submit_kitty_transmission(&mut term, &options, &pixels, file);
                assert_eq!(response, b"\x1b_Gi=1,I=9,p=7;OK\x1b\\");
                let query = image41::kitty::parse_command(b"I=9");
                assert_eq!(term.kitty_images().resolve_existing_id(&query), Some(1));
                assert_eq!(term.kitty_images().get(1).unwrap().frames[0].pixels, pixels);
                let images = visible_images(&term);
                assert_eq!(images.len(), visible_count);
                if let Some(image) = images.first() {
                    assert_eq!(image.kitty_image_id, Some(1));
                }
                term.process(b"\x1b[6n");
                assert_eq!(term.take_pending_output(), cursor_reply);
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn direct_and_deferred_kitty_transmissions_reject_undecodable_pixels() {
        let short_pixels = [255, 0, 0];
        let path = write_temp_payload("short-transmission", &short_pixels);
        for file in [None, Some(path.as_path())] {
            for action in ['t', 'T'] {
                let mut term = TestTerm::new_80x24();
                let options = format!("a={action},i=47,f=32,s=1,v=1,c=1,r=1,p=7");
                let response = submit_kitty_transmission(&mut term, &options, &short_pixels, file);
                assert_eq!(response, b"\x1b_Gi=47,p=7;EINVAL\x1b\\");
                assert!(term.kitty_images().get(47).is_none());
                assert!(visible_images(&term).is_empty());
                term.process(b"\x1b[6n");
                assert_eq!(term.take_pending_output(), b"\x1b[1;1R");
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejected_numbered_kitty_upload_preserves_placements_and_the_previous_alias() {
        let pixels = [255, 0, 0, 255, 255, 0, 0, 255];
        let path = write_temp_payload("failed-admission", &pixels);
        for file in [None, Some(path.as_path())] {
            let mut term = TestTerm::new_80x24();
            term.inner.protocol.limits.kitty_graphics_storage_bytes = 8;
            term.process(b"\x1b_Ga=T,i=47,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
            term.process(b"\x1b_Ga=t,I=9,f=32,s=1,v=1;/wAA/w==\x1b\\");
            term.take_pending_output();
            let response =
                submit_kitty_transmission(&mut term, "a=t,I=9,f=32,s=2,v=1", &pixels, file);
            assert_eq!(response, b"\x1b_Gi=2,I=9;ENOSPC\x1b\\");
            assert_eq!(visible_images(&term)[0].kitty_image_id, Some(47));
            let query = image41::kitty::parse_command(b"I=9");
            assert_eq!(term.kitty_images().resolve_existing_id(&query), Some(1));
            assert!(term.kitty_images().get(2).is_none());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_decoded_kitty_file_cannot_commit_after_the_budget_is_reduced() {
        let path = write_temp_payload("budget", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        term.process(format!("\x1b_Ga=t,t=f,f=32,s=1,v=1,i=47;{encoded}\x1b\\").as_bytes());
        let request = term.effects.kitty_file_requests.pop().unwrap();
        let file = request.prepare();
        term.inner.protocol.limits.kitty_graphics_storage_bytes = 1;
        let effects = term.inner.apply_prepared_kitty_file(file);
        assert!(effects.host_bytes.ends_with(b";ENOSPC\x1b\\"));
        assert!(term.kitty_images().get(47).is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deferred_file_display_does_not_use_a_stale_screen_or_grid_position() {
        let payload = write_temp_payload("stale-screen", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(payload.to_string_lossy().as_bytes());
        for (start, update) in [
            (&b"prompt\x1b[?1049h"[..], &b"\x1b[?1049l"[..]),
            (&b"\x1b[24;2H"[..], &b"\n"[..]),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(start);
            term.process(format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47;{encoded}\x1b\\").as_bytes());
            let file = term.effects.kitty_file_requests.pop().unwrap().prepare();
            term.process(update);
            let before = term.active.cursor;
            let effects = crate::apply::apply_prepared_kitty_file(&mut term.inner, file);
            assert!(effects.host_bytes.ends_with(b";ENOENT\x1b\\"));
            assert!(term.active.images.is_empty());
            assert_eq!(
                (term.active.cursor.row, term.active.cursor.col),
                (before.row, before.col)
            );
        }
        std::fs::remove_file(payload).unwrap();
    }

    #[test]
    fn two_approved_uploads_with_one_image_number_get_distinct_ids() {
        let path = write_temp_payload("numbered", &[255, 0, 0, 255]);
        let payload = BASE64.encode(path.to_string_lossy().as_bytes());
        let upload = format!("\x1b_Ga=t,t=f,f=32,s=1,v=1,I=9;{payload}\x1b\\");
        let mut term = TestTerm::new_80x24();
        term.process(upload.as_bytes());
        term.process(upload.as_bytes());
        let mut ids = Vec::new();
        for request in std::mem::take(&mut term.effects.kitty_file_requests) {
            let response = term.inner.apply_kitty_file_request(request);
            assert!(response.host_bytes.ends_with(b";OK\x1b\\"));
            let query = image41::kitty::parse_command(b"I=9");
            ids.push(term.kitty_images().resolve_existing_id(&query).unwrap());
        }
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        term.process(b"\x1b_Ga=d,d=N,I=9\x1b\\");
        let query = image41::kitty::parse_command(b"I=9");
        assert_eq!(
            term.kitty_images().resolve_existing_id(&query),
            Some(ids[0])
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deferred_relative_upload_rejects_a_recreated_parent_at_the_same_position() {
        let path = write_temp_payload("replaced-parent", &[255, 0, 0, 255]);
        let payload = BASE64.encode(path.to_string_lossy().as_bytes());
        let child = format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=2,P=1,Q=7;{payload}\x1b\\");
        for virtual_parent in [0, 1] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=1;AAAA/w==\x1b\\");
            let placement = format!("\x1b_Ga=p,i=1,p=7,U={virtual_parent},c=1,r=1,C=1\x1b\\");
            term.process(placement.as_bytes());
            term.process(child.as_bytes());
            let file = term.effects.kitty_file_requests.pop().unwrap().prepare();
            term.process(b"\x1b_Ga=d,d=i,i=1,p=7\x1b\\");
            term.process(placement.as_bytes());
            let response = term.inner.apply_prepared_kitty_file(file);
            assert!(
                response.host_bytes.ends_with(b";ENOENT\x1b\\"),
                "virtual={virtual_parent}: {:?}",
                response.host_bytes
            );
            assert!(term.kitty_images().get(2).is_none());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deferred_root_upload_cannot_replace_newer_pixels_or_placements() {
        let path = write_temp_payload("old-root", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        term.process(format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47;{encoded}\x1b\\").as_bytes());
        let old = term.effects.kitty_file_requests.pop().unwrap().prepare();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,p=9,c=1,r=1,C=1;AP8A/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        let effects = term.inner.apply_prepared_kitty_file(old);
        assert!(effects.host_bytes.ends_with(b";ENOENT\x1b\\"));
        assert_eq!(
            term.kitty_images().get(47).unwrap().frames[0].pixels,
            [0, 255, 0, 255]
        );
        assert_eq!(visible_images(&term).len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_kitty_replacement_preserves_pixels_and_placement() {
        let path = write_temp_payload("invalid-replacement", &[0, 255, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,p=9,C=1;/wAA/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        let id = visible_images(&term)[0].id;
        term.take_pending_output();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,p=9,x=2,C=1;AP8A/w==\x1b\\");
        assert!(term.take_pending_output().ends_with(b";EINVAL\x1b\\"));
        term.process(
            format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47,p=9,x=2,C=1;{encoded}\x1b\\").as_bytes(),
        );
        let file = term.effects.kitty_file_requests.pop().unwrap().prepare();
        assert!(
            term.inner
                .apply_prepared_kitty_file(file)
                .host_bytes
                .ends_with(b";EINVAL\x1b\\")
        );
        assert_eq!(
            term.kitty_images().get(47).unwrap().frames[0].pixels,
            [255, 0, 0, 255]
        );
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].id, id);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replacing_an_image_can_reuse_its_placement_budget() {
        for switch_screens in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.protocol.limits.inline_graphics_decoded_bytes =
                crate::image::PlacementCharge::BYTES;
            if switch_screens {
                term.process(b"\x1b[?47h");
            }
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,C=1;/wAA/w==\x1b\\");
            assert!(term.take_pending_output().ends_with(b";OK\x1b\\"));
            if switch_screens {
                term.process(b"\x1b[?47l");
                assert_eq!(term.stash.images.len(), 1);
            }
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,C=1;AP8A/w==\x1b\\");
            assert!(term.take_pending_output().ends_with(b";OK\x1b\\"));
            assert_eq!(visible_images(&term).len(), 1);
            assert!(term.stash.images.is_empty());
            assert_eq!(
                term.kitty_images().get(47).unwrap().frames[0].pixels,
                [0, 255, 0, 255]
            );
        }
    }

    #[test]
    fn deleting_one_pending_kitty_root_does_not_cancel_others() {
        let path = write_temp_payload("deleted-pending", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        for id in [47, 48] {
            term.process(
                format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i={id},C=1;{encoded}\x1b\\").as_bytes(),
            );
        }
        let requests = std::mem::take(&mut term.effects.kitty_file_requests);
        assert_eq!(requests.len(), 2);
        term.process(b"\x1b_Ga=d,d=I,i=47\x1b\\");
        for request in requests {
            term.inner.apply_prepared_kitty_file(request.prepare());
        }
        assert!(term.kitty_images().get(47).is_none());
        assert!(term.kitty_images().get(48).is_some());
        assert_eq!(visible_images(&term).len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn anonymous_kitty_display_does_not_use_the_reusable_storage_budget() {
        let mut term = TestTerm::new_80x24();
        term.protocol.limits.kitty_graphics_storage_bytes = 0;
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=47;/wAA/w==\x1b\\");
        assert!(term.kitty_images().get(47).is_none());
    }

    #[test]
    fn kitty_anchor_does_not_depend_on_read_boundaries() {
        let scroll = b"one\r\ntwo\r\nthree\r\nfour\r\nfive";
        let place = b"\x1b[4;2H\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\";
        for split in [false, true] {
            let mut term = TestTerm::new(8, 4, 0, 16, 8);
            if split {
                term.process(scroll);
                term.process(place);
            } else {
                term.process(&[scroll.as_slice(), place.as_slice()].concat());
            }
            let images = visible_images(&term);
            assert_eq!((images[0].screen_row, images[0].screen_col), (3, 1));
        }
    }

    #[test]
    fn kitty_image_uses_the_cursor_rows_physical_column() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1;3H\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        term.process(b"\x1b[2;1H\x1b#6\x1b[2;3H\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images[0].screen_col, 2);
        assert_eq!(images[1].screen_col, 4);
    }

    #[test]
    fn a_kitty_range_delete_invalidates_pending_roots_in_that_range() {
        let path = write_temp_payload("range-delete", &[255, 0, 0, 255]);
        let payload = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        for id in [4, 6] {
            term.process(format!("\x1b_Ga=t,t=f,f=32,s=1,v=1,i={id};{payload}\x1b\\").as_bytes());
        }
        term.process(b"\x1b_Ga=d,d=R,x=3,y=5\x1b\\");
        let requests = std::mem::take(&mut term.effects.kitty_file_requests);
        for request in requests {
            term.inner.apply_prepared_kitty_file(request.prepare());
        }
        assert!(term.kitty_images().get(4).is_none());
        assert!(term.kitty_images().get(6).is_some());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deferred_root_upload_preserves_newer_frame_and_placement_changes() {
        let path = write_temp_payload("older-root-update", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        for update in [
            b"\x1b_Ga=f,f=32,s=1,v=1,i=47;AP8A/w==\x1b\\".as_slice(),
            b"\x1b_Ga=p,i=47,p=9,U=1,c=1,r=1\x1b\\",
            b"\x1b_Ga=p,i=47,p=9,c=1,r=1,C=1\x1b\\",
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=47;AAAA/w==\x1b\\");
            term.process(format!("\x1b_Ga=t,t=f,f=32,s=1,v=1,i=47;{encoded}\x1b\\").as_bytes());
            let old = term.effects.kitty_file_requests.pop().unwrap().prepare();
            term.take_pending_output();
            term.process(update);
            assert!(term.take_pending_output().ends_with(b";OK\x1b\\"));
            let effects = term.inner.apply_prepared_kitty_file(old);
            assert!(effects.host_bytes.ends_with(b";ENOENT\x1b\\"));
            assert_eq!(
                term.kitty_images().get(47).unwrap().frames[0].pixels,
                [0, 0, 0, 255]
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn kitty_rejects_unknown_compression_for_queries_roots_and_frames() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=47;AAAA/w==\x1b\\");
        term.take_pending_output();
        for action in ['q', 't', 'f'] {
            term.process(
                format!("\x1b_Ga={action},f=32,s=1,v=1,i=47,o=x;/wAA/w==\x1b\\").as_bytes(),
            );
            assert!(term.take_pending_output().ends_with(b";EINVAL\x1b\\"));
            let image = term.kitty_images().get(47).unwrap();
            assert_eq!(image.frames.len(), 1);
            assert_eq!(image.frames[0].pixels, [0, 0, 0, 255]);
        }
    }

    #[test]
    fn merging_kitty_file_requests_replies_to_distinct_overflow() {
        let path = write_temp_payload("merge-approvals", &[1, 2, 3, 4]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        let mut combined = crate::TerminalEffects::default();
        for ids in [1..=3, 4..=6] {
            for id in ids {
                term.process(
                    format!("\x1b_Ga=q,t=f,f=32,s=1,v=1,i={id};{encoded}\x1b\\").as_bytes(),
                );
            }
            assert_eq!(term.effects.kitty_file_requests.len(), 3);
            combined.extend(std::mem::take(&mut term.effects));
        }
        assert_eq!(combined.kitty_file_requests.len(), 4);
        assert_eq!(
            combined.host_bytes,
            b"\x1b_Gi=5;EPERM\x1b\\\x1b_Gi=6;EPERM\x1b\\"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_temporary_file_query_is_unsupported_and_never_requests_approval() {
        let path = write_temp_payload("tty-graphics-protocol-denied", &[1, 2, 3, 4]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        term.process(format!("\x1b_Ga=q,t=t,f=32,s=1,v=1,i=7;{encoded}\x1b\\").as_bytes());
        assert!(term.effects.kitty_file_requests.is_empty());
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOTSUP\x1b\\");
        assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3, 4]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn hard_reset_discards_the_previous_kitty_upload() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=41,m=1;/wAA\x1b\\\x1bc");
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=42;AP8A/w==\x1b\\");
        let store = term.inner.kitty_images();
        assert!(store.get(41).is_none());
        assert_eq!(
            store.get(42).unwrap().frames[0].pixels.as_slice(),
            &[0, 255, 0, 255]
        );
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

        term.process(b"\x1bP7q~~~~~\x1b\\");
        term.process(b"\x1bP7q!3~\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.active.cursor.row, 0);

        term.process(b"\x1bP7q!2~\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].display_width, images[0].display_height), (2, 6));
    }

    #[test]
    fn iterm_downloads_offer_bytes_without_displaying_them() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]1337;File=name=YS50eHQ=;size=999:YQ==\x07");
        term.process(b"\x1b]1337;MultipartFile=name=Yi50eHQ=;inline=0\x1b\\");
        term.process(b"\x1b]1337;FilePart=Y\x1b\\\x1b]1337;FilePart=mM=\x1b\\");
        assert_eq!(term.effects.iterm_downloads.len(), 1);
        term.process(b"\x1b]1337;FileEnd\x1b\\");

        let downloads = &term.effects.iterm_downloads;
        assert_eq!(downloads.len(), 2);
        assert_eq!(downloads[0].suggested_name.as_deref(), Some("a.txt"));
        assert_eq!(downloads[0].bytes, b"a");
        assert_eq!(downloads[1].suggested_name.as_deref(), Some("b.txt"));
        assert_eq!(downloads[1].bytes, b"bc");
        assert!(visible_images(&term).is_empty());
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn iterm_download_batches_keep_the_first_four_and_count_overflow() {
        let downloads = [
            "\x1b]1337;File=name=YQ==:YQ==\x07",
            "\x1b]1337;File=name=Yg==:Yg==\x07",
            "\x1b]1337;File=name=Yw==:Yw==\x07",
            "\x1b]1337;File=name=ZA==:ZA==\x07",
            "\x1b]1337;File=name=ZQ==:ZQ==\x07",
        ];
        for split in [0, 3] {
            let mut term = TestTerm::new_80x24();
            term.process(downloads[..split].concat().as_bytes());
            term.process(downloads[split..].concat().as_bytes());
            let offers = &term.effects.iterm_downloads;
            let names: Vec<_> = offers
                .iter()
                .map(|offer| offer.suggested_name.as_deref().unwrap())
                .collect();
            assert_eq!(names, ["a", "b", "c", "d"]);
            assert_eq!(term.effects.dropped_iterm_downloads, 1);
        }
    }

    #[test]
    fn iterm_does_not_offer_invalid_or_partial_downloads() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.protocol,
            TerminalLimits {
                inline_graphics_payload_bytes: 4,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1b]1337;File=:%%%%\x07\x1b]1337;File=:YWJjZA==\x07");
        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
        term.process(b"\x1b]1337;FilePart=x\x07\x1b]1337;FileEnd\x07");
        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
        term.process(b"\x1b]1337;FilePart=Yg==\x18\x1b]1337;FileEnd\x07");
        assert!(term.effects.iterm_downloads.is_empty());
        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=Y\x07");
        term.process(b"\x1b]1337;FilePart=w==\x07\x1b]1337;FileEnd\x07");
        assert_eq!(term.effects.iterm_downloads.len(), 1);
        assert_eq!(term.effects.iterm_downloads.pop().unwrap().bytes, b"c");

        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
        term.process(b"\x1bc\x1b]1337;FileEnd\x07");
        assert!(term.effects.iterm_downloads.is_empty());

        term.process(b"\x1b]1337;File=:\x07");
        assert_eq!(term.effects.iterm_downloads.len(), 1);
        assert!(term.effects.iterm_downloads[0].bytes.is_empty());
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
        let start = b"\x1b]1337;MultipartFile=inline=1;name=cGljdHVyZS5wbmc=\x07";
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
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name.as_deref(), Some("picture.png"));
    }

    fn assert_inline_image_anchor_and_cursor(
        placement: &str,
        cursor: (u32, u32),
    ) {
        for (line_size, screen_col) in [(5, 2), (6, 4), (3, 4), (4, 4)] {
            let mut term = TestTerm::new(10, 4, 0, 16, 8);
            term.process(format!("\x1b#{line_size}\x1b[1;3H{placement}").as_bytes());

            let images = visible_images(&term);
            assert_eq!(images.len(), 1, "DEC #{line_size}");
            assert_eq!(
                (images[0].screen_row, images[0].screen_col),
                (0, screen_col),
                "DEC #{line_size}"
            );
            assert_eq!((term.active.cursor.row, term.active.cursor.col), cursor);
        }
    }

    #[test]
    fn sixel_image_uses_physical_anchor_and_keeps_logical_cursor_advancement() {
        assert_inline_image_anchor_and_cursor("\x1bP7q@\x1b\\", (1, 0));
    }

    #[test]
    fn sixel_cursor_advancement_scrolls_only_within_vertical_margins() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[24;1HSTATUS\x1b[2;23r\x1b[23;1H\x1bP7q@\x1b\\X");

        assert_eq!(term.row_text(23).trim_end(), "STATUS");
        assert_eq!(term.row_text(22).trim_end(), "X");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].screen_row, 21);
    }

    #[test]
    fn iterm_image_uses_physical_anchor_and_keeps_logical_cursor_advancement() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        assert_inline_image_anchor_and_cursor(
            &format!("\x1b]1337;File=inline=1:{PNG}\x07"),
            (0, 3),
        );
    }

    #[test]
    fn inline_images_anchor_at_the_visible_column_during_pending_wrap() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        for image in [
            "\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\".to_owned(),
            "\x1bPq@\x1b\\".to_owned(),
            format!("\x1b]1337;File=inline=1;doNotMoveCursor=1:{PNG}\x07"),
        ] {
            let mut term = TestTerm::new(5, 3, 50, 16, 8);
            term.process(b"abcde");
            term.process(image.as_bytes());
            let placements = visible_images(&term);
            assert_eq!(placements.len(), 1, "{image:?}");
            assert_eq!((placements[0].screen_row, placements[0].screen_col), (0, 4));
            term.process(b"X");
            assert_eq!(term.cell_char(1, 0), 'X');
        }
    }

    #[test]
    fn kitty_cursor_movement_and_deletion_agree_at_the_right_margin() {
        for position in [b"\x1b[1;5H".as_slice(), b"abcde"] {
            let mut term = TestTerm::new(5, 4, 50, 16, 8);
            term.process(position);
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,r=2;/wAA/w==\x1b\\");
            assert_eq!(term.cursor(), (2, 4));
            term.process(b"\x1b[1;1Habcde\x1b_Ga=d,d=c\x1b\\");
            assert!(visible_images(&term).is_empty());
        }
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
    fn retransmitting_a_kitty_image_releases_the_stale_placement() {
        let mut term = TestTerm::new_80x24();
        for _ in 0..32 {
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,C=1;/wAA/w==\x1b\\");
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=42;OK\x1b\\");
            assert_eq!(term.active.images.len(), 1);
            assert_eq!(visible_images(&term).len(), 1);
        }
    }

    #[test]
    fn rejected_numbered_transmission_preserves_the_previous_alias() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,I=42,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,I=42,q=2;bad\x1b\\");
        term.process(b"\x1b_Ga=p,I=42,C=1\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
    }

    #[test]
    fn uppercase_kitty_deletion_releases_data_only_after_the_last_placement() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=42,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=8,C=1,q=2\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=p,i=42,p=9,C=1,q=2\x1b\\");
        term.process(b"\x1b_Ga=d,d=I,i=42,p=8\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        assert!(term.kitty_images().get(42).is_some());
        term.process(b"\x1b_Ga=d,d=P,x=1,y=2\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.kitty_images().get(42).is_none());
    }

    #[test]
    fn uppercase_kitty_delete_by_image_id_removes_placements_on_both_screens() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,C=1,q=2;/wAA/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b[?1049h\x1b_Ga=p,i=42,C=1,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b_Ga=d,d=I,i=42\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.kitty_images().get(42).is_none());
        term.process(b"\x1b[?1049l");
        assert!(visible_images(&term).is_empty());
    }

    #[test]
    fn transparent_sixel_redraw_reuses_the_budget_and_preserves_unpainted_pixels() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        term.protocol.limits.inline_graphics_decoded_bytes = 16;
        term.process(b"\x1bP7;1q\"1;1;2;2#1;2;100;0;0@A\x1b\\");
        let original = visible_images(&term).pop().unwrap();
        assert_eq!((original.image.width, original.image.height), (2, 2));
        assert_eq!(original.image.frames[0].pixels[0..4], [255, 0, 0, 255]);
        assert_eq!(original.image.frames[0].pixels[12..16], [255, 0, 0, 255]);
        let redraws = [
            (
                b"\x1b[H\x1bP7;1q\"1;1;2;2#2;2;0;100;0?@\x1b\\".as_slice(),
                [0, 255, 0, 255],
            ),
            (
                b"\x1b[H\x1bP7;1q#2;2;0;0;100?@\x1b\\".as_slice(),
                [0, 0, 255, 255],
            ),
        ];
        for (redraw, color) in redraws.into_iter().cycle().take(12) {
            term.process(redraw);
            let images = visible_images(&term);
            assert_eq!(images.len(), 1);
            let image = &images[0];
            assert_ne!(image.id, original.id);
            let pixels = &image.image.frames[0].pixels;
            assert_eq!(pixels[0..4], [255, 0, 0, 255]);
            assert_eq!(pixels[4..8], color);
            assert_eq!(pixels[8..12], [0, 0, 0, 0]);
            assert_eq!(pixels[12..16], [255, 0, 0, 255]);
            assert_eq!(term.active.images.len(), 1);
            assert_eq!(term.cursor(), (if color[1] == 255 { 2 } else { 1 }, 0));
        }
        assert_eq!(original.image.frames[0].pixels[4..8], [0, 0, 0, 0]);
    }

    #[test]
    fn sixel_preserves_declared_blank_extent_and_advances_past_it() {
        let mut term = TestTerm::new(10, 8, 10, 16, 8);
        term.process(b"\x1bPq\"1;1;4;48~\x1b\\X");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].image.width, images[0].image.height), (4, 48));
        assert_eq!(images[0].image.frames[0].pixels.last(), Some(&255));
        assert_eq!(term.cell_char(3, 0), 'X');
    }

    #[test]
    fn rectangle_writes_remove_inline_images_only_at_the_destination_anchor() {
        let operations = [
            (
                b"\x1b[88;2;1;2;1$x".as_slice(),
                b"\x1b[88;1;1;1;1$x".as_slice(),
            ),
            (
                b"\x1b[5;1;5;1;1;2;1;1$v".as_slice(),
                b"\x1b[5;1;5;1;1;1;1;1$v".as_slice(),
            ),
        ];
        for (write_below_anchor, write_over_anchor) in operations {
            let mut term = TestTerm::new(10, 8, 10, 16, 8);
            term.process(b"\x1b[5;1HX\x1b[1;1H\x1bPq\"1;1;4;48~\x1b\\");
            term.process(b"\x1b[1;1H\x1b_Ga=T,f=32,s=1,v=1,i=42,C=1,q=2;/wAA/w==\x1b\\");
            assert_eq!(visible_images(&term).len(), 2);

            term.process(write_below_anchor);
            assert_eq!(term.cell_char(1, 0), 'X');
            assert_eq!(visible_images(&term).len(), 2);

            term.process(write_over_anchor);
            assert_eq!(term.cell_char(0, 0), 'X');
            let images = visible_images(&term);
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].image.width, 1);
        }
    }

    #[test]
    fn writes_use_recycled_image_anchors_in_the_same_input_chunk() {
        let scroll = b"\x1b[4;1H\n";
        for write in [
            b"\x1b[88;1;1;1;1$x".as_slice(),
            b"\x1b[4;1;4;1;1;1;1;1$v",
            b"\x1b[1;1HX",
            b"\x1b[1;1;1;1$z",
        ] {
            let surviving_images = |split| {
                let mut term = TestTerm::new(10, 4, 0, 16, 8);
                term.process(b"\x1b[2;1H\x1bPq~\x1b\\\x1b[3;1H\x1bPq~~\x1b\\");
                assert_eq!(visible_images(&term).len(), 2);

                if split {
                    term.process(scroll);
                    term.process(write);
                } else {
                    term.process(&[scroll.as_slice(), write].concat());
                }
                visible_images(&term)
                    .iter()
                    .map(|image| (image.screen_row, image.image.width))
                    .collect::<Vec<_>>()
            };
            assert_eq!(surviving_images(true), [(1, 2)], "{write:?}");
            assert_eq!(surviving_images(false), [(1, 2)], "{write:?}");
        }
    }

    #[test]
    fn printing_across_a_wrap_keeps_the_image_scrolled_above_the_new_row() {
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(
            concat!(
                "\x1b[4;1H\x1b]1337;File=inline=1;doNotMoveCursor=1:",
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
                "iZk9HQAAAABJRU5ErkJggg==\x07",
            )
            .as_bytes(),
        );
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].screen_row, 3);
        term.process(b"\x1b[4;2H123456789Z");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].screen_row, 2);
        assert_eq!(term.cell_char(3, 0), 'Z');
    }

    #[test]
    fn clearing_scrollback_updates_image_anchors_before_the_next_write() {
        let mut term = TestTerm::new(10, 4, 10, 16, 8);
        term.process(b"\x1b[4;1H\n\x1b[2;1H\x1bPq~\x1b\\\x1b[3;1H\x1bPq~~\x1b\\");
        assert_eq!(visible_images(&term).len(), 2);

        term.process(b"\x1b[3J\x1b[2;1HX");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].screen_row, images[0].image.width), (2, 2));
    }

    #[test]
    fn width_reflow_preserves_the_visible_part_of_a_sixel_after_top_trim() {
        for columns in [10, 9] {
            let mut term = TestTerm::new(10, 4, 0, 16, 8);
            term.process(b"\x1bPq\"1;1;4;48~\x1b\\");
            let original = visible_images(&term).pop().unwrap();
            assert_eq!(original.display_height, 48);

            term.resize(columns, 3);
            let images = visible_images(&term);
            assert_eq!(images.len(), 1, "resized to {columns} columns");
            assert_eq!(images[0].screen_row, 0);
            assert_eq!(images[0].display_height, 32);
            assert_eq!(
                &images[0].image.frames[0].pixels[..],
                &original.image.frames[0].pixels[16 * 4 * 4..],
            );
        }
    }

    #[test]
    fn sixel_keeps_its_visible_rows_after_the_anchor_is_recycled() {
        for history in [0, 1] {
            let mut term = TestTerm::new(10, 3, history, 16, 8);
            term.process(b"\x1bPq\"1;1;4;48~\x1b\\");
            let images = visible_images(&term);
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].screen_row, if history == 0 { 0 } else { -1 });
            assert_eq!(images[0].display_height, if history == 0 { 32 } else { 48 });
            assert_eq!(term.cursor(), (2, 0));
            term.process(b"\r\n\r\n\r\n");
            assert!(visible_images(&term).is_empty());
        }
    }

    #[test]
    fn sixel_full_erase_clears_visible_pixels_and_keeps_scrollback() {
        let sixel = b"\x1bPq\"1;1;4;48#1;2;100;0;0!4~-!4~-!4~-!4~-!4~-!4~-!4~-!4~\x1b\\";
        let mut term = TestTerm::new(10, 3, 1, 16, 8);
        term.process(sixel);
        let original = visible_images(&term).pop().unwrap();
        assert_eq!((original.screen_row, original.display_height), (-1, 48));

        term.process(b"\x1b[2J");
        assert!(visible_images(&term).is_empty());

        assert_eq!(term.scroll_viewport_up(1), 1);
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].id, original.id);
        assert_eq!((images[0].screen_row, images[0].display_height), (0, 16));
        assert_eq!(images[0].source_bounds(), [0, 0, 4, 16]);
        assert_eq!(term.scroll_viewport_down(1), 1);

        term.process(b"\x1b[3J");
        assert!(visible_images(&term).is_empty());
        assert!(term.active.images.is_empty());

        for erase in [b"\x1b[H\x1b[2J\x1b[3J", b"\x1b[H\x1b[0J\x1b[3J"] {
            let mut term = TestTerm::new(10, 3, 1, 16, 8);
            term.process(sixel);
            term.process(erase);
            assert!(visible_images(&term).is_empty());
            assert!(term.active.images.is_empty());
        }
    }

    #[test]
    fn iterm_cells_refit_on_cell_metric_changes_without_scaling_pixel_dimensions() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        let mut term = TestTerm::new(10, 8, 0, 16, 8);
        for (col, width, height) in [
            (1, "2", "3"),
            (4, "2", "23px"),
            (8, "9px", "19px"),
            (10, "8px", "2"),
        ] {
            term.process(
                format!(
                    "\x1b[1;{col}H\x1b]1337;File=inline=1;doNotMoveCursor=1;preserveAspectRatio=0;\
                     width={width};height={height}:{PNG}\x07"
                )
                .as_bytes(),
            );
        }
        let cursor = term.cursor();
        let images = visible_images(&term);
        for (image, size) in images.iter().zip([(16, 48), (16, 23), (9, 19), (8, 32)]) {
            assert_eq!((image.display_width, image.display_height), size);
        }
        assert_eq!(images.len(), 4);
        term.set_cell_dimensions(6, 24);
        let zoomed = visible_images(&term);
        assert_eq!(zoomed.len(), 4);
        for ((old, new), size) in
            images
                .iter()
                .zip(zoomed)
                .zip([(12, 72), (12, 23), (9, 19), (8, 48)])
        {
            assert_eq!((new.display_width, new.display_height), size);
            assert_eq!(old.id, new.id);
            assert_eq!(old.source_bounds(), new.source_bounds());
            assert_eq!(old.screen_col, new.screen_col);
        }
        assert_eq!(term.cursor(), cursor);
    }

    #[test]
    fn iterm_cell_resize_preserves_the_fraction_of_source_already_cropped() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(format!("\x1b]1337;File=inline=1;width=40px;height=3:{PNG}\x07").as_bytes());
        let original = visible_images(&term).pop().unwrap();
        assert_eq!(original.cell_y_offset, 4);
        term.process(b"\x1b[4;1H\n");
        let trimmed = visible_images(&term).pop().unwrap();
        assert_eq!((trimmed.display_height, trimmed.clipped_top_px), (28, 12));
        term.set_cell_dimensions(12, 10);
        let zoomed = visible_images(&term).pop().unwrap();
        assert_eq!(zoomed.id, original.id);
        assert_eq!(zoomed.cell_y_offset, 0);
        assert_eq!(
            (
                zoomed.display_width,
                zoomed.display_height,
                zoomed.clipped_top_px
            ),
            (30, 21, 9)
        );
        assert_eq!(zoomed.source_bounds(), original.source_bounds());
    }

    #[test]
    fn iterm_keeps_its_visible_rows_and_scale_after_the_anchor_is_recycled() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        for history in [0, 1] {
            let mut term = TestTerm::new(10, 4, history, 16, 8);
            term.process(
                format!("\x1b]1337;File=inline=1;width=23px;height=47px:{PNG}\x07").as_bytes(),
            );
            assert_eq!(term.cursor(), (2, 3));
            let original = visible_images(&term).pop().unwrap();
            assert_eq!(original.cell_y_offset, 12);
            assert_eq!((original.display_width, original.display_height), (23, 23));

            term.process(b"\x1b[4;1H");
            if history != 0 {
                term.process(b"\n");
                let image = visible_images(&term).pop().unwrap();
                assert_eq!(image.screen_row, -1);
                assert_eq!(image.clipped_top_px, 0);
            }
            for clipped in [4, 20] {
                term.process(b"\n");
                if history != 0 {
                    assert_eq!(visible_images(&term).len(), usize::from(clipped == 4));
                    term.scroll_viewport_up(1);
                }
                let images = visible_images(&term);
                assert_eq!(images.len(), 1);
                let image = &images[0];
                assert_eq!(image.id, original.id);
                assert_eq!(image.screen_row, 0);
                assert_eq!(image.cell_y_offset, 0);
                assert_eq!(image.clipped_top_px, clipped);
                assert_eq!(image.display_height + clipped, original.display_height);
                assert_eq!(image.display_width, original.display_width);
                assert_eq!(image.source_bounds(), original.source_bounds());
                if history != 0 {
                    term.scroll_viewport_down(1);
                }
            }
            term.process(b"\n");
            assert!(term.active.images.is_empty());
        }
    }

    #[test]
    fn iterm_full_erase_clips_inline_images_at_the_scrollback_boundary() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        for height in ["47px", "3"] {
            let input =
                format!("\x1b]1337;File=inline=1;width=23px;height={height}:{PNG}\x07\x1b[4;1H\n");
            let mut term = TestTerm::new(10, 4, 1, 16, 8);
            term.process(input.as_bytes());
            let original = visible_images(&term).pop().unwrap();
            assert_eq!(original.screen_row, -1);

            term.process(b"\x1b[2J");
            assert!(visible_images(&term).is_empty());
            assert_eq!(term.scroll_viewport_up(1), 1);
            let retained = visible_images(&term).pop().unwrap();
            assert_eq!(retained.id, original.id);
            assert_eq!(retained.screen_row, 0);
            assert_eq!(retained.clip_bottom_row, Some(1));
            assert_eq!(retained.display_width, original.display_width);
            assert_eq!(retained.display_height, original.display_height);
            assert_eq!(retained.cell_y_offset, original.cell_y_offset);
            assert_eq!(retained.source_bounds(), original.source_bounds());
            assert_eq!(retained.cell_fit.is_some(), height == "3");
            assert_eq!(term.scroll_viewport_down(1), 1);

            term.process(b"\x1b[3J");
            assert!(visible_images(&term).is_empty());
            assert!(term.active.images.is_empty());

            for erase in [b"\x1b[H\x1b[2J\x1b[3J", b"\x1b[H\x1b[0J\x1b[3J"] {
                let mut term = TestTerm::new(10, 4, 1, 16, 8);
                term.process(input.as_bytes());
                term.process(erase);
                assert!(visible_images(&term).is_empty());
                assert!(term.active.images.is_empty());
            }
        }
    }

    #[test]
    fn sixel_anchors_scroll_once_when_scrollback_is_full() {
        let show_images = |history| {
            let mut term = TestTerm::new(10, 3, history, 16, 8);
            term.process(b"A\r\nB\r\nC\r\nD");
            term.process(b"\x1b[2;2H\x1bPq~\x1b\\\x1b[3;2H\x1bPq~\x1b\\");
            visible_images(&term)
                .into_iter()
                .map(|image| image.screen_row)
                .collect::<Vec<_>>()
        };
        assert_eq!(show_images(10), [0, 1]);
        assert_eq!(show_images(1), show_images(10));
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
    fn kitty_full_erase_removes_visible_placements_and_keeps_scrollback() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\\x1b[2K\x1b[0J");
        assert_eq!(visible_images(&term).len(), 1);

        term.process(b"\x1b[3;1H\n\x1b_Ga=T,f=32,s=1,v=1,i=8,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b[2J");
        assert!(visible_images(&term).is_empty());
        assert!(term.inner.images.kitty_images.get(7).is_some());
        assert!(term.inner.images.kitty_images.get(8).is_some());
        assert!(
            term.active
                .images
                .values()
                .any(|image| image.kitty_image_id == Some(7))
        );
    }

    #[test]
    fn kitty_delete_all_does_not_drop_an_image_still_used_by_placeholder_text() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(&kitty_virtual_rgba(7, &[255; 8]));
        term.process(kitty_placeholder(7).as_bytes());
        term.process(b"\x1b[3;1H\n\x1b_Ga=p,i=7,p=1,C=1,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);

        term.process(b"\x1b_Ga=d,d=A\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.inner.images.kitty_images.get(7).is_some());
        term.scroll_viewport_up(1);
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert!(images[0].clip_cell.is_some());
    }

    #[test]
    fn anonymous_kitty_placements_keep_redrawing_at_the_inline_limit() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.inner.protocol.limits.inline_graphics_decoded_bytes =
            crate::image::PlacementCharge::BYTES + 4;
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1,q=2;/wAA/w==\x1b\\");
        let first = visible_images(&term).pop().unwrap();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1,q=2;AP8A/w==\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_ne!(images[0].id, first.id);
        assert_eq!(images[0].image.frames[0].pixels, [0, 255, 0, 255]);
    }

    #[test]
    fn relative_kitty_placement_follows_a_moved_parent_and_can_be_deleted_by_cell() {
        let mut term = TestTerm::new(15, 5, 20, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        let child_position = |term: &TestTerm| {
            visible_images(term)
                .into_iter()
                .find(|image| image.kitty_image_id == Some(8))
                .unwrap()
                .screen_col
        };
        assert_eq!(child_position(&term), 2);
        term.process(b"\x1b[1;5H\x1b_Ga=p,i=7,p=11,C=1,q=2\x1b\\");
        assert_eq!(child_position(&term), 6);
        term.process(b"\x1b_Ga=d,d=p,x=7,y=1\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        assert_eq!(visible_images(&term)[0].kitty_image_id, Some(7));
    }

    #[test]
    fn relative_kitty_placement_rejects_cycles_and_does_not_outlive_its_parent() {
        let mut term = TestTerm::new(15, 5, 20, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b_Ga=p,i=7,p=11,P=8,Q=12\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,p=11;ECYCLE\x1b\\");
        assert_eq!(visible_images(&term).len(), 2);
        term.process(b"\x1b_Ga=d,d=i,i=7,p=11\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert!(term.active.images.is_empty());
    }

    #[test]
    fn grid_scroll_trims_the_parent_anchor_instead_of_the_childs_old_cell() {
        let mut term = TestTerm::new(15, 5, 0, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b[3;5H\x1b_Ga=p,i=7,p=11,C=1,q=2\x1b\\");
        term.process(b"\x1b[5;1H\n");
        let child = visible_images(&term)
            .into_iter()
            .find(|image| image.kitty_image_id == Some(8))
            .unwrap();
        assert_eq!((child.screen_row, child.screen_col), (1, 6));
    }

    #[test]
    fn relative_kitty_placement_does_not_follow_a_retransmitted_parent() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=7,H=2,q=2;AP8A/w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 2);

        term.process(b"\x1b[3;5H\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;AAD//w==\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        assert!(
            term.active
                .images
                .values()
                .all(|image| image.kitty_image_id != Some(8))
        );

        term.process(b"\x1b_Ga=p,i=8,P=7,H=2\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8;ENOENT\x1b\\");
    }

    #[test]
    fn removing_a_relative_placement_preserves_an_independent_copy() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b[3;5H\x1b_Ga=p,i=8,p=13,C=1,q=2\x1b\\");
        term.process(b"\x1b_Ga=d,d=i,i=7,p=11,q=2\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(8));
        assert_eq!((images[0].screen_row, images[0].screen_col), (2, 4));
        assert!(term.kitty_images().get(8).is_some());
    }

    #[test]
    fn retransmitting_a_kitty_image_releases_its_children_on_the_inactive_screen() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=7,H=2,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b[?1049h");
        assert!(
            term.stash
                .images
                .values()
                .any(|image| image.kitty_image_id == Some(8))
        );

        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,q=2;AAD//w==\x1b\\");
        assert!(
            term.stash
                .images
                .values()
                .all(|image| image.kitty_image_id != Some(8))
        );
    }

    #[test]
    fn hidden_virtual_descendants_count_toward_the_placement_limit() {
        let mut term = TestTerm::new_80x24();
        term.process(&kitty_virtual_rgba(7, &[255; 8]));
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=8,q=2;AP8A/w==\x1b\\");
        let limit = crate::image::MAX_VIRTUAL_DESCENDANTS_PER_SCREEN;
        for placement in 1..=limit {
            term.process(format!("\x1b_Ga=p,i=8,p={placement},P=7,q=2\x1b\\").as_bytes());
        }
        assert_eq!(term.active.images.len(), limit);
        assert!(visible_images(&term).is_empty());
        term.take_pending_output();
        term.process(b"\x1b_Ga=p,i=8,p=1,P=7\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=1;OK\x1b\\");
        term.process(b"\x1b_Ga=p,i=8,p=999,P=7\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=999;ENOSPC\x1b\\");
        assert_eq!(term.active.images.len(), limit);
    }

    #[test]
    fn replacing_a_physical_kitty_parent_with_a_virtual_placement_releases_its_children() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        assert_eq!(term.active.images.len(), 2);

        term.process(b"\x1b_Ga=p,i=7,p=11,U=1,c=1,r=1,q=2\x1b\\");
        assert!(term.active.images.is_empty());
    }

    #[test]
    fn relative_kitty_images_follow_virtual_placeholder_coordinates() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=42,Q=11,H=2,V=1;AP8A/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=9,p=13,P=8,Q=12,H=1,q=2;AP8A/w==\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=12;OK\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert_eq!((term.active.cursor.row, term.active.cursor.col), (0, 0));

        let placeholder = "\x1b[38;5;42;58;5;11m\u{10EEEE}\u{0305}\u{0305}\x1b[0m";
        term.process(format!("\x1b[2;8H{placeholder}\x1b[4;3H{placeholder}").as_bytes());
        let position = |term: &TestTerm, id| {
            visible_images(term)
                .into_iter()
                .find(|image| image.kitty_image_id == Some(id))
                .map(|image| (image.screen_row, image.screen_col))
        };
        assert_eq!(position(&term, 8), Some((2, 4)));
        assert_eq!(position(&term, 9), Some((2, 5)));

        term.process(b"\x1b[2;8H\x1b[X");
        assert_eq!(position(&term, 8), Some((4, 4)));
        assert_eq!(position(&term, 9), Some((4, 5)));

        term.process(b"\x1b_Ga=p,i=42,p=11,U=1,c=1,r=1,q=2\x1b\\");
        assert_eq!(position(&term, 8), Some((4, 4)));

        term.process(b"\x1b_Ga=d,d=p,x=5,y=5,q=2\x1b\\");
        assert_eq!(position(&term, 8), None);
        assert_eq!(position(&term, 9), None);
        assert!(term.active.images.is_empty());
    }

    #[test]
    fn deleting_a_virtual_kitty_parent_does_not_rebind_its_child() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        assert_eq!(term.active.images.len(), 1);

        term.process(b"\x1b_Ga=d,d=i,i=42,p=11,q=2\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=11,U=1,c=1,r=1,q=2\x1b\\");
        assert!(term.active.images.is_empty());
    }

    #[test]
    fn virtual_kitty_children_remain_attached_across_completed_command_blocks() {
        let mut term = TestTerm::new(15, 6, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=1,r=2,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=42,H=2,q=2;AP8A/w==\x1b\\");
        term.process("\x1b[2;1H\x1b[38;5;42m\u{10EEEE}\u{030D}\u{0305}\x1b[0m".as_bytes());
        term.process(b"\x1b]133;A\x07new");
        assert_eq!(term.active.scrollback_blocks.len(), 1);
        assert_eq!(term.active.images.len(), 1);

        let child = visible_images(&term)
            .into_iter()
            .find(|image| image.kitty_image_id == Some(8))
            .unwrap();
        assert_eq!((child.screen_row, child.screen_col), (0, 2));

        term.process(b"\x1b_Ga=p,i=42,U=1,c=1,r=1,q=2\x1b\\");
        assert!(visible_images(&term).is_empty());
        term.process(b"\x1b_Ga=p,i=42,U=1,c=1,r=2,q=2\x1b\\");
        assert!(
            visible_images(&term)
                .iter()
                .any(|image| image.kitty_image_id == Some(8))
        );
    }

    #[test]
    fn indexed_virtual_kitty_anchors_survive_palette_changes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,H=2,q=2;AP8A/w==\x1b\\");
        term.process("\x1b[38;5;42m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        let child_is_visible = |term: &TestTerm| {
            visible_images(term)
                .iter()
                .any(|image| image.kitty_image_id == Some(8))
        };
        assert!(child_is_visible(&term));
        term.process(b"\x1b]4;42;rgb:01/02/03\x07");
        assert!(child_is_visible(&term));
        term.process(b"\x1b]104;42\x07");
        assert!(child_is_visible(&term));
    }

    #[test]
    fn kitty_placeholders_distinguish_indexed_ids_from_matching_rgb_ids() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]4;42;rgb:00/d7/87\x07");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=42,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=55175,p=55175,U=1,c=1,r=1,q=2;AP8A/w==\x1b\\");
        term.process(
            concat!(
                "\x1b[38;5;42;58;5;42m\u{10EEEE}\u{0305}\u{0305}",
                "\x1b[38;2;0;215;135;58;2;0;215;135m\u{10EEEE}\u{0305}\u{0305}\x1b[0m",
            )
            .as_bytes(),
        );
        let image_ids = |term: &TestTerm| {
            visible_images(term)
                .into_iter()
                .map(|image| image.kitty_image_id.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(image_ids(&term), [42, 55175]);
        term.process(b"\x1b]4;42;rgb:01/02/03\x07");
        assert_eq!(image_ids(&term), [42, 55175]);
    }

    #[test]
    fn virtual_kitty_children_follow_a_placeholder_copied_to_another_row() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,H=2,q=2;AP8A/w==\x1b\\");
        term.process("\x1b[38;5;42m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
        assert!(
            visible_images(&term)
                .iter()
                .any(|image| image.kitty_image_id == Some(8))
        );
        term.process(b"\x1b[1;1;1;1;1;3;4;1$v\x1b[1;1H\x1b[2K");

        let child = visible_images(&term)
            .into_iter()
            .find(|image| image.kitty_image_id == Some(8))
            .unwrap();
        assert_eq!((child.screen_row, child.screen_col), (2, 5));
    }

    #[test]
    fn virtual_kitty_children_follow_placeholders_scrolled_inside_left_and_right_margins() {
        for (row, edit, expected) in [(4, 'M', 1), (2, 'L', 3)] {
            let mut term = TestTerm::new(15, 6, 10, 16, 8);
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,H=2,q=2;AP8A/w==\x1b\\");
            term.process(b"\x1b[?69h\x1b[2;10s");
            term.process(format!("\x1b[{row};4H").as_bytes());
            term.process("\x1b[38;5;42m\u{10EEEE}\u{0305}\u{0305}\x1b[0m".as_bytes());
            assert_eq!(term.active.left_margin, 1);
            assert_eq!(term.active.right_margin, 9);
            assert!(
                visible_images(&term)
                    .iter()
                    .any(|image| image.kitty_image_id == Some(8))
            );
            term.process(format!("\x1b[1;2H\x1b[2{edit}").as_bytes());

            let child = visible_images(&term)
                .into_iter()
                .find(|image| image.kitty_image_id == Some(8))
                .unwrap();
            assert_eq!((child.screen_row, child.screen_col), (expected, 5));
        }
    }

    #[test]
    fn relative_kitty_placement_survives_a_scrollback_limit_reduction() {
        let mut term = TestTerm::new(15, 5, 10, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b[4;5H\x1b_Ga=p,i=7,p=11,C=1,q=2\x1b\\");
        term.process(b"\x1b[5;1H\n\n\n");
        term.set_scrollback_policy(0);

        let child = visible_images(&term)
            .into_iter()
            .find(|image| image.kitty_image_id == Some(8))
            .unwrap();
        assert_eq!((child.screen_row, child.screen_col), (0, 6));
    }

    #[test]
    fn relative_kitty_placement_follows_a_parent_out_of_a_completed_block() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07show\r\n\x1b]133;C\x07");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
        assert_eq!(term.active.scrollback_blocks[0].images.len(), 2);

        term.process(b"\x1b[3;5H\x1b_Ga=p,i=7,p=11,C=1,q=2\x1b\\");
        assert!(term.active.scrollback_blocks[0].images.is_empty());
        let images = visible_images(&term);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].screen_row, images[1].screen_row);
        assert_eq!(images[0].screen_col + 2, images[1].screen_col);
    }

    #[test]
    fn kitty_row_delete_addresses_the_visible_screen_after_scrolling() {
        let mut term = TestTerm::new(15, 5, 10, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=T,f=32,s=1,v=1,i=8,C=1,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b[5;1H\n");
        assert_eq!(visible_images(&term)[0].kitty_image_id, Some(8));

        term.process(b"\x1b_Ga=d,d=y,y=1,q=2\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.active.images.len(), 1);
        assert_eq!(
            term.active.images.values().next().unwrap().kitty_image_id,
            Some(7)
        );
    }

    #[test]
    fn kitty_cursor_advance_moves_the_view_then_scrolls_at_the_end_of_a_dec_page() {
        let with_page = || {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            let viewport = term.inner.viewport;
            crate::screen::activate_page_memory(&mut term.inner.active, &viewport, 72);
            term.process(b"AAA");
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
        assert_eq!(kitty.active.cursor.col, 1);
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
    fn kitty_scroll_crops_the_source_to_the_remaining_bands() {
        let pixels: Vec<_> = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]]
            .into_iter()
            .flat_map(|color| color.repeat(16))
            .collect();
        let payload = BASE64.encode(pixels);
        for region in ["\x1b[?1049h", "\x1b[2;4r\x1b[2;1H"] {
            let mut term = TestTerm::new(10, 4, 0, 16, 8);
            term.process(region.as_bytes());
            term.process(format!("\x1b_Ga=T,f=32,s=1,v=48,i=7,C=1,q=2;{payload}\x1b\\").as_bytes());
            term.process(b"\x1b[4;1H\n");
            let images = visible_images(&term);
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].display_height, 32);
            assert_eq!(images[0].image.height, 48);
            assert_eq!(images[0].clipped_top_px, 16);
            let pixels = images[0].image.frames[0].pixels.as_slice();
            assert_eq!(&pixels[64..68], &[0, 255, 0, 255]);
            assert_eq!(&pixels[128..132], &[0, 0, 255, 255]);
        }
    }

    #[test]
    fn kitty_unicode_placeholder_accepts_an_explicit_column_above_255() {
        let mut term = TestTerm::new(270, 4, 0, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=257,r=1,q=2;/wAA/w==\x1b\\");
        term.process("\x1b[1;257H\x1b[38;5;42m\u{10EEEE}\u{0305}\u{A8E6}".as_bytes());
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].clip_cell, Some((0, 256)));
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
        assert!(
            crate::lifecycle_ops::referenced_kitty_image_ids(term.active(), term.kitty_images())
                .contains(&1)
        );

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
