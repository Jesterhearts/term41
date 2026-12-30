//! In-memory GIF and video decoding for inline images and streaming
//! backgrounds.

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use oxideav_core::Decoder;
use oxideav_core::DecoderLimits;
use oxideav_core::Demuxer;
use oxideav_core::Error;
use oxideav_core::MediaType;
use oxideav_core::OutputParamsWatch;
use oxideav_core::PixelFormat;
use oxideav_core::RuntimeContext;
use oxideav_core::StreamInfo;
use oxideav_core::TimeBase;
use oxideav_core::VideoFrame;
use oxideav_image::Image;

use crate::DecodedImage;
use crate::Frame;

static CONTEXT: LazyLock<RuntimeContext> = LazyLock::new(|| {
    let mut ctx = RuntimeContext::new();
    oxideav_meta::register_all(&mut ctx);
    ctx
});

/// Pull packed RGBA frames from a single video stream.
pub struct FrameReader {
    pub width: u32,
    pub height: u32,
    source: Arc<[u8]>,
    demuxer: Box<dyn Demuxer>,
    decoder: Box<dyn Decoder>,
    stream: StreamInfo,
    rotation: Rotation,
    params_watch: OutputParamsWatch,
    timing: VecDeque<FrameTiming>,
    lookahead: Option<Picture>,
    lookahead_error: Option<Error>,
    last_delay: Duration,
    flushed: bool,
    failed: bool,
    budget: Option<FrameBudget>,
}

struct FrameBudget {
    bytes_left: usize,
    frames_left: usize,
}

#[derive(Default)]
struct FrameTiming {
    pts: Option<i64>,
    delay: Option<Duration>,
}

struct Picture {
    // pack_picture converts every decoded format to RGBA before lookahead.
    image: Image,
    known_opaque: bool,
    bytes: usize,
    timing: FrameTiming,
}

pub(crate) struct PackedFrame {
    pub pixels: Vec<u8>,
    pub delay: Duration,
    #[cfg_attr(not(any(test, feature = "wallpaper")), allow(dead_code))]
    pub known_opaque: bool,
}

impl PackedFrame {
    fn into_pair(self) -> (Vec<u8>, Duration) {
        (self.pixels, self.delay)
    }
}

#[derive(Clone, Copy, Default)]
enum Rotation {
    #[default]
    None,
    Clockwise,
    Half,
    Counterclockwise,
}

impl Rotation {
    fn from_matrix(matrix: [i32; 9]) -> Self {
        const ONE: i32 = 1 << 16;
        const NEG_ONE: i32 = -ONE;
        const W: i32 = 1 << 30;
        match matrix {
            [0, ONE, 0, NEG_ONE, 0, 0, _, _, W] => Self::Clockwise,
            [NEG_ONE, 0, 0, 0, NEG_ONE, 0, _, _, W] => Self::Half,
            [0, NEG_ONE, 0, ONE, 0, 0, _, _, W] => Self::Counterclockwise,
            _ => Self::None,
        }
    }

    fn dimensions(
        self,
        width: u32,
        height: u32,
    ) -> (u32, u32) {
        match self {
            Self::Clockwise | Self::Counterclockwise => (height, width),
            _ => (width, height),
        }
    }

    fn pack_rgba(
        self,
        image: Image,
        bytes: usize,
        mut pixels: Vec<u8>,
    ) -> Vec<u8> {
        debug_assert_eq!(image.format(), PixelFormat::Rgba);
        // A tightly packed plane already owns exactly the bytes playback
        // needs. Keep the recycled destination for layouts that need packing.
        if matches!(self, Self::None | Self::Half)
            && image.as_packed().is_some_and(|plane| plane.len() == bytes)
        {
            let mut packed = image.into_raw();
            if matches!(self, Self::Half) {
                packed.as_chunks_mut::<4>().0.reverse();
            }
            return packed;
        }
        let plane = &image.frame().image_planes()[0];
        let (width, height) = (image.width() as usize, image.height() as usize);
        pixels.clear();
        pixels.reserve(bytes);
        match self {
            Self::None | Self::Half => {
                for y in 0..height {
                    let start = y * plane.stride;
                    pixels.extend_from_slice(&plane.data[start..start + width * 4]);
                }
                if matches!(self, Self::Half) {
                    pixels.as_chunks_mut::<4>().0.reverse();
                }
            }
            Self::Clockwise | Self::Counterclockwise => {
                for y in 0..width {
                    for x in 0..height {
                        let (sx, sy) = if matches!(self, Self::Clockwise) {
                            (y, height - 1 - x)
                        } else {
                            (width - 1 - y, x)
                        };
                        let offset = sy * plane.stride + sx * 4;
                        pixels.extend_from_slice(&plane.data[offset..offset + 4]);
                    }
                }
            }
        }
        pixels
    }
}

