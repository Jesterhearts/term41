use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use config41::PermissionPolicy;
use image41::kitty::Compression;
use image41::kitty::DeleteSelector;
use image41::kitty::FeatureQuery;
use image41::kitty::ImageData;
use image41::kitty::ImageIdentity;
use image41::kitty::KittyAction;
use image41::kitty::KittyDeleteTarget;
use image41::kitty::KittyPacket;
use image41::kitty::KittyReply;
use image41::kitty::PlacementParams;
use image41::kitty::QuietMode;
use image41::kitty::TransmissionMedium;
use image41::kitty::TransmitParams;
use vte_mode41::C1Mode;

use self::deletion::handle_kitty_delete;
use self::deletion::reclaim_kitty_images;
use self::deletion::remove_detached_screen_placements;
use self::file::KittyFileAction;
use self::file::KittyFileRequests;
use self::file::decode_kitty_file_request;
use self::file::display_target;
use self::file::handle_file_request;
use self::file::make_file_request;
use self::placement::KittyPlacementAnchor;
use self::placement::commit_kitty_placement;
use self::placement::placement_anchor;
use self::placement::prepare_kitty_placement;
use self::placement::remove_kitty_physical_placement;
use self::spatial::SpatialDelete;
use self::upload::UploadAppendOutcome;
use self::upload::append_kitty_chunk_unlocked;
use self::upload::append_needs_unlocked_copy;
use crate::Screen;
use crate::TerminalLimits;
use crate::Viewport;
use crate::conformance;
use crate::dispatch::PendingApplication;
use crate::offload::OffloadJob;
use crate::processing::TerminalAccess;
use crate::protocol_state::TerminalImageState;
use crate::screen::placement::PlacementParent;
use crate::screen::placement::RelativePlacement;
use crate::screen::placement::VirtualAnchors;
use crate::screen::placement::screen_images;

pub(crate) mod animation;
mod deletion;
mod file;
pub(crate) mod iterm;
pub(crate) mod layout;
mod placement;
pub(crate) mod sixel;
mod spatial;
mod upload;

const MAX_CONTROL_BYTES: usize = 4096;

pub use self::file::KittyFilePolicyHandle;
pub use self::file::KittyFileRequest;
pub(crate) use self::file::PendingKittyFiles;
pub use self::file::PreparedKittyFile;
use self::file::apply_decoded_kitty_file;
pub(crate) use self::file::apply_kitty_file_with_access;
pub(crate) use self::file::deny_kitty_file_request;
#[cfg(feature = "native-session")]
pub(crate) use self::file::finish_kitty_file_frame;
pub(crate) use self::file::reject_kitty_file;
#[cfg(feature = "native-session")]
pub(crate) use self::file::start_kitty_file_with_access;
pub(crate) use self::iterm::handle_iterm_graphics;
pub use self::layout::ItermCellFit;
pub(crate) use self::sixel::SixelPlan;
pub(crate) use self::sixel::place_sixel_image;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CellDimensions {
    width: u32,
    height: u32,
}

impl CellDimensions {
    fn from_pane(pane: &crate::PaneCore) -> Self {
        Self {
            width: pane.metrics.cell_width,
            height: pane.metrics.cell_height,
        }
    }
}

#[derive(Clone, Copy)]
struct KittyFilePolicy {
    permission: PermissionPolicy,
    temporary_media: bool,
    generation: u64,
}

struct KittyTransmissionState<'a> {
    cursor_movement: config41::KittyCursorMovement,
    store: &'a mut image41::kitty::KittyImageStore,
    screen: &'a mut Screen,
    stash: &'a mut Screen,
    viewport: &'a Viewport,
    next_image_id: &'a mut u64,
    cell_size: CellDimensions,
    limits: TerminalLimits,
}

impl<'a> KittyTransmissionState<'a> {
    fn borrow(pane: &'a mut crate::PaneCore) -> Self {
        let cell_size = CellDimensions::from_pane(pane);
        Self {
            store: &mut pane.images.kitty_images,
            cursor_movement: pane.kitty_cursor_movement,
            screen: &mut pane.active,
            stash: &mut pane.stash,
            viewport: &pane.viewport,
            next_image_id: &mut pane.images.next_image_id,
            cell_size,
            limits: pane.protocol.limits,
        }
    }
}

struct AssembledKitty<'a> {
    action: KittyAction,
    reply: KittyReply,
    payload: Cow<'a, [u8]>,
}

impl AssembledKitty<'_> {
    fn from_packet(packet: KittyPacket) -> Option<Self> {
        Some(Self {
            action: packet.action.ok()?,
            reply: packet.reply,
            payload: Cow::Owned(packet.payload),
        })
    }
}

pub(crate) struct KittyDirectOffload {
    action: KittyAction,
    reply: KittyReply,
    payload: Vec<u8>,
    data: ImageData,
    payload_limit: usize,
    decode_limit: usize,
    c1_mode: C1Mode,
    revision: u64,
}

pub(crate) struct CompletedKittyDirectOffload {
    action: KittyAction,
    reply: KittyReply,
    decoded: KittyDecode,
    c1_mode: C1Mode,
    revision: u64,
}

impl KittyDirectOffload {
    fn with_payload(
        mut self,
        payload: Vec<u8>,
    ) -> Self {
        self.payload = payload;
        self
    }

    pub(crate) fn run(self) -> CompletedKittyDirectOffload {
        let decoded = image41::kitty::try_decode_payload_with_limits(
            &self.data,
            &self.payload,
            self.payload_limit,
            self.decode_limit,
        );
        // Drop the raw wire payload on the blocking thread; direct
        // transmissions only need the decoded pixels back on the parser thread.
        drop(self.payload);
        CompletedKittyDirectOffload {
            action: self.action,
            reply: self.reply,
            decoded,
            c1_mode: self.c1_mode,
            revision: self.revision,
        }
    }
}

pub(crate) struct KittyAutoApprovedOffload {
    request: KittyFileRequest,
    live_policy_generation: Arc<AtomicU64>,
}

pub(crate) struct CompletedKittyAutoApprovedOffload {
    request: KittyFileRequest,
    decoded: KittyDecode,
}

impl KittyAutoApprovedOffload {
    pub(crate) fn run(self) -> CompletedKittyAutoApprovedOffload {
        // Recheck policy before opening or unlinking temporary media so a
        // revocation while queued cannot perform file I/O.
        let decoded = if self.live_policy_generation.load(Ordering::Acquire)
            != self.request.policy_generation()
        {
            Err(image41::DecodeError::InvalidData)
        } else {
            decode_kitty_file_request(&self.request)
        };
        CompletedKittyAutoApprovedOffload {
            request: self.request,
            decoded,
        }
    }
}

pub(crate) fn handle_kitty_graphics(
    data: &[u8],
    access: &mut TerminalAccess<'_, '_>,
    effects: &mut crate::TerminalEffects,
) -> PendingApplication {
    let Some((parsed, payload)) = parse_apc_frame(data, access) else {
        return PendingApplication::None;
    };
    let terminal = access.pane();
    let c1_mode = terminal.modes.c1_mode;
    let pending_output = &mut effects.host_bytes;
    if let Ok(KittyAction::FeatureQuery(query)) = parsed.action {
        let permissions = &terminal.protocol.feature_permissions;
        let files = permissions.kitty_graphics_files != PermissionPolicy::Deny
            && query.medium().is_some_and(|medium| {
                unsupported_transmission(medium, permissions.kitty_graphics_temporary_media)
                    .is_none()
            });
        send_kitty_feature_reply(&parsed.reply, query, c1_mode, pending_output, files);
        return PendingApplication::None;
    }
    let Some(packet) = assemble_kitty_command(parsed, payload, access, c1_mode, pending_output)
    else {
        return PendingApplication::None;
    };
    let action = packet.action;
    let reply = packet.reply;
    if reply.image.conflicts()
        || action
            .image_data()
            .is_some_and(|data| data.compression == Compression::Unsupported)
    {
        send_kitty_response(
            &reply,
            reply.image.image_id,
            false,
            "EINVAL",
            c1_mode,
            pending_output,
        );
        return PendingApplication::None;
    }

    if let Some(offload) = prepare_direct_decode_offload(action, reply, c1_mode, access.pane()) {
        let payload = match packet.payload {
            Cow::Owned(vec) => vec,
            Cow::Borrowed(slice) if slice.len() > crate::processing::PARSE_SLICE => {
                let Some(copied) = access.unlocked_unchanged(
                    |pane| pane.images.kitty_upload.revision,
                    || slice.to_vec(),
                ) else {
                    return PendingApplication::None;
                };
                copied
            }
            Cow::Borrowed(slice) => slice.to_vec(),
        };
        return PendingApplication::Offload(Box::new(OffloadJob::KittyDirectDecode(
            offload.with_payload(payload),
        )));
    }
    match dispatch_kitty_command(
        action,
        &reply,
        &packet.payload,
        Err(image41::DecodeError::InvalidData),
        access,
        c1_mode,
        effects,
    ) {
        Some(offload) => PendingApplication::Offload(offload),
        None => PendingApplication::None,
    }
}

