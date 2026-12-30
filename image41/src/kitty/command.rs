use super::action::*;
use crate::parse_decimal_u32;

/// All key=value fields from a single kitty graphics APC escape.
///
/// Animation actions reuse the layout keys: `s/v` are state/loops for `a=a`,
/// `r/c` are frame numbers, `z` is the frame gap, and `X/Y/C` select
/// composition coordinates, background color, or overwrite mode as defined by
/// the action.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WireCommand {
    /// Whether the control block contains metadata beyond action and
    /// continuation.
    has_command_header: bool,
    /// Whether the action was explicit in the control block.
    has_explicit_action: bool,
    /// `a` - action (default `t`, or zero if an action value was malformed).
    action: u8,
    /// `e` - action whose supported options a feature query asks about.
    feature_query: Option<u8>,
    /// `f` - pixel format: 24 (RGB), 32 (RGBA, default), 100 (PNG by spec;
    /// term41 also accepts JPEG bytes as a compatibility extension).
    format: u32,
    /// `t` - transmission medium: `d` direct, `f` file, `t` temporary file,
    /// `s` shared memory. The terminal gates local access separately.
    transmission: u8,
    /// `o` - compression: 0 none, `z` zlib.
    compression: u8,
    /// `i` - image id (1-4294967295, 0 = unset).
    image_id: u32,
    /// `I` - image number (client-assigned, terminal maps to an id).
    image_number: u32,
    /// An `i` or `I` field did not contain a complete unsigned decimal value.
    malformed_image_identity: bool,
    /// `p` - placement id.
    placement_id: u32,
    /// `s` - source image width in pixels (required for raw formats).
    width: u32,
    /// `v` - source image height in pixels (required for raw formats).
    height: u32,
    /// `S` - bytes to read from file payloads (0 = to end).
    data_size: u32,
    /// `O` - byte offset to read from file payloads.
    data_offset: u32,
    /// `x` - left edge of the source rectangle (pixels).
    src_x: u32,
    /// `y` - top edge of the source rectangle (pixels).
    src_y: u32,
    /// `w` - width of the source rectangle (0 = full width).
    src_w: u32,
    /// `h` - height of the source rectangle (0 = full height).
    src_h: u32,
    /// `c` - display columns (0 = auto).
    columns: u32,
    /// `r` - display rows (0 = auto).
    rows: u32,
    /// `X` - pixel offset within the cell (horizontal).
    cell_x_offset: u32,
    /// `Y` - pixel offset within the cell (vertical).
    cell_y_offset: u32,
    /// `z` - z-index for stacking order.
    z_index: i32,
    /// `m` - more data: 1 = more chunks follow, 0 = final chunk.
    more: u8,
    /// `q` - suppress responses: 0 = normal, 1 = suppress OK, 2 = suppress all.
    quiet: u8,
    /// `C` - cursor movement: 0 = move cursor, 1 = don't move.
    no_move_cursor: bool,
    /// `U` - create a virtual placement for Unicode placeholders.
    virtual_placement: bool,
    /// `P` - parent image id for relative placement.
    parent_image_id: u32,
    /// `Q` - parent placement id for relative placement.
    parent_placement_id: u32,
    /// `H` - horizontal cell offset from the parent placement.
    relative_col_offset: i32,
    /// `V` - vertical cell offset from the parent placement.
    relative_row_offset: i32,
    /// `d` - delete specifier character.
    delete: u8,
}

impl Default for WireCommand {
    fn default() -> Self {
        Self {
            has_command_header: false,
            has_explicit_action: false,
            action: b't',
            feature_query: None,
            format: 32,
            transmission: b'd',
            compression: 0,
            image_id: 0,
            image_number: 0,
            malformed_image_identity: false,
            placement_id: 0,
            width: 0,
            height: 0,
            data_size: 0,
            data_offset: 0,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            columns: 0,
            rows: 0,
            cell_x_offset: 0,
            cell_y_offset: 0,
            z_index: 0,
            more: 0,
            quiet: 0,
            no_move_cursor: false,
            virtual_placement: false,
            parent_image_id: 0,
            parent_placement_id: 0,
            relative_col_offset: 0,
            relative_row_offset: 0,
            delete: 0,
        }
    }
}

/// Packet fields shared by all Kitty actions and their error replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyReply {
    pub image: ImageIdentity,
    pub placement_id: u32,
    pub frame_number: Option<u32>,
    pub quiet: QuietMode,
    pub malformed_image_identity: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedKittyCommand;

/// One Kitty graphics packet, including chunk framing and undecoded payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyPacket {
    pub action: Result<KittyAction, MalformedKittyCommand>,
    pub reply: KittyReply,
    pub more: bool,
    pub payload: Vec<u8>,
    has_command_header: bool,
    explicit_action: Option<u8>,
}

