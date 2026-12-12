use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use flate2::Decompress;
use flate2::FlushDecompress;
use flate2::Status;

use crate::ItermDownload;
use crate::MAX_PERMISSION_REQUESTS;
use crate::TerminalEffects;

#[derive(Debug, Default)]
pub(crate) struct Transfers {
    sessions: HashMap<String, Session>,
}

#[derive(Debug)]
struct Session {
    quiet: u8,
    files: HashMap<String, Incoming>,
}

#[derive(Debug)]
struct Incoming {
    name: String,
    expected: Option<usize>,
    encoded: usize,
    bytes: Vec<u8>,
    inflater: Option<Decompress>,
    stream_end: bool,
}

fn decode(value: &str) -> Result<Vec<u8>, &'static str> {
    let engine = if value.ends_with('=') {
        &STANDARD
    } else {
        &STANDARD_NO_PAD
    };
    engine.decode(value).map_err(|_| "EINVAL")
}

fn valid_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:./@-".contains(&byte))
}

type Fields<'a> = HashMap<&'a str, &'a str>;

impl Incoming {
    fn new(
        fields: &Fields<'_>,
        limit: usize,
    ) -> Result<Self, &'static str> {
        if !matches!(fields.get("ft"), None | Some(&"regular"))
            || !matches!(fields.get("tt"), None | Some(&"simple" | &"rsync"))
        {
            return Err("ENOTSUP");
        }
        let inflater = match fields.get("zip") {
            None | Some(&"none") => None,
            Some(&"zlib") => Some(Decompress::new(true)),
            _ => return Err("ENOTSUP"),
        };
        let expected = match fields.get("sz") {
            None | Some(&"-1") => None,
            Some(size) => Some(size.parse::<usize>().map_err(|_| "EINVAL")?),
        };
        if expected.is_some_and(|size| size > limit) {
            return Err("EFBIG");
        }
        let name =
            String::from_utf8(decode(fields.get("n").ok_or("EINVAL")?)?).map_err(|_| "EINVAL")?;
        if name.is_empty() || name.len() > 4096 || name.contains('\0') {
            return Err("EINVAL");
        }
        Ok(Self {
            name,
            expected,
            encoded: 0,
            bytes: Vec::new(),
            inflater,
            stream_end: false,
        })
    }

    fn append(
        &mut self,
        data: &str,
        limit: usize,
        last: bool,
    ) -> Result<(), &'static str> {
        self.encoded = self.encoded.checked_add(data.len()).ok_or("EFBIG")?;
        if self.encoded > limit {
            return Err("EFBIG");
        }
        let chunk = decode(data)?;
        if chunk.len() > 4096 {
            return Err("EFBIG");
        }
        let max = self.expected.unwrap_or(limit).min(limit);
        if let Some(inflater) = &mut self.inflater {
            let mut remaining = chunk.as_slice();
            let mut buffer = [0; 8192];
            while !remaining.is_empty() || (last && !self.stream_end) {
                if self.stream_end {
                    return Err("EINVAL");
                }
                let before = (inflater.total_in(), inflater.total_out());
                let status = inflater
                    .decompress(remaining, &mut buffer, FlushDecompress::None)
                    .map_err(|_| "EINVAL")?;
                let consumed = (inflater.total_in() - before.0) as usize;
                let written = (inflater.total_out() - before.1) as usize;
                if self.bytes.len().saturating_add(written) > max {
                    return Err("EFBIG");
                }
                self.stream_end = status == Status::StreamEnd;
                if consumed == 0 && written == 0 && !self.stream_end {
                    return Err("EINVAL");
                }
                remaining = &remaining[consumed..];
                self.bytes.extend_from_slice(&buffer[..written]);
            }
        } else {
            if self.bytes.len().saturating_add(chunk.len()) > max {
                return Err("EFBIG");
            }
            self.bytes.extend(chunk);
        }
        if last && self.expected.is_some_and(|size| size != self.bytes.len()) {
            return Err("EINVAL");
        }
        Ok(())
    }
}