pub(crate) fn complete_kitty_direct_decode(
    access: &mut TerminalAccess<'_, '_>,
    completed: CompletedKittyDirectOffload,
    effects: &mut crate::TerminalEffects,
) -> PendingApplication {
    if access.pane().images.kitty_upload.revision != completed.revision {
        return PendingApplication::None;
    }
    match dispatch_kitty_command(
        completed.action,
        &completed.reply,
        &[],
        completed.decoded,
        access,
        completed.c1_mode,
        effects,
    ) {
        Some(offload) => PendingApplication::Offload(offload),
        None => PendingApplication::None,
    }
}

fn parse_apc_frame<'a>(
    data: &'a [u8],
    access: &mut TerminalAccess<'_, '_>,
) -> Option<(KittyPacket, &'a [u8])> {
    let control = data.strip_prefix(b"G")?;

    // Limit work on a missing separator. A rejected chunk cannot be
    // skipped without invalidating the rest of its upload.
    let Some((control, separator)) = kitty_control(control) else {
        access.pane().images.cancel_kitty_upload();
        return None;
    };
    let parsed = image41::kitty::parse_command(control);
    let payload = separator.map_or(&[][..], |separator| &data[separator + 2..]);
    Some((parsed, payload))
}

fn prepare_direct_decode_offload(
    action: KittyAction,
    reply: KittyReply,
    c1_mode: C1Mode,
    terminal: &crate::PaneCore,
) -> Option<KittyDirectOffload> {
    let data = action
        .image_data()
        .filter(|data| data.medium == TransmissionMedium::Direct)?;
    let limits = terminal.protocol.limits;
    let placement = match action {
        KittyAction::Transmit(params) => params.placement,
        _ => None,
    };
    let can_decode = match action {
        KittyAction::TransmitFrame(_) => {
            animation::existing_image_id(reply.image, &terminal.images.kitty_images).is_ok()
        }
        _ => placement.is_none_or(|placement| {
            placement_anchor(
                &placement,
                &terminal.active,
                &terminal.viewport,
                &terminal.images.kitty_images,
            )
            .is_ok()
        }),
    };
    can_decode.then(|| KittyDirectOffload {
        action,
        reply,
        payload: Vec::new(),
        data,
        payload_limit: limits.kitty_graphics_payload_bytes,
        decode_limit: kitty_decode_limit(placement, reply.image, limits),
        c1_mode,
        revision: terminal.images.kitty_upload.revision,
    })
}

fn dispatch_kitty_command(
    action: KittyAction,
    reply: &KittyReply,
    payload: &[u8],
    decoded: KittyDecode,
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    effects: &mut crate::TerminalEffects,
) -> Option<Box<OffloadJob>> {
    let (terminal, views) = access.parts();
    let pending_output = &mut effects.host_bytes;
    let limits = terminal.protocol.limits;
    let file_policy = KittyFilePolicy {
        permission: terminal.protocol.feature_permissions.kitty_graphics_files,
        temporary_media: terminal
            .protocol
            .feature_permissions
            .kitty_graphics_temporary_media,
        generation: terminal.protocol.kitty_file_policy_generation(),
    };
    let live_policy_generation = Arc::clone(&terminal.protocol.kitty_file_policy_generation);
    let mut auto_approved = Vec::new();
    let mut file_requests = KittyFileRequests {
        pending: if file_policy.permission == PermissionPolicy::Allow {
            &mut auto_approved
        } else {
            &mut effects.kitty_file_requests
        },
        denials: terminal
            .host_reports
            .defer_kitty_file_denials
            .then(|| effects.kitty_file_denials.get_or_insert_default()),
    };
    let preserve_reading = !matches!(
        action,
        KittyAction::ControlAnimation(_)
            | KittyAction::ComposeFrame(_)
            | KittyAction::TransmitFrame(_)
    );
    let mut reading_positions = if preserve_reading {
        crate::snapshot_dirty::ReadingAnchors::capture(terminal, views)
    } else {
        crate::snapshot_dirty::ReadingAnchors::None
    };
    match action {
        KittyAction::ControlAnimation(params) => {
            animation::handle_control(reply, &params, access, c1_mode, pending_output);
            return None;
        }
        KittyAction::ComposeFrame(params) => {
            return animation::handle_composition(reply, &params, access, c1_mode, pending_output);
        }
        KittyAction::TransmitFrame(params) => {
            let frame_offload = animation::handle_frame(
                reply,
                params,
                payload,
                decoded,
                access,
                c1_mode,
                pending_output,
                limits,
                &mut file_requests,
                file_policy,
            );
            return frame_offload
                .or_else(|| auto_approved_offload(auto_approved, live_policy_generation));
        }
        KittyAction::Query(data) => handle_kitty_query(
            reply,
            data,
            payload,
            decoded,
            c1_mode,
            pending_output,
            limits,
            &mut file_requests,
            file_policy,
        ),
        KittyAction::Transmit(params) => {
            let cell_size = CellDimensions::from_pane(terminal);
            let screen_epoch = terminal.images.screen_epoch;
            let request_start = file_requests.pending.len();
            let previous_identity =
                file::replacement_identity(&terminal.images.kitty_images, reply.image);
            handle_kitty_transmit(
                reply,
                params,
                payload,
                decoded,
                KittyTransmissionState::borrow(terminal),
                c1_mode,
                pending_output,
                &mut file_requests,
                file_policy,
                screen_epoch,
            );
            file::record_file_requests(
                &mut terminal.images,
                cell_size,
                reply.image,
                params,
                previous_identity,
                &mut file_requests.pending[request_start..],
            );
        }
        KittyAction::Place(placement) => {
            let store = &terminal.images.kitty_images;
            let replaced_virtual = (!placement.virtual_placement && placement.placement_id != 0)
                .then(|| store.resolve_existing_id(reply.image))
                .flatten()
                .filter(|&id| {
                    store
                        .virtual_placement(id, placement.placement_id)
                        .is_some()
                });
            handle_kitty_place(
                reply,
                &placement,
                KittyTransmissionState::borrow(terminal),
                c1_mode,
                pending_output,
            );
            let store = &mut terminal.images.kitty_images;
            if replaced_virtual.is_some_and(|id| {
                store
                    .virtual_placement(id, placement.placement_id)
                    .is_none()
            }) {
                remove_detached_screen_placements(&mut terminal.stash, store);
            }
        }
        KittyAction::Delete(target) => {
            delete_kitty_command(terminal, target, CellDimensions::from_pane(terminal));
        }
        KittyAction::FeatureQuery(_) | KittyAction::Unsupported => {}
    }
    reading_positions.restore(terminal, views);
    auto_approved_offload(auto_approved, live_policy_generation)
}

struct SpatialPlacementDelete {
    spatial: SpatialDelete,
    cell_size: CellDimensions,
    virtual_anchors: VirtualAnchors,
    rendered_base: usize,
}

fn prepare_spatial_delete(
    spatial: SpatialDelete,
    screen: &Screen,
    viewport: &Viewport,
    images: &TerminalImageState,
    cell_size: CellDimensions,
) -> SpatialPlacementDelete {
    let index = images.kitty_images.placement_index();
    let pending = file::pending_virtual_parents(images, screen, &index);
    let virtual_anchors = screen_images::virtual_placement_anchors_with_pending(
        screen,
        viewport.cols,
        &index,
        pending,
    );
    SpatialPlacementDelete {
        spatial,
        cell_size,
        virtual_anchors,
        rendered_base: screen_images::image_active_rendered_base(screen),
    }
}

fn delete_kitty_command(
    terminal: &mut crate::PaneCore,
    target: KittyDeleteTarget,
    cell_size: CellDimensions,
) {
    let screen = &mut terminal.active;
    let images = &mut terminal.images;
    let viewport = &terminal.viewport;
    let spatial = if let DeleteSelector::Spatial(selector) = target.selector {
        let Some(spatial) = SpatialDelete::from_selector(selector, screen, viewport) else {
            return;
        };
        Some(prepare_spatial_delete(
            spatial, screen, viewport, images, cell_size,
        ))
    } else {
        None
    };
    if let Some(spatial) = &spatial {
        file::record_spatial_delete(images, screen, spatial);
    } else {
        file::invalidate_deleted_file_requests(images, target);
    }
    handle_kitty_delete(
        target,
        screen,
        &mut terminal.stash,
        &mut images.kitty_images,
        spatial.as_ref(),
    );
}

pub(crate) fn erase_visible_kitty_placements(
    images: &mut TerminalImageState,
    screen: &mut Screen,
    viewport: &Viewport,
    cell_size: (u32, u32),
) {
    let spatial = prepare_spatial_delete(
        SpatialDelete::visible(screen, viewport),
        screen,
        viewport,
        images,
        CellDimensions {
            width: cell_size.0,
            height: cell_size.1,
        },
    );
    file::record_spatial_delete(images, screen, &spatial);
    if screen
        .images
        .values()
        .any(crate::PlacedImage::is_kitty_placement)
    {
        deletion::delete_spatial_placements(screen, &images.kitty_images, &spatial);
        remove_detached_screen_placements(screen, &images.kitty_images);
    }
}