impl KittyPacket {
    /// Whether this packet can extend an upload started by `first`.
    pub fn continues_transmission(
        &self,
        first: &Self,
    ) -> bool {
        self.action.is_ok()
            && !self.has_command_header
            && self
                .explicit_action
                .is_none_or(|action| action == first.explicit_action.unwrap_or(b't'))
    }
}

/// Parse a Kitty APC after its leading `G`.
pub fn parse_command(payload: &[u8]) -> KittyPacket {
    let mut cmd = WireCommand::default();
    let (control, data) = match payload.iter().position(|&b| b == b';') {
        Some(pos) => (&payload[..pos], &payload[pos + 1..]),
        None => (payload, &[] as &[u8]),
    };

    // Temporary transfers can remove their sources, so reject malformed
    // fields that could change the medium, range, or decoded pixels.
    const TEMP_MEDIA_KEYS: &[u8] = b"tSOfsvo";
    let mut temp_media_seen = [false; TEMP_MEDIA_KEYS.len()];
    let mut temp_media_invalid = false;
    let mut delete_field_invalid = false;
    for field in control.split(|&byte| byte == b',') {
        let mut parts = field.splitn(2, |&byte| byte == b'=');
        let key = parts.next().unwrap_or_default();
        let value = parts.next();
        if let [trimmed_key] = key.trim_ascii() {
            // The parser ignores padded keys. Reject them where ignoring
            // the key could broaden a delete or change a temporary transfer.
            let strict_value = if key.len() == 1 {
                value.unwrap_or_default()
            } else {
                &[]
            };
            delete_field_invalid |= malformed_delete_field(*trimmed_key, strict_value);
            if let Some(index) = TEMP_MEDIA_KEYS.iter().position(|k| k == trimmed_key) {
                let valid = match trimmed_key {
                    b't' => strict_value.len() == 1,
                    b'o' => strict_value == b"z",
                    _ => parse_decimal_u32(strict_value).is_some(),
                };
                temp_media_invalid |= temp_media_seen[index] || !valid;
                temp_media_seen[index] = true;
            }
        }
        if let ([key], Some(value)) = (key, value) {
            cmd.has_command_header |= !matches!(*key, b'a' | b'm' | b'q');
            cmd.has_explicit_action |= *key == b'a';
            apply_key(&mut cmd, *key, value);
        } else if matches!(key.trim_ascii(), b"i" | b"I") {
            cmd.malformed_image_identity = true;
        }
    }

    if matches!(cmd.transmission, b't' | b's') && temp_media_invalid {
        cmd.action = 0;
    }
    KittyPacket {
        action: project_action(&cmd, delete_field_invalid),
        reply: KittyReply {
            image: cmd.image(),
            placement_id: cmd.placement_id,
            frame_number: matches!(cmd.action, b'f' | b'a').then_some(cmd.rows),
            quiet: match cmd.quiet {
                0 => QuietMode::Normal,
                1 => QuietMode::ErrorsOnly,
                _ => QuietMode::Silent,
            },
            malformed_image_identity: cmd.malformed_image_identity,
        },
        more: cmd.more == 1,
        payload: data.to_vec(),
        has_command_header: cmd.has_command_header,
        explicit_action: cmd.has_explicit_action.then_some(cmd.action),
    }
}

fn project_action(
    cmd: &WireCommand,
    delete_field_invalid: bool,
) -> Result<KittyAction, MalformedKittyCommand> {
    if cmd.action == 0 || cmd.malformed_image_identity {
        return Err(MalformedKittyCommand);
    }
    Ok(match cmd.action {
        b'q' => match cmd.feature_query {
            Some(key) => KittyAction::FeatureQuery(FeatureQuery::new(key, cmd)),
            None => KittyAction::Query(cmd.image_data()),
        },
        b't' | b'T' => KittyAction::Transmit(TransmitParams {
            data: cmd.image_data(),
            placement: (cmd.action == b'T').then(|| cmd.placement()),
        }),
        b'p' => KittyAction::Place(cmd.placement()),
        b'd' => {
            let target = cmd.delete_target();
            let missing_image = matches!(
                target.selector,
                DeleteSelector::Image {
                    image: ImageIdentity {
                        image_id: 0,
                        image_number: 0
                    },
                    ..
                }
            );
            if delete_field_invalid || missing_image {
                return Err(MalformedKittyCommand);
            }
            KittyAction::Delete(target)
        }
        b'f' => KittyAction::TransmitFrame(cmd.frame_transmission()),
        b'a' => KittyAction::ControlAnimation(cmd.animation_control()),
        b'c' => KittyAction::ComposeFrame(cmd.frame_composition()),
        _ => KittyAction::Unsupported,
    })
}

