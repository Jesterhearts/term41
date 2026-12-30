//! Shared Linux display discovery for Wayland and X11 clipboard backends.

pub(crate) struct DisplayEnv {
    #[cfg(any(feature = "wayland-data-control", test))]
    wayland_display: bool,
    #[cfg(any(feature = "wayland-data-control", test))]
    wayland_socket: bool,
    x11: bool,
}

impl DisplayEnv {
    pub(crate) fn current() -> Self {
        Self {
            #[cfg(any(feature = "wayland-data-control", test))]
            wayland_display: std::env::var_os("WAYLAND_DISPLAY").is_some(),
            #[cfg(any(feature = "wayland-data-control", test))]
            wayland_socket: std::env::var_os("WAYLAND_SOCKET").is_some(),
            x11: std::env::var_os("DISPLAY").is_some(),
        }
    }

    #[cfg(any(feature = "wayland-data-control", test))]
    pub(crate) fn has_wayland(&self) -> bool {
        self.wayland_display
    }

    #[cfg(any(feature = "wayland-data-control", test))]
    pub(crate) fn has_inherited_wayland_socket(&self) -> bool {
        self.wayland_socket
    }

    pub(crate) fn has_x11(&self) -> bool {
        self.x11
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn display_environment_detects_wayland_and_x11_backends() {
        const DISPLAY_CASE: &str = "TERM41_TEST_DISPLAY_CASE";
        let cases = [
            ((None, None, None), (false, false)),
            ((Some(""), Some(""), None), (true, true)),
            ((Some(":99"), None, Some("")), (false, true)),
            ((Some(":99"), None, Some("3")), (false, true)),
            ((Some(":99"), Some("wayland-1"), Some("3")), (true, true)),
        ];
        if let Ok(case) = std::env::var(DISPLAY_CASE) {
            let ((_, _, socket), expected) = cases[case.parse::<usize>().unwrap()];
            let display = DisplayEnv::current();
            assert_eq!((display.has_wayland(), display.has_x11()), expected);
            assert_eq!(display.has_inherited_wayland_socket(), socket.is_some());
            return;
        }
        for (index, ((x11, wayland, socket), _)) in cases.into_iter().enumerate() {
            let mut test = Command::new(std::env::current_exe().unwrap());
            test.args([
                "--exact",
                "linux::tests::display_environment_detects_wayland_and_x11_backends",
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
        use crate::ClipboardKind;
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
}
