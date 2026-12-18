use std::sync::Arc;
use std::sync::OnceLock;
use std::thread::Thread;

pub(super) use runtime41::io_runtime;
use tokio::sync::Notify;

/// A PTY has one output consumer. Both wake mechanisms retain a permit
/// when output arrives just before the consumer starts waiting.
#[derive(Clone)]
pub enum ConsumerWake {
    Thread(Arc<OnceLock<Thread>>),
    Task(Arc<Notify>),
}

impl Default for ConsumerWake {
    fn default() -> Self {
        Self::Task(Arc::default())
    }
}

impl From<Arc<OnceLock<Thread>>> for ConsumerWake {
    fn from(thread: Arc<OnceLock<Thread>>) -> Self {
        Self::Thread(thread)
    }
}

impl From<Arc<Notify>> for ConsumerWake {
    fn from(wake: Arc<Notify>) -> Self {
        Self::Task(wake)
    }
}

impl ConsumerWake {
    pub fn notify(&self) {
        match self {
            Self::Task(wake) => wake.notify_one(),
            Self::Thread(handle) => {
                if let Some(thread) = handle.get() {
                    thread.unpark();
                }
            }
        }
    }
}
