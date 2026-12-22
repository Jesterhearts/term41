//! Glyph Protocol outlines. The terminal owns the glossary;
//! rendering reads an immutable snapshot and never interprets font bytecode.
mod color;
mod raster;
#[cfg(test)]
mod tests;

const INVALID: &str = "malformed_payload";
const MAX_POINTS: usize = 65536 / 12;
const BASE: u32 = 0x100000;
const FIRST_ID: u16 = 0x8000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Slot(u16);

impl Slot {
    pub fn new(ch: char) -> Option<Self> {
        let offset = (ch as u32).checked_sub(BASE)?;
        (offset < 1024).then_some(Self(offset as u16))
    }

    pub(crate) fn id(self) -> u16 {
        FIRST_ID + self.0
    }

    /// Identify a glossary glyph within the downloadable font.
    pub fn from_id(id: u16) -> Option<Self> {
        let offset = id.checked_sub(FIRST_ID)?;
        (offset < 1024).then_some(Self(offset))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Size {
    #[default]
    Contain,
    Cover,
    Stretch,
    Height,
    Advance,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    upm: u16,
    aw: Option<u16>,
    lh: Option<u16>,
    ymin: Option<i16>,
    width: u8,
    size: Size,
    horizontal: f32,
    vertical: Option<f32>,
    pad: [f32; 4],
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            upm: 1000,
            aw: None,
            lh: None,
            ymin: None,
            width: 1,
            size: Size::Contain,
            horizontal: 0.5,
            vertical: Some(0.5),
            pad: [0.; 4],
        }
    }
}

fn positive(value: &str) -> Result<u16, &'static str> {
    value.parse::<u16>().ok().filter(|n| *n != 0).ok_or(INVALID)
}

fn alignment(value: &str) -> Result<f32, &'static str> {
    match value {
        "start" => Ok(0.),
        "center" => Ok(0.5),
        "end" => Ok(1.),
        _ => Err(INVALID),
    }
}

impl Placement {
    /// Parse one placement parameter. Return false for an unknown key.
    pub fn set(
        &mut self,
        key: &str,
        value: &str,
    ) -> Result<bool, &'static str> {
        match key {
            "upm" => self.upm = positive(value)?,
            "aw" => self.aw = Some(positive(value)?),
            "lh" => self.lh = Some(positive(value)?),
            "ymin" => self.ymin = Some(value.parse().map_err(|_| INVALID)?),
            "width" => {
                self.width = match value {
                    "1" => 1,
                    "2" => 2,
                    _ => return Err(INVALID),
                }
            }
            "size" => {
                self.size = match value {
                    "contain" => Size::Contain,
                    "cover" => Size::Cover,
                    "stretch" => Size::Stretch,
                    "advance" => Size::Advance,
                    "height" => Size::Height,
                    _ => return Err(INVALID),
                }
            }
            "align" => {
                let (x, y) = value.split_once(',').ok_or(INVALID)?;
                self.horizontal = alignment(x)?;
                self.vertical = if y == "baseline" {
                    None
                } else {
                    Some(alignment(y)?)
                };
            }
            "pad" => {
                let mut fields = value.split(',');
                let mut pad = [0.; 4];
                for part in &mut pad {
                    *part = fields.next().ok_or(INVALID)?.parse().map_err(|_| INVALID)?;
                    if !(0.0..=1.0).contains(part) {
                        return Err(INVALID);
                    }
                }
                if fields.next().is_some() {
                    return Err(INVALID);
                }
                self.pad = if pad[0] + pad[2] >= 1. || pad[1] + pad[3] >= 1. {
                    [0.; 4]
                } else {
                    pad
                };
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Point {
    x: i16,
    y: i16,
    flags: u8,
    end: bool,
}

#[derive(Debug, PartialEq)]
pub struct Glyph {
    outlines: Box<[Box<[Point]>]>,
    color: Option<Box<color::ColorGlyph>>,
    placement: Placement,
}

#[derive(Clone, Copy)]
pub enum Format {
    Glyf,
    ColrV0,
    ColrV1,
}

fn byte(input: &mut &[u8]) -> Result<u8, &'static str> {
    input.split_off_first().copied().ok_or(INVALID)
}

fn word(input: &mut &[u8]) -> Result<u16, &'static str> {
    Ok(u16::from_be_bytes([byte(input)?, byte(input)?]))
}

fn coordinate(
    input: &mut &[u8],
    previous: i16,
    flags: u8,
    short: u8,
    same: u8,
) -> Result<i16, &'static str> {
    let delta = match (flags & short != 0, flags & same != 0) {
        (false, true) => 0,
        (false, false) => word(input)? as i16,
        (true, true) => i16::from(byte(input)?),
        (true, false) => -i16::from(byte(input)?),
    };
    previous.checked_add(delta).ok_or(INVALID)
}

