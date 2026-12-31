use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use config41::FeaturePermissions;
use config41::PermissionPolicy;
use image41::DecodedImage;
use image41::kitty::DeleteSelector;
use image41::kitty::FrameTransmitParams;
use image41::kitty::ImageData;
use image41::kitty::ImageIdentity;
use image41::kitty::KittyDeleteTarget;
use image41::kitty::KittyImageStore;
use image41::kitty::KittyReply;
use image41::kitty::PixelFormat;
use image41::kitty::PlacementParams;
use image41::kitty::TransmissionMedium;
use image41::kitty::TransmitParams;
use vte_mode41::C1Mode;

use super::CellDimensions;
use super::KittyDecode;
use super::KittyTransmissionState;
use super::SpatialPlacementDelete;
use super::animation;
use super::finish_kitty_transmission;
use super::kitty_decode_limit;
use super::placement::KittyPlacementAnchor;
use super::placement::kitty_placement_geometry;
use super::placement::named_physical_placement;
use super::placement::placement_anchor;
use super::placement::relative_placement;
use super::send_kitty_response;
use super::spatial::SpatialDeleteHit;
use super::spatial::resolve_spatial_hit;
use crate::PaneCore;
use crate::Screen;
use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalLimits;
use crate::Viewport;
use crate::effects::KittyFileDenials;
use crate::processing::TerminalAccess;
use crate::protocol_state::TerminalImageState;
use crate::screen;
use crate::screen::placement::KittyPlacementGeometry;
use crate::screen::placement::PlacementAnchor;
use crate::screen::placement::PlacementParent;
use crate::screen::placement::RelativePlacement;
use crate::screen::placement::VirtualParent;
use crate::screen::placement::resolve_placement_anchor;
use crate::snapshot_dirty::DirtyHint;
use crate::snapshot_dirty::ProtocolBaseline;

pub(crate) fn apply_kitty_file_with_access(
    mut access: TerminalAccess<'_, '_>,
    file: PreparedKittyFile,
) -> TerminalEffects {
    let (mut effects, frame_offload) = start_kitty_file_with_access(&mut access, file);
    if let Some(frame_offload) = frame_offload {
        let completed = access.without_lock(|| frame_offload.run());
        let frame_effects = finish_kitty_file_frame(&mut access, completed);
        effects
            .host_bytes
            .extend_from_slice(&frame_effects.host_bytes);
        effects.pane_input_mirror_changed |= frame_effects.pane_input_mirror_changed;
        effects.input_context_changed |= frame_effects.input_context_changed;
        effects.view_input_mirror_changed |= frame_effects.view_input_mirror_changed;
    }
    effects
}

pub(crate) fn start_kitty_file_with_access(
    access: &mut TerminalAccess<'_, '_>,
    file: PreparedKittyFile,
) -> (TerminalEffects, Option<animation::KittyFrameRenderOffload>) {
    if file.denied {
        return (reject_kitty_file(file.request), None);
    }
    let (pane_before, view_before) = {
        let (pane, views) = access.parts();
        (
            crate::InputMirror::capture_pane(pane),
            crate::snapshot_dirty::ViewInputContextBaseline::capture(pane, views),
        )
    };
    let mut effects = TerminalEffects::default();
    let frame_offload =
        apply_decoded_kitty_file(access, file.request, file.image, &mut effects.host_bytes);
    let (pane, views) = access.parts();
    pane.settle_scrollback_with_views(views);
    let pane_mirror_changed = pane_before != crate::InputMirror::capture_pane(pane);
    effects.pane_input_mirror_changed |= pane_mirror_changed;
    effects.input_context_changed |= pane_mirror_changed;
    effects.view_input_mirror_changed |= view_before.changed(pane, views);
    (effects, frame_offload)
}

pub(crate) fn finish_kitty_file_frame(
    access: &mut TerminalAccess<'_, '_>,
    completed: animation::CompletedKittyFrameRenderOffload,
) -> TerminalEffects {
    let (pane_before, view_before, baseline) = {
        let (pane, views) = access.parts();
        (
            crate::InputMirror::capture_pane(pane),
            crate::snapshot_dirty::ViewInputContextBaseline::capture(pane, views),
            ProtocolBaseline::capture(pane, views, false),
        )
    };
    let mut effects = TerminalEffects::default();
    animation::commit_rendered_frame(access, completed, &mut effects.host_bytes);
    let (pane, views) = access.parts();
    baseline.reconcile(pane, views, DirtyHint::SCREEN);
    pane.settle_scrollback_with_views(views);
    let pane_mirror_changed = pane_before != crate::InputMirror::capture_pane(pane);
    effects.pane_input_mirror_changed |= pane_mirror_changed;
    effects.input_context_changed |= pane_mirror_changed;
    effects.view_input_mirror_changed |= view_before.changed(pane, views);
    effects
}

