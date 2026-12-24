use std::ffi::OsStr;
use std::ffi::OsString;

/// Look up the last value for a key in a captured environment.
pub fn lookup_env<'a>(
    env: &'a [(OsString, OsString)],
    name: &str,
) -> Option<&'a OsStr> {
    env.iter()
        .rev()
        .find(|(key, _)| env_key_matches(key, name))
        .map(|(_, value)| value.as_os_str())
}

#[cfg(not(windows))]
fn env_key_matches(
    key: &OsStr,
    name: &str,
) -> bool {
    key == name
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn env_key_matches(
    key: &OsStr,
    name: &str,
) -> bool {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Globalization::CSTR_EQUAL;
    use windows_sys::Win32::Globalization::CompareStringOrdinal;

    if name.is_ascii() && key.as_encoded_bytes().is_ascii() {
        return key.eq_ignore_ascii_case(name);
    }
    let key: Vec<u16> = key.encode_wide().collect();
    let name: Vec<u16> = name.encode_utf16().collect();
    let (Ok(key_len), Ok(name_len)) = (i32::try_from(key.len()), i32::try_from(name.len())) else {
        return false;
    };
    // Explicit lengths keep the comparison inside the two UTF-16 buffers.
    unsafe { CompareStringOrdinal(key.as_ptr(), key_len, name.as_ptr(), name_len, 1) == CSTR_EQUAL }
}

#[test]
fn env_lookup_uses_the_last_platform_match() {
    let env = [
        ("PATH".into(), "first".into()),
        ("PATH".into(), "second".into()),
        ("Path".into(), "third".into()),
    ];
    let expected = if cfg!(windows) { "third" } else { "second" };
    assert_eq!(lookup_env(&env, "PATH"), Some(OsStr::new(expected)));
    assert_eq!(lookup_env(&env, "HOME"), None);
}