impl WireCommand {
    fn image(&self) -> ImageIdentity {
        ImageIdentity {
            image_id: self.image_id,
            image_number: self.image_number,
        }
    }

    fn image_data(&self) -> ImageData {
        ImageData {
            format: match self.format {
                24 => PixelFormat::Rgb,
                32 => PixelFormat::Rgba,
                100 => PixelFormat::Encoded,
                _ => PixelFormat::Unsupported,
            },
            medium: match self.transmission {
                b'd' => TransmissionMedium::Direct,
                b'f' => TransmissionMedium::File,
                b't' => TransmissionMedium::TemporaryFile,
                b's' => TransmissionMedium::SharedMemory,
                _ => TransmissionMedium::Unsupported,
            },
            compression: match self.compression {
                0 => Compression::None,
                b'z' => Compression::Zlib,
                _ => Compression::Unsupported,
            },
            pixel_width: self.width,
            pixel_height: self.height,
            file_size: self.data_size,
            file_offset: self.data_offset,
        }
    }

    fn placement(&self) -> PlacementParams {
        PlacementParams {
            placement_id: self.placement_id,
            source_rect: [self.src_x, self.src_y, self.src_w, self.src_h],
            columns: self.columns,
            rows: self.rows,
            cell_x_offset: self.cell_x_offset,
            cell_y_offset: self.cell_y_offset,
            z_index: self.z_index,
            no_move_cursor: self.no_move_cursor,
            virtual_placement: self.virtual_placement,
            parent_image_id: self.parent_image_id,
            parent_placement_id: self.parent_placement_id,
            relative_col_offset: self.relative_col_offset,
            relative_row_offset: self.relative_row_offset,
        }
    }

    fn frame_transmission(&self) -> FrameTransmitParams {
        FrameTransmitParams {
            data: self.image_data(),
            frame_number: self.rows,
            base_frame: self.columns,
            destination_x: self.src_x,
            destination_y: self.src_y,
            background_rgba: self.cell_y_offset,
            blend: match self.cell_x_offset {
                0 => FrameBlend::Alpha,
                1 => FrameBlend::Overwrite,
                _ => FrameBlend::Unsupported,
            },
            gap_ms: self.z_index,
        }
    }

    fn animation_control(&self) -> AnimationControlParams {
        AnimationControlParams {
            current_frame: self.columns,
            timed_frame: self.rows,
            gap_ms: self.z_index,
            playback: match self.width {
                0 => AnimationPlayback::Unchanged,
                1 => AnimationPlayback::Stopped,
                2 => AnimationPlayback::Loading,
                3 => AnimationPlayback::Running,
                _ => AnimationPlayback::Unsupported,
            },
            loop_count: self.height.checked_sub(1),
        }
    }

    fn frame_composition(&self) -> FrameComposeParams {
        FrameComposeParams {
            source_frame: self.rows,
            destination_frame: self.columns,
            source_x: self.cell_x_offset,
            source_y: self.cell_y_offset,
            destination_x: self.src_x,
            destination_y: self.src_y,
            region_width: self.src_w,
            region_height: self.src_h,
            overwrite: self.no_move_cursor,
        }
    }

    fn delete_target(&self) -> KittyDeleteTarget {
        use DeleteSelector as Delete;
        use SpatialSelector as Spatial;
        let selector = match self.delete.to_ascii_lowercase() {
            0 | b'a' => Delete::Spatial(Spatial::Visible),
            b'c' => Delete::Spatial(Spatial::Cursor),
            b'i' => Delete::Image {
                image: ImageIdentity {
                    image_id: self.image_id,
                    image_number: 0,
                },
                placement_id: self.placement_id,
            },
            b'n' => Delete::Image {
                image: ImageIdentity {
                    image_id: 0,
                    image_number: self.image_number,
                },
                placement_id: self.placement_id,
            },
            b'f' => Delete::Frame {
                image: self.image(),
                frame_number: self.rows,
            },
            b'p' | b'q' => Delete::Spatial(Spatial::Cell {
                column: self.src_x,
                row: self.src_y,
                layer: self
                    .delete
                    .eq_ignore_ascii_case(&b'q')
                    .then_some(self.z_index),
            }),
            b'x' => Delete::Spatial(Spatial::Column(self.src_x)),
            b'y' => Delete::Spatial(Spatial::Row(self.src_y)),
            b'r' => Delete::ImageRange {
                first: self.src_x,
                last: self.src_y,
            },
            b'z' => Delete::Layer(self.z_index),
            _ => Delete::Unsupported,
        };
        KittyDeleteTarget {
            free_data: self.delete.is_ascii_uppercase(),
            selector,
        }
    }
}