pub(crate) fn reject_kitty_file(request: KittyFileRequest) -> TerminalEffects {
    TerminalEffects {
        host_bytes: request.denial_reply(),
        ..TerminalEffects::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyFileRequest {
    reply: KittyReply,
    path: PathBuf,
    action: KittyFileAction,
    c1_mode: C1Mode,
    limits: TerminalLimits,
    policy_generation: u64,
    root: Option<KittyRootRevision>,
}

// Raw uploads already declare their size. For encoded files, keep a bounded
// set of hit tests until approval reveals the dimensions.
const MAX_DEFERRED_SPATIAL_HITS: usize = 32;

#[derive(Debug)]
struct PendingKittyDisplay {
    target: Weak<KittyDisplayTarget>,
    z_index: i32,
    raw_geometry: Option<KittyPlacementGeometry>,
    spatial_hits: Vec<SpatialDeleteHit>,
    hit_limit_reached: bool,
}

#[derive(Debug, Default)]
pub(crate) struct PendingKittyFiles {
    roots: HashMap<u32, Weak<PendingKittyRoot>>,
    displays: Vec<PendingKittyDisplay>,
}

#[derive(Debug, PartialEq, Eq)]
struct PendingKittyRoot {
    /// `Some(0)` means the transmission displays an unnamed placement.
    placement_id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KittyRootRevision {
    ticket: Arc<PendingKittyRoot>,
    image: Option<(u32, u64)>,
}

/// Wait-free handle for checking whether a [`KittyFileRequest`] still matches
/// the pane's Kitty file policy generation without locking the terminal.
#[derive(Clone, Debug)]
pub struct KittyFilePolicyHandle {
    generation: Arc<AtomicU64>,
}

impl KittyFilePolicyHandle {
    pub(crate) fn from_protocol(protocol: &crate::TerminalProtocolState) -> Self {
        Self {
            generation: Arc::clone(&protocol.kitty_file_policy_generation),
        }
    }
}

impl KittyFileRequest {
    /// Whether the policy that admitted this request is still current.
    pub fn allowed_by(
        &self,
        terminal: &Terminal,
    ) -> bool {
        self.allowed_by_pane(terminal.pane())
    }

    /// Wait-free policy check against the pane's policy generation and the
    /// live feature permissions.
    pub fn allowed_by_policy(
        &self,
        policy: &KittyFilePolicyHandle,
        permissions: &FeaturePermissions,
    ) -> bool {
        self.policy_generation == policy.generation.load(Ordering::Acquire)
            && self.permitted_by(permissions)
    }

    /// Policy generation captured when this request was admitted.
    pub(crate) fn policy_generation(&self) -> u64 {
        self.policy_generation
    }

    /// Pane-level version of [`Self::allowed_by`].
    pub fn allowed_by_pane(
        &self,
        pane: &PaneCore,
    ) -> bool {
        self.policy_generation == pane.protocol.kitty_file_policy_generation()
            && self.permitted_by(&pane.protocol.feature_permissions)
    }

    /// Recheck the live configuration just before starting a worker job.
    pub fn permitted_by(
        &self,
        permissions: &config41::FeaturePermissions,
    ) -> bool {
        permissions.kitty_graphics_files != PermissionPolicy::Deny
            && super::unsupported_transmission(
                self.action.data().medium,
                permissions.kitty_graphics_temporary_media,
            )
            .is_none()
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
            image: Err(image41::DecodeError::InvalidData),
            denied: true,
        }
    }

    /// Encode the denial and release any pending image or placement.
    pub fn denial_reply(self) -> Vec<u8> {
        let mut reply = Vec::new();
        deny_kitty_file_request(self, &mut reply);
        reply
    }

    pub fn coalesces_with(
        &self,
        other: &Self,
    ) -> bool {
        matches!(self.action, KittyFileAction::Query(_)) && self == other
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
        match self.action.data().medium {
            TransmissionMedium::SharedMemory if cfg!(windows) => {
                format!("Read shared memory\n{path}")
            }
            TransmissionMedium::SharedMemory => format!("Read and unlink shared memory\n{path}"),
            TransmissionMedium::TemporaryFile => format!("Read and delete temporary image\n{path}"),
            _ => format!("Read image file\n{path}"),
        }
    }
}

pub(super) fn replacement_identity(
    store: &KittyImageStore,
    image: ImageIdentity,
) -> Option<(u32, u64)> {
    // A number labels a new image. Only explicit IDs can replace an image.
    let id = image.image_id;
    (id != 0).then(|| (id, store.image_update_generation(id)))
}

pub(super) fn record_file_requests(
    images: &mut TerminalImageState,
    cell_size: CellDimensions,
    image: ImageIdentity,
    params: TransmitParams,
    previous_identity: Option<(u32, u64)>,
    requests: &mut [KittyFileRequest],
) {
    let PendingKittyFiles { roots, displays } = &mut images.pending_kitty_files;
    for request in requests {
        if let KittyFileAction::Transmit {
            target: Some(target),
            ..
        } = &request.action
            && target.anchor.is_some()
            && let Some(placement) = params.placement
        {
            displays.retain(|display| display.target.strong_count() > 0);
            let raw_geometry = matches!(params.data.format, PixelFormat::Rgb | PixelFormat::Rgba)
                .then(|| {
                    let [_, _, width, height] = image41::kitty::source_rect_for_size(
                        (params.data.pixel_width, params.data.pixel_height),
                        placement.source_rect,
                    );
                    kitty_placement_geometry(&placement, (width, height), cell_size)
                });
            displays.push(PendingKittyDisplay {
                target: Arc::downgrade(target),
                z_index: placement.z_index,
                raw_geometry,
                spatial_hits: Vec::new(),
                hit_limit_reached: false,
            });
        }
        if image.image_id != 0 {
            roots.retain(|_, ticket| ticket.strong_count() > 0);
            let ticket = Arc::new(PendingKittyRoot {
                placement_id: params.placement.map(|placement| placement.placement_id),
            });
            roots.insert(image.image_id, Arc::downgrade(&ticket));
            request.root = Some(KittyRootRevision {
                ticket,
                image: previous_identity,
            });
        }
    }
    if image.image_id != 0 && replacement_identity(&images.kitty_images, image) != previous_identity
    {
        roots.remove(&image.image_id);
    }
}

pub(super) fn invalidate_deleted_file_requests(
    images: &mut TerminalImageState,
    target: KittyDeleteTarget,
) {
    let store = &images.kitty_images;
    let PendingKittyFiles { roots, displays } = &mut images.pending_kitty_files;
    let KittyDeleteTarget {
        free_data,
        selector,
    } = target;
    match selector {
        DeleteSelector::Image {
            image,
            placement_id,
        } => {
            if let Some(id) = store.resolve_existing_id(image)
                && ((free_data && placement_id == 0)
                    || roots
                        .get(&id)
                        .and_then(Weak::upgrade)
                        .and_then(|ticket| ticket.placement_id)
                        .is_some_and(|placement| placement_id == 0 || placement_id == placement))
            {
                roots.remove(&id);
            }
        }
        DeleteSelector::ImageRange { first, last } => {
            let ids = first..=last;
            // A placement-only delete leaves transmissions that only store
            // pixels intact.
            roots.retain(|id, ticket| {
                !ids.contains(id)
                    || (!free_data
                        && ticket
                            .upgrade()
                            .is_some_and(|root| root.placement_id.is_none()))
            });
        }
        DeleteSelector::Layer(layer) => {
            displays.retain(|display| display.target.strong_count() > 0 && display.z_index != layer)
        }
        _ => {}
    }
}

pub(super) fn pending_virtual_parents<'a>(
    images: &'a TerminalImageState,
    screen: &'a Screen,
    index: &'a image41::kitty::KittyPlacementIndex,
) -> impl Iterator<Item = VirtualParent> + 'a {
    let document_base = screen::active_block_document_base(screen);
    images
        .pending_kitty_files
        .displays
        .iter()
        .filter_map(move |display| {
            let target = display.target.upgrade()?;
            if target.screen_epoch != images.screen_epoch || target.document_base != document_base {
                return None;
            }
            match resolve_placement_anchor(&screen.images, index, target.relative?, None).ok()? {
                PlacementAnchor::Virtual(parent, ..) => Some(parent),
                PlacementAnchor::Grid(..) => None,
            }
        })
}

pub(super) fn record_spatial_delete(
    images: &mut TerminalImageState,
    screen: &Screen,
    delete: &SpatialPlacementDelete,
) {
    let displays = &mut images.pending_kitty_files.displays;
    if displays.is_empty() {
        return;
    }
    let index = images.kitty_images.placement_index();
    let epoch = images.screen_epoch;
    let document_base = screen::active_block_document_base(screen);
    displays.retain_mut(|display| {
        let Some(target) = display.target.upgrade() else {
            return false;
        };
        if target.screen_epoch != epoch || target.document_base != document_base {
            return true;
        }
        let anchor = target
            .anchor
            .expect("pending physical display has an anchor");
        // Approval must use the position and cell size at deletion time.
        let Some(hit) = resolve_spatial_hit(
            delete,
            screen,
            &index,
            target.relative,
            (anchor.row as i64, i64::from(anchor.col)),
            display.z_index,
        ) else {
            return true;
        };
        if let Some(geometry) = display.raw_geometry {
            return !hit.intersects_geometry(geometry);
        }
        if !hit.can_hit_untrimmed() || display.spatial_hits.contains(&hit) {
            return true;
        }
        if display.spatial_hits.len() == MAX_DEFERRED_SPATIAL_HITS {
            display.hit_limit_reached = true;
        } else {
            display.spatial_hits.push(hit);
        }
        true
    });
}