fn select_decoder(
    demuxer: &dyn Demuxer,
    limit: usize,
) -> oxideav_core::Result<(StreamInfo, Box<dyn Decoder>)> {
    demuxer
        .streams()
        .iter()
        .filter(|s| s.params.media_type == MediaType::Video)
        .find_map(|s| {
            let mut stream = s.clone();
            if let Some((w, h)) = stream.params.width.zip(stream.params.height)
                && crate::rgba_bytes(w, h)? > limit
            {
                return None;
            }
            let limits = DecoderLimits::default()
                .with_max_pixels_per_frame((limit / 4) as u64)
                .with_max_alloc_bytes_per_frame(limit as u64);
            stream.params = stream.params.with_limits(limits);
            CONTEXT
                .codecs
                .first_decoder(&stream.params)
                .ok()
                .map(|d| (stream, d))
        })
        .ok_or_else(|| Error::unsupported("no decodable video stream"))
}

impl FrameReader {
    pub fn open(data: Vec<u8>) -> Option<Self> {
        Self::open_shared(data.into())
    }

    pub(crate) fn open_shared(data: Arc<[u8]>) -> Option<Self> {
        Self::from_source(data, None)
            .inspect_err(|e| log::warn!("media open: {e}"))
            .ok()
    }

    fn from_source(
        source: Arc<[u8]>,
        budget: Option<FrameBudget>,
    ) -> oxideav_core::Result<Self> {
        let mut cursor = Cursor::new(source.clone());
        let format = CONTEXT.containers.probe_input(&mut cursor, None)?;
        let limit = budget
            .as_ref()
            .map_or(crate::DEFAULT_MEDIA_BUDGET_BYTES, |budget| {
                budget.bytes_left
            });
        let input = Box::new(cursor);
        let (demuxer, (mut stream, decoder), rotation) = match format.as_str() {
            "mp4" => {
                let demuxer = oxideav_mp4::demux::open_typed(input, &CONTEXT.codecs)?;
                let selected = select_decoder(&demuxer, limit)?;
                let rotation = demuxer
                    .track_header(selected.0.index)
                    .map(|header| Rotation::from_matrix(header.matrix))
                    .unwrap_or_default();
                (Box::new(demuxer) as Box<dyn Demuxer>, selected, rotation)
            }
            "mov" => {
                let demuxer = oxideav_mov::demuxer::MovDemuxer::open_with(input, &CONTEXT.codecs)?;
                let selected = select_decoder(&demuxer, limit)?;
                let rotation = demuxer
                    .tracks
                    .get(selected.0.index as usize)
                    .map(|track| Rotation::from_matrix(track.tkhd.matrix))
                    .unwrap_or_default();
                (Box::new(demuxer) as Box<dyn Demuxer>, selected, rotation)
            }
            _ => {
                let demuxer = CONTEXT
                    .containers
                    .open_demuxer(&format, input, &CONTEXT.codecs)?;
                let selected = select_decoder(&*demuxer, limit)?;
                (demuxer, selected, Rotation::None)
            }
        };
        let params_watch = OutputParamsWatch::new();
        params_watch.prime(&*decoder, &mut stream.params);
        let mut reader = Self {
            width: 0,
            height: 0,
            source,
            demuxer,
            decoder,
            stream,
            rotation,
            params_watch,
            timing: VecDeque::new(),
            lookahead: None,
            lookahead_error: None,
            last_delay: DEFAULT_DELAY,
            flushed: false,
            failed: false,
            budget,
        };
        // In-band codec headers may establish the displayed dimensions only
        // when the first picture is decoded. Keep that picture for the caller.
        reader.lookahead = Some(
            reader
                .pull()?
                .ok_or_else(|| Error::invalid("no video frames"))?,
        );
        Ok(reader)
    }