/// The action and supported options requested by a feature query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureQuery {
    key: u8,
    options: FeatureOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeatureOptions {
    Transmit(TransmitParams),
    Place(PlacementParams),
    Delete(u8, DeleteSelector),
    Frame(FrameTransmitParams),
    ControlAnimation(AnimationControlParams),
    ComposeFrame(FrameComposeParams),
    Unsupported,
}

impl FeatureQuery {
    fn new(
        key: u8,
        cmd: &WireCommand,
    ) -> Self {
        let options = match key {
            b't' | b'T' => FeatureOptions::Transmit(TransmitParams {
                data: cmd.image_data(),
                placement: (key == b'T').then(|| cmd.placement()),
            }),
            b'p' => FeatureOptions::Place(cmd.placement()),
            b'd' => FeatureOptions::Delete(cmd.delete, cmd.delete_target().selector),
            b'f' => FeatureOptions::Frame(cmd.frame_transmission()),
            b'a' => FeatureOptions::ControlAnimation(cmd.animation_control()),
            b'c' => FeatureOptions::ComposeFrame(cmd.frame_composition()),
            _ => FeatureOptions::Unsupported,
        };
        Self { key, options }
    }

    pub fn medium(self) -> Option<TransmissionMedium> {
        match self.options {
            FeatureOptions::Transmit(params) => Some(params.data.medium),
            FeatureOptions::Frame(params) => Some(params.data.medium),
            _ => None,
        }
    }

    /// Append supported option keys to the reply control block.
    pub fn write_options(
        self,
        output: &mut String,
        files_allowed: bool,
    ) {
        use std::fmt::Write as _;

        if self.options == FeatureOptions::Unsupported {
            return;
        }
        let _ = write!(output, ",e={}", char::from(self.key));
        match self.options {
            FeatureOptions::Transmit(params) => {
                write_data_options(output, params.data, files_allowed);
                if let Some(placement) = params.placement {
                    write_placement_options(output, placement);
                }
            }
            FeatureOptions::Place(placement) => write_placement_options(output, placement),
            FeatureOptions::Delete(key, selector) => {
                write_delete_options(output, key, selector);
            }
            FeatureOptions::Frame(params) => {
                write_data_options(output, params.data, files_allowed);
                write_unsigned_options(
                    output,
                    &[
                        ('r', params.frame_number),
                        ('c', params.base_frame),
                        ('x', params.destination_x),
                        ('y', params.destination_y),
                        ('X', u32::from(params.blend == FrameBlend::Overwrite)),
                        ('Y', params.background_rgba),
                    ],
                );
                write_signed_options(output, &[('z', params.gap_ms)]);
            }
            FeatureOptions::ControlAnimation(params) => {
                write_animation_control_options(output, params);
            }
            FeatureOptions::ComposeFrame(params) => {
                write_unsigned_options(
                    output,
                    &[
                        ('r', params.source_frame),
                        ('c', params.destination_frame),
                        ('x', params.destination_x),
                        ('y', params.destination_y),
                        ('w', params.region_width),
                        ('h', params.region_height),
                        ('X', params.source_x),
                        ('Y', params.source_y),
                        ('C', u32::from(params.overwrite)),
                    ],
                );
            }
            FeatureOptions::Unsupported => {}
        }
    }
}

fn write_animation_control_options(
    output: &mut String,
    params: AnimationControlParams,
) {
    let state = match params.playback {
        AnimationPlayback::Unchanged | AnimationPlayback::Unsupported => 0,
        AnimationPlayback::Stopped => 1,
        AnimationPlayback::Loading => 2,
        AnimationPlayback::Running => 3,
    };
    write_unsigned_options(
        output,
        &[
            ('s', state),
            ('r', params.timed_frame),
            ('c', params.current_frame),
            ('v', params.loop_count.map_or(0, |count| count + 1)),
        ],
    );
    write_signed_options(output, &[('z', params.gap_ms)]);
}

fn write_delete_options(
    output: &mut String,
    key: u8,
    selector: DeleteSelector,
) {
    use std::fmt::Write as _;

    if selector == DeleteSelector::Unsupported {
        return;
    }
    if !matches!(key, 0 | b'a') {
        let _ = write!(output, ",d={}", char::from(key));
    }
    match selector {
        DeleteSelector::Image { placement_id, .. } => {
            write_unsigned_options(output, &[('p', placement_id)]);
        }
        DeleteSelector::Frame { frame_number, .. } => {
            write_unsigned_options(output, &[('r', frame_number)]);
        }
        DeleteSelector::ImageRange { first, last } => {
            write_unsigned_options(output, &[('x', first), ('y', last)]);
        }
        DeleteSelector::Layer(layer) => write_signed_options(output, &[('z', layer)]),
        DeleteSelector::Spatial(SpatialSelector::Cell { column, row, layer }) => {
            write_unsigned_options(output, &[('x', column), ('y', row)]);
            write_signed_options(output, &[('z', layer.unwrap_or_default())]);
        }
        DeleteSelector::Spatial(SpatialSelector::Column(column)) => {
            write_unsigned_options(output, &[('x', column)]);
        }
        DeleteSelector::Spatial(SpatialSelector::Row(row)) => {
            write_unsigned_options(output, &[('y', row)]);
        }
        DeleteSelector::Spatial(SpatialSelector::Visible | SpatialSelector::Cursor)
        | DeleteSelector::Unsupported => {}
    }
}