fn pending_display_error(
    displays: &mut Vec<PendingKittyDisplay>,
    target: &Arc<KittyDisplayTarget>,
    placement: &PlacementParams,
    decoded: Option<&DecodedImage>,
) -> Result<(), &'static str> {
    if target.anchor.is_none() {
        return Ok(());
    }
    let target = Arc::downgrade(target);
    let index = displays
        .iter()
        .position(|display| display.target.ptr_eq(&target))
        .ok_or("ENOENT")?;
    let display = displays.swap_remove(index);
    let Some(image) = decoded else {
        return Ok(());
    };
    if !display.spatial_hits.is_empty() {
        let [_, _, width, height] = image41::kitty::source_rect(image, placement.source_rect);
        if display.spatial_hits.iter().any(|hit| {
            let geometry = kitty_placement_geometry(placement, (width, height), hit.cell_size);
            hit.intersects_geometry(geometry)
        }) {
            return Err("ENOENT");
        }
    }
    if display.hit_limit_reached {
        // Do not resurrect a placement if a hit test had to be dropped.
        return Err("ENOSPC");
    }
    Ok(())
}

/// The result of reading an approved file, ready to apply to the terminal.
pub struct PreparedKittyFile {
    pub(crate) request: KittyFileRequest,
    pub(crate) image: KittyDecode,
    pub(crate) denied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum KittyFileAction {
    Query(ImageData),
    Transmit {
        params: TransmitParams,
        target: Option<Arc<KittyDisplayTarget>>,
    },
    Frame {
        params: FrameTransmitParams,
        image_id: u32,
        generation: u64,
        target: Option<image41::kitty::KittyFrameIdentity>,
        base: Option<image41::kitty::KittyFrameIdentity>,
    },
}

impl KittyFileAction {
    fn data(&self) -> ImageData {
        match self {
            Self::Query(data) => *data,
            Self::Transmit { params, .. } => params.data,
            Self::Frame { params, .. } => params.data,
        }
    }