    fn pack_picture(
        &mut self,
        frame: VideoFrame,
    ) -> oxideav_core::Result<Picture> {
        self.params_watch
            .observe(&*self.decoder, &mut self.stream.params);
        let (width, height) = self
            .stream
            .params
            .width
            .zip(self.stream.params.height)
            .ok_or_else(|| Error::invalid("video dimensions are unknown"))?;
        let limit = self
            .budget
            .as_ref()
            .map_or(crate::DEFAULT_MEDIA_BUDGET_BYTES, |budget| {
                budget.bytes_left
            });
        let bytes = crate::rgba_bytes(width, height)
            .filter(|&bytes| bytes <= limit)
            .ok_or_else(|| Error::resource_exhausted("packed video frame byte budget exceeded"))?;
        if let Some(budget) = &mut self.budget {
            if budget.frames_left == 0 {
                return Err(Error::resource_exhausted(
                    "inline image frame budget exceeded",
                ));
            }
            budget.bytes_left -= bytes;
            budget.frames_left -= 1;
        }
        let index = frame
            .pts
            .and_then(|pts| self.timing.iter().position(|t| t.pts == Some(pts)))
            .unwrap_or(0);
        let mut timing = self.timing.remove(index).unwrap_or_default();
        timing.pts = frame.pts.or(timing.pts);
        let image = Image::from_video_frame(frame, &self.stream.params)
            .map_err(|e| Error::invalid(e.to_string()))?;
        let dimensions = self.rotation.dimensions(image.width(), image.height());
        if self.width == 0 {
            (self.width, self.height) = dimensions;
        } else if dimensions != (self.width, self.height) {
            return Err(Error::unsupported(
                "video dimensions changed during playback",
            ));
        }
        // Validate conversion during the first-frame probe. Defer packing
        // until the caller supplies the destination slot, even for lookahead.
        // Palette entries can carry transparency even without an alpha plane.
        let known_opaque = !image.format().has_alpha() && !image.format().is_palette();
        let image = if image.format() == PixelFormat::Rgba {
            image
        } else {
            image
                .to_format(PixelFormat::Rgba)
                .map_err(|e| Error::invalid(e.to_string()))?
        };
        Ok(Picture {
            known_opaque,
            image,
            bytes,
            timing,
        })
    }

