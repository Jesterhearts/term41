/// All key=value fields from a single kitty graphics APC escape.
///
/// Animation actions reuse the layout keys: `s/v` are state/loops for `a=a`,
/// `r/c` are frame numbers, `z` is the frame gap, and `X/Y/C` select
/// composition coordinates, background color, or overwrite mode as defined by
/// the action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyCommand {
    /// Whether the control block contains metadata beyond action and
    /// continuation.
    pub has_command_header: bool,
    /// Whether the action was explicit in the control block.
    pub has_explicit_action: bool,
    /// `a` - action (default `t`, or zero if an action value was malformed).
    pub action: u8,
    /// `e` - action whose supported options a feature query asks about.
    pub feature_query: Option<u8>,
    /// `f` - pixel format: 24 (RGB), 32 (RGBA, default), 100 (PNG by spec;
    /// term41 also accepts JPEG bytes as a compatibility extension).
    pub format: u32,
    /// `t` - transmission medium: `d` direct, `f` file, `t` temporary file,
    /// `s` shared memory. The terminal gates local access separately.
    pub transmission: u8,
    /// `o` - compression: 0 none, `z` zlib.
    pub compression: u8,
    /// `i` - image id (1-4294967295, 0 = unset).
    pub image_id: u32,
    /// `I` - image number (client-assigned, terminal maps to an id).
    pub image_number: u32,
    /// An `i` or `I` field did not contain a complete unsigned decimal value.
    pub malformed_image_identity: bool,
    /// `p` - placement id.
    pub placement_id: u32,
    /// `s` - source image width in pixels (required for raw formats).
    pub width: u32,
    /// `v` - source image height in pixels (required for raw formats).
    pub height: u32,
    /// `S` - bytes to read from file payloads (0 = to end).
    pub data_size: u32,
    /// `O` - byte offset to read from file payloads.
    pub data_offset: u32,
    /// `x` - left edge of the source rectangle (pixels).
    pub src_x: u32,
    /// `y` - top edge of the source rectangle (pixels).
    pub src_y: u32,
    /// `w` - width of the source rectangle (0 = full width).
    pub src_w: u32,
    /// `h` - height of the source rectangle (0 = full height).
    pub src_h: u32,
    /// `c` - display columns (0 = auto).
    pub columns: u32,
    /// `r` - display rows (0 = auto).
    pub rows: u32,
    /// `X` - pixel offset within the cell (horizontal).
    pub cell_x_offset: u32,
    /// `Y` - pixel offset within the cell (vertical).
    pub cell_y_offset: u32,
    /// `z` - z-index for stacking order.
    pub z_index: i32,
    /// `m` - more data: 1 = more chunks follow, 0 = final chunk.
    pub more: u8,
    /// `q` - suppress responses: 0 = normal, 1 = suppress OK, 2 = suppress all.
    pub quiet: u8,
    /// `C` - cursor movement: 0 = move cursor, 1 = don't move.
    pub no_move_cursor: bool,
    /// `U` - create a virtual placement for Unicode placeholders.
    pub virtual_placement: bool,
    /// `P` - parent image id for relative placement.
    pub parent_image_id: u32,
    /// `Q` - parent placement id for relative placement.
    pub parent_placement_id: u32,
    /// `H` - horizontal cell offset from the parent placement.
    pub relative_col_offset: i32,
    /// `V` - vertical cell offset from the parent placement.
    pub relative_row_offset: i32,
    /// `d` - delete specifier character.
    pub delete: u8,
    /// A delete selector field was malformed or a required identity was absent.
    pub malformed_delete_selector: bool,
    /// Raw base64 payload (not yet decoded).
    pub payload: Vec<u8>,
}

impl Default for KittyCommand {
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
            malformed_delete_selector: false,
            payload: Vec::new(),
        }
    }
}

impl KittyCommand {
    /// Whether the parsed control fields make this command invalid.
    pub fn is_malformed(&self) -> bool {
        self.action == 0
            || self.malformed_image_identity
            || (self.action == b'd' && self.malformed_delete_selector)
    }

    /// Whether this command can extend an upload started by `first`.
    pub fn continues_transmission(
        &self,
        first: &Self,
    ) -> bool {
        !self.is_malformed()
            && !self.has_command_header
            && (!self.has_explicit_action || self.action == first.action)
    }
}

