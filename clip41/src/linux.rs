//! Shared Linux display discovery and command-line clipboard reads.

use std::ffi::OsString;
use std::process::Command;

use crate::ClipboardKind;
use crate::subprocess::RawClipboardRead;
use crate::subprocess::bounded_clipboard_output;

pub(crate) struct DisplayEnv {
    wayland_display: Option<OsString>,
    #[cfg(any(feature = "wayland-data-control", test))]
    wayland_socket: bool,
    x11: bool,
}

impl DisplayEnv {
    pub(crate) fn current() -> Self {
        Self {
            wayland_display: std::env::var_os("WAYLAND_DISPLAY"),
            #[cfg(any(feature = "wayland-data-control", test))]
            wayland_socket: std::env::var_os("WAYLAND_SOCKET").is_some(),
            x11: std::env::var_os("DISPLAY").is_some(),
        }
    }

    pub(crate) fn has_raw_image_wayland(&self) -> bool {
        self.wayland_display
            .as_ref()
            .is_some_and(|value| !value.is_empty())
    }

    #[cfg(any(feature = "wayland-data-control", test))]
    pub(crate) fn has_mime_wayland(&self) -> bool {
        self.wayland_display.is_some()
    }

    #[cfg(any(feature = "wayland-data-control", test))]
    pub(crate) fn has_inherited_wayland_socket(&self) -> bool {
        self.wayland_socket
    }

    pub(crate) fn has_x11(&self) -> bool {
        self.x11
    }
}

pub(crate) fn xclip_read(
    kind: ClipboardKind,
    target: &str,
) -> RawClipboardRead {
    let selection = match kind {
        ClipboardKind::Clipboard => "clipboard",
        ClipboardKind::Primary => "primary",
    };
    bounded_clipboard_output(Command::new("xclip").args([
        "-selection",
        selection,
        "-t",
        target,
        "-o",
    ]))
}

const RAW_IMAGE_TYPES: [&str; 2] = ["image/gif", "image/png"];

pub(crate) fn read_raw_image_bytes() -> Option<Vec<u8>> {
    let display = DisplayEnv::current();
    if display.has_raw_image_wayland() {
        match read_wayland_image() {
            RawClipboardRead::Bytes(bytes) => return Some(bytes),
            // The clipboard exists but offers neither image type.
            RawClipboardRead::NoData => return None,
            RawClipboardRead::Unavailable => {}
        }
    }
    if display.has_x11() {
        for mime in RAW_IMAGE_TYPES {
            if let RawClipboardRead::Bytes(bytes) = xclip_read(ClipboardKind::Clipboard, mime) {
                return Some(bytes);
            }
        }
    }
    None
}