fn kitty_control(control: &[u8]) -> Option<(&[u8], Option<usize>)> {
    let separator = control
        .iter()
        .take(MAX_CONTROL_BYTES + 1)
        .position(|&b| b == b';');
    let end = separator.unwrap_or(control.len());
    (end <= MAX_CONTROL_BYTES).then(|| (&control[..end], separator))
}

pub(crate) fn receiving_kitty_continuation(
    bytes: &[u8],
    first: &KittyPacket,
) -> bool {
    bytes
        .strip_prefix(b"G")
        .and_then(kitty_control)
        .is_some_and(|(control, _)| {
            image41::kitty::parse_command(control).continues_transmission(first)
        })
}

fn assemble_kitty_command<'a>(
    parsed: KittyPacket,
    payload: &'a [u8],
    access: &mut TerminalAccess<'_, '_>,
    c1_mode: C1Mode,
    output: &mut Vec<u8>,
) -> Option<AssembledKitty<'a>> {
    let terminal = access.pane();
    let limit = terminal.protocol.limits.kitty_graphics_payload_bytes;
    let images = &mut terminal.images;
    let Ok(action) = parsed.action else {
        images.cancel_kitty_upload();
        send_kitty_response(
            &parsed.reply,
            parsed.reply.image.image_id,
            false,
            "EINVAL",
            c1_mode,
            output,
        );
        return None;
    };
    if matches!(action, KittyAction::Delete(_)) {
        images.cancel_kitty_upload();
        return Some(AssembledKitty {
            action,
            reply: parsed.reply,
            payload: Cow::Borrowed(payload),
        });
    }

    let chunks = &mut images.kitty_chunked;
    chunks.discard_interrupted_transmission(&parsed);
    let total = chunks.payload.len().saturating_add(payload.len());
    if total > limit {
        let mut response = chunks.cmd.as_ref().unwrap_or(&parsed).reply;
        if parsed.reply.quiet != QuietMode::Normal {
            response.quiet = parsed.reply.quiet;
        }
        send_kitty_response(
            &response,
            response.image.image_id,
            false,
            "ENOSPC",
            c1_mode,
            output,
        );
        images.cancel_kitty_upload();
        return None;
    }

    images.kitty_upload.update(parsed.more);
    if chunks.cmd.is_none() && !parsed.more {
        return Some(AssembledKitty {
            action,
            reply: parsed.reply,
            payload: Cow::Borrowed(payload),
        });
    }
    if !append_needs_unlocked_copy(
        payload.len(),
        chunks.payload.len(),
        chunks.payload.capacity(),
    ) {
        return chunks
            .feed_slice(parsed, payload, limit)
            .ok()
            .flatten()
            .and_then(AssembledKitty::from_packet);
    }

    match append_kitty_chunk_unlocked(access, parsed, payload, total, limit) {
        UploadAppendOutcome::Complete(command) => command.and_then(AssembledKitty::from_packet),
        UploadAppendOutcome::Rejected(response) => {
            send_kitty_response(
                &response,
                response.image.image_id,
                false,
                "ENOSPC",
                c1_mode,
                output,
            );
            None
        }
        UploadAppendOutcome::Discarded => None,
    }
}

fn auto_approved_offload(
    mut requests: Vec<KittyFileRequest>,
    live_policy_generation: Arc<AtomicU64>,
) -> Option<Box<OffloadJob>> {
    debug_assert!(requests.len() <= 1);
    let request = requests.pop()?;
    Some(Box::new(OffloadJob::KittyAutoApprovedFile(
        KittyAutoApprovedOffload {
            request,
            live_policy_generation,
        },
    )))
}

pub(crate) fn complete_kitty_auto_approved(
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    completed: CompletedKittyAutoApprovedOffload,
    pending_output: &mut Vec<u8>,
) -> Option<Box<OffloadJob>> {
    apply_decoded_kitty_file(access, completed.request, completed.decoded, pending_output)
        .map(|frame_offload| Box::new(OffloadJob::KittyFrameRender(frame_offload)))
}

fn unsupported_transmission(
    medium: TransmissionMedium,
    temporary_media: bool,
) -> Option<&'static str> {
    let disabled = medium.is_file() && !cfg!(feature = "file-media");
    let temporary_disabled = medium.is_temporary()
        && !(temporary_media && image41::kitty::TEMPORARY_FILE_TRANSMISSION_SUPPORTED);
    (disabled || temporary_disabled).then_some("ENOTSUP")
}

fn store_kitty_image(
    store: &mut image41::kitty::KittyImageStore,
    identity: ImageIdentity,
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
        let mut referenced = screen_images::referenced_kitty_image_ids(screen, store);
        referenced.extend(screen_images::referenced_kitty_image_ids(stash, store));
        protected.extend(store.resolve_existing_id(identity));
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
        store.publish_transmission_number(identity, id);
    }
    result
}

pub(crate) type KittyDecode = Result<image41::DecodedImage, image41::DecodeError>;

fn kitty_decode_error(error: image41::DecodeError) -> &'static str {
    match error {
        image41::DecodeError::BudgetExceeded => "ENOMEM: out of memory",
        image41::DecodeError::InvalidData => "EINVAL: invalid data",
    }
}

fn kitty_decode_limit(
    placement: Option<PlacementParams>,
    identity: ImageIdentity,
    limits: TerminalLimits,
) -> usize {
    if identity == ImageIdentity::default()
        && placement.is_some_and(|placement| !placement.virtual_placement)
    {
        limits.inline_graphics_decoded_bytes
    } else {
        limits.kitty_graphics_storage_bytes
    }
}

fn store_kitty_virtual_placement(
    store: &mut image41::kitty::KittyImageStore,
    screens: [&mut Screen; 2],
    cmd: &PlacementParams,
    kitty_image_id: u32,
    cell_size: CellDimensions,
) -> Result<(), &'static str> {
    let image = store.get(kitty_image_id).ok_or("ENOENT")?;
    validate_virtual_placement(image, cmd, kitty_image_id, cell_size)?;
    store
        .store_virtual_placement(kitty_image_id, cmd)
        .map_err(|_| "ENOSPC")?;
    if cmd.placement_id != 0 {
        for screen in screens {
            remove_kitty_physical_placement(screen, kitty_image_id, cmd.placement_id);
            remove_detached_screen_placements(screen, store);
        }
    }
    Ok(())
}

fn validate_virtual_placement(
    image: &image41::DecodedImage,
    cmd: &PlacementParams,
    image_id: u32,
    cell_size: CellDimensions,
) -> Result<(), &'static str> {
    if image_id == 0 || cmd.parent_image_id != 0 || cmd.parent_placement_id != 0 {
        return Err("EINVAL");
    }
    let [_, _, width, height] = image41::kitty::source_rect(image, cmd.source_rect);
    layout::kitty_image_layout(
        (width, height),
        (cmd.columns, cmd.rows),
        (cell_size.width, cell_size.height),
        (cmd.cell_x_offset, cmd.cell_y_offset),
    )
    .ok_or("EINVAL")?;
    Ok(())
}