    fn placement(&self) -> Option<PlacementParams> {
        match self {
            Self::Transmit { params, .. } => params.placement,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct KittyDisplayTarget {
    screen_epoch: u64,
    document_base: u64,
    grid_size: (u32, u32),
    pub(super) anchor: Option<KittyPlacementAnchor>,
    relative: Option<RelativePlacement>,
    replaced_placement: Option<PlacementParent>,
}

pub(super) fn display_target(
    screen_epoch: u64,
    image: ImageIdentity,
    cmd: &PlacementParams,
    screen: &Screen,
    viewport: &Viewport,
    store: &KittyImageStore,
) -> Result<KittyDisplayTarget, &'static str> {
    // A placement-only delete leaves the image revision used by the root
    // ticket intact. Track the named slot separately so it stays deleted.
    let id = image.image_id;
    let replaced_placement = if id != 0 && cmd.placement_id != 0 {
        named_physical_placement(screen, store, id, cmd.placement_id)
            .map(|(image, _)| PlacementParent::Physical(image.id))
            .or_else(|| {
                store
                    .placement_index()
                    .virtual_placement(id, cmd.placement_id)
                    .map(|placement| PlacementParent::Virtual(placement.into()))
            })
    } else {
        None
    };
    Ok(KittyDisplayTarget {
        screen_epoch,
        document_base: screen::active_block_document_base(screen),
        grid_size: (viewport.cols, viewport.rows),
        anchor: (!cmd.virtual_placement)
            .then(|| placement_anchor(cmd, screen, viewport, store))
            .transpose()?,
        relative: relative_placement(cmd, screen, store)?,
        replaced_placement,
    })
}

pub(super) fn make_file_request(
    reply: &KittyReply,
    payload: &[u8],
    mut action: KittyFileAction,
    c1_mode: C1Mode,
    limits: TerminalLimits,
    policy_generation: u64,
) -> Result<Option<KittyFileRequest>, &'static str> {
    let medium = action.data().medium;
    if !medium.is_file() {
        return Ok(None);
    }
    let path = image41::kitty::file_payload_path(payload).ok_or("EINVAL")?;
    let path = match medium {
        TransmissionMedium::File => image41::kitty::resolve_file_payload_path(&path, false),
        medium => image41::kitty::temporary_media_path(medium, &path),
    }
    .ok_or("EINVAL")?;
    let mut reply = *reply;
    // An append must stay an append if more frames arrive before approval.
    if let KittyFileAction::Frame {
        params,
        target: None,
        ..
    } = &mut action
    {
        params.frame_number = 0;
        reply.frame_number = Some(0);
    }
    Ok(Some(KittyFileRequest {
        reply,
        path,
        action,
        c1_mode,
        limits,
        policy_generation,
        root: None,
    }))
}

pub(super) struct KittyFileRequests<'a> {
    pub(super) pending: &'a mut Vec<KittyFileRequest>,
    pub(super) denials: Option<&'a mut KittyFileDenials>,
}

pub(super) fn handle_file_request(
    request: KittyFileRequest,
    permission: PermissionPolicy,
    pending_output: &mut Vec<u8>,
    file_requests: &mut KittyFileRequests<'_>,
) {
    let pending = &mut *file_requests.pending;
    match permission {
        PermissionPolicy::Allow => pending.push(request),
        PermissionPolicy::Ask
            if pending
                .iter()
                .any(|pending| pending.coalesces_with(&request)) => {}
        PermissionPolicy::Ask if pending.len() < crate::effects::MAX_PERMISSION_REQUESTS => {
            pending.push(request);
        }
        PermissionPolicy::Ask if let Some(denials) = &mut file_requests.denials => {
            denials.push(request.denial_reply());
        }
        PermissionPolicy::Ask | PermissionPolicy::Deny => {
            deny_kitty_file_request(request, pending_output);
        }
    }
}

pub(super) fn decode_kitty_file_request(request: &KittyFileRequest) -> KittyDecode {
    #[cfg(not(feature = "file-media"))]
    {
        let _ = request;
        Err(image41::DecodeError::InvalidData)
    }
    #[cfg(feature = "file-media")]
    {
        let data = request.action.data();
        image41::kitty::try_decode_file_payload_with_limits(
            &data,
            &request.path,
            data.medium.is_temporary(),
            request.limits.kitty_graphics_payload_bytes,
            kitty_decode_limit(
                request.action.placement(),
                request.reply.image,
                request.limits,
            ),
        )
    }
}

pub(super) fn apply_decoded_kitty_file(
    access: &mut TerminalAccess<'_, '_>,
    request: KittyFileRequest,
    decoded: KittyDecode,
    pending_output: &mut Vec<u8>,
) -> Option<animation::KittyFrameRenderOffload> {
    let preserve_reading = matches!(request.action, KittyFileAction::Transmit { .. });
    let baseline = {
        let (pane, views) = access.parts();
        ProtocolBaseline::capture(pane, views, preserve_reading)
    };
    let (hint, offload) =
        apply_decoded_kitty_file_request(access, request, decoded, pending_output);
    let (pane, views) = access.parts();
    baseline.reconcile(pane, views, hint);
    offload
}

fn apply_decoded_kitty_file_request(
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    request: KittyFileRequest,
    decoded: KittyDecode,
    pending_output: &mut Vec<u8>,
) -> (DirtyHint, Option<animation::KittyFrameRenderOffload>) {
    let terminal = access.pane();
    if !request.allowed_by_pane(terminal) {
        deny_kitty_file_request(request, pending_output);
        return (DirtyHint::NONE, None);
    }
    if let Some(revision) = &request.root {
        let key = request.reply.image.image_id;
        let current = terminal.images.pending_kitty_files.roots.get(&key);
        if current.is_none_or(|current| !Weak::ptr_eq(current, &Arc::downgrade(&revision.ticket)))
            || replacement_identity(&terminal.images.kitty_images, request.reply.image)
                != revision.image
        {
            send_kitty_response(
                &request.reply,
                key,
                false,
                "ENOENT",
                request.c1_mode,
                pending_output,
            );
            return (DirtyHint::NONE, None);
        }
        terminal.images.pending_kitty_files.roots.remove(&key);
    }
    let limits = terminal.protocol.limits;
    if decoded.as_ref().is_ok_and(|image| {
        image.byte_len().is_none_or(|bytes| {
            bytes > kitty_decode_limit(request.action.placement(), request.reply.image, limits)
        })
    }) {
        send_kitty_response(
            &request.reply,
            request.reply.image.image_id,
            false,
            "ENOSPC",
            request.c1_mode,
            pending_output,
        );
        return (DirtyHint::NONE, None);
    }
    let reply = &request.reply;
    match (request.action, decoded) {
        (
            KittyFileAction::Frame {
                params,
                image_id,
                generation,
                target,
                base,
            },
            decoded,
        ) => {
            let store = &mut terminal.images.kitty_images;
            let current_base = if target.is_none() {
                store.frame_identity(image_id, params.base_frame)
            } else {
                None
            };
            if store.image_generation(image_id) != generation
                || store.get(image_id).is_none()
                || store.frame_identity(image_id, params.frame_number) != target
                || current_base != base
            {
                send_kitty_response(
                    reply,
                    image_id,
                    false,
                    "ENOENT",
                    request.c1_mode,
                    pending_output,
                );
            } else {
                let offload = animation::finish_frame(
                    reply,
                    &params,
                    image_id,
                    decoded,
                    access,
                    Some(request.policy_generation),
                    request.c1_mode,
                    pending_output,
                );
                return (DirtyHint::NONE, offload);
            }
        }
        (KittyFileAction::Query(_), Ok(_)) => {
            send_kitty_response(
                reply,
                reply.image.image_id,
                true,
                "",
                request.c1_mode,
                pending_output,
            );
        }
        (KittyFileAction::Query(_), Err(error)) => {
            send_kitty_response(
                reply,
                reply.image.image_id,
                false,
                super::kitty_decode_error(error),
                request.c1_mode,
                pending_output,
            );
        }
        (KittyFileAction::Transmit { params, target }, decoded) => {
            let screen_epoch = terminal.images.screen_epoch;
            let display = target.as_ref().zip(params.placement.as_ref());
            let pending = display.map_or(Ok(()), |(target, placement)| {
                pending_display_error(
                    &mut terminal.images.pending_kitty_files.displays,
                    target,
                    placement,
                    decoded.as_ref().ok(),
                )
            });
            let state = KittyTransmissionState::borrow(terminal);
            let stale = decoded.is_ok()
                && display.is_some_and(|(target, placement)| {
                    display_target(
                        screen_epoch,
                        reply.image,
                        placement,
                        state.screen,
                        state.viewport,
                        state.store,
                    )
                    .as_ref()
                        != Ok(target.as_ref())
                });
            if let Err(error) = if stale { Err("ENOENT") } else { pending } {
                send_kitty_response(
                    reply,
                    reply.image.image_id,
                    false,
                    error,
                    request.c1_mode,
                    pending_output,
                );
                return (DirtyHint::NONE, None);
            }
            finish_kitty_transmission(
                reply,
                params.placement,
                decoded,
                target.and_then(|target| target.anchor),
                state,
                request.c1_mode,
                pending_output,
            );
            return (DirtyHint::SCREEN, None);
        }
    }
    (DirtyHint::NONE, None)
}

pub(crate) fn deny_kitty_file_request(
    request: KittyFileRequest,
    pending_output: &mut Vec<u8>,
) {
    send_kitty_response(
        &request.reply,
        request.reply.image.image_id,
        false,
        "EPERM",
        request.c1_mode,
        pending_output,
    );
}

#[cfg(feature = "file-media")]
#[cfg(test)]
pub(super) mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use config41::PermissionPolicy;
    use config41::TerminalLimits;

    use crate::graphics::tests::kitty_placeholder;
    use crate::graphics::tests::kitty_virtual_rgba;
    use crate::graphics::tests::visible_images;
    use crate::settings;
    use crate::test_support::TestTerm;

