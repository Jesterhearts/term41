use std::os::windows::io::OwnedHandle;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Error;
use winapi::um::wincon::COORD;

use crate::cmdbuilder::CommandBuilder;
use crate::win::io_pipe::input_pipe;
use crate::win::io_pipe::output_pipe;
pub use crate::win::io_pipe::CancelPipeIo as CancelInputWrite;
pub use crate::win::io_pipe::CancelPipeIo as CancelOutputRead;
use crate::win::io_pipe::InputWriter;
use crate::win::io_pipe::OutputReader;
use crate::win::psuedocon::PsuedoCon;
use crate::Child;
use crate::MasterPty;
use crate::PtyPair;
use crate::PtySize;
use crate::PtySystem;
use crate::SlavePty;

#[derive(Default)]
pub struct ConPtySystem {}

impl PtySystem for ConPtySystem {
    fn openpty(
        &self,
        size: PtySize,
    ) -> anyhow::Result<PtyPair> {
        let (writer, input) = input_pipe()?;
        let (reader, output) = output_pipe()?;

        let con = PsuedoCon::new(
            COORD {
                X: size.cols as i16,
                Y: size.rows as i16,
            },
            input,
            output,
        )?;

        let master = ConPtyMasterPty {
            inner: Arc::new(Mutex::new(Inner {
                con,
                readable: Some(reader),
                retained_output: None,
                writable: Some(writer),
                retained_input: None,
                size,
                released: false,
            })),
        };

        let slave = ConPtySlavePty {
            inner: master.inner.clone(),
        };

        Ok(PtyPair {
            master: Box::new(master),
            slave: Box::new(slave),
        })
    }
}

pub(super) struct Inner {
    readable: Option<OutputReader>,
    retained_output: Option<Arc<OwnedHandle>>,
    con: PsuedoCon,
    writable: Option<InputWriter>,
    retained_input: Option<Arc<OwnedHandle>>,
    size: PtySize,
    released: bool,
}

impl Inner {
    pub fn resize(
        &mut self,
        num_rows: u16,
        num_cols: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> Result<(), Error> {
        self.con.resize(COORD {
            X: num_cols as i16,
            Y: num_rows as i16,
        })?;
        self.size = PtySize {
            rows: num_rows,
            cols: num_cols,
            pixel_width,
            pixel_height,
        };
        Ok(())
    }
}

#[derive(Clone)]
pub struct ConPtyMasterPty {
    inner: Arc<Mutex<Inner>>,
}

pub struct ConPtySlavePty {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Clone)]
pub struct ConsoleClose(Sender<()>);

impl ConsoleClose {
    /// Request shutdown on the close worker without waiting for a native read
    /// or resize to finish.
    pub fn close(&self) {
        let _ = self.0.send(());
    }
}

impl ConPtyMasterPty {
    /// Take the cancellable reader after spawning the console process.
    pub fn take_reader(&self) -> anyhow::Result<(Box<dyn std::io::Read + Send>, CancelOutputRead)> {
        let mut inner = self.inner.lock().unwrap();
        let reader = inner
            .readable
            .take()
            .ok_or_else(|| anyhow::anyhow!("reader already taken"))?;
        if inner.released {
            // The pump may stop while a retained tab still has descendants.
            // Keep the output pipe connected until the console is dropped.
            inner.retained_output = Some(reader.pipe());
        }
        let cancel = reader.cancel_handle();
        Ok((Box::new(reader), cancel))
    }

    pub fn take_cancelable_writer(
        &self
    ) -> anyhow::Result<(Box<dyn std::io::Write + Send>, CancelInputWrite)> {
        let mut inner = self.inner.lock().unwrap();
        let writer = inner
            .writable
            .take()
            .ok_or_else(|| anyhow::anyhow!("writer already taken"))?;
        if inner.released {
            inner.retained_input = Some(writer.pipe());
        }
        let cancel = writer.cancel_handle();
        Ok((Box::new(writer), cancel))
    }

    /// After spawning, get a close signal and whether ConPTY released its
    /// owner.
    pub fn close_handle(&self) -> (ConsoleClose, bool) {
        let inner = self.inner.lock().unwrap();
        (ConsoleClose(inner.con.close_sender()), inner.released)
    }
}

impl MasterPty for ConPtyMasterPty {
    fn resize(
        &self,
        size: PtySize,
    ) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.resize(size.rows, size.cols, size.pixel_width, size.pixel_height)
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        let inner = self.inner.lock().unwrap();
        Ok(inner.size.clone())
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
        let inner = self.inner.lock().unwrap();
        let reader = inner
            .readable
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("console has closed"))?;
        Ok(Box::new(OutputReader::new(reader.pipe())?))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn std::io::Write + Send>> {
        Ok(Box::new(
            self.inner
                .lock()
                .unwrap()
                .writable
                .take()
                .ok_or_else(|| anyhow::anyhow!("writer already taken"))?,
        ))
    }
}

impl SlavePty for ConPtySlavePty {
    fn spawn_command(
        &self,
        cmd: CommandBuilder,
    ) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        let mut inner = self.inner.lock().unwrap();
        let child = inner.con.spawn_command(cmd)?;
        if !inner.released {
            inner.released = inner.con.release_owner();
        }
        Ok(Box::new(child))
    }
}