fn transmit_kitty_placement(
    image: image41::DecodedImage,
    cmd: &PlacementParams,
    identity: ImageIdentity,
    id: u32,
    anchor: Option<KittyPlacementAnchor>,
    state: KittyTransmissionState<'_>,
) -> Result<(), &'static str> {
    let KittyTransmissionState {
        store,
        screen,
        stash,
        viewport,
        next_image_id,
        cell_size,
        limits,
        ..
    } = state;
    if cmd.virtual_placement {
        validate_virtual_placement(&image, cmd, id, cell_size)?;
        if !store.can_add_virtual_after_transmit(id) {
            return Err("ENOSPC");
        }
        store_kitty_image(
            store,
            identity,
            id,
            image,
            limits,
            screen,
            stash,
            HashSet::new(),
        )?;
        // The store holds fewer placements after replacing the old root.
        return store.store_virtual_placement(id, cmd).map_err(|_| "ENOSPC");
    }

    let prepared = prepare_kitty_placement(
        &image,
        cmd,
        id,
        store,
        screen,
        cell_size,
        anchor.ok_or("EINVAL")?,
        limits.inline_graphics_decoded_bytes,
        (id != 0).then_some(&*stash),
    )?;
    let protected = placement_parent_images(screen, prepared.relative_to())?;
    if id != 0 && protected.contains(&id) {
        return Err("ENOPARENT");
    }
    // Replacing the stored image removes its old placements and creates a new
    // generation.
    store_kitty_image(store, identity, id, image, limits, screen, stash, protected)?;
    commit_kitty_placement(
        prepared,
        store,
        screen,
        viewport,
        next_image_id,
        state.cursor_movement,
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
                images.extend(parent.shared_kitty_image_id());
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

fn send_kitty_response(
    reply: &KittyReply,
    image_id: u32,
    ok: bool,
    message: &str,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    if reply.quiet == QuietMode::Silent
        || (reply.image == ImageIdentity::default() && !reply.malformed_image_identity)
        || (reply.quiet == QuietMode::ErrorsOnly && ok)
    {
        return;
    }
    let status = if ok { "OK" } else { message };
    let image_number = if reply.image.image_number != 0 {
        format!(",I={}", reply.image.image_number)
    } else {
        String::new()
    };
    let placement = if reply.placement_id != 0 && image_id != 0 {
        format!(",p={}", reply.placement_id)
    } else {
        String::new()
    };
    let frame = reply
        .frame_number
        .filter(|&number| number != 0)
        .map(|number| format!(",r={number}"))
        .unwrap_or_default();
    conformance::write_apc(
        pending_output,
        c1_mode,
        format_args!("Gi={image_id}{image_number}{placement}{frame};{status}"),
    );
}

fn send_kitty_feature_reply(
    reply: &KittyReply,
    query: FeatureQuery,
    c1_mode: C1Mode,
    output: &mut Vec<u8>,
    files: bool,
) {
    if reply.image.image_id == 0
        || reply.image.image_number != 0
        || reply.quiet != QuietMode::Normal
    {
        return;
    }
    let mut options = format!("Gi={}", reply.image.image_id);
    query.write_options(&mut options, files);
    conformance::write_apc(output, c1_mode, format_args!("{options};OK"));
}

fn handle_kitty_query(
    reply: &KittyReply,
    data: ImageData,
    payload: &[u8],
    decoded: KittyDecode,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    limits: TerminalLimits,
    file_requests: &mut KittyFileRequests<'_>,
    file_policy: KittyFilePolicy,
) {
    let id = reply.image.image_id;
    if let Some(message) = unsupported_transmission(data.medium, file_policy.temporary_media) {
        send_kitty_response(reply, id, false, message, c1_mode, pending_output);
        return;
    }
    match make_file_request(
        reply,
        payload,
        KittyFileAction::Query(data),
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
            return;
        }
        Ok(None) => {}
        Err(message) => {
            send_kitty_response(reply, id, false, message, c1_mode, pending_output);
            return;
        }
    }
    match decoded {
        Ok(_) => send_kitty_response(reply, id, true, "", c1_mode, pending_output),
        Err(error) => send_kitty_response(
            reply,
            id,
            false,
            kitty_decode_error(error),
            c1_mode,
            pending_output,
        ),
    }
}