    const PNG_PIXEL: &str = concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
        "iZk9HQAAAABJRU5ErkJggg==",
    );

    pub(in crate::graphics) fn write_temp_payload(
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

    pub(in crate::graphics) fn submit_kitty_transmission(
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
    fn direct_and_deferred_kitty_transmissions_store_or_display_and_reply() {
        let pixels = [0, 255, 0, 255];
        let path = write_temp_payload("successful-transmission", &pixels);
        for file in [None, Some(path.as_path())] {
            for (action, visible_count, cursor_reply) in
                [('t', 0, &b"\x1b[2;5R"[..]), ('T', 1, &b"\x1b[2;6R"[..])]
            {
                let mut term = TestTerm::new_80x24();
                term.process(b"\x1b[2;5H");
                let options = format!("a={action},I=9,f=32,s=1,v=1,c=1,r=1,p=7");
                let response = submit_kitty_transmission(&mut term, &options, &pixels, file);
                assert_eq!(response, b"\x1b_Gi=1,I=9,p=7;OK\x1b\\");
                let query = image41::kitty::parse_command(b"I=9");
                assert_eq!(
                    term.kitty_images().resolve_existing_id(query.reply.image),
                    Some(1)
                );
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
                assert_eq!(response, b"\x1b_Gi=47,p=7;EINVAL: invalid data\x1b\\");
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
            term.inner.pane.protocol.limits.kitty_graphics_storage_bytes = 8;
            term.process(b"\x1b_Ga=T,i=47,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
            term.process(b"\x1b_Ga=t,I=9,f=32,s=1,v=1;/wAA/w==\x1b\\");
            term.take_pending_output();
            let response =
                submit_kitty_transmission(&mut term, "a=t,I=9,f=32,s=2,v=1", &pixels, file);
            assert_eq!(response, b"\x1b_Gi=2,I=9;ENOSPC\x1b\\");
            assert_eq!(visible_images(&term)[0].kitty_image_id, Some(47));
            let query = image41::kitty::parse_command(b"I=9");
            assert_eq!(
                term.kitty_images().resolve_existing_id(query.reply.image),
                Some(1)
            );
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
        term.inner.pane.protocol.limits.kitty_graphics_storage_bytes = 1;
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
            (&b"\x1b[2;5H"[..], &b"\x1b[3;7H"[..]),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(start);
            term.process(format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47;{encoded}\x1b\\").as_bytes());
            let file = term.effects.kitty_file_requests.pop().unwrap().prepare();
            term.process(update);
            let before = term.pane.active.cursor;
            let effects = term.inner.apply_prepared_kitty_file(file);
            assert!(effects.host_bytes.ends_with(b";ENOENT\x1b\\"));
            assert!(term.pane.active.images.is_empty());
            assert_eq!(
                (term.pane.active.cursor.row, term.pane.active.cursor.col),
                (before.row, before.col)
            );
        }
        std::fs::remove_file(payload).unwrap();
    }

    #[test]
    fn deferred_file_display_is_invalidated_by_repeated_clearing_alt_entry() {
        let path = write_temp_payload("repeated-alt-entry", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let upload = format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47,C=1;{encoded}\x1b\\");
        for mode in [47, 1047, 1049] {
            let mut term = TestTerm::new_80x24();
            let entry = format!("\x1b[?{mode}h");
            term.process(entry.as_bytes());
            term.process(upload.as_bytes());
            let file = term.effects.kitty_file_requests.pop().unwrap().prepare();

            term.process(entry.as_bytes());
            assert!(term.on_alt_screen());
            assert_eq!(term.cursor(), (0, 0));

            let effects = term.inner.apply_prepared_kitty_file(file);
            if mode == 47 {
                assert_eq!(effects.host_bytes, b"\x1b_Gi=47;OK\x1b\\");
                assert_eq!(visible_images(&term).len(), 1);
            } else {
                assert_eq!(effects.host_bytes, b"\x1b_Gi=47;ENOENT\x1b\\");
                assert!(visible_images(&term).is_empty());
                assert!(term.kitty_images().get(47).is_none());
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deferred_virtual_upload_survives_cursor_movement() {
        let path = write_temp_payload("virtual-after-cursor-move", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[2;5H");
        term.process(
            format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47,U=1,p=9,c=1,r=1;{encoded}\x1b\\").as_bytes(),
        );
        let file = term.effects.kitty_file_requests.pop().unwrap().prepare();
        term.process(b"\x1b[3;7H");

        let effects = term.inner.apply_prepared_kitty_file(file);
        assert_eq!(effects.host_bytes, b"\x1b_Gi=47,p=9;OK\x1b\\");
        assert!(term.kitty_images().virtual_placement(47, 9).is_some());
        assert_eq!(term.cursor(), (2, 6));
        std::fs::remove_file(path).unwrap();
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
            ids.push(
                term.kitty_images()
                    .resolve_existing_id(query.reply.image)
                    .unwrap(),
            );
        }
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        term.process(b"\x1b_Ga=d,d=N,I=9\x1b\\");
        let query = image41::kitty::parse_command(b"I=9");
        assert_eq!(
            term.kitty_images().resolve_existing_id(query.reply.image),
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
    fn deferred_named_replacement_cannot_restore_a_deleted_placement() {
        let path = write_temp_payload("deleted-placement", &[0, 255, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        for (virtual_placement, delete) in
            [(0, "d=i,i=47,p=9"), (0, "d=p,x=1,y=1"), (1, "d=i,i=47,p=9")]
        {
            let mut term = TestTerm::new_80x24();
            let options = format!("a=T,f=32,s=1,v=1,i=47,p=9,C=1,U={virtual_placement},c=1,r=1");
            term.process(format!("\x1b_G{options};/wAA/w==\x1b\\").as_bytes());
            term.process(format!("\x1b_G{options},t=f;{encoded}\x1b\\").as_bytes());
            let file = term.effects.kitty_file_requests.pop().unwrap().prepare();

            term.process(format!("\x1b_Ga=d,{delete}\x1b\\").as_bytes());
            let response = term.inner.apply_prepared_kitty_file(file);
            assert_eq!(response.host_bytes, b"\x1b_Gi=47,p=9;ENOENT\x1b\\");
            assert!(visible_images(&term).is_empty());
            assert!(term.kitty_images().virtual_placement(47, 9).is_none());
            assert_eq!(
                term.kitty_images().get(47).unwrap().frames[0].pixels,
                [255, 0, 0, 255]
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deleting_a_pending_named_kitty_placement_prevents_it_from_appearing() {
        let path = write_temp_payload("deleted-pending-slot", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        for (selector, placement, canceled) in [('I', 9, true), ('i', 9, true), ('I', 8, false)] {
            let mut term = TestTerm::new_80x24();
            term.process(
                format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47,p=9,C=1;{encoded}\x1b\\").as_bytes(),
            );
            let request = term.effects.kitty_file_requests.pop().unwrap();
            term.process(format!("\x1b_Ga=d,d={selector},i=47,p={placement}\x1b\\").as_bytes());

            let response = term.inner.apply_prepared_kitty_file(request.prepare());
            let status = if canceled { "ENOENT" } else { "OK" };
            assert_eq!(
                response.host_bytes,
                format!("\x1b_Gi=47,p=9;{status}\x1b\\").as_bytes()
            );
            assert_eq!(term.kitty_images().get(47).is_none(), canceled);
            assert_eq!(visible_images(&term).is_empty(), canceled);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn bulk_kitty_delete_and_full_erase_cancel_pending_physical_displays() {
        let pixels = [255, 0, 0, 255];
        let path = write_temp_payload("bulk-deleted-display", &pixels);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let display = format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=47,p=9,C=1;{encoded}\x1b\\");
        for delete in [
            b"\x1b_Ga=d,d=a\x1b\\".as_slice(),
            b"\x1b_Ga=d,d=A\x1b\\",
            b"\x1b_Ga=d\x1b\\",
            b"\x1b[2J",
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(display.as_bytes());
            term.process(format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,I=8,C=1;{encoded}\x1b\\").as_bytes());
            term.process(format!("\x1b_Ga=t,t=f,f=32,s=1,v=1,i=48;{encoded}\x1b\\").as_bytes());
            term.process(
                format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=49,p=9,U=1,c=1,r=1;{encoded}\x1b\\")
                    .as_bytes(),
            );
            term.process(delete);
            let requests = std::mem::take(&mut term.effects.kitty_file_requests);
            assert_eq!(requests.len(), 4);
            let replies: Vec<_> = requests
                .into_iter()
                .map(|request| {
                    term.inner
                        .apply_prepared_kitty_file(request.prepare())
                        .host_bytes
                })
                .collect();
            assert_eq!(
                replies,
                [
                    b"\x1b_Gi=47,p=9;ENOENT\x1b\\".as_slice(),
                    b"\x1b_Gi=0,I=8;ENOENT\x1b\\",
                    b"\x1b_Gi=48;OK\x1b\\",
                    b"\x1b_Gi=49,p=9;OK\x1b\\",
                ],
                "{delete:?}"
            );
            assert!(visible_images(&term).is_empty());
            assert!(term.kitty_images().get(47).is_none());
            assert!(term.kitty_images().get(48).is_some());
            assert!(term.kitty_images().virtual_placement(49, 9).is_some());
            let response = submit_kitty_transmission(
                &mut term,
                "a=T,f=32,s=1,v=1,i=47,p=9,C=1",
                &pixels,
                Some(&path),
            );
            assert_eq!(response, b"\x1b_Gi=47,p=9;OK\x1b\\");
            assert_eq!(visible_images(&term).len(), 1);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn bulk_kitty_delete_and_full_erase_preserve_pending_placements_outside_the_right_edge() {
        let raw = write_temp_payload("bulk-offscreen-raw", &[255, 0, 0, 255]);
        let png = write_temp_payload("bulk-offscreen-png", &BASE64.decode(PNG_PIXEL).unwrap());
        for (path, format) in [(&raw, "f=32,s=1,v=1"), (&png, "f=100")] {
            let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
            for delete in [
                b"\x1b_Ga=d,d=a\x1b\\".as_slice(),
                b"\x1b_Ga=d,d=A\x1b\\",
                b"\x1b_Ga=d\x1b\\",
                b"\x1b[2J",
            ] {
                let mut term = TestTerm::new(10, 4, 20, 16, 8);
                term.process(b"\x1b[1;10H");
                for (id, cols) in [(7, 6), (8, 3)] {
                    term.process(
                        format!("\x1b_Ga=T,t=f,{format},i={id},c={cols},r=1,C=1;{encoded}\x1b\\")
                            .as_bytes(),
                    );
                }
                term.process(delete);

                let requests = std::mem::take(&mut term.effects.kitty_file_requests);
                let replies: Vec<_> = requests
                    .into_iter()
                    .map(|request| term.inner.apply_kitty_file_request(request).host_bytes)
                    .collect();
                assert_eq!(
                    replies,
                    [b"\x1b_Gi=7;OK\x1b\\".as_slice(), b"\x1b_Gi=8;ENOENT\x1b\\"],
                    "{format}: {delete:?}"
                );
                assert!(visible_images(&term).is_empty());

                term.resize(16, 4);
                let images = visible_images(&term);
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].kitty_image_id, Some(7));
            }
        }
        std::fs::remove_file(raw).unwrap();
        std::fs::remove_file(png).unwrap();
    }

    #[test]
    fn deleting_a_layer_cancels_only_pending_physical_displays_on_that_layer() {
        let pixels = [255, 0, 0, 255];
        let path = write_temp_payload("deleted-layer", &pixels);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        for selector in ['z', 'Z'] {
            let mut term = TestTerm::new_80x24();
            let mut requests = Vec::new();
            for options in [
                "a=T,i=47,p=9,z=3",
                "a=T,I=8,z=3",
                "a=T,i=48,p=9,z=-3",
                "a=t,i=49,z=3",
                "a=T,i=50,p=9,z=3,U=1,c=1,r=1",
            ] {
                term.process(
                    format!("\x1b_G{options},t=f,f=32,s=1,v=1,C=1;{encoded}\x1b\\").as_bytes(),
                );
                requests.push(term.effects.kitty_file_requests.pop().unwrap());
            }
            term.process(format!("\x1b_Ga=d,d={selector},z=3\x1b\\").as_bytes());
            let replies: Vec<_> = requests
                .into_iter()
                .map(|request| term.inner.apply_kitty_file_request(request).host_bytes)
                .collect();
            assert_eq!(
                replies,
                [
                    b"\x1b_Gi=47,p=9;ENOENT\x1b\\".as_slice(),
                    b"\x1b_Gi=0,I=8;ENOENT\x1b\\",
                    b"\x1b_Gi=48,p=9;OK\x1b\\",
                    b"\x1b_Gi=49;OK\x1b\\",
                    b"\x1b_Gi=50,p=9;OK\x1b\\",
                ]
            );
            assert!(term.kitty_images().get(47).is_none());
            assert!(term.kitty_images().virtual_placement(50, 9).is_some());
            assert_eq!(visible_images(&term).len(), 1);
            let response = submit_kitty_transmission(
                &mut term,
                "a=T,f=32,s=1,v=1,i=47,p=9,z=3,C=1",
                &pixels,
                Some(&path),
            );
            assert_eq!(response, b"\x1b_Gi=47,p=9;OK\x1b\\");
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn spatial_kitty_deletes_match_pending_file_placements() {
        let raw = write_temp_payload("spatial-raw", &[255, 0, 0, 255]);
        let png = write_temp_payload("spatial-png", &BASE64.decode(PNG_PIXEL).unwrap());
        for (path, format) in [(&raw, "f=32,s=1,v=1"), (&png, "f=100")] {
            let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
            for (delete, canceled) in [
                ("d=c", true),
                ("d=C", true),
                ("d=p,x=1,y=1", true),
                ("d=P,x=2,y=1", false),
                ("d=q,x=1,y=1,z=-3", true),
                ("d=Q,x=1,y=1,z=3", false),
                ("d=X,x=1", true),
                ("d=x,x=2", false),
                ("d=Y,y=1", true),
                ("d=y,y=2", false),
            ] {
                let mut term = TestTerm::new_80x24();
                term.process(
                    format!("\x1b_Ga=T,t=f,{format},i=47,C=1,z=-3;{encoded}\x1b\\").as_bytes(),
                );
                let request = term.effects.kitty_file_requests.pop().unwrap();
                term.process(b"\x1b_Ga=display,i=47\x1b\\");
                term.process(format!("\x1b_Ga=d,{delete}\x1b\\").as_bytes());

                let status = if canceled { "ENOENT" } else { "OK" };
                let response = term.inner.apply_kitty_file_request(request);
                assert_eq!(
                    response.host_bytes,
                    format!("\x1b_Gi=47;{status}\x1b\\").as_bytes(),
                    "{format}: {delete}"
                );
                assert_eq!(visible_images(&term).is_empty(), canceled);
            }

            let mut term = TestTerm::new(10, 4, 20, 16, 8);
            term.process(
                format!("\x1b_Ga=T,t=f,{format},i=47,c=2,r=1,C=1;{encoded}\x1b\\").as_bytes(),
            );
            term.process(format!("\x1b_Ga=T,t=f,{format},i=48,C=1;{encoded}\x1b\\").as_bytes());
            term.process(b"\x1b_Ga=d,d=x,x=2\x1b\\");
            let requests = std::mem::take(&mut term.effects.kitty_file_requests);
            let responses: Vec<_> = requests
                .into_iter()
                .map(|request| term.inner.apply_kitty_file_request(request).host_bytes)
                .collect();
            assert_eq!(
                responses,
                [
                    b"\x1b_Gi=47;ENOENT\x1b\\".as_slice(),
                    b"\x1b_Gi=48;OK\x1b\\"
                ],
                "{format}"
            );
        }
        std::fs::remove_file(raw).unwrap();
        std::fs::remove_file(png).unwrap();
    }

    #[test]
    fn spatial_delete_matches_pending_children_of_a_virtual_parent() {
        let raw = write_temp_payload("virtual-child-raw", &[255, 0, 0, 255]);
        let png = write_temp_payload("virtual-child-png", &BASE64.decode(PNG_PIXEL).unwrap());
        for (path, format) in [(&raw, "f=32,s=1,v=1"), (&png, "f=100")] {
            let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
            for (column, status) in [(6, "ENOENT"), (7, "OK")] {
                let mut term = TestTerm::new_80x24();
                term.process(&kitty_virtual_rgba(7, &[255; 8]));
                term.process(b"\x1b[1;4H");
                term.process(kitty_placeholder(7).as_bytes());
                term.process(
                    format!("\x1b_Ga=T,t=f,{format},i=47,P=7,H=2,C=1;{encoded}\x1b\\").as_bytes(),
                );
                let request = term.effects.kitty_file_requests.pop().unwrap();

                term.process(format!("\x1b_Ga=d,d=p,x={column},y=1\x1b\\").as_bytes());
                let response = term.inner.apply_kitty_file_request(request);
                assert_eq!(
                    response.host_bytes,
                    format!("\x1b_Gi=47;{status}\x1b\\").as_bytes(),
                    "{format}: column {column}"
                );
                assert_eq!(
                    visible_images(&term)
                        .into_iter()
                        .find(|image| image.kitty_image_id == Some(47))
                        .map(|image| image.screen_col),
                    (status == "OK").then_some(5)
                );
            }
        }
        std::fs::remove_file(raw).unwrap();
        std::fs::remove_file(png).unwrap();
    }

    #[test]
    fn pending_encoded_kitty_placement_bounds_distinct_spatial_hit_tests() {
        let path = write_temp_payload("spatial-hit-limit", &BASE64.decode(PNG_PIXEL).unwrap());
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        for (distinct, status) in [(false, "OK"), (true, "ENOSPC")] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("\x1b_Ga=T,t=f,f=100,i=47,C=1;{encoded}\x1b\\").as_bytes());
            let request = term.effects.kitty_file_requests.pop().unwrap();
            for index in 0..=super::MAX_DEFERRED_SPATIAL_HITS {
                let col = if distinct { index + 2 } else { 2 };
                term.process(format!("\x1b_Ga=d,d=x,x={col}\x1b\\").as_bytes());
            }

            let response = term.inner.apply_kitty_file_request(request);
            assert_eq!(
                response.host_bytes,
                format!("\x1b_Gi=47;{status}\x1b\\").as_bytes()
            );
            assert_eq!(visible_images(&term).is_empty(), distinct);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn mismatched_kitty_delete_identity_preserves_stored_and_pending_displays() {
        let path = write_temp_payload("mismatched-delete-identity", &[0, 255, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        for (setup, id, delete, error) in [
            ("i=7", 7, "d=N,i=7", b"\x1b_Gi=7;EINVAL\x1b\\".as_slice()),
            ("I=7", 1, "d=I,I=7", b"\x1b_Gi=0,I=7;EINVAL\x1b\\"),
            ("i=7", 7, " d=i,i=7", b"\x1b_Gi=7;EINVAL\x1b\\"),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(
                format!("\x1b_Ga=T,f=32,s=1,v=1,{setup},C=1,q=2;/wAA/w==\x1b\\").as_bytes(),
            );
            term.process(
                format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i={id},C=1;{encoded}\x1b\\").as_bytes(),
            );
            let request = term.effects.kitty_file_requests.pop().unwrap();

            term.process(format!("\x1b_Ga=d,{delete}\x1b\\").as_bytes());
            assert_eq!(term.take_pending_output(), error);
            assert_eq!(visible_images(&term)[0].kitty_image_id, Some(id));

            let response = term.inner.apply_prepared_kitty_file(request.prepare());
            assert_eq!(
                response.host_bytes,
                format!("\x1b_Gi={id};OK\x1b\\").as_bytes()
            );
            assert_eq!(visible_images(&term)[0].kitty_image_id, Some(id));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn lowercase_kitty_id_delete_preserves_pending_pixel_uploads() {
        let pixels = [255, 0, 0, 255];
        let path = write_temp_payload("deleted-pixel-upload", &pixels);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        for (setup, selector, id, identity, status) in [
            ("", 'i', 47, "i=47", "OK"),
            ("", 'I', 47, "i=47", "ENOENT"),
            ("a=T,i=47", 'i', 47, "i=47", "OK"),
            ("a=T,I=99", 'n', 1, "I=99", "OK"),
        ] {
            let mut term = TestTerm::new_80x24();
            if !setup.is_empty() {
                term.process(
                    format!("\x1b_G{setup},f=32,s=1,v=1,C=1,q=2;AAAA/w==\x1b\\").as_bytes(),
                );
                assert_eq!(visible_images(&term).len(), 1);
            }
            term.process(format!("\x1b_Ga=t,t=f,f=32,s=1,v=1,i={id};{encoded}\x1b\\").as_bytes());
            let request = term.effects.kitty_file_requests.pop().unwrap();
            term.process(format!("\x1b_Ga=d,d={selector},{identity}\x1b\\").as_bytes());
            assert!(visible_images(&term).is_empty());

            let response = term.inner.apply_prepared_kitty_file(request.prepare());
            assert_eq!(
                response.host_bytes,
                format!("\x1b_Gi={id};{status}\x1b\\").as_bytes()
            );
            let stored = term.kitty_images().get(id);
            assert_eq!(
                stored.map(|image| image.frames[0].pixels.as_slice()),
                (status == "OK").then_some(pixels.as_slice())
            );
            assert!(visible_images(&term).is_empty());
        }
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
    fn lowercase_kitty_range_delete_cancels_pending_placements_in_that_range() {
        let path = write_temp_payload("lowercase-range-delete", &[255, 0, 0, 255]);
        let payload = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        for (action, options) in [
            ('T', "i=40"),
            ('T', "i=47,p=9"),
            ('t', "i=50"),
            ('T', "i=51,p=9"),
        ] {
            term.process(
                format!("\x1b_Ga={action},t=f,f=32,s=1,v=1,{options},C=1;{payload}\x1b\\")
                    .as_bytes(),
            );
        }
        let requests = std::mem::take(&mut term.effects.kitty_file_requests);
        assert_eq!(requests.len(), 4);
        term.process(b"\x1b_Ga=d,d=r,x=40,y=50\x1b\\");
        let replies: Vec<_> = requests
            .into_iter()
            .map(|request| {
                term.inner
                    .apply_prepared_kitty_file(request.prepare())
                    .host_bytes
            })
            .collect();
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            replies,
            [
                b"\x1b_Gi=40;ENOENT\x1b\\".as_slice(),
                b"\x1b_Gi=47,p=9;ENOENT\x1b\\",
                b"\x1b_Gi=50;OK\x1b\\",
                b"\x1b_Gi=51,p=9;OK\x1b\\",
            ]
        );
        assert!(term.kitty_images().get(50).is_some());
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kitty_image_id, Some(51));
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

    #[cfg(target_os = "linux")]
    #[test]
    fn temporary_media_requires_current_permission_and_consumes_only_the_approved_name() {
        use std::io::Write;
        for (medium, root) in [('t', "/tmp"), ('s', "/dev/shm")] {
            let name = format!("tty-graphics-protocol-{}-{medium}", std::process::id());
            let path = std::path::Path::new(root).join(&name);
            std::fs::File::create_new(&path)
                .unwrap()
                .write_all(&[0, 1, 2, 3, 4])
                .unwrap();
            let input = if medium == 's' {
                format!("/{name}")
            } else {
                path.display().to_string()
            };
            let encoded = BASE64.encode(input);
            let query = format!("\x1b_Ga=q,t={medium},f=32,s=1,v=1,O=1,S=4,i=7;{encoded}\x1b\\");
            let mut term = TestTerm::new_80x24();
            let mut permissions = term.inner.pane.protocol.feature_permissions.clone();
            permissions.kitty_graphics_temporary_media = true;
            settings::set_feature_permissions(&mut term.inner.pane.protocol, permissions.clone());
            term.process(query.as_bytes());
            let request = term.effects.kitty_file_requests.pop().unwrap();
            assert!(request.permission_feature().contains(&name));
            permissions.kitty_graphics_temporary_media = false;
            settings::set_feature_permissions(&mut term.inner.pane.protocol, permissions.clone());
            assert!(!request.allowed_by(&term.inner));
            assert!(path.exists());
            permissions.kitty_graphics_temporary_media = true;
            permissions.kitty_graphics_files = PermissionPolicy::Allow;
            settings::set_feature_permissions(&mut term.inner.pane.protocol, permissions);
            term.process(query.as_bytes());
            assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;OK\x1b\\");
            assert!(!path.exists());
            for (action, red) in [('T', 1), ('f', 42)] {
                std::fs::File::create_new(&path)
                    .unwrap()
                    .write_all(&[0, red, 2, 3, 255])
                    .unwrap();
                term.process(query.replace("a=q", &format!("a={action}")).as_bytes());
                assert!(term.take_pending_output().ends_with(b";OK\x1b\\"));
                assert!(!path.exists());
            }
            assert_eq!(
                visible_images(&term)[0].image.frames[0].pixels,
                [1, 2, 3, 255]
            );
            term.process(b"\x1b_Ga=a,i=7,c=2\x1b\\");
            assert_eq!(
                visible_images(&term)[0].image.frames[0].pixels,
                [42, 2, 3, 255]
            );
        }
    }

    #[test]
    fn a_temporary_file_query_is_disabled_by_default_and_never_requests_approval() {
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
    fn kitty_file_queries_coalesce_within_the_new_policy_generation() {
        let path = write_temp_payload("queries-after-policy-change", &[1, 2, 3, 4]);
        let query = kitty_file_query(&path);
        let mut term = TestTerm::new_80x24();
        term.process(&query);
        for policy in [PermissionPolicy::Deny, PermissionPolicy::Ask] {
            let mut permissions = term.inner.pane.protocol.feature_permissions.clone();
            permissions.kitty_graphics_files = policy;
            settings::set_feature_permissions(&mut term.inner.pane.protocol, permissions);
        }

        term.process(&query.repeat(crate::effects::MAX_PERMISSION_REQUESTS + 1));
        assert!(term.take_pending_output().is_empty());
        let requests = &term.effects.kitty_file_requests;
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].allowed_by(&term.inner));
        assert!(requests[1].allowed_by(&term.inner));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn kitty_file_payload_allow_reads_without_prompt() {
        let path = write_temp_payload("allow.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();
        let mut permissions = term.inner.pane.protocol.feature_permissions.clone();
        permissions.kitty_graphics_files = PermissionPolicy::Allow;
        settings::set_feature_permissions(&mut term.inner.pane.protocol, permissions);

        term.process(&kitty_file_query(&path));

        assert!(term.effects.kitty_file_requests.is_empty());
        assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;OK\x1b\\");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn kitty_file_payload_deny_replies_permission_error() {
        let path = write_temp_payload("deny.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();
        let mut permissions = term.inner.pane.protocol.feature_permissions.clone();
        permissions.kitty_graphics_files = PermissionPolicy::Deny;
        settings::set_feature_permissions(&mut term.inner.pane.protocol, permissions);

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
    fn kitty_file_reports_insufficient_pixel_storage_after_approval() {
        let path = write_temp_payload("limit.rgba", &[1, 2, 3, 4]);
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                kitty_graphics_storage_bytes: 3,
                ..TerminalLimits::default()
            },
        );

        term.process(&kitty_file_query(&path));
        let request = term.effects.kitty_file_requests.pop().expect("request");
        let effects = term.inner.apply_kitty_file_request(request);
        term.effects.extend(effects);

        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=7;ENOMEM: out of memory\x1b\\"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn deferred_kitty_file_placement_signals_input_mirror_changes() {
        let path = write_temp_payload("mirror-scroll.rgba", &[255, 0, 0, 255]);
        let encoded = BASE64.encode(path.to_string_lossy().as_bytes());
        let mut term = TestTerm::new_80x24();
        for i in 0..30 {
            term.process(format!("line-{i}\r\n").as_bytes());
        }
        assert_eq!(term.inner.scroll_viewport_up(1), 1);
        assert_eq!(term.inner.input_mirror().viewport_offset, 1);

        // Quiet 3-row placement at the bottom row scrolls the viewport and
        // increases viewport_offset to keep the user's reading position pinned.
        term.process(format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,r=3,q=2,i=48;{encoded}\x1b\\").as_bytes());
        let file = term.effects.kitty_file_requests.pop().unwrap().prepare();
        let effects = term.inner.apply_prepared_kitty_file(file);
        assert!(effects.host_bytes.is_empty());
        assert_eq!(term.inner.input_mirror().viewport_offset, 3);
        assert!(!effects.input_context_changed);
        assert!(!effects.pane_input_mirror_changed);
        assert!(effects.view_input_mirror_changed);
        assert!(effects.input_mirror_changed());

        let _ = std::fs::remove_file(path);
    }
}