impl Transfers {
    pub(crate) fn apply(
        &mut self,
        payload: &[u8],
        limit: usize,
        mode: crate::C1Mode,
        effects: &mut TerminalEffects,
    ) {
        let Some(fields) = parse(payload) else {
            self.sessions.clear();
            return;
        };
        let id = fields["id"];
        let action = fields["ac"];
        let fid = fields.get("fid").copied().unwrap_or_default();
        let quiet = match action {
            "send" | "receive" => match fields.get("q") {
                None | Some(&"0") => 0,
                Some(&"1") => 1,
                Some(&"2") => 2,
                _ => return,
            },
            _ => match self.sessions.get(id) {
                Some(session) => session.quiet,
                None => return,
            },
        };
        let result = match action {
            "receive" => Err("EPERM"),
            "send" => {
                if self.sessions.len() >= MAX_PERMISSION_REQUESTS && !self.sessions.contains_key(id)
                {
                    Err("EBUSY")
                } else {
                    self.sessions.insert(
                        id.to_owned(),
                        Session {
                            quiet,
                            files: HashMap::new(),
                        },
                    );
                    Ok(("OK", None))
                }
            }
            "finish" | "cancel" => {
                self.sessions.remove(id);
                if action == "finish" {
                    return;
                }
                Ok(("CANCELED", None))
            }
            "file" | "data" | "end_data" if !fid.is_empty() => {
                let full = self
                    .sessions
                    .values()
                    .map(|session| session.files.len())
                    .sum::<usize>()
                    >= MAX_PERMISSION_REQUESTS;
                let session = self.sessions.get_mut(id).unwrap();
                if action == "file" {
                    if session.files.remove(fid).is_some() {
                        Err("EINVAL")
                    } else if full {
                        Err("EBUSY")
                    } else {
                        Incoming::new(&fields, limit).map(|file| {
                            session.files.insert(fid.to_owned(), file);
                            ("STARTED", None)
                        })
                    }
                } else {
                    let Some(file) = session.files.get_mut(fid) else {
                        return;
                    };
                    let last = action == "end_data";
                    let data = fields.get("d").copied().unwrap_or_default();
                    if let Err(error) = file.append(data, limit, last) {
                        session.files.remove(fid);
                        Err(error)
                    } else if last {
                        let file = session.files.remove(fid).unwrap();
                        let size = file.bytes.len();
                        if effects.offer_download(ItermDownload {
                            suggested_name: Some(file.name),
                            bytes: file.bytes,
                        }) {
                            Ok(("OK", Some(size)))
                        } else {
                            Err("EBUSY")
                        }
                    } else {
                        Ok(("PROGRESS", Some(file.bytes.len())))
                    }
                }
            }
            "status" => return,
            _ => {
                self.sessions.remove(id);
                Err("EINVAL")
            }
        };
        if quiet == 2 || (quiet == 1 && result.is_ok()) {
            return;
        }
        let (status, size) = result.unwrap_or_else(|error| (error, None));
        let mut reply = format!("5113;ac=status;id={id}");
        if !fid.is_empty() {
            reply.push_str(&format!(";fid={fid}"));
        }
        reply.push_str(&format!(";st={}", STANDARD.encode(status)));
        if let Some(size) = size {
            reply.push_str(&format!(";sz={size}"));
        }
        crate::conformance::write_osc(&mut effects.host_bytes, mode, format_args!("{reply}"));
    }
}