fn write_data_options(
    output: &mut String,
    data: ImageData,
    files_allowed: bool,
) {
    use std::fmt::Write as _;

    match data.format {
        PixelFormat::Rgb => output.push_str(",f=24"),
        PixelFormat::Encoded => output.push_str(",f=100"),
        _ => {}
    }
    if files_allowed {
        let medium = match data.medium {
            TransmissionMedium::File => Some('f'),
            TransmissionMedium::TemporaryFile => Some('t'),
            TransmissionMedium::SharedMemory => Some('s'),
            _ => None,
        };
        if let Some(medium) = medium {
            let _ = write!(output, ",t={medium}");
            write_unsigned_options(output, &[('S', data.file_size), ('O', data.file_offset)]);
        }
    }
    if data.compression == Compression::Zlib {
        output.push_str(",o=z");
    }
    if matches!(data.format, PixelFormat::Rgb | PixelFormat::Rgba) {
        write_unsigned_options(output, &[('s', data.pixel_width), ('v', data.pixel_height)]);
    }
}

fn write_placement_options(
    output: &mut String,
    placement: PlacementParams,
) {
    let [x, y, width, height] = placement.source_rect;
    write_unsigned_options(
        output,
        &[
            ('C', u32::from(placement.no_move_cursor)),
            ('U', u32::from(placement.virtual_placement)),
            ('p', placement.placement_id),
            ('P', placement.parent_image_id),
            ('Q', placement.parent_placement_id),
            ('c', placement.columns),
            ('r', placement.rows),
            ('x', x),
            ('y', y),
            ('w', width),
            ('h', height),
            ('X', placement.cell_x_offset),
            ('Y', placement.cell_y_offset),
        ],
    );
    write_signed_options(
        output,
        &[
            ('z', placement.z_index),
            ('H', placement.relative_col_offset),
            ('V', placement.relative_row_offset),
        ],
    );
}

fn write_unsigned_options(
    output: &mut String,
    options: &[(char, u32)],
) {
    use std::fmt::Write as _;

    for &(key, value) in options {
        if value != 0 {
            let _ = write!(output, ",{key}={value}");
        }
    }
}

fn write_signed_options(
    output: &mut String,
    options: &[(char, i32)],
) {
    use std::fmt::Write as _;

    for &(key, value) in options {
        if value != 0 {
            let _ = write!(output, ",{key}={value}");
        }
    }
}

fn malformed_delete_field(
    key: u8,
    value: &[u8],
) -> bool {
    match key {
        b'a' => value != b"d",
        b'd' => !matches!(value, [selector] if selector.is_ascii_alphabetic()),
        b'i' | b'I' | b'p' | b'r' | b'x' | b'y' => parse_decimal_u32(value).is_none(),
        b'z' => {
            value.starts_with(b"+")
                || str::from_utf8(value).map_or(true, |value| value.parse::<i32>().is_err())
        }
        _ => false,
    }
}

fn parse_u32(val: &[u8]) -> u32 {
    let mut n: u32 = 0;
    for &b in val {
        if b.is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add((b - b'0') as u32);
        } else {
            break;
        }
    }
    n
}

fn parse_i32(val: &[u8]) -> i32 {
    if val.first() == Some(&b'-') {
        -(i64::from(parse_u32(&val[1..])).min(1_i64 << 31)) as i32
    } else {
        parse_u32(val).min(i32::MAX as u32) as i32
    }
}

