use std::io;
use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

struct FlushWriter<F>(F);

impl<F: FnMut() -> io::Result<()>> Write for FlushWriter<F> {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        (self.0)()
    }
}

pub(crate) fn failing_flush(message: String) -> impl Write + Send {
    FlushWriter(move || Err(io::Error::other(message.clone())))
}

pub(crate) struct FlushGate {
    pub(crate) started: mpsc::Receiver<()>,
    pub(crate) release: mpsc::Sender<io::Result<()>>,
}

pub(crate) fn blocked_flush() -> (impl Write + Send, FlushGate) {
    let (flushing, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let writer = FlushWriter(move || {
        flushing.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap()
    });
    (writer, FlushGate { started, release })
}