fn parse(payload: &[u8]) -> Option<Fields<'_>> {
    if payload.len() > 16384 {
        return None;
    }
    let mut fields = Fields::new();
    for field in std::str::from_utf8(payload).ok()?.split(';') {
        let (key, value) = field.split_once('=')?;
        if matches!(key, "id" | "fid") && !valid_id(value) {
            return None;
        }
        if matches!(
            key,
            "ac" | "id" | "fid" | "n" | "ft" | "tt" | "zip" | "d" | "sz" | "q"
        ) && fields.insert(key, value).is_some()
        {
            return None;
        }
    }
    fields.get("id")?;
    fields.get("ac")?;
    Some(fields)
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestTerm;

    fn send(
        term: &mut TestTerm,
        command: &str,
    ) {
        term.process(format!("\x1b]5113;id=test;ac={command}\x1b\\").as_bytes());
    }

    #[test]
    fn kitty_download_replies_and_offers_completed_files_only() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send");
        send(&mut term, "file;fid=1;n=YS50eHQ=;sz=3;mod=123");
        send(&mut term, "data;fid=1;d=YQ==");
        assert!(term.effects.iterm_downloads.is_empty());
        for byte in b"\x1b]5113;ac=end_data;fid=1;id=test;d=YmM=\x1b\\" {
            term.process(&[*byte]);
        }
        send(&mut term, "finish");
        assert_eq!(
            term.take_pending_output(),
            concat!(
                "\x1b]5113;ac=status;id=test;st=T0s=\x1b\\",
                "\x1b]5113;ac=status;id=test;fid=1;st=U1RBUlRFRA==\x1b\\",
                "\x1b]5113;ac=status;id=test;fid=1;st=UFJPR1JFU1M=;sz=1\x1b\\",
                "\x1b]5113;ac=status;id=test;fid=1;st=T0s=;sz=3\x1b\\",
            )
            .as_bytes()
        );
        let downloads = &term.effects.iterm_downloads;
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].suggested_name.as_deref(), Some("a.txt"));
        assert_eq!(downloads[0].bytes, b"abc");
    }

    #[test]
    fn kitty_download_interleaves_zlib_and_empty_files() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ;zip=zlib;sz=5");
        send(&mut term, "data;fid=1;d=eJzLSM3J");
        send(&mut term, "file;fid=2;n=Yg==;sz=0");
        send(&mut term, "end_data;fid=2");
        send(&mut term, "end_data;fid=1;d=yQcABiwCFQ==");
        assert!(term.take_pending_output().is_empty());
        assert!(term.effects.iterm_downloads[0].bytes.is_empty());
        assert_eq!(term.effects.iterm_downloads[1].bytes, b"hello");
    }

    #[test]
    fn kitty_download_rejects_uploads_and_incomplete_or_invalid_files() {
        let mut term = TestTerm::new_80x24();
        send(&mut term, "receive;q=1");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5113;ac=status;id=test;st=RVBFUk0=\x1b\\"
        );
        for (extra, data) in [
            (";ft=symlink", "YQ=="),
            (";zip=zlib", "eJzLSM3J"),
            (";sz=2", "YQ=="),
            ("", "!"),
        ] {
            send(&mut term, "send;q=1");
            send(&mut term, &format!("file;fid=1;n=YQ=={extra}"));
            send(&mut term, &format!("data;fid=1;d={data}"));
            send(&mut term, "end_data;fid=1");
            assert!(!term.take_pending_output().is_empty());
        }
        for interrupt in [
            "\x1bc",
            "\x1b]5113;ac=data\x18",
            "\x1b]5113;id=test;ac=cancel\x07",
            "\x1b]5113;id=test;ac=finish\x07",
        ] {
            send(&mut term, "send;q=2");
            send(&mut term, "file;fid=1;n=YQ==");
            term.process(interrupt.as_bytes());
            send(&mut term, "end_data;fid=1");
        }
        assert!(term.effects.iterm_downloads.is_empty());
    }

    #[test]
    fn kitty_download_shares_iterm_limits_and_queue() {
        let mut term = TestTerm::new_80x24();
        term.inner.protocol.limits.inline_graphics_payload_bytes = 4;
        send(&mut term, "send;q=2");
        send(&mut term, "file;fid=1;n=YQ==");
        send(&mut term, "data;fid=1;d=YQ==");
        send(&mut term, "end_data;fid=1;d=Yg==");
        assert!(term.effects.iterm_downloads.is_empty());
        term.process(b"\x1b]1337;File=:YQ==\x07");
        for index in 1..=4 {
            send(&mut term, &format!("file;fid={index};n=Yg=="));
            send(&mut term, &format!("end_data;fid={index};d=Yg=="));
        }
        assert_eq!(term.effects.iterm_downloads.len(), 4);
        assert_eq!(term.effects.dropped_iterm_downloads, 1);
    }
}