    fn pull(&mut self) -> oxideav_core::Result<Option<Picture>> {
        loop {
            match self.decoder.receive_frame() {
                Ok(oxideav_core::Frame::Video(frame)) => {
                    return self.pack_picture(frame).map(Some);
                }
                Ok(event) => {
                    self.params_watch
                        .observe_frame(&event, &mut self.stream.params);
                    continue;
                }
                Err(Error::NeedMore | Error::Eof) if self.flushed => return Ok(None),
                Err(Error::NeedMore | Error::Eof) => {}
                Err(e) => return Err(e),
            }
            match self.demuxer.next_packet() {
                Ok(pkt) if pkt.stream_index == self.stream.index => {
                    match self.decoder.send_packet(&pkt) {
                        Err(Error::InvalidData(reason)) => {
                            log::debug!("skipping damaged media packet: {reason}");
                            continue;
                        }
                        result => result?,
                    }
                    // Some packets never produce a picture. Keep only recent
                    // timestamps for matching frames reordered by the codec.
                    if self.timing.len() == 256 {
                        self.timing.pop_front();
                    }
                    self.timing.push_back(FrameTiming {
                        pts: pkt.pts,
                        delay: pkt
                            .duration
                            .map(|d| duration_from_timebase(d, pkt.time_base)),
                    });
                }
                Ok(_) => {}
                Err(Error::Eof | Error::InvalidData(_) | Error::Io(_)) => {
                    self.decoder.flush()?;
                    self.flushed = true;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn timed_frame(
        &mut self,
        output: &mut Vec<u8>,
    ) -> oxideav_core::Result<Option<PackedFrame>> {
        if let Some(error) = self.lookahead_error.take() {
            return Err(error);
        }
        let picture = match self.lookahead.take() {
            Some(frame) => frame,
            None => match self.pull()? {
                Some(frame) => frame,
                None => return Ok(None),
            },
        };
        // WebM and AVI often carry presentation timestamps without a
        // duration. Use the next presentation time, or the last interval at
        // EOF.
        let delay = if let Some(delay) = picture.timing.delay {
            delay
        } else {
            match self.pull() {
                Ok(next) => self.lookahead = next,
                Err(error @ Error::ResourceExhausted(_)) => return Err(error),
                Err(error) => self.lookahead_error = Some(error),
            }
            let interval = self
                .lookahead
                .as_ref()
                .and_then(|next| next.timing.pts?.checked_sub(picture.timing.pts?));
            interval.filter(|d| *d > 0).map_or(self.last_delay, |d| {
                duration_from_timebase(d, self.stream.time_base)
            })
        };
        let pixels = self
            .rotation
            .pack_rgba(picture.image, picture.bytes, std::mem::take(output));
        self.last_delay = delay;
        Ok(Some(PackedFrame {
            pixels,
            delay,
            known_opaque: picture.known_opaque,
        }))
    }

    pub fn next_frame(&mut self) -> Option<(Vec<u8>, Duration)> {
        self.next_into(&mut Vec::new()).map(PackedFrame::into_pair)
    }

    pub(crate) fn next_into(
        &mut self,
        output: &mut Vec<u8>,
    ) -> Option<PackedFrame> {
        if self.failed {
            return None;
        }
        self.timed_frame(output).unwrap_or_else(|e| {
            log::warn!("media decode: {e}");
            self.failed = true;
            None
        })
    }

    pub fn next_frame_looping(&mut self) -> Option<(Vec<u8>, Duration)> {
        self.next_frame_reusing(Vec::new())
            .map(PackedFrame::into_pair)
    }

    pub(crate) fn next_frame_reusing(
        &mut self,
        mut output: Vec<u8>,
    ) -> Option<PackedFrame> {
        if let Some(frame) = self.next_into(&mut output) {
            return Some(frame);
        }
        if self.failed || !self.seek_to_start() {
            return None;
        }
        self.next_into(&mut output)
    }

    /// Reopen the shared bytes: not every container supports seeking, and
    /// GIF disposal state must start fresh on each pass.
    pub fn seek_to_start(&mut self) -> bool {
        let Ok(reader) = Self::from_source(self.source.clone(), None) else {
            return false;
        };
        *self = reader;
        true
    }
}

const DEFAULT_DELAY: Duration = Duration::from_millis(100);

fn duration_from_timebase(
    units: i64,
    tb: TimeBase,
) -> Duration {
    if units <= 0 || tb.num() <= 0 || tb.den() <= 0 {
        return DEFAULT_DELAY;
    }
    Duration::from_nanos(tb.rescale(units, TimeBase::NANOS) as u64)
}

/// Collect frames for an inline image. Keep playable frames after a decode
/// error, but reject the transfer if it exceeds a resource budget.
pub fn decode(
    data: &[u8],
    max_bytes: usize,
) -> Option<DecodedImage> {
    let budget = FrameBudget {
        bytes_left: max_bytes,
        // Small frames can still exhaust memory and make playback scans
        // expensive.
        frames_left: 4096,
    };
    let mut reader = FrameReader::from_source(data.into(), Some(budget)).ok()?;
    let play_count = if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        match reader
            .demuxer
            .metadata()
            .iter()
            .find(|(key, _)| key == "loop_count")
            .and_then(|(_, value)| value.parse::<u16>().ok())
        {
            Some(0) => None,
            repeats => std::num::NonZeroU32::new(u32::from(repeats.unwrap_or(0)) + 1),
        }
    } else {
        None
    };
    let width = reader.width;
    let height = reader.height;
    let mut frames: Vec<Frame> = Vec::new();
    loop {
        match reader.timed_frame(&mut Vec::new()) {
            Ok(Some(PackedFrame { pixels, delay, .. })) => frames.push(Frame { pixels, delay }),
            Ok(None) => break,
            Err(Error::ResourceExhausted(_)) => return None,
            Err(error) => {
                log::warn!("media decode: {error}");
                break;
            }
        }
    }
    if frames.is_empty() {
        return None;
    }
    Some(DecodedImage {
        width,
        height,
        frames: frames.into(),
        play_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_duration_falls_back_to_default() {
        let tb = TimeBase::new(1, 100);
        assert_eq!(duration_from_timebase(0, tb), Duration::from_millis(100));
    }

    #[test]
    fn rational_conversion_matches_expected() {
        // GIF standard: 10 units at 1/100 = 100ms.
        let tb = TimeBase::new(1, 100);
        assert_eq!(duration_from_timebase(10, tb), Duration::from_millis(100));
        // 1/1000 timebase, 250 units = 250ms.
        let tb = TimeBase::new(1, 1000);
        assert_eq!(duration_from_timebase(250, tb), Duration::from_millis(250));
    }

    #[test]
    fn broken_timebase_falls_back() {
        let tb = TimeBase::new(0, 0);
        assert_eq!(duration_from_timebase(5, tb), Duration::from_millis(100));
    }

    /// Two 2x1 frames with different colors and delays.
    const TWO_FRAME_GIF_B64: &str =
        "R0lGODlhAgABAIEAAP8AAAAAAAAAAAAAACH/\
         C05FVFNDQVBFMi4wAwEAAAAh+QQAAwAAACwAAAAAAgABAAAIBQABAAgIACH5BAEHAAEALAAAAAACAAEAgQAA/\
         wAAAAAAAAAAAAgFAAEACAgAOw==";

    #[test]
    fn decodes_two_frame_gif_with_delays() {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(TWO_FRAME_GIF_B64)
            .unwrap();
        let img = crate::decode_image_bounded(&bytes, crate::DEFAULT_MEDIA_BUDGET_BYTES)
            .expect("gif decodes");
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.frames.len(), 2);
        assert_eq!(img.frames[0].delay, Duration::from_millis(30));
        assert_eq!(img.frames[1].delay, Duration::from_millis(70));
        assert_eq!(img.frames[0].pixels, [255, 0, 0, 255].repeat(2));
        assert_eq!(img.frames[1].pixels, [0, 0, 255, 255].repeat(2));
    }

    #[test]
    fn finite_gif_stays_on_its_last_frame_without_a_deadline() {
        use base64::Engine;
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(TWO_FRAME_GIF_B64)
            .unwrap();
        let extension = bytes
            .windows(11)
            .position(|bytes| bytes == b"NETSCAPE2.0")
            .unwrap();
        bytes.drain(extension - 3..extension + 16);
        let image = crate::decode_image_bounded(&bytes, crate::DEFAULT_MEDIA_BUDGET_BYTES).unwrap();
        assert_eq!(image.play_count.unwrap().get(), 1);
        assert_eq!(image.frame_timing(Duration::from_millis(30)), (1, None));
        assert_eq!(image.frame_timing(Duration::from_secs(10)), (1, None));
    }

    #[test]
    fn gif_frame_bytes_count_toward_a_single_budget() {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(TWO_FRAME_GIF_B64)
            .unwrap();
        assert!(decode(&bytes, 7).is_none());
        assert!(decode(&bytes, 15).is_none());
        assert_eq!(decode(&bytes, 16).unwrap().frames.len(), 2);
    }

    #[test]
    fn corrupt_gif_packet_does_not_hide_surrounding_frames() {
        use base64::Engine;
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(TWO_FRAME_GIF_B64)
            .unwrap();
        // Insert a copy of the first graphic block with invalid LZW codes.
        let mut damaged = bytes[44..70].to_vec();
        damaged[20..25].fill(0xff);
        bytes.splice(70..70, damaged);
        let image = crate::decode_image_bounded(&bytes, crate::DEFAULT_MEDIA_BUDGET_BYTES)
            .expect("remaining frames decode");
        assert_eq!(image.frames.len(), 2);
        assert_eq!(image.frames[0].pixels, [255, 0, 0, 255].repeat(2));
        assert_eq!(image.frames[1].pixels, [0, 0, 255, 255].repeat(2));
    }

    #[test]
    fn webm_frames_without_packet_durations_keep_their_cadence() {
        let bytes = include_bytes!("../tests/fixtures/vp8-25fps.webm");
        let mut reader = FrameReader::open(bytes.to_vec()).unwrap();
        for _ in 0..6 {
            let frame = reader.next_frame_reusing(Vec::new()).unwrap();
            assert!(frame.known_opaque);
            assert!(frame.pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        }
        let image = crate::decode_image_bounded(bytes, crate::DEFAULT_MEDIA_BUDGET_BYTES)
            .expect("VP8 video decodes");
        assert_eq!((image.width, image.height), (32, 32));
        assert_eq!(image.frames.len(), 5);
        for frame in image.frames.iter() {
            assert_eq!(frame.delay, Duration::from_millis(40));
            assert_eq!(frame.pixels.len(), 32 * 32 * 4);
        }
    }

    #[test]
    fn packed_rgba_transfers_the_decoder_allocation() {
        let pixels = [1, 2, 3, 4, 5, 6, 7, 8];
        for (rotation, expected) in [
            (Rotation::None, pixels),
            (Rotation::Half, [5, 6, 7, 8, 1, 2, 3, 4]),
        ] {
            let image = Image::from_rgba8(2, 1, pixels.to_vec()).unwrap();
            let source = image.as_packed().unwrap().as_ptr();
            let result = rotation.pack_rgba(image, 8, vec![0; 8]);
            assert_eq!(result.as_ptr(), source);
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn rotation_packs_padded_non_square_rgba_without_changing_byte_count() {
        let one = 1 << 16;
        let w = 1 << 30;
        for (matrix, dimensions, order) in [
            ([one, 0, 0, 0, one, 0, 0, 0, w], (3, 2), [0, 1, 2, 3, 4, 5]),
            ([0, one, 0, -one, 0, 0, 9, 8, w], (2, 3), [3, 0, 4, 1, 5, 2]),
            (
                [-one, 0, 0, 0, -one, 0, 0, 0, w],
                (3, 2),
                [5, 4, 3, 2, 1, 0],
            ),
            ([0, -one, 0, one, 0, 0, 0, 0, w], (2, 3), [2, 5, 1, 4, 0, 3]),
            ([0, one, 0, -one, 0, 1, 0, 0, w], (3, 2), [0, 1, 2, 3, 4, 5]),
            ([0, one, 0, -one, 0, 0, 0, 0, 0], (3, 2), [0, 1, 2, 3, 4, 5]),
            (
                [0, one * 2, 0, -one, 0, 0, 0, 0, w],
                (3, 2),
                [0, 1, 2, 3, 4, 5],
            ),
        ] {
            let pixels = [
                [0, 10, 20, 30],
                [1, 11, 21, 31],
                [2, 12, 22, 32],
                [3, 13, 23, 33],
                [4, 14, 24, 34],
                [5, 15, 25, 35],
            ];
            let mut data = pixels[..3].as_flattened().to_vec();
            data.extend_from_slice(&[255; 4]);
            data.extend_from_slice(pixels[3..].as_flattened());
            let frame = VideoFrame {
                pts: None,
                planes: vec![oxideav_core::VideoPlane { stride: 16, data }],
            };
            let mut params =
                oxideav_core::CodecParameters::video(oxideav_core::CodecId::new("rawvideo"));
            params.width = Some(3);
            params.height = Some(2);
            params.pixel_format = Some(PixelFormat::Rgba);
            let image = Image::from_video_frame(frame, &params).unwrap();
            let rotation = Rotation::from_matrix(matrix);
            assert_eq!(rotation.dimensions(3, 2), dimensions);
            let recycled = vec![0; 24];
            let buffer = recycled.as_ptr();
            let result = rotation.pack_rgba(image, 24, recycled);
            assert_eq!(result.as_ptr(), buffer);
            assert_eq!(result.len(), 24);
            assert_eq!(result.as_chunks::<4>().0, order.map(|index| pixels[index]));
        }
    }

    #[test]
    fn mp4_display_rotations_preserve_frame_timing_and_budget() {
        let bytes = include_bytes!("../tests/fixtures/display-matrix.mp4");
        let source = crate::decode_image_bounded(bytes, crate::DEFAULT_MEDIA_BUDGET_BYTES).unwrap();
        let (width, height) = (source.width as usize, source.height as usize);
        assert_eq!((width, height), (32, 16));
        assert_eq!(source.frames.len(), 2);
        assert_ne!(source.frames[0].pixels, source.frames[1].pixels);
        let frame_bytes = width * height * 4;
        let matrix_offset = bytes.windows(4).rposition(|word| word == b"tkhd").unwrap() + 44;
        let one = 1i32 << 16;
        let w = 1i32 << 30;
        for (matrix, dimensions, source_pixel) in [
            ([0, one, 0, -one, 0, 0, 16 * one, 0, w], (height, width), 1),
            ([-one, 0, 0, 0, -one, 0, 0, 0, w], (width, height), 2),
            ([0, -one, 0, one, 0, 0, 0, 0, w], (height, width), 3),
            ([0, one, 1, -one, 0, 0, 0, 0, w], (width, height), 0),
            ([-one, 0, 0, 0, one, 0, 0, 0, w], (width, height), 0),
        ] {
            let mut tagged = bytes.to_vec();
            tagged[matrix_offset..matrix_offset + 36]
                .copy_from_slice(matrix.map(i32::to_be_bytes).as_flattened());
            assert!(crate::decode_image_bounded(&tagged, frame_bytes * 2 - 1).is_none());
            let image = crate::decode_image_bounded(&tagged, frame_bytes * 2).unwrap();
            assert_eq!((image.width as usize, image.height as usize), dimensions);
            assert_eq!(image.frames.len(), source.frames.len());
            for (frame, original) in image.frames.iter().zip(source.frames.iter()) {
                assert_eq!(frame.delay, original.delay);
                for (index, pixel) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
                    let (x, y) = (index % dimensions.0, index / dimensions.0);
                    let (sx, sy) = match source_pixel {
                        1 => (y, height - 1 - x),
                        2 => (width - 1 - x, height - 1 - y),
                        3 => (width - 1 - y, x),
                        _ => (x, y),
                    };
                    assert_eq!(*pixel, original.pixels.as_chunks::<4>().0[sy * width + sx]);
                }
            }
        }
    }

    #[test]
    #[cfg(feature = "wallpaper")]
    fn mov_display_rotation_reaches_wallpaper_and_looping_reader() {
        let bytes = include_bytes!("../tests/fixtures/display-matrix.mov");
        let format = CONTEXT
            .containers
            .probe_input(&mut Cursor::new(bytes), None)
            .unwrap();
        assert_eq!(format, "mov");
        let source = crate::decode_image_bounded(
            include_bytes!("../tests/fixtures/display-matrix.mp4"),
            crate::DEFAULT_MEDIA_BUDGET_BYTES,
        )
        .unwrap();
        let image = crate::decode_image_bounded(bytes, crate::DEFAULT_MEDIA_BUDGET_BYTES).unwrap();
        assert_eq!((image.width, image.height), (16, 32));
        assert_eq!(image.frames.len(), 2);
        let mut reader = FrameReader::open(bytes.to_vec()).unwrap();
        assert_eq!(reader.stream.index, 1);
        assert_eq!((reader.width, reader.height), (16, 32));
        assert!(crate::decode_image_bounded(bytes, 4095).is_none());
        assert_eq!(
            crate::decode_image_bounded(bytes, 4096)
                .unwrap()
                .frames
                .len(),
            2
        );
        for i in [0, 1, 0] {
            let (pixels, delay) = reader.next_frame_looping().unwrap();
            assert_eq!(pixels, image.frames[i].pixels);
            assert_eq!(delay, image.frames[i].delay);
            for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = (index % 16, index / 16);
                assert_eq!(
                    *pixel,
                    source.frames[i].pixels.as_chunks::<4>().0[32 * x + 31 - y]
                );
            }
        }

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/display-matrix.mov");
        let mut playback = crate::background::BackgroundPlayback::open(&path).unwrap();
        let frame = playback.first_frame().unwrap();
        assert_eq!((frame.width, frame.height), (16, 32));
        assert_eq!(frame.pixels, image.frames[0].pixels);
    }

    #[test]
    fn rejects_garbage_bytes() {
        assert!(decode(b"this is not a valid image file", 128).is_none());
    }

    #[test]
    fn rejects_empty_bytes() {
        assert!(decode(&[], 128).is_none());
    }

    #[test]
    fn frame_reader_next_frame_returns_none_at_eof() {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(TWO_FRAME_GIF_B64)
            .unwrap();
        let mut reader = FrameReader::open(bytes).expect("open");
        assert!(reader.next_frame().is_some(), "frame 1");
        assert!(reader.next_frame().is_some(), "frame 2");
        assert!(reader.next_frame().is_none(), "EOF after 2 frames");
        // Repeated calls stay at EOF until a seek.
        assert!(reader.next_frame().is_none(), "still EOF");
    }

    #[test]
    fn frame_reader_next_frame_looping_wraps_around() {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(TWO_FRAME_GIF_B64)
            .unwrap();
        let mut reader = FrameReader::open(bytes).expect("open");
        // Pull a full cycle plus a third frame - the third should be
        // frame 1 of the next loop, not None.
        let f1 = reader.next_frame_looping().expect("frame 1");
        let f2 = reader.next_frame_looping().expect("frame 2");
        assert_eq!(f2.0.len(), 8);
        let f3 = reader.next_frame_reusing(f2.0).expect("frame 1 of loop 2");
        assert!(!f3.known_opaque);
        assert_eq!(f1.0.len(), 8, "2×1 RGBA");
        assert_eq!(f3.pixels.len(), 8);
        // Loop restart should land on frame 1 again - same pixel data as f1.
        assert_eq!(f1.0, f3.pixels, "first-frame content matches across loops");
    }
}
