use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;

use wgpu::CurrentSurfaceTexture;

#[derive(Default)]
struct Completion {
    texture: Option<CurrentSurfaceTexture>,
    waiter: Option<thread::Thread>,
}

impl Completion {
    fn publish(
        &mut self,
        texture: CurrentSurfaceTexture,
    ) {
        self.texture = Some(texture);
        if let Some(waiter) = self.waiter.take() {
            waiter.unpark();
        }
    }

    fn ready_or_subscribe(&mut self) -> bool {
        // Register under the same lock as publication so a late acquisition
        // cannot leave the last frame asleep or wake an idle window forever.
        if self.texture.is_none() {
            self.waiter = Some(thread::current());
            return false;
        }
        true
    }
}

pub(super) struct Acquisition {
    requests: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
    completion: Arc<Mutex<Completion>>,
    pending: bool,
}

impl Acquisition {
    pub(super) fn new(surface: Arc<wgpu::Surface<'static>>) -> std::io::Result<Self> {
        Self::spawn(move || {
            tracing::trace_span!(target: "term41_render", "get_current_texture")
                .in_scope(|| surface.get_current_texture())
        })
    }

    pub(super) fn spawn(
        acquire: impl Fn() -> CurrentSurfaceTexture + Send + 'static
    ) -> std::io::Result<Self> {
        let (requests, incoming) = mpsc::channel();
        let completion = Arc::new(Mutex::new(Completion::default()));
        let output = completion.clone();
        let worker = thread::Builder::new()
            .name("surface-acquire".into())
            .spawn(move || {
                while incoming.recv().is_ok() {
                    // Never hold the completion lock across a driver call.
                    let texture = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&acquire))
                        .unwrap_or(CurrentSurfaceTexture::Lost);
                    output.lock().unwrap().publish(texture);
                }
            })?;
        Ok(Self {
            requests: Some(requests),
            worker: Some(worker),
            completion,
            pending: false,
        })
    }

    pub(super) fn request(&mut self) {
        if !self.pending {
            self.pending = true;
            if self.requests.as_ref().unwrap().send(()).is_err() {
                self.completion
                    .lock()
                    .unwrap()
                    .publish(CurrentSurfaceTexture::Lost);
            }
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    pub(super) fn ready(&self) -> bool {
        self.pending && self.completion.lock().unwrap().texture.is_some()
    }

    /// Keep a usable image for the blit, but consume failures before drawing.
    pub(super) fn probe(&mut self) -> Option<Result<(), CurrentSurfaceTexture>> {
        let mut completion = self.completion.lock().unwrap();
        if !completion.ready_or_subscribe() {
            return None;
        }
        if matches!(
            completion.texture,
            Some(CurrentSurfaceTexture::Success(_) | CurrentSurfaceTexture::Suboptimal(_))
        ) {
            return Some(Ok(()));
        }
        self.pending = false;
        completion.texture.take().map(Err)
    }

    pub(super) fn poll(&mut self) -> Option<CurrentSurfaceTexture> {
        let mut completion = self.completion.lock().unwrap();
        if !completion.ready_or_subscribe() {
            return None;
        }
        self.pending = false;
        completion.texture.take()
    }

    #[cfg(test)]
    pub(super) fn wait_until_ready(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if self.completion.lock().unwrap().ready_or_subscribe() {
                return;
            }
            thread::park_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
            assert!(
                std::time::Instant::now() < deadline,
                "surface acquisition timed out"
            );
        }
    }
}

#[test]
fn slow_acquisition_coalesces_requests_and_wakes_the_waiting_renderer() {
    use std::time::Duration;

    let timeout = Duration::from_secs(5);
    let (started, calls) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut acquisition = Acquisition::spawn(move || {
        started.send(()).unwrap();
        gate.recv_timeout(timeout).unwrap();
        CurrentSurfaceTexture::Timeout
    })
    .unwrap();
    acquisition.request();
    calls.recv_timeout(timeout).unwrap();
    for _ in 0..3 {
        acquisition.request();
        assert!(acquisition.poll().is_none());
    }
    release.send(()).unwrap();
    acquisition.wait_until_ready();
    assert!(matches!(
        acquisition.probe(),
        Some(Err(CurrentSurfaceTexture::Timeout))
    ));
    assert!(!acquisition.pending());
    drop(release);
    drop(acquisition);
    assert!(matches!(
        calls.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

impl Drop for Acquisition {
    fn drop(&mut self) {
        // Release the native surface before software rendering takes over.
        self.requests.take();
        let _ = self.worker.take().unwrap().join();
    }
}
