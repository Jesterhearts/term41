#![cfg(target_os = "linux")]

use std::fs::Permissions;
use std::io;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use protocol41::Envelope;
use protocol41::Hello;
use protocol41::LocalStream;
use protocol41::LocalStreamExt as _;
use protocol41::envelope::Body;
use protocol41::local::connect;
use protocol41::read_frame;
use protocol41::write_frame;

struct Daemon(Child);

impl Daemon {
    fn spawn(runtime_directory: &Path) -> Self {
        Self(
            Command::new("/bin/sh")
                .args(["-c", "umask 0777; exec \"$1\"", "term41d-test"])
                .arg(env!("CARGO_BIN_EXE_term41d"))
                .env("XDG_RUNTIME_DIR", runtime_directory)
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn connect(
        &mut self,
        runtime_directory: &Path,
    ) -> LocalStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let result = connect(runtime_directory);
            match result {
                Ok(stream) => {
                    stream
                        .set_recv_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return stream;
                }
                Err(error) => {
                    assert!(
                        self.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
                        "Could not connect to term41d: {error}"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hello(
    mut stream: LocalStream,
    request_id: u64,
) -> Vec<u8> {
    write_frame(
        &mut stream,
        &Envelope {
            request_id,
            body: Some(Body::Hello(Hello::default())),
        },
    )
    .unwrap();
    let reply = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(reply.request_id, request_id);
    let Some(Body::Welcome(welcome)) = reply.body else {
        panic!("Expected Welcome");
    };
    assert_eq!(welcome.daemon_instance_id.len(), 16);
    welcome.daemon_instance_id
}

#[test]
fn foreground_daemon_accepts_hello_and_recovers_after_restart() {
    let runtime = tempfile::Builder::new()
        .prefix("term41d-runtime-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut daemon = Daemon::spawn(runtime.path());
    let instance = hello(daemon.connect(runtime.path()), 1);
    assert_eq!(hello(daemon.connect(runtime.path()), 2), instance);

    let mut incomplete = daemon.connect(runtime.path());
    incomplete.write_all(&[0]).unwrap();
    let result = read_frame(&mut incomplete);
    assert!(
        matches!(result, Ok(None))
            || matches!(&result, Err(error) if error.kind() == io::ErrorKind::ConnectionReset),
        "Expected the daemon to close the stalled connection: {result:?}"
    );
    assert_eq!(hello(daemon.connect(runtime.path()), 3), instance);

    let mut oversized = daemon.connect(runtime.path());
    oversized.write_all(&4097u32.to_be_bytes()).unwrap();
    assert!(read_frame(&mut oversized).unwrap().is_none());

    drop(daemon);
    let mut restarted = Daemon::spawn(runtime.path());
    assert_ne!(hello(restarted.connect(runtime.path()), 4), instance);
}