fn read_wayland_image() -> RawClipboardRead {
    for mime in RAW_IMAGE_TYPES {
        let result =
            bounded_clipboard_output(Command::new("wl-paste").env_remove("WAYLAND_SOCKET").args([
                "--no-newline",
                "--type",
                mime,
            ]));
        if result != RawClipboardRead::NoData {
            return result;
        }
    }
    RawClipboardRead::NoData
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    const CASE: &str = "TERM41_TEST_RAW_IMAGE_CASE";

    #[test]
    fn display_environment_selects_raw_image_mime_and_x11_backends() {
        const DISPLAY_CASE: &str = "TERM41_TEST_DISPLAY_CASE";
        let cases = [
            ((None, None, None), (false, false, false)),
            ((Some(""), Some(""), None), (false, true, true)),
            ((Some(":99"), None, Some("")), (false, false, true)),
            ((Some(":99"), None, Some("3")), (false, false, true)),
            (
                (Some(":99"), Some("wayland-1"), Some("3")),
                (true, true, true),
            ),
        ];
        if let Ok(case) = std::env::var(DISPLAY_CASE) {
            let ((_, _, socket), expected) = cases[case.parse::<usize>().unwrap()];
            let display = DisplayEnv::current();
            assert_eq!(
                (
                    display.has_raw_image_wayland(),
                    display.has_mime_wayland(),
                    display.has_x11()
                ),
                expected
            );
            assert_eq!(display.has_inherited_wayland_socket(), socket.is_some());
            return;
        }
        for (index, ((x11, wayland, socket), _)) in cases.into_iter().enumerate() {
            let mut test = Command::new(std::env::current_exe().unwrap());
            test.args([
                "--exact",
                "linux::tests::display_environment_selects_raw_image_mime_and_x11_backends",
            ])
            .env(DISPLAY_CASE, index.to_string());
            for (name, value) in [
                ("DISPLAY", x11),
                ("WAYLAND_DISPLAY", wayland),
                ("WAYLAND_SOCKET", socket),
            ] {
                match value {
                    Some(value) => test.env(name, value),
                    None => test.env_remove(name),
                };
            }
            let output = test.output().unwrap();
            assert!(output.status.success(), "case {index}: {output:?}");
        }
    }

    #[test]
    fn raw_image_selection_uses_x11_only_when_wayland_is_unavailable() {
        let cases = [
            ("missing", Some(&b"GIF89a"[..])),
            ("unavailable", Some(&b"GIF89a"[..])),
            ("png", Some(&b"wayland-png"[..])),
            ("empty", None),
        ];
        if let Ok(case) = std::env::var(CASE) {
            let expected = cases.into_iter().find(|(name, _)| *name == case).unwrap().1;
            assert_eq!(read_raw_image_bytes().as_deref(), expected);
            return;
        }

        let directory =
            std::env::temp_dir().join(format!("clip41-raw-image-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let xclip = directory.join("xclip");
        write_helper(
            &xclip,
            r#"[ "$*" = "-selection clipboard -t image/gif -o" ] || exit 2
printf GIF89a"#,
        );
        for (case, _) in cases {
            let wayland = directory.join("wl-paste");
            match case {
                "missing" => {}
                "unavailable" => write_helper(
                    &wayland,
                    r#"echo 'Failed to connect to a Wayland server' >&2
exit 1"#,
                ),
                "png" | "empty" => write_helper(
                    &wayland,
                    r#"[ -z "${WAYLAND_SOCKET+x}" ] || exit 2
[ "$1 $2" = "--no-newline --type" ] || exit 2
case "$3" in
    image/gif) echo 'Clipboard content is not available as requested type "image/gif"' >&2 ;;
    image/png) if [ "$TERM41_TEST_RAW_IMAGE_CASE" = png ]; then printf wayland-png; exit 0; fi
               echo 'Nothing is copied' >&2 ;;
    *) exit 2 ;;
esac
exit 1"#,
                ),
                _ => unreachable!(),
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "linux::tests::raw_image_selection_uses_x11_only_when_wayland_is_unavailable",
                ])
                .env(CASE, case)
                .env("PATH", &directory)
                .env("WAYLAND_DISPLAY", "test-wayland")
                .env("WAYLAND_SOCKET", "3")
                .env("DISPLAY", ":99")
                .output()
                .unwrap();
            assert!(output.status.success(), "{case}: {output:?}");
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "requires the real wl-paste executable on PATH"]
    fn raw_image_helper_leaves_the_inherited_wayland_socket_untouched() {
        use std::io;
        use std::io::Read;
        use std::net::Shutdown;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixListener;
        use std::os::unix::net::UnixStream;
        use std::process::Stdio;
        use std::time::Duration;

        const CHILD: &str = "TERM41_TEST_RAW_IMAGE_SOCKET";
        if std::env::var_os(CHILD).is_some() {
            assert!(crate::Clipboard::new().get_raw_image_bytes().is_none());
            assert_eq!(
                std::env::var_os("WAYLAND_SOCKET").as_deref(),
                Some("3".as_ref())
            );
            return;
        }

        let path = std::env::temp_dir().join(format!("clip41-raw-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let (mut peer, inherited) = UnixStream::pair().unwrap();
        // A helper that takes the inherited socket gets EOF after its
        // handshake.
        peer.shutdown(Shutdown::Write).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", r#"exec 3<&0 </dev/null; exec "$@""#, "clip41-test"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::raw_image_helper_leaves_the_inherited_wayland_socket_untouched",
                "--ignored",
            ])
            .env(CHILD, "1")
            .env("WAYLAND_DISPLAY", &path)
            .env("WAYLAND_SOCKET", "3")
            .env_remove("DISPLAY")
            .stdin(OwnedFd::from(inherited))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Accept the named display's connection so wl-paste reaches EOF
        // without waiting for the helper deadline.
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut reached_display = false;
        loop {
            match listener.accept() {
                Ok((client, _)) => {
                    reached_display = true;
                    drop(client);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("Wayland listener failed: {error}"),
            }
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::remove_file(path).unwrap();
        let output = child.wait_with_output().unwrap();
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            received.is_empty(),
            "inherited socket received {received:?}"
        );
        assert!(
            reached_display,
            "wl-paste did not connect to the named display"
        );
    }

    #[cfg(feature = "wayland-data-control")]
    #[test]
    #[ignore = "requires an isolated Xvfb display with TERM41_TEST_X11 set"]
    fn direct_x11_writes_with_wayland_display_absent() {
        use std::io::Read;
        use std::net::Shutdown;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;
        use std::time::Duration;

        use crate::Clipboard;
        use crate::WriteOutcome;

        const CHILD: &str = "TERM41_TEST_DIRECT_X11_SOCKET";
        assert!(std::env::var_os("TERM41_TEST_X11").is_some());
        if std::env::var_os(CHILD).is_some() {
            assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
            let inherited = std::env::var_os("WAYLAND_SOCKET");
            let (send, result) = mpsc::sync_channel(1);
            let text = "direct X11 clipboard write";
            assert!(Clipboard::new().write_text_async(
                vec![ClipboardKind::Clipboard],
                text.into(),
                move |outcome| send.send(outcome).unwrap(),
            ));
            assert_eq!(
                result.recv_timeout(Duration::from_secs(5)),
                Ok(WriteOutcome::System)
            );
            assert_eq!(arboard::Clipboard::new().unwrap().get_text().unwrap(), text);
            assert_eq!(std::env::var_os("WAYLAND_SOCKET"), inherited);
            return;
        }

        for socket in [None, Some(""), Some("3")] {
            let (mut peer, inherited) = UnixStream::pair().unwrap();
            peer.shutdown(Shutdown::Write).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut child = Command::new("/bin/sh");
            child
                .args(["-c", r#"exec 3<&0 </dev/null; exec "$@""#, "clip41-test"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "linux::tests::direct_x11_writes_with_wayland_display_absent",
                    "--ignored",
                ])
                .env(CHILD, "1")
                .env_remove("WAYLAND_DISPLAY")
                .stdin(OwnedFd::from(inherited));
            match socket {
                Some(value) => child.env("WAYLAND_SOCKET", value),
                None => child.env_remove("WAYLAND_SOCKET"),
            };
            let output = child.output().unwrap();
            drop(child);
            assert!(
                output.status.success(),
                "WAYLAND_SOCKET={socket:?}: {output:?}"
            );
            let mut received = Vec::new();
            peer.read_to_end(&mut received).unwrap();
            assert!(
                received.is_empty(),
                "inherited socket received {received:?}"
            );
        }
    }

    fn write_helper(
        path: &Path,
        script: &str,
    ) {
        fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