fn handle_kitty_transmit(
    reply: &KittyReply,
    params: TransmitParams,
    payload: &[u8],
    decoded: KittyDecode,
    state: KittyTransmissionState<'_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
    file_requests: &mut KittyFileRequests<'_>,
    file_policy: KittyFilePolicy,
    screen_epoch: u64,
) {
    if let Some(message) = unsupported_transmission(params.data.medium, file_policy.temporary_media)
    {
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
    let target = params
        .placement
        .map(|placement| {
            display_target(
                screen_epoch,
                reply.image,
                &placement,
                state.screen,
                state.viewport,
                state.store,
            )
        })
        .transpose();
    let anchor = match target.and_then(|target| {
        let anchor = target.as_ref().and_then(|target| target.anchor);
        if !params.data.medium.is_file() {
            return Ok((None, anchor));
        }
        let action = KittyFileAction::Transmit {
            params,
            target: target.map(std::sync::Arc::new),
        };
        Ok((
            make_file_request(
                reply,
                payload,
                action,
                c1_mode,
                state.limits,
                file_policy.generation,
            )?,
            anchor,
        ))
    }) {
        Ok((Some(request), _)) => {
            handle_file_request(
                request,
                file_policy.permission,
                pending_output,
                file_requests,
            );
            return;
        }
        Ok((None, anchor)) => anchor,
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
    finish_kitty_transmission(
        reply,
        params.placement,
        decoded,
        anchor,
        state,
        c1_mode,
        pending_output,
    );
}

fn finish_kitty_transmission(
    reply: &KittyReply,
    placement: Option<PlacementParams>,
    decoded: KittyDecode,
    anchor: Option<KittyPlacementAnchor>,
    state: KittyTransmissionState<'_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let id = state.store.resolve_transmission_id(reply.image);
    let result = match (decoded, placement) {
        (Ok(image), Some(placement)) => {
            transmit_kitty_placement(image, &placement, reply.image, id, anchor, state)
        }
        (Ok(image), None) => store_kitty_image(
            state.store,
            reply.image,
            id,
            image,
            state.limits,
            state.screen,
            state.stash,
            HashSet::new(),
        ),
        (Err(error), _) => Err(kitty_decode_error(error)),
    };
    match result {
        Ok(()) => send_kitty_response(reply, id, true, "", c1_mode, pending_output),
        Err(message) => send_kitty_response(reply, id, false, message, c1_mode, pending_output),
    }
}

fn handle_kitty_place(
    reply: &KittyReply,
    cmd: &PlacementParams,
    state: KittyTransmissionState<'_>,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let KittyTransmissionState {
        store,
        screen,
        stash,
        viewport,
        next_image_id,
        cell_size,
        limits,
        ..
    } = state;
    let Some(id) = store.resolve_existing_id(reply.image) else {
        send_kitty_response(
            reply,
            reply.image.image_id,
            false,
            "ENOENT: image not found",
            c1_mode,
            pending_output,
        );
        return;
    };
    let result = if cmd.virtual_placement {
        store_kitty_virtual_placement(store, [screen, stash], cmd, id, cell_size)
    } else if let Some(image) = store.get(id) {
        let prepared = placement_anchor(cmd, screen, viewport, store).and_then(|anchor| {
            prepare_kitty_placement(
                image,
                cmd,
                id,
                store,
                screen,
                cell_size,
                anchor,
                limits.inline_graphics_decoded_bytes,
                None,
            )
        });
        prepared.map(|placement| {
            commit_kitty_placement(
                placement,
                store,
                screen,
                viewport,
                next_image_id,
                state.cursor_movement,
            )
        })
    } else {
        Err("ENOENT: image not found")
    };
    match result {
        Ok(()) => send_kitty_response(reply, id, true, "", c1_mode, pending_output),
        Err(message) => send_kitty_response(reply, id, false, message, c1_mode, pending_output),
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use config41::TerminalLimits;
    use utils41::Instant;

    use super::sixel;
    use crate::screen::placement::screen_images;
    use crate::settings;
    use crate::test_support::TestTerm;

    #[test]
    fn text_after_apc_bell_stays_in_the_string_until_st() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_unknown\x07hidden");
        assert_eq!(term.pane.active.cursor.col, 0);
        term.process(b"\x1b");
        term.process(b"\\X");
        assert_eq!(term.pane.active.cursor.col, 1);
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
        term.pane.protocol.limits.kitty_graphics_payload_bytes = 8;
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
    fn replacing_an_image_can_reuse_its_placement_budget() {
        for switch_screens in [false, true] {
            let mut term = TestTerm::new_80x24();
            term.pane.protocol.limits.inline_graphics_decoded_bytes =
                crate::screen::placement::PlacementCharge::BYTES;
            if switch_screens {
                term.process(b"\x1b[?47h");
            }
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,C=1;/wAA/w==\x1b\\");
            assert!(term.take_pending_output().ends_with(b";OK\x1b\\"));
            if switch_screens {
                term.process(b"\x1b[?47l");
                assert_eq!(term.pane.stash.images.len(), 1);
            }
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=47,C=1;AP8A/w==\x1b\\");
            assert!(term.take_pending_output().ends_with(b";OK\x1b\\"));
            assert_eq!(visible_images(&term).len(), 1);
            assert!(term.pane.stash.images.is_empty());
            assert_eq!(
                term.kitty_images().get(47).unwrap().frames[0].pixels,
                [0, 255, 0, 255]
            );
        }
    }

    #[test]
    fn kitty_distinguishes_pixel_budget_from_invalid_data_and_missing_images() {
        let mut term = TestTerm::new_80x24();
        for limit in [0, 3] {
            term.pane.protocol.limits.kitty_graphics_storage_bytes = limit;
            term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7;/wAA/w==\x1b\\");
            term.process(b"\x1b_Ga=q,f=24,s=1,v=1,i=7;/wAA\x1b\\");
            term.process(b"\x1b_Ga=p,i=7\x1b\\");
            assert_eq!(
                term.take_pending_output(),
                b"\x1b_Gi=7;ENOMEM: out of memory\x1b\\\x1b_Gi=7;ENOMEM: out of memory\x1b\\\x1b_Gi=7;ENOENT: image not found\x1b\\"
            );
        }
        term.pane.protocol.limits.kitty_graphics_storage_bytes = 4;
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7;/wAA\x1b\\");
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7;/wAA/w==\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=7;EINVAL: invalid data\x1b\\\x1b_Gi=7;OK\x1b\\"
        );
    }

    #[test]
    fn anonymous_kitty_display_does_not_use_the_reusable_storage_budget() {
        let mut term = TestTerm::new_80x24();
        term.pane.protocol.limits.kitty_graphics_storage_bytes = 0;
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
    fn kitty_dispatch_rejects_conflicting_ids_before_querying_or_placing() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=47,q=2;AAAA/w==\x1b\\");
        term.process(b"\x1b_Ga=q,t=s,i=47,I=9;AAAA\x1b\\");
        term.process(b"\x1b_Ga=p,i=47,I=9,p=7,C=1\x1b\\");

        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=47,I=9;EINVAL\x1b\\\x1b_Gi=47,I=9,p=7;EINVAL\x1b\\"
        );
        assert!(visible_images(&term).is_empty());
    }

    #[test]
    fn malformed_kitty_image_identities_preserve_stored_images_and_placements() {
        let mut term = TestTerm::new_80x24();
        for identity in ["i=7", "i=4294967295", "I=42", "I=4294967295"] {
            term.process(
                format!("\x1b_Ga=T,f=32,s=1,v=1,{identity},U=1,p=9,c=1,r=1,q=2;AAAA/w==\x1b\\")
                    .as_bytes(),
            );
        }
        let snapshot = |term: &TestTerm| {
            let store = term.kitty_images();
            ["i=7", "i=4294967295", "I=42", "I=4294967295"].map(|identity| {
                let cmd = image41::kitty::parse_command(identity.as_bytes());
                let id = store.resolve_existing_id(cmd.reply.image).unwrap();
                let placement = store.virtual_placement(id, 9).unwrap();
                (
                    id,
                    store.get(id).unwrap().frames[0].pixels.clone(),
                    store.image_generation(id),
                    placement.identity,
                    placement.generation,
                )
            })
        };
        let before = snapshot(&term);
        for identity in ["i=7x", "i=4294967296", "I=42x", "I=4294967296"] {
            term.process(
                format!("\x1b_Ga=T,f=32,s=1,v=1,{identity},U=1,p=9,c=2,r=1;/wAA/w==\x1b\\")
                    .as_bytes(),
            );
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=0;EINVAL\x1b\\");
            assert_eq!(snapshot(&term), before, "{identity}");
        }
    }

    #[test]
    fn oversized_control_data_cancels_the_previous_kitty_upload() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\");
        term.process(format!("\x1b_G{};/w==\x1b\\", "x".repeat(4097)).as_bytes());
        term.process(b"\x1b_Gm=0;/w==\x1b\\");
        assert!(term.kitty_images().get(7).is_none());
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=8;AP8A/w==\x1b\\");
        assert_eq!(
            term.kitty_images().get(8).unwrap().frames[0].pixels,
            [0, 255, 0, 255]
        );
    }

    #[test]
    fn malformed_kitty_image_id_cannot_attach_continuations_to_an_older_upload() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\");
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7x,m=1;/wAA\x1b\\");
        term.process(b"\x1b_Gm=0;/w==\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=0;EINVAL\x1b\\");
        assert!(term.kitty_images().get(7).is_none());
    }

    #[test]
    fn malformed_kitty_commands_interrupt_uploads_and_keep_their_error_ids() {
        for command in ["a=display", "a=d,d=I,p=4x", "a=t,t=t,S=broken"] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\");
            term.process(format!("\x1b_G{command},i=13,I=19,p=4\x1b\\").as_bytes());
            term.process(b"\x1b_Gm=0;/w==\x1b\\");
            assert_eq!(
                term.take_pending_output(),
                b"\x1b_Gi=13,I=19,p=4;EINVAL\x1b\\"
            );
            assert!(term.kitty_images().get(7).is_none(), "{command}");
        }
    }

    #[test]
    fn kitty_feature_queries_report_options_for_the_requested_action() {
        let mut term = TestTerm::new_80x24();
        for (keys, options) in [
            (
                "e=f,f=24,o=z,s=8,v=9,r=2,c=4,x=1,y=3,X=1,Y=255,z=-10",
                "e=f,f=24,o=z,s=8,v=9,r=2,c=4,x=1,y=3,X=1,Y=255,z=-10",
            ),
            ("e=f,f=32,t=d,c=0,z=0,X=2", "e=f"),
            ("e=a,s=2,r=3,c=4,v=1,z=48", "e=a,s=2,r=3,c=4,v=1,z=48"),
            ("e=a,s=3,v=4294967295,z=-1", "e=a,s=3,v=4294967295,z=-1"),
            ("e=a,s=4,r=0,c=0,v=0,z=0,X=1", "e=a"),
            (
                "e=c,r=7,c=9,x=1,y=3,w=23,h=27,X=4,Y=8,C=1",
                "e=c,r=7,c=9,x=1,y=3,w=23,h=27,X=4,Y=8,C=1",
            ),
            ("e=c,r=0,c=0,w=0,h=0,C=2,z=12", "e=c"),
            ("e=p,p=7,c=2,r=3,X=1,z=-4", "e=p,p=7,c=2,r=3,X=1,z=-4"),
            ("e=T,f=24,s=2,v=3,c=4,S=6,O=1", "e=T,f=24,s=2,v=3,c=4"),
            ("e=d,d=N", "e=d,d=N"),
            ("e=d,d=Q,x=3,y=2,z=-4", "e=d,d=Q,x=3,y=2,z=-4"),
            ("e=d,d=a,x=3,y=2,z=-4", "e=d"),
            ("e=d,d=k", "e=d"),
        ] {
            term.process(format!("\x1b_Ga=q,i=13,{keys}\x1b\\").as_bytes());
            assert_eq!(
                term.take_pending_output(),
                format!("\x1b_Gi=13,{options};OK\x1b\\").as_bytes(),
            );
        }
        assert!(term.effects.kitty_file_requests.is_empty());
        assert!(term.kitty_images().get(13).is_none());
    }

    #[test]
    fn kitty_feature_queries_leave_pending_uploads_intact() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\");
        term.process(b"\x1b_Ga=q,e=T,i=13\x1b\\");
        term.process(b"\x1b_Gm=0;/w==\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=13,e=T;OK\x1b\\\x1b_Gi=7;OK\x1b\\"
        );
        assert_eq!(
            term.kitty_images().get(7).unwrap().frames[0].pixels,
            [255, 0, 0, 255]
        );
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

    pub(super) fn kitty_virtual_rgba(
        image_id: u32,
        rgba: &[u8],
    ) -> Vec<u8> {
        let payload = BASE64.encode(rgba);
        format!("\x1b_Ga=T,f=32,s=2,v=1,i={image_id},U=1,c=1,r=1;{payload}\x1b\\").into_bytes()
    }

    pub(super) fn kitty_placeholder(image_id: u8) -> String {
        format!("\x1b[38;5;{image_id}m\u{10EEEE}\u{0305}\u{0305}\x1b[39m")
    }

    pub(super) fn visible_images(term: &TestTerm) -> Vec<crate::VisibleImage> {
        crate::view::visible_images(
            &term.inner.pane.active,
            &term.inner.pane.viewport,
            term.inner.viewport_offset(),
            term.inner.cell_height(),
            term.inner.cell_width(),
            &term.inner.pane.images.kitty_images,
            &term.inner.pane.colors.palette,
            Instant::now(),
        )
        .collect()
    }

    #[test]
    fn kitty_shared_memory_query_is_disabled_by_default() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b_Ga=q,t=s,i=7;AAAA\x1b\\");

        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOTSUP\x1b\\");
    }

    #[test]
    fn file_media_feature_queries_follow_build_and_permission_settings() {
        let mut term = TestTerm::new_80x24();
        for medium in ['f', 's', 't'] {
            let query = format!("\x1b_Ga=q,e=T,i=7,t={medium},S=4,O=1\x1b\\");
            for (enabled, policy) in [
                (false, config41::PermissionPolicy::Allow),
                (true, config41::PermissionPolicy::Deny),
                (true, config41::PermissionPolicy::Ask),
            ] {
                let permissions = &mut term.pane.protocol.feature_permissions;
                permissions.kitty_graphics_temporary_media = enabled;
                permissions.kitty_graphics_files = policy;
                term.process(query.as_bytes());
                let supported = cfg!(feature = "file-media")
                    && policy != config41::PermissionPolicy::Deny
                    && (medium == 'f'
                        || (enabled && image41::kitty::TEMPORARY_FILE_TRANSMISSION_SUPPORTED));
                let option = if supported {
                    format!(",t={medium},S=4,O=1")
                } else {
                    String::new()
                };
                assert_eq!(
                    term.take_pending_output(),
                    format!("\x1b_Gi=7,e=T{option};OK\x1b\\").as_bytes()
                );
            }
        }
        assert!(term.effects.kitty_file_requests.is_empty());
    }

    #[cfg(all(feature = "native-session", not(feature = "file-media")))]
    #[test]
    fn kitty_file_media_without_decoder_is_unavailable_before_permission() {
        let mut term = TestTerm::new_80x24();
        term.pane.protocol.feature_permissions.kitty_graphics_files =
            config41::PermissionPolicy::Ask;
        term.process(b"\x1b_Ga=t,i=7,s=1,v=1,q=2;/wAA/w==\x1b\\");

        for action in ['T', 't', 'f'] {
            term.process(format!("\x1b_Ga=q,e={action},i=7,t=f,S=4,O=1\x1b\\").as_bytes());
            assert_eq!(
                term.take_pending_output(),
                format!("\x1b_Gi=7,e={action};OK\x1b\\").as_bytes()
            );
        }
        for action in ['q', 'T', 't', 'f'] {
            term.process(format!("\x1b_Ga={action},i=7,t=f,s=1,v=1;L3Rlc3Q=\x1b\\").as_bytes());
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOTSUP\x1b\\");
            assert!(term.effects.kitty_file_requests.is_empty());
        }
    }

    #[test]
    fn malformed_temporary_transfers_never_reach_the_host() {
        let mut term = TestTerm::new_80x24();
        term.pane
            .protocol
            .feature_permissions
            .kitty_graphics_temporary_media = true;
        for params in [
            "t=shm",
            "t=t,t=s",
            "t=s,O=-1",
            "t=s,S=4294967296",
            "t=s,O=0,O=1",
        ] {
            term.process(format!("\x1b_Ga=T,i=7,{params};L3Rlc3Q=\x1b\\").as_bytes());
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;EINVAL\x1b\\");
            assert!(term.effects.kitty_file_requests.is_empty());
        }
    }

    #[test]
    fn kitty_shared_memory_transmit_does_not_allocate_image_number() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b_Ga=t,t=s,I=13;AAAA\x1b\\");
        term.process(b"\x1b_Ga=p,I=13\x1b\\");

        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=0,I=13;ENOTSUP\x1b\\\x1b_Gi=0,I=13;ENOENT: image not found\x1b\\"
        );
    }

    #[test]
    fn kitty_payload_limit_reports_no_space() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                kitty_graphics_payload_bytes: 3,
                ..TerminalLimits::default()
            },
        );

        term.process(b"\x1b_Ga=t,i=7;AAAA\x1b\\");

        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOSPC\x1b\\");
    }

    #[test]
    fn kitty_oversized_continuation_respects_quiet_mode() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                kitty_graphics_payload_bytes: 7,
                ..TerminalLimits::default()
            },
        );

        for (quiet, response) in [
            (0, b"\x1b_Gi=7;ENOSPC\x1b\\".as_slice()),
            (1, b"\x1b_Gi=7;ENOSPC\x1b\\".as_slice()),
            (2, b"".as_slice()),
        ] {
            term.process(b"\x1b_Ga=t,i=7,s=1,v=1,m=1;/wAA\x1b\\");
            assert!(term.take_pending_output().is_empty());
            term.process(format!("\x1b_Gm=0,q={quiet};/w==\x1b\\").as_bytes());
            assert_eq!(term.take_pending_output(), response, "q={quiet}");
            assert!(term.kitty_images().get(7).is_none());
        }
    }

    const ITERM_PIXEL: &[u8] = concat!(
        "\x1b]1337;File=inline=1;doNotMoveCursor=1:",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
        "iZk9HQAAAABJRU5ErkJggg==\x07",
    )
    .as_bytes();

    #[test]
    fn inline_protocols_share_placement_slots_and_reuse_them_on_redraw() {
        let mut term = TestTerm::new_80x24();
        let budget = &term.pane.active.inline_image_budget;
        let slots: Vec<_> = (0..4095)
            .map(|_| budget.reserve_placement(usize::MAX).unwrap())
            .collect();
        term.process(ITERM_PIXEL);
        assert_eq!(term.pane.active.images.len(), 1);
        term.process(b"\x1b[2G\x1bP7q@\x1b\\");
        term.process(ITERM_PIXEL);
        assert_eq!(term.cursor(), (0, 1));
        assert_eq!(term.pane.active.images.len(), 1);
        term.process(b"\x1b[H\x1bP7q@\x1b\\\x1b[H");
        let placement = term.pane.active.images.values().next().unwrap();
        assert!(matches!(
            placement.kind,
            crate::screen::placement::PlacementKind::Sixel(..)
        ));
        term.process(b"\x1b[2G");
        term.process(ITERM_PIXEL);
        assert_eq!(term.pane.active.images.len(), 1);
        drop(slots);
        term.process(ITERM_PIXEL);
        assert_eq!(term.pane.active.images.len(), 2);
    }

    #[test]
    fn direct_placements_share_the_cell_limit_across_protocols() {
        let mut term = TestTerm::new_80x24();
        let kitty = b"\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\";
        term.process(ITERM_PIXEL);
        for _ in 0..16 {
            term.process(kitty);
        }
        assert_eq!(term.pane.active.images.len(), 16);
        term.process(b"\x1bP7;1q@\x1b\\");
        assert_eq!(term.pane.active.images.len(), 16);
        assert_eq!(term.cursor(), (0, 0));
        term.process(b"\x1bP7q@\x1b\\");
        assert_eq!(term.pane.active.images.len(), 16);
        assert!(
            term.pane
                .active
                .images
                .values()
                .any(|p| matches!(p.kind, crate::screen::placement::PlacementKind::Sixel(..)))
        );
    }

    #[test]
    fn kitty_deletion_distinguishes_anonymous_and_shared_placements_from_iterm() {
        let mut term = TestTerm::new_80x24();
        term.process(ITERM_PIXEL);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1,z=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1,i=7,p=3,z=1,q=2;/wAA/w==\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 3);
        assert_eq!(images[0].z_index, 0);
        assert_eq!(images[1].kitty_image_id, Some(7));
        assert_eq!(images[2].kitty_image_id, None);
        assert_eq!(images[2].z_index, 1);
        let anonymous_id = images[2].id;

        term.process(b"\x1b_Ga=d,d=i,i=7,p=3,q=2\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 2);
        assert_eq!(images[1].id, anonymous_id);
        assert_eq!(images[1].z_index, 1);

        term.process(b"\x1b_Ga=d,d=z,z=1,q=2\x1b\\");
        let remaining = visible_images(&term);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, images[0].id);
    }

    #[test]
    fn iterm_redraw_needs_room_for_metadata_and_pixels() {
        let mut term = TestTerm::new_80x24();
        let limit = crate::screen::placement::PlacementCharge::BYTES + 4;
        term.pane.protocol.limits.inline_graphics_decoded_bytes = limit;
        term.process(ITERM_PIXEL);
        let old = *term.pane.active.images.keys().next().unwrap();
        term.pane.protocol.limits.inline_graphics_decoded_bytes = limit - 1;
        term.process(ITERM_PIXEL);
        assert!(term.pane.active.images.contains_key(&old));
        term.pane.protocol.limits.inline_graphics_decoded_bytes = limit;
        term.process(ITERM_PIXEL);
        assert_eq!(term.pane.active.images.len(), 1);
        assert!(!term.pane.active.images.contains_key(&old));
    }

    #[test]
    fn sixel_budget_before_render_only_credits_replaceable_pixels() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        term.pane.protocol.limits.inline_graphics_decoded_bytes =
            crate::screen::placement::PlacementCharge::BYTES + 16;
        term.process(b"\x1bP7q\"1;1;2;2@\x1b\\");
        for header in [b"\x1bP7q".as_slice(), b"\x1bP7;1q"] {
            let mut parser = vtepp::Parser::new();
            let mut actions = parser.parse(header);
            let Some(vtepp::Action::Hook { params, .. }) = actions.next_action() else {
                panic!("expected a sixel hook");
            };
            let params = *params;
            drop(actions);
            let raster = image41::sixel::measure_sixel(
                params,
                b"\"2;1;2;1@",
                16,
                term.pane.colors.palette.bg,
            )
            .unwrap();
            term.process(b"\x1b[1;2H");
            assert!(super::sixel::sixel_plan(&term.inner.pane, &raster).is_none());
            term.process(b"\x1b[H");
            let plan = super::sixel::sixel_plan(&term.inner.pane, &raster).unwrap();
            assert!(
                plan.same_source(&super::sixel::sixel_plan(&term.inner.pane, &raster).unwrap())
            );
            let held = term
                .pane
                .active
                .images
                .values()
                .next()
                .unwrap()
                .kind
                .inline_pixels()
                .unwrap()
                .clone();
            assert!(super::sixel::sixel_plan(&term.inner.pane, &raster).is_none());
            drop(held);
        }
    }

    #[test]
    fn transparent_sixel_reserves_the_composite_before_replacing_the_base() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        let limit = crate::screen::placement::PlacementCharge::BYTES + 16;
        term.pane.protocol.limits.inline_graphics_decoded_bytes = limit;
        term.process(b"\x1bP7;1q\"1;1;2;2#1;2;100;0;0@A\x1b\\\x1b[H");
        let original = visible_images(&term).pop().unwrap();
        let busy = term
            .inner
            .pane
            .images
            .render_budget
            .reserve(limit - 12, limit)
            .unwrap();
        let patch = b"\x1bP7;1q#2;2;0;100;0@\x1b\\";
        term.process(patch);
        assert_eq!(term.cursor(), (0, 0));
        assert_eq!(visible_images(&term)[0].id, original.id);

        drop(busy);
        term.process(patch);
        let updated = visible_images(&term).pop().unwrap();
        assert_ne!(updated.id, original.id);
        assert_eq!(updated.image.frames[0].pixels[..4], [0, 255, 0, 255]);
        assert_eq!(updated.image.frames[0].pixels[12..], [255, 0, 0, 255]);
        assert!(
            term.inner
                .pane
                .images
                .render_budget
                .reserve(limit, limit)
                .is_some()
        );
    }

    #[test]
    fn transparent_sixel_rechecks_the_base_after_rendering() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        let mut parser = vtepp::Parser::new();
        let mut actions = parser.parse(b"\x1bP7;1q");
        let Some(vtepp::Action::Hook { params, .. }) = actions.next_action() else {
            panic!("expected a sixel hook");
        };
        let params = *params;
        drop(actions);
        let raster =
            image41::sixel::measure_sixel(params, b"?@", 16, term.pane.colors.palette.bg).unwrap();
        let plan = |term: &TestTerm| super::sixel::sixel_plan(&term.inner.pane, &raster).unwrap();
        let empty = plan(&term);
        term.process(b"\x1bP7;1q@A\x1b\\\x1b[H");
        let original = plan(&term);
        assert!(!empty.same_source(&original));
        let rendered = sixel::render_sixel(&raster, &original).unwrap();
        term.process(b"\x1bP7;1qA@\x1b\\\x1b[H");
        let retry =
            super::sixel::try_place_sixel(&mut term.inner.pane, &raster, rendered, original)
                .err()
                .unwrap();
        assert!(retry.same_source(&plan(&term)));
        let rendered = sixel::render_sixel(&raster, &retry).unwrap();
        term.pane.protocol.limits.inline_graphics_decoded_bytes =
            crate::screen::placement::PlacementCharge::BYTES + 16;
        let base = term.pane.active.images.values().next().unwrap().clone();
        assert!(
            super::sixel::try_place_sixel(&mut term.inner.pane, &raster, rendered, retry).is_ok()
        );
        assert!(term.pane.active.images.contains_key(&base.id));
        assert_eq!(term.cursor(), (0, 0));
    }

    #[test]
    fn sixel_waits_for_a_complete_terminator_and_discards_interrupted_images() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1bP7q!2~\x18\x1bP7q!2~\x1a\x1bP7q!2~\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;1R");
        term.process(b"\x1bP7q!2~\x1b");
        assert!(visible_images(&term).is_empty());
        term.process(b"\\");
        assert_eq!(visible_images(&term).len(), 1);
    }

    #[test]
    fn sixel_checks_wire_bytes_and_decoded_size_independently() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                inline_graphics_payload_bytes: 4,
                inline_graphics_decoded_bytes: crate::screen::placement::PlacementCharge::BYTES
                    + 48,
                ..TerminalLimits::default()
            },
        );

        term.process(b"\x1bP7q~~~~~\x1b\\");
        term.process(b"\x1bP7q!3~\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.pane.active.cursor.row, 0);

        term.process(b"\x1bP7q!2~\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].display_width, images[0].display_height), (2, 6));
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
            assert_eq!(
                (term.pane.active.cursor.row, term.pane.active.cursor.col),
                cursor
            );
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
    fn kitty_named_physical_placement_replaces_only_its_previous_copy() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=42,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=8,C=1,q=2\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=p,i=42,p=9,c=2,r=2,C=1,q=2\x1b\\");
        term.process(b"\x1b[4;3H\x1b_Ga=p,i=42,p=9,c=2,r=2,C=1,q=2\x1b\\");
        term.process(b"\x1b_Ga=p,i=42,p=9,c=4294967295,r=2\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=42,p=9;EINVAL\x1b\\");
        assert_eq!(term.pane.active.cursor.row, 3);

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
            assert_eq!(term.pane.active.images.len(), 1);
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
    fn transparent_sixel_redraw_reuses_the_budget_and_preserves_unpainted_pixels() {
        let mut term = TestTerm::new(10, 8, 0, 1, 1);
        term.pane.protocol.limits.inline_graphics_decoded_bytes =
            crate::screen::placement::PlacementCharge::BYTES + 16;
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
            assert_eq!(term.pane.active.images.len(), 1);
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
        let images_at_half_pitch = |term: &TestTerm| {
            crate::view::visible_image_sources_at_pitch(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                term.cell_height(),
                term.cell_width(),
                8.0,
                term.kitty_images(),
                term.palette(),
                Instant::now(),
            )
            .collect::<Vec<_>>()
        };
        assert!(images_at_half_pitch(&term).is_empty());

        assert_eq!(term.scroll_viewport_up(1), 1);
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].id, original.id);
        assert_eq!((images[0].screen_row, images[0].display_height), (0, 16));
        assert_eq!(images[0].source_bounds(), [0, 0, 4, 16]);
        let images = images_at_half_pitch(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].clip_bottom_row, Some(1));
        assert_eq!(term.scroll_viewport_down(1), 1);

        term.process(b"\x1b[3J");
        assert!(visible_images(&term).is_empty());
        assert!(term.pane.active.images.is_empty());

        for erase in [b"\x1b[H\x1b[2J\x1b[3J", b"\x1b[H\x1b[0J\x1b[3J"] {
            let mut term = TestTerm::new(10, 3, 1, 16, 8);
            term.process(sixel);
            term.process(erase);
            assert!(visible_images(&term).is_empty());
            assert!(term.pane.active.images.is_empty());
        }
    }

    #[test]
    fn sixel_hard_reset_removes_placements_that_cross_into_the_visible_screen() {
        let mut term = TestTerm::new(10, 3, 1, 16, 8);
        term.process(b"\x1bPq\"1;1;4;48#1;2;100;0;0!4~-!4~-!4~-!4~-!4~-!4~-!4~-!4~\x1b\\");
        let original = visible_images(&term).pop().unwrap();
        assert_eq!((original.screen_row, original.display_height), (-1, 48));

        term.process(b"\x1bc");
        assert!(visible_images(&term).is_empty());
        assert!(!term.pane.active.images.contains_key(&original.id));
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
    fn anonymous_kitty_placements_keep_redrawing_at_the_inline_limit() {
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.inner
            .pane
            .protocol
            .limits
            .inline_graphics_decoded_bytes = crate::screen::placement::PlacementCharge::BYTES + 4;
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1,q=2;/wAA/w==\x1b\\");
        let first = visible_images(&term).pop().unwrap();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,C=1,q=2;AP8A/w==\x1b\\");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_ne!(images[0].id, first.id);
        assert_eq!(images[0].image.frames[0].pixels, [0, 255, 0, 255]);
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
        assert!(term.pane.active.images.is_empty());
    }

    #[test]
    fn reparenting_preserves_the_depth_limit_for_live_and_archived_kitty_descendants() {
        for archived in [false, true] {
            let mut term = TestTerm::new_80x24();
            if archived {
                term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07show\r\n\x1b]133;C\x07");
            }
            term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=1,C=1,q=2;/wAA/w==\x1b\\");
            for id in 2..=17 {
                let parent = id - 1;
                term.process(format!("\x1b_Ga=p,i=7,p={id},P=7,Q={parent},q=2\x1b\\").as_bytes());
            }
            if archived {
                term.process(b"\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
                assert_eq!(term.pane.active.archive.blocks()[0].images.len(), 17);
            }
            term.process(b"\x1b[3;5H\x1b_Ga=p,i=7,p=18,C=1,q=2\x1b\\");
            assert_eq!(visible_images(&term).len(), 18);

            term.process(b"\x1b_Ga=p,i=7,p=1,P=7,Q=18\x1b\\");
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,p=1;ETOODEEP\x1b\\");
            assert_eq!(visible_images(&term).len(), 18);
            if archived {
                assert_eq!(term.pane.active.archive.blocks()[0].images.len(), 17);
            }

            term.process(b"\x1b_Ga=d,d=i,i=7,p=17,q=2\x1b\\");
            term.process(b"\x1b_Ga=p,i=7,p=1,P=7,Q=18\x1b\\");
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,p=1;OK\x1b\\");
            let images = visible_images(&term);
            assert_eq!(images.len(), 17);
            let parent_row = images.last().unwrap().screen_row;
            assert!(
                images
                    .iter()
                    .all(|image| (image.screen_row, image.screen_col) == (parent_row, 4))
            );
        }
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
            term.pane
                .active
                .images
                .values()
                .all(|image| image.shared_kitty_image_id() != Some(8))
        );

        term.process(b"\x1b_Ga=p,i=8,P=7,H=2\x1b\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=8;ENOENT: image not found\x1b\\"
        );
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
            term.pane
                .stash
                .images
                .values()
                .any(|image| image.shared_kitty_image_id() == Some(8))
        );

        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,q=2;AAD//w==\x1b\\");
        assert!(
            term.pane
                .stash
                .images
                .values()
                .all(|image| image.shared_kitty_image_id() != Some(8))
        );
    }

    #[test]
    fn hidden_virtual_descendants_count_toward_the_placement_limit() {
        let mut term = TestTerm::new_80x24();
        term.process(&kitty_virtual_rgba(7, &[255; 8]));
        term.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=8,q=2;AP8A/w==\x1b\\");
        let limit = crate::screen::placement::MAX_VIRTUAL_DESCENDANTS_PER_SCREEN;
        for placement in 1..=limit {
            term.process(format!("\x1b_Ga=p,i=8,p={placement},P=7,q=2\x1b\\").as_bytes());
        }
        assert_eq!(term.pane.active.images.len(), limit);
        assert!(visible_images(&term).is_empty());
        term.take_pending_output();
        term.process(b"\x1b_Ga=p,i=8,p=1,P=7\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=1;OK\x1b\\");
        term.process(b"\x1b_Ga=p,i=8,p=999,P=7\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=999;ENOSPC\x1b\\");
        assert_eq!(term.pane.active.images.len(), limit);
    }

    #[test]
    fn replacing_a_physical_kitty_parent_with_a_virtual_placement_releases_its_children() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,p=11,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=7,Q=11,H=2,q=2;AP8A/w==\x1b\\");
        assert_eq!(term.pane.active.images.len(), 2);

        term.process(b"\x1b_Ga=p,i=7,p=11,U=1,c=1,r=1,q=2\x1b\\");
        assert!(term.pane.active.images.is_empty());
    }

    #[test]
    fn relative_kitty_images_follow_virtual_placeholder_coordinates() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=11,U=1,c=1,r=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=42,Q=11,H=2,V=1;AP8A/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=9,p=13,P=8,Q=12,H=1,q=2;AP8A/w==\x1b\\");
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=8,p=12;OK\x1b\\");
        assert!(visible_images(&term).is_empty());
        assert_eq!(
            (term.pane.active.cursor.row, term.pane.active.cursor.col),
            (0, 0)
        );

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
        assert!(term.pane.active.images.is_empty());
    }

    #[test]
    fn virtual_kitty_children_remain_attached_across_completed_command_blocks() {
        let mut term = TestTerm::new(15, 6, 100, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=1,r=2,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,p=12,P=42,H=2,q=2;AP8A/w==\x1b\\");
        term.process("\x1b[2;1H\x1b[38;5;42m\u{10EEEE}\u{030D}\u{0305}\x1b[0m".as_bytes());
        term.process(b"\x1b]133;A\x07new");
        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert_eq!(term.pane.active.images.len(), 1);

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
            assert_eq!(term.pane.active.left_margin, 1);
            assert_eq!(term.pane.active.right_margin, 9);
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
        assert_eq!(term.pane.active.archive.blocks()[0].images.len(), 2);

        term.process(b"\x1b[3;5H\x1b_Ga=p,i=7,p=11,C=1,q=2\x1b\\");
        assert!(term.pane.active.archive.blocks()[0].images.is_empty());
        let images = visible_images(&term);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].screen_row, images[1].screen_row);
        assert_eq!(images[0].screen_col + 2, images[1].screen_col);
    }

    #[test]
    fn kitty_cursor_advance_moves_the_view_then_scrolls_at_the_end_of_a_dec_page() {
        let with_page = || {
            let mut term = TestTerm::new(5, 3, 100, 16, 8);
            let viewport = term.inner.pane.viewport;
            crate::screen::resize_page_memory(&mut term.inner.pane.active, &viewport, 72);
            term.process(b"AAA");
            term.process("\x1bE".repeat(66).as_bytes());
            term.process(b"BBB\r\nCCC\r\nDDD\r\nEEE\r\nFFF\x1b[3;1H");
            assert_eq!(
                term.pane.active.page_memory.as_ref().unwrap().display_top,
                68
            );
            term
        };
        let mut kitty = with_page();
        kitty.process(b"\x1b_Ga=T,f=32,s=1,v=1,c=1,r=4,q=2;/wAA/w==\x1b\\");
        let mut rows = with_page();
        rows.process(b"\x1bE\x1bE\x1bE\x1bE");

        assert_eq!(kitty.pane.active.cursor.row, 2);
        assert_eq!(kitty.pane.active.cursor.col, 1);
        assert_eq!(
            kitty.pane.active.page_memory.as_ref().unwrap().display_top,
            69
        );
        assert!(
            kitty
                .pane
                .active
                .grid
                .rows
                .iter()
                .any(|row| row.cells[0] == "A")
        );
        let cell_rows = |term: &TestTerm| {
            term.pane
                .active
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
    fn kitty_virtual_placement_replaces_physical_placements_on_both_screens() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,p=9,C=1,q=2;/wAA/w==\x1b\\");
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=8,P=42,Q=9,H=2,q=2;AP8A/w==\x1b\\");
        term.process(b"\x1b[2;1H\x1b_Ga=p,i=42,p=10,C=1,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 3);
        term.process(b"\x1b[?1049h\x1b_Ga=p,i=42,p=9,C=1,q=2\x1b\\");
        assert_eq!(visible_images(&term).len(), 1);
        term.process(b"\x1b_Ga=p,i=42,p=9,U=1,c=1,r=1,q=2\x1b\\");
        assert!(visible_images(&term).is_empty());

        term.process(b"\x1b[?1049l\x1b[1;1H");
        term.process("\x1b[38;5;42;58;5;9m\u{10EEEE}\u{0305}\u{0305}".as_bytes());
        let images = visible_images(&term);
        assert_eq!(images.len(), 2);
        assert!(images.iter().any(|image| image.clip_cell == Some((0, 0))));
        assert!(images.iter().any(|image| {
            image.screen_row == 1 && image.kitty_image_id == Some(42) && image.clip_cell.is_none()
        }));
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
    fn native_kitty_crop_keeps_the_same_pixels_when_cell_height_changes() {
        let payload = BASE64.encode([255; 48 * 4]);
        for (y, clipped) in [(0, 16), (10, 6)] {
            let mut term = TestTerm::new(10, 4, 0, 16, 8);
            term.process(b"\x1b[?1049h");
            term.process(
                format!("\x1b_Ga=T,f=32,s=1,v=48,i=7,Y={y},C=1,q=2;{payload}\x1b\\").as_bytes(),
            );
            term.process(b"\x1b[4;1H\n");
            for cell_height in [16, 8, 24, 16] {
                term.set_cell_dimensions(8, cell_height);
                let images = visible_images(&term);
                assert_eq!(images.len(), 1);
                let image = &images[0];
                assert_eq!(image.screen_row, 0);
                assert_eq!(image.cell_y_offset, 0);
                assert_eq!(image.clipped_top_px, clipped);
                assert_eq!(image.display_height, 48 - clipped);
            }
            term.process(b"\n");
            let images = visible_images(&term);
            assert_eq!(images[0].clipped_top_px, clipped + 16);
            assert_eq!(images[0].display_height, 32 - clipped);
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
    fn kitty_unicode_placeholder_uses_both_physical_columns_of_a_double_width_cell() {
        let mut term = TestTerm::new(10, 4, 20, 16, 8);
        term.process(b"\x1b_Ga=T,f=32,s=1,v=1,i=42,U=1,c=2,r=1,q=2;/wAA/w==\x1b\\");
        term.process("\x1b#6\x1b[1;3H\x1b[38;5;42m\u{10EEEE}\u{0305}\u{030D}".as_bytes());

        let images = visible_images(&term);
        assert_eq!(
            images
                .iter()
                .map(|image| image.clip_cell.unwrap())
                .collect::<Vec<_>>(),
            [(0, 4), (0, 5)],
        );
        for image in images {
            assert_eq!(image.screen_col, 2);
            assert_eq!(image.display_width, 32);
            let [_, _, width, height] = image.source_bounds();
            assert_eq!(
                image
                    .cell_fit
                    .unwrap()
                    .kitty_rect((width, height), (8.0, 16.0)),
                Some((0.0, 0.0, 32.0, 16.0)),
            );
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
            &mut term.inner.pane.protocol,
            TerminalLimits {
                kitty_graphics_storage_bytes: 8,
                ..TerminalLimits::default()
            },
        );

        term.process(&kitty_virtual_rgba(1, &[255, 0, 0, 255, 0, 0, 255, 255]));
        term.process(kitty_placeholder(1).as_bytes());
        assert_eq!(visible_images(&term).len(), 1);
        assert!(
            screen_images::referenced_kitty_image_ids(term.active(), term.kitty_images())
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
            &mut term.inner.pane.protocol,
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
}
