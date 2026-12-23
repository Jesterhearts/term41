//! Keep directory transfers inside one user-approved download. No archive
//! member is opened, extracted or resolved against the local filesystem.

use std::collections::BTreeMap;
use std::io::Write;

use super::Incoming;
use super::ItermDownload;
use super::Kind;
use super::Session;
use super::TerminalEffects;

struct Bounded {
    data: Vec<u8>,
    limit: usize,
}

impl Write for Bounded {
    fn write(
        &mut self,
        buf: &[u8],
    ) -> std::io::Result<usize> {
        super::append_bytes(&mut self.data, buf, self.limit).map_err(std::io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 100
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !part.contains(['\\', ':'])
                && !part.chars().any(char::is_control)
        })
}

fn members(session: &Session) -> Result<BTreeMap<&str, &Incoming>, &'static str> {
    let root = session
        .files
        .values()
        .filter(|f| f.kind == Kind::Directory)
        .map(|f| f.name.trim_end_matches('/'))
        .min_by_key(|s| s.len())
        .ok_or("EINVAL")?;
    let prefix = root
        .rsplit_once('/')
        .map_or("", |(parent, _)| &root[..parent.len() + 1]);
    let mut members = BTreeMap::new();
    for file in session.files.values() {
        let name = file.name.trim_end_matches('/');
        if !file.complete
            || !(name == root || name.strip_prefix(root).is_some_and(|s| s.starts_with('/')))
        {
            return Err("EINVAL");
        }
        let path = name.strip_prefix(prefix).ok_or("EINVAL")?;
        if !safe_path(path) || members.insert(path, file).is_some() {
            return Err("EINVAL");
        }
    }
    for path in members.keys() {
        if let Some((parent, _)) = path.rsplit_once('/')
            && members
                .get(parent)
                .is_none_or(|file| file.kind != Kind::Directory)
        {
            return Err("EINVAL");
        }
    }
    Ok(members)
}

fn link_target<'a>(
    session: &'a Session,
    file: &Incoming,
    prefix: &str,
) -> Result<&'a str, &'static str> {
    let data = std::str::from_utf8(&file.bytes).map_err(|_| "EINVAL")?;
    let id = if file.kind == Kind::Symlink {
        data.strip_prefix("fid:").ok_or("EPERM")?
    } else {
        data
    };
    let target = session
        .files
        .get(id)
        .filter(|f| f.kind == Kind::Regular)
        .ok_or("EINVAL")?;
    if file.kind == Kind::HardLink {
        return target.name.strip_prefix(prefix).ok_or("EINVAL");
    }
    let (parent, name) = target.name.rsplit_once('/').ok_or("EINVAL")?;
    if file.name.rsplit_once('/').map(|p| p.0) != Some(parent) {
        return Err("EPERM");
    }
    Ok(name)
}

pub(super) fn offer(
    session: Session,
    limit: usize,
    effects: &mut TerminalEffects,
) -> Result<(), &'static str> {
    if session.failed {
        return Err("EINVAL");
    }
    let members = members(&session)?;
    let (&root, directory) = members.first_key_value().ok_or("EINVAL")?;
    let prefix = directory
        .name
        .trim_end_matches('/')
        .strip_suffix(root)
        .ok_or("EINVAL")?;
    let mut builder = tar::Builder::new(Bounded {
        data: Vec::new(),
        limit,
    });
    // Put regular files before links so hard link targets already exist.
    for links in [false, true] {
        for (&path, file) in &members {
            if matches!(file.kind, Kind::HardLink | Kind::Symlink) != links {
                continue;
            }
            let mut header = tar::Header::new_ustar();
            header.set_mode(if file.kind == Kind::Directory {
                0o700
            } else {
                0o600
            });
            header.set_entry_type(match file.kind {
                Kind::Regular => tar::EntryType::Regular,
                Kind::Directory => tar::EntryType::Directory,
                Kind::HardLink => tar::EntryType::Link,
                Kind::Symlink => tar::EntryType::Symlink,
            });
            if links {
                header
                    .set_link_name(link_target(&session, file, prefix)?)
                    .map_err(|_| "EINVAL")?;
            }
            let data = if file.kind == Kind::Regular {
                file.bytes.as_slice()
            } else {
                &[]
            };
            header.set_size(data.len() as u64);
            builder
                .append_data(&mut header, path, data)
                .map_err(|_| "EFBIG")?;
        }
    }
    let bytes = builder.into_inner().map_err(|_| "EFBIG")?.data;
    if !effects.offer_download(ItermDownload {
        suggested_name: Some(format!("{root}.tar")),
        bytes,
    }) {
        return Err("EBUSY");
    }
    Ok(())
}
