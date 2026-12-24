use super::command::FeatureQuery;

/// The operation selected by a Kitty graphics packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyAction {
    Query(ImageData),
    FeatureQuery(FeatureQuery),
    Transmit(TransmitParams),
    Place(PlacementParams),
    Delete(KittyDeleteTarget),
    TransmitFrame(FrameTransmitParams),
    ControlAnimation(AnimationControlParams),
    ComposeFrame(FrameComposeParams),
    /// An unrecognized action. Ignore it after applying packet framing rules.
    Unsupported,
}

impl KittyAction {
    /// Parameters for actions that carry encoded image data.
    pub fn image_data(self) -> Option<ImageData> {
        match self {
            Self::Query(data) => Some(data),
            Self::Transmit(params) => Some(params.data),
            Self::TransmitFrame(params) => Some(params.data),
            _ => None,
        }
    }
}

/// Identifiers supplied by the client. Zero means the key was omitted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImageIdentity {
    pub image_id: u32,
    pub image_number: u32,
}

impl ImageIdentity {
    pub fn conflicts(self) -> bool {
        self.image_id != 0 && self.image_number != 0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum QuietMode {
    #[default]
    Normal,
    ErrorsOnly,
    Silent,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgb,
    #[default]
    Rgba,
    /// PNG, with JPEG accepted as an extension.
    Encoded,
    Unsupported,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TransmissionMedium {
    #[default]
    Direct,
    File,
    TemporaryFile,
    SharedMemory,
    Unsupported,
}

impl TransmissionMedium {
    pub fn is_temporary(self) -> bool {
        matches!(self, Self::TemporaryFile | Self::SharedMemory)
    }

    pub fn is_file(self) -> bool {
        self == Self::File || self.is_temporary()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    #[default]
    None,
    Zlib,
    Unsupported,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImageData {
    pub format: PixelFormat,
    pub medium: TransmissionMedium,
    pub compression: Compression,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Number of bytes to read. Zero means read to the end of the file.
    pub file_size: u32,
    pub file_offset: u32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PlacementParams {
    pub placement_id: u32,
    /// Left edge, top edge, width and height in source pixels.
    pub source_rect: [u32; 4],
    pub columns: u32,
    pub rows: u32,
    pub cell_x_offset: u32,
    pub cell_y_offset: u32,
    pub z_index: i32,
    pub no_move_cursor: bool,
    pub virtual_placement: bool,
    pub parent_image_id: u32,
    pub parent_placement_id: u32,
    pub relative_col_offset: i32,
    pub relative_row_offset: i32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransmitParams {
    pub data: ImageData,
    pub placement: Option<PlacementParams>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameTransmitParams {
    pub data: ImageData,
    pub frame_number: u32,
    pub base_frame: u32,
    pub destination_x: u32,
    pub destination_y: u32,
    pub background_rgba: u32,
    pub blend: FrameBlend,
    pub gap_ms: i32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum FrameBlend {
    #[default]
    Alpha,
    Overwrite,
    Unsupported,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AnimationControlParams {
    pub current_frame: u32,
    pub timed_frame: u32,
    pub gap_ms: i32,
    pub playback: AnimationPlayback,
    /// Unchanged when absent, unlimited when present with zero cycles.
    pub loop_count: Option<u32>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AnimationPlayback {
    #[default]
    Unchanged,
    Stopped,
    Loading,
    Running,
    Unsupported,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameComposeParams {
    pub source_frame: u32,
    pub destination_frame: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub destination_x: u32,
    pub destination_y: u32,
    pub region_width: u32,
    pub region_height: u32,
    pub overwrite: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyDeleteTarget {
    pub free_data: bool,
    pub selector: DeleteSelector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteSelector {
    Image {
        image: ImageIdentity,
        placement_id: u32,
    },
    Frame {
        image: ImageIdentity,
        frame_number: u32,
    },
    ImageRange {
        first: u32,
        last: u32,
    },
    Layer(i32),
    Spatial(SpatialSelector),
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpatialSelector {
    Visible,
    Cursor,
    Cell {
        column: u32,
        row: u32,
        layer: Option<i32>,
    },
    Column(u32),
    Row(u32),
}