fn apply_key(
    cmd: &mut WireCommand,
    key: u8,
    val: &[u8],
) {
    match key {
        b'a' if cmd.action != 0 => {
            cmd.action = match val {
                [action] if action.is_ascii_alphabetic() => *action,
                _ => 0,
            };
        }
        b'e' => cmd.feature_query = val.first().copied(),
        b'f' => cmd.format = parse_u32(val),
        b't' => {
            if let Some(&v) = val.first() {
                cmd.transmission = v;
            }
        }
        b'o' => {
            if let Some(&v) = val.first() {
                cmd.compression = v;
            }
        }
        b'i' | b'I' => match parse_decimal_u32(val) {
            Some(id) if key == b'i' => cmd.image_id = id,
            Some(number) => cmd.image_number = number,
            None => cmd.malformed_image_identity = true,
        },
        b'p' => cmd.placement_id = parse_u32(val),
        b's' => cmd.width = parse_u32(val),
        b'v' => cmd.height = parse_u32(val),
        b'S' => cmd.data_size = parse_u32(val),
        b'O' => cmd.data_offset = parse_u32(val),
        b'x' => cmd.src_x = parse_u32(val),
        b'y' => cmd.src_y = parse_u32(val),
        b'w' => cmd.src_w = parse_u32(val),
        b'h' => cmd.src_h = parse_u32(val),
        b'c' => cmd.columns = parse_u32(val),
        b'r' => cmd.rows = parse_u32(val),
        b'X' => cmd.cell_x_offset = parse_u32(val),
        b'Y' => cmd.cell_y_offset = parse_u32(val),
        b'z' => cmd.z_index = parse_i32(val),
        b'm' => cmd.more = parse_u32(val) as u8,
        b'q' => cmd.quiet = parse_u32(val) as u8,
        b'C' => cmd.no_move_cursor = parse_u32(val) == 1,
        b'U' => cmd.virtual_placement = parse_u32(val) == 1,
        b'P' => cmd.parent_image_id = parse_u32(val),
        b'Q' => cmd.parent_placement_id = parse_u32(val),
        b'H' => cmd.relative_col_offset = parse_i32(val),
        b'V' => cmd.relative_row_offset = parse_i32(val),
        b'd' => {
            if let Some(&v) = val.first() {
                cmd.delete = v;
            }
        }
        _ => {}
    }
}

/// Accumulates chunks for a multi-part kitty graphics transmission.
#[derive(Debug, Default)]
pub struct ChunkedTransmission {
    /// Control keys from the first chunk. Its payload moves into `payload`.
    pub cmd: Option<KittyPacket>,
    /// Accumulated base64 payload across chunks.
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkedTransmissionError {
    PayloadLimitExceeded,
}

impl ChunkedTransmission {
    /// Drop a pending upload before handling a new command or rejecting a
    /// malformed chunk. A later continuation must not finish the old upload.
    pub fn discard_interrupted_transmission(
        &mut self,
        command: &KittyPacket,
    ) {
        if self
            .cmd
            .as_ref()
            .is_some_and(|first| !command.continues_transmission(first))
        {
            self.clear();
        }
    }

    /// Create an empty chunk accumulator.
    pub fn new() -> Self {
        Self::default()
    }

    /// Abort any in-progress multi-part upload.
    pub fn clear(&mut self) {
        self.cmd = None;
        self.payload = Vec::new();
    }

    /// Feed a command. Returns `Some(merged_command)` when the final chunk
    /// arrives (`m=0`), or `None` while accumulating (`m=1`).
    pub fn feed(
        &mut self,
        mut cmd: KittyPacket,
        max_payload_bytes: usize,
    ) -> Result<Option<KittyPacket>, ChunkedTransmissionError> {
        self.discard_interrupted_transmission(&cmd);
        if self.payload.len().saturating_add(cmd.payload.len()) > max_payload_bytes {
            self.clear();
            return Err(ChunkedTransmissionError::PayloadLimitExceeded);
        }
        let Some(mut first) = self.cmd.take() else {
            if !cmd.more {
                cmd.more = false;
                return Ok(Some(cmd));
            }
            self.payload = std::mem::take(&mut cmd.payload);
            self.cmd = Some(cmd);
            return Ok(None);
        };

        self.payload.extend_from_slice(&cmd.payload);
        if cmd.reply.quiet != QuietMode::Normal {
            first.reply.quiet = cmd.reply.quiet;
        }

        if cmd.more {
            self.cmd = Some(first);
            return Ok(None);
        }

        first.payload = std::mem::take(&mut self.payload);
        first.more = false;
        Ok(Some(first))
    }