/// Parse an APC payload into a `KittyCommand`.
///
/// Expected format: `G<key>=<val>,<key>=<val>,...;<base64 payload>`
/// The leading `G` must already have been verified by the caller.
pub fn parse_command(payload: &[u8]) -> KittyCommand {
    let mut cmd = KittyCommand::default();

    // Find semicolon separating control data from base64 payload.
    let (control, data) = match payload.iter().position(|&b| b == b';') {
        Some(pos) => (&payload[..pos], &payload[pos + 1..]),
        None => (payload, &[] as &[u8]),
    };

    cmd.payload = data.to_vec();

    // Parse comma-separated key=value pairs.
    for field in control.split(|&byte| byte == b',') {
        let mut parts = field.splitn(2, |&byte| byte == b'=');
        let key = parts.next().unwrap_or_default();
        let value = parts.next();
        if let ([key], Some(value)) = (key, value) {
            cmd.has_command_header |= !matches!(*key, b'a' | b'm' | b'q');
            cmd.has_explicit_action |= *key == b'a';
            apply_key(&mut cmd, *key, value);
        } else if matches!(key.trim_ascii(), b"i" | b"I") {
            cmd.malformed_image_identity = true;
        }
    }

    // A successful temporary transfer removes its source, so do not infer
    // its medium, range, compression, or pixel layout from malformed fields.
    if matches!(cmd.transmission, b't' | b's') {
        const KEYS: [&[u8; 1]; 7] = [b"t", b"S", b"O", b"f", b"s", b"v", b"o"];
        let mut seen = [false; KEYS.len()];
        for field in control.split(|&byte| byte == b',') {
            let mut parts = field.splitn(2, |&b| b == b'=');
            let key = parts.next().unwrap_or_default();
            let Some(index) = KEYS.iter().position(|&id| id == key.trim_ascii()) else {
                continue;
            };
            let value = parts.next().unwrap_or_default();
            let valid_value = match key {
                b"t" => value.len() == 1,
                b"o" => value == b"z",
                _ => parse_decimal_u32(value).is_some(),
            };
            if key.len() != 1 || seen[index] || !valid_value {
                cmd.action = 0;
                break;
            }
            seen[index] = true;
        }
    }
    if cmd.action == b'd' {
        let missing_identity = match cmd.delete.to_ascii_lowercase() {
            b'i' => cmd.image_id == 0,
            b'n' => cmd.image_number == 0,
            _ => false,
        };
        cmd.malformed_delete_selector = missing_identity
            || control.split(|&byte| byte == b',').any(|field| {
                let mut parts = field.splitn(2, |&byte| byte == b'=');
                let raw_key = parts.next().unwrap_or_default();
                let [key] = raw_key.trim_ascii() else {
                    return false;
                };
                // The parser ignores padded keys. Treat them as malformed
                // rather than falling back to a broader delete.
                let value = if raw_key.len() == 1 {
                    parts.next().unwrap_or_default()
                } else {
                    &[]
                };
                malformed_delete_field(*key, value)
            });
    }
    cmd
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

fn parse_decimal_u32(value: &[u8]) -> Option<u32> {
    if !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    str::from_utf8(value).ok()?.parse().ok()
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
    cmd: &mut KittyCommand,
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
    pub cmd: Option<KittyCommand>,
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
        command: &KittyCommand,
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
        mut cmd: KittyCommand,
        max_payload_bytes: usize,
    ) -> Result<Option<KittyCommand>, ChunkedTransmissionError> {
        self.discard_interrupted_transmission(&cmd);
        if self.payload.len().saturating_add(cmd.payload.len()) > max_payload_bytes {
            self.clear();
            return Err(ChunkedTransmissionError::PayloadLimitExceeded);
        }
        let Some(mut first) = self.cmd.take() else {
            if cmd.more != 1 {
                cmd.more = 0;
                return Ok(Some(cmd));
            }
            self.payload = std::mem::take(&mut cmd.payload);
            self.cmd = Some(cmd);
            return Ok(None);
        };

        self.payload.extend_from_slice(&cmd.payload);
        if cmd.quiet != 0 {
            first.quiet = cmd.quiet;
        }

        if cmd.more == 1 {
            self.cmd = Some(first);
            return Ok(None);
        }

        first.payload = std::mem::take(&mut self.payload);
        first.more = 0;
        Ok(Some(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_actions_do_not_become_delete_or_transmit() {
        for command in [b"a=display,i=7".as_slice(), b"a=,i=7", b"a=bad,a=d,i=7"] {
            assert_eq!(parse_command(command).action, 0);
        }
        assert!(parse_command(b"a=d,a,i=7").malformed_delete_selector);
        assert!(parse_command(b"a=d, a=display,i=7").malformed_delete_selector);
    }

    #[test]
    fn animation_gap_accepts_the_full_signed_integer_range() {
        assert_eq!(parse_command(b"a=f,z=-2147483648").z_index, i32::MIN);
        assert_eq!(parse_command(b"a=f,z=2147483647").z_index, i32::MAX);
    }

    #[test]
    fn parse_transmit_display_png() {
        let cmd = parse_command(b"a=T,f=100,s=200,v=150,i=42;AAAA");
        assert_eq!(cmd.action, b'T');
        assert_eq!(cmd.format, 100);
        assert_eq!(cmd.width, 200);
        assert_eq!(cmd.height, 150);
        assert_eq!(cmd.image_id, 42);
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
                parse_command(command).malformed_image_identity,
                "{command:?}"
            );
        }
        for command in [b"i=0".as_slice(), b"I=0007", b"i=4294967295", b"m=0"] {
            assert!(
                !parse_command(command).malformed_image_identity,
                "{command:?}"
            );
        }
        assert_eq!(parse_command(b"i=7x").image_id, 0);
        assert_eq!(parse_command(b"I=4294967296").image_number, 0);
        assert_eq!(parse_command(b"i=4294967295").image_id, u32::MAX);
    }

    #[test]
    fn parse_defaults() {
        let cmd = parse_command(b";AAAA");
        assert_eq!(cmd.action, b't');
        assert_eq!(cmd.format, 32);
        assert_eq!(cmd.transmission, b'd');
        assert_eq!(cmd.payload, b"AAAA");
    }

    #[test]
    fn parse_file_range_and_relative_placement_keys() {
        let cmd = parse_command(b"a=p,i=5,p=9,S=123,O=7,U=1,P=3,Q=4,H=-2,V=6;");
        assert_eq!(cmd.action, b'p');
        assert_eq!(cmd.image_id, 5);
        assert_eq!(cmd.placement_id, 9);
        assert_eq!(cmd.data_size, 123);
        assert_eq!(cmd.data_offset, 7);
        assert!(cmd.virtual_placement);
        assert_eq!(cmd.parent_image_id, 3);
        assert_eq!(cmd.parent_placement_id, 4);
        assert_eq!(cmd.relative_col_offset, -2);
        assert_eq!(cmd.relative_row_offset, 6);
    }

    #[test]
    fn temporary_media_checks_complete_pixel_layout_fields() {
        assert!(parse_command(b"f=32bad,s=1,v=1,t=s").is_malformed());
        assert!(parse_command(b"f=100,s=bad,t=t").is_malformed());
        assert!(!parse_command(b"t=t,s=1,v=1").is_malformed());
        assert!(!parse_command(b"t=s,f=100").is_malformed());
        assert!(!parse_command(b"f=32bad,s=1,v=1").is_malformed());
        assert!(parse_command(b"t=s,o=zjunk").is_malformed());
        assert!(parse_command(b"t=s,o=z,o=z").is_malformed());
        assert!(!parse_command(b"t=s,o=z").is_malformed());
    }

    #[test]
    fn parse_delete_command() {
        let cmd = parse_command(b"a=d,d=i,i=7");
        assert_eq!(cmd.action, b'd');
        assert_eq!(cmd.delete, b'i');
        assert_eq!(cmd.image_id, 7);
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
            assert!(parse_command(command).malformed_delete_selector);
        }
        for command in [
            b"a=d,d=I,i=7,p=4294967295".as_slice(),
            b"a=d,d=N,I=7",
            b"a=d,d=Z,z=-2147483648",
            b"a=d,d=Z,z=2147483647",
            b"a=d",
            b"a=f,r=1suffix",
        ] {
            assert!(!parse_command(command).malformed_delete_selector);
        }
    }

    #[test]
    fn parse_negative_z_index() {
        let cmd = parse_command(b"z=-1,i=1;");
        assert_eq!(cmd.z_index, -1);
    }

    #[test]
    fn chunked_accumulation() {
        let mut chunked = ChunkedTransmission::new();

        let c1 = KittyCommand {
            action: b'T',
            format: 100,
            image_id: 5,
            more: 1,
            payload: b"AAAA".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(c1, usize::MAX).unwrap().is_none());

        let c2 = KittyCommand {
            more: 1,
            payload: b"BBBB".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(c2, usize::MAX).unwrap().is_none());

        let c3 = KittyCommand {
            more: 0,
            payload: b"CCCC".to_vec(),
            ..Default::default()
        };
        let final_cmd = chunked.feed(c3, usize::MAX).unwrap().unwrap();
        assert_eq!(final_cmd.action, b'T');
        assert_eq!(final_cmd.format, 100);
        assert_eq!(final_cmd.image_id, 5);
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
        assert_eq!(complete.image_id, 5);
        assert_eq!(complete.quiet, 2);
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
        let first = KittyCommand {
            more: 1,
            payload: b"AAAA".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(first, 8).unwrap().is_none());

        let second = KittyCommand {
            more: 0,
            payload: b"BBBBB".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(second, 8).is_err());
        assert!(chunked.cmd.is_none());
        assert!(chunked.payload.is_empty());
    }
}