impl Glyph {
    pub const MAX_BYTES: usize = 32 * 1024;

    pub fn storage_bytes(&self) -> usize {
        // Include the definition, shared allocation and spare map buckets.
        256 + self.outlines.iter().map(|p| p.len() * 12).sum::<usize>()
            + self.outlines.len().saturating_sub(1) * 32
            + self.color.as_ref().map_or(0, |color| color.storage_bytes())
    }

    pub(crate) fn uses_foreground(&self) -> bool {
        self.color
            .as_ref()
            .is_some_and(|color| color.uses_foreground)
    }

    pub(crate) fn width(&self) -> u8 {
        self.placement.width
    }

    /// Read a single simple glyf record. Check the expanded point count
    /// before allocating, including for repeat-compressed flags.
    pub fn decode(
        input: &[u8],
        placement: Placement,
    ) -> Result<Self, &'static str> {
        Self::decode_format(input, placement, Format::Glyf)
    }

    /// Validate all tables and resolve the paint graph before publication.
    pub fn decode_format(
        input: &[u8],
        placement: Placement,
        format: Format,
    ) -> Result<Self, &'static str> {
        if input.len() > Self::MAX_BYTES {
            return Err("payload_too_large");
        }
        let mut remaining = MAX_POINTS;
        match format {
            Format::Glyf => Ok(Self {
                outlines: Box::new([decode_outline(input, &mut remaining)?]),
                color: None,
                placement,
            }),
            Format::ColrV0 => color::decode(input, placement, 0),
            Format::ColrV1 => color::decode(input, placement, 1),
        }
    }
}

fn decode_outline(
    mut input: &[u8],
    remaining_points: &mut usize,
) -> Result<Box<[Point]>, &'static str> {
    let count = word(&mut input)? as i16;
    if count < 0 {
        return Err("composite_unsupported");
    }
    // Ignore the untrusted bounding box. Placement uses decoded points.
    input = input.get(8..).ok_or(INVALID)?;
    let ends = input.split_off(..count as usize * 2).ok_or(INVALID)?;
    let mut n = 0;
    let (ends, _) = ends.as_chunks::<2>();
    for &pair in ends {
        let end = usize::from(u16::from_be_bytes(pair)) + 1;
        if end <= n {
            return Err(INVALID);
        }
        if end > *remaining_points {
            return Err("outline_too_large");
        }
        n = end;
    }
    // A blank outline may consist of just the ten-byte glyf header.
    if (n != 0 || !input.is_empty()) && word(&mut input)? != 0 {
        return Err("hinting_unsupported");
    }
    *remaining_points -= n;
    let mut points = vec![Point::default(); n];
    for &pair in ends {
        points[usize::from(u16::from_be_bytes(pair))].end = true;
    }
    let mut remaining = points.as_mut_slice();
    while !remaining.is_empty() {
        let flags = byte(&mut input)?;
        if flags & 0x80 != 0 {
            return Err(INVALID);
        }
        let run = if flags & 8 != 0 {
            usize::from(byte(&mut input)?) + 1
        } else {
            1
        };
        for point in remaining.split_off_mut(..run).ok_or(INVALID)? {
            point.flags = flags;
        }
    }
    let mut x = 0;
    for p in &mut points {
        x = coordinate(&mut input, x, p.flags, 2, 16)?;
        p.x = x;
    }
    let mut y = 0;
    for p in &mut points {
        y = coordinate(&mut input, y, p.flags, 4, 32)?;
        p.y = y;
        p.flags &= 1;
    }
    // Fonts may pad records to a four-byte boundary.
    if input.len() > 3 || input.iter().any(|&b| b != 0) {
        return Err(INVALID);
    }
    Ok(points.into_boxed_slice())
}