    /// Feed a command whose payload is borrowed separately from `cmd.payload`.
    /// Returns `Some(merged_command)` when the final chunk arrives (`m=0`), or
    /// `None` while accumulating (`m=1`).
    pub fn feed_slice(
        &mut self,
        mut cmd: KittyPacket,
        payload: &[u8],
        max_payload_bytes: usize,
    ) -> Result<Option<KittyPacket>, ChunkedTransmissionError> {
        self.discard_interrupted_transmission(&cmd);
        if self.payload.len().saturating_add(payload.len()) > max_payload_bytes {
            self.clear();
            return Err(ChunkedTransmissionError::PayloadLimitExceeded);
        }
        let Some(mut first) = self.cmd.take() else {
            if !cmd.more {
                cmd.payload = payload.to_vec();
                cmd.more = false;
                return Ok(Some(cmd));
            }
            self.payload = payload.to_vec();
            self.cmd = Some(cmd);
            return Ok(None);
        };

        self.payload.extend_from_slice(payload);
        if cmd.reply.quiet != QuietMode::Normal {
            first.reply.quiet = cmd.reply.quiet;
        }

        if cmd.more {
            self.cmd = Some(first);
            return Ok(None);
        }

        first.payload = std::mem::take(&mut self.payload);
        first.more = false;
        Ok(Some(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_actions_do_not_become_delete_or_transmit() {
        for command in [b"a=display,i=7".as_slice(), b"a=,i=7", b"a=bad,a=d,i=7"] {
            assert!(parse_command(command).action.is_err());
        }
        assert!(parse_command(b"a=d,a,i=7").action.is_err());
        assert!(parse_command(b"a=d, a=display,i=7").action.is_err());
    }

    #[test]
    fn animation_gap_accepts_the_full_signed_integer_range() {
        for (wire, gap) in [
            (b"a=f,z=-2147483648".as_slice(), i32::MIN),
            (b"a=f,z=2147483647", i32::MAX),
        ] {
            let Ok(KittyAction::TransmitFrame(params)) = parse_command(wire).action else {
                panic!("expected frame transmission");
            };
            assert_eq!(params.gap_ms, gap);
        }
    }

    #[test]
    fn parse_transmit_display_png() {
        let cmd = parse_command(b"a=T,f=100,s=200,v=150,i=42;AAAA");
        let Ok(KittyAction::Transmit(params)) = cmd.action else {
            panic!("expected image transmission");
        };
        assert!(params.placement.is_some());
        assert_eq!(params.data.format, PixelFormat::Encoded);
        assert_eq!(
            (params.data.pixel_width, params.data.pixel_height),
            (200, 150)
        );
        assert_eq!(cmd.reply.image.image_id, 42);
        assert_eq!(cmd.payload, b"AAAA");
    }

    #[test]
    fn image_identities_require_complete_unsigned_decimal_values() {
        for command in [
            b"i=7x".as_slice(),
            b"i=4294967296",
            b"i=+7",
            b"I=-7",
            b"I=",
            b"I",
            b" i=7",
            b"I =7",
            b"i=7x,i=7",
        ] {
            assert!(
                parse_command(command).reply.malformed_image_identity,
                "{command:?}"
            );
        }
        for command in [b"i=0".as_slice(), b"I=0007", b"i=4294967295", b"m=0"] {
            assert!(
                !parse_command(command).reply.malformed_image_identity,
                "{command:?}"
            );
        }
        assert_eq!(parse_command(b"i=7x").reply.image.image_id, 0);
        assert_eq!(parse_command(b"I=4294967296").reply.image.image_number, 0);
        assert_eq!(
            parse_command(b"i=4294967295").reply.image.image_id,
            u32::MAX
        );
    }

    #[test]
    fn parse_defaults() {
        let cmd = parse_command(b";AAAA");
        assert_eq!(
            cmd.action,
            Ok(KittyAction::Transmit(TransmitParams::default()))
        );
        assert_eq!(cmd.payload, b"AAAA");
    }

    #[test]
    fn parse_file_range_and_relative_placement_keys() {
        let cmd = parse_command(b"a=T,i=5,p=9,S=123,O=7,U=1,P=3,Q=4,H=-2,V=6;");
        let Ok(KittyAction::Transmit(params)) = cmd.action else {
            panic!("expected image transmission");
        };
        assert_eq!(cmd.reply.image.image_id, 5);
        assert_eq!(params.data.file_size, 123);
        assert_eq!(params.data.file_offset, 7);
        let placement = params.placement.unwrap();
        assert_eq!(placement.placement_id, 9);
        assert!(placement.virtual_placement);
        assert_eq!(placement.parent_image_id, 3);
        assert_eq!(placement.parent_placement_id, 4);
        assert_eq!(placement.relative_col_offset, -2);
        assert_eq!(placement.relative_row_offset, 6);
    }

    #[test]
    fn temporary_media_checks_complete_pixel_layout_fields() {
        assert!(parse_command(b"f=32bad,s=1,v=1,t=s").action.is_err());
        assert!(parse_command(b"f=100,s=bad,t=t").action.is_err());
        assert!(!parse_command(b"t=t,s=1,v=1").action.is_err());
        assert!(!parse_command(b"t=s,f=100").action.is_err());
        assert!(!parse_command(b"f=32bad,s=1,v=1").action.is_err());
        assert!(parse_command(b"t=s,o=zjunk").action.is_err());
        assert!(parse_command(b"t=s,o=z,o=z").action.is_err());
        assert!(!parse_command(b"t=s,o=z").action.is_err());
    }

    #[test]
    fn parse_delete_command() {
        for (wire, free_data) in [(b"a=d,d=i,i=7".as_slice(), false), (b"a=d,d=I,i=7", true)] {
            let cmd = parse_command(wire);
            assert_eq!(
                cmd.action,
                Ok(KittyAction::Delete(KittyDeleteTarget {
                    free_data,
                    selector: DeleteSelector::Image {
                        image: ImageIdentity {
                            image_id: 7,
                            image_number: 0
                        },
                        placement_id: 0,
                    },
                }))
            );
        }
    }

    #[test]
    fn delete_selectors_require_complete_numbers_in_range() {
        for command in [
            b"p=1suffix,a=d,d=I,i=7".as_slice(),
            b"a=d, d=i,i=7",
            b"a=d,d =i,i=7",
            b"a=d,d=I,i=7, p=1",
            b"a=d,d=i",
            b"a=d,d=I,I=7",
            b"a=d,d=I,i=0",
            b"a=d,d=n",
            b"a=d,d=N,i=7",
            b"a=d,d=N,I=0",
            b"a=d,d=R,x=1,y=4294967296",
            b"a=d,d=Z,z=-2147483649",
            b"a=d,d=Z,z=+1",
        ] {
            assert!(parse_command(command).action.is_err());
        }
        for command in [
            b"a=d,d=I,i=7,p=4294967295".as_slice(),
            b"a=d,d=N,I=7",
            b"a=d,d=Z,z=-2147483648",
            b"a=d,d=Z,z=2147483647",
            b"a=d",
            b"a=f,r=1suffix",
        ] {
            assert!(!parse_command(command).action.is_err());
        }
    }

    #[test]
    fn parse_negative_z_index() {
        let Ok(KittyAction::Place(placement)) = parse_command(b"a=p,z=-1,i=1;").action else {
            panic!("expected placement");
        };
        assert_eq!(placement.z_index, -1);
    }

    #[test]
    fn chunked_accumulation() {
        let mut chunked = ChunkedTransmission::new();

        let first = parse_command(b"a=T,f=100,i=5,m=1;AAAA");
        let expected = first.action;
        assert!(chunked.feed(first, usize::MAX).unwrap().is_none());
        assert!(
            chunked
                .feed(parse_command(b"m=1;BBBB"), usize::MAX)
                .unwrap()
                .is_none()
        );

        let final_cmd = chunked
            .feed(parse_command(b";CCCC"), usize::MAX)
            .unwrap()
            .unwrap();
        assert_eq!(final_cmd.action, expected);
        assert_eq!(final_cmd.reply.image.image_id, 5);
        assert_eq!(final_cmd.payload, b"AAAABBBBCCCC");
    }

    #[test]
    fn first_chunk_reuses_the_parsed_payload() {
        let mut chunks = ChunkedTransmission::new();
        let single = parse_command(b"m=0;AAAA");
        let buffer = single.payload.as_ptr();
        let complete = chunks.feed(single, 4).unwrap().unwrap();
        assert_eq!(complete.payload.as_ptr(), buffer);
        assert!(chunks.feed(parse_command(b"m=0;AAAA"), 3).is_err());

        let first = parse_command(b"i=5,m=1;AAAA");
        let buffer = first.payload.as_ptr();
        assert!(chunks.feed(first, 8).unwrap().is_none());
        assert_eq!(chunks.payload.as_ptr(), buffer);
        assert!(chunks.cmd.as_ref().unwrap().payload.is_empty());
        let last = parse_command(b"q=2,m=0;BBBB");
        let complete = chunks.feed(last, 8).unwrap().unwrap();
        assert_eq!(complete.payload, b"AAAABBBB");
        assert_eq!(complete.reply.image.image_id, 5);
        assert_eq!(complete.reply.quiet, QuietMode::Silent);
    }

    #[test]
    fn malformed_action_without_a_header_interrupts_the_previous_upload() {
        let mut chunks = ChunkedTransmission::new();
        assert!(
            chunks
                .feed(parse_command(b"a=t,i=7,m=1;AAAA"), 8)
                .unwrap()
                .is_none()
        );
        chunks.discard_interrupted_transmission(&parse_command(b"a=invalid"));
        assert!(chunks.cmd.is_none());
        assert!(chunks.payload.is_empty());
    }

    #[test]
    fn chunked_accumulation_enforces_payload_limit() {
        let mut chunked = ChunkedTransmission::new();
        let first = parse_command(b"m=1;AAAA");
        assert!(chunked.feed(first, 8).unwrap().is_none());

        let second = parse_command(b"m=0;BBBBB");
        assert!(chunked.feed(second, 8).is_err());
        assert!(chunked.cmd.is_none());
        assert!(chunked.payload.is_empty());
    }
}
