use std::sync::OnceLock;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use notify41::EventKind;
use notify41::Urgency;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::window_host::TabMessage;
use crate::window_host::ViewId;

pub(crate) type Key = (ViewId, String);

pub(crate) struct Recipient {
    // A desktop banner can outlive its tab. Never retain the PTY here.
    pub(crate) proxy: crate::app_events::WindowProxy,
    pub(crate) group: u32,
}

struct Active {
    key: Key,
    id: notify41::Id,
    recipient: Option<Box<Recipient>>,
    options: terminal41::NotificationOptions,
}

pub(crate) struct Banner {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) urgency: Urgency,
    pub(crate) options: terminal41::NotificationOptions,
    pub(crate) recipient: Option<Box<Recipient>>,
}

pub(crate) enum Request {
    Show(Option<Key>, Banner),
    Close(Key),
}

struct NotificationWorker {
    sender: mpsc::Sender<Request>,
    shutdown: Mutex<Option<WorkerShutdown>>,
}

struct WorkerShutdown {
    stop: oneshot::Sender<()>,
    done: std_mpsc::Receiver<()>,
}

const NOTIFICATION_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

impl NotificationWorker {
    fn start() -> std::io::Result<Self> {
        let runtime = runtime41::io_runtime()?;
        // Bound the backlog if the desktop service stops responding.
        let (sender, receiver) = mpsc::channel(8);
        let (stop, stopping) = oneshot::channel();
        let (finished, done) = std_mpsc::channel();
        runtime.spawn(async move {
            let mut service = notify41::Service::default();
            tokio::select! {
                biased;
                _ = stopping => {}
                () = deliver_notifications(&mut service, receiver) => {}
            }
            if let Err(error) = service.shutdown().await {
                log::warn!("Could not shut down notifications: {error}");
            }
            let _ = finished.send(());
        });
        Ok(Self {
            sender,
            shutdown: Mutex::new(Some(WorkerShutdown { stop, done })),
        })
    }

    fn stop(&self) {
        if let Some(WorkerShutdown { stop, done }) = self.shutdown.lock().take() {
            let _ = stop.send(());
            // A filesystem stall must not keep the application from exiting.
            if let Err(error) = done.recv_timeout(NOTIFICATION_SHUTDOWN_GRACE) {
                log::warn!("Notification worker did not finish cleanup: {error}");
            }
        }
    }
}

static NOTIFICATIONS: OnceLock<Option<NotificationWorker>> = OnceLock::new();

pub(crate) fn shutdown_notifications() {
    if let Some(worker) = NOTIFICATIONS.get_or_init(|| None) {
        worker.stop();
    }
}

async fn deliver_notifications(
    service: &mut notify41::Service,
    mut receiver: mpsc::Receiver<Request>,
) {
    let mut ids = std::collections::VecDeque::new();
    loop {
        tokio::select! {
            request = receiver.recv() => {
                let Some(request) = request else { break };
                let result = show_notification(service, &mut ids, request).await;
                ids.retain(|item| service.is_current(&item.id));
                if let Err(error) = result {
                    log::warn!("Could not deliver desktop notification: {error}");
                }
            }
            signal = service.next_event() => {
                if let Some(event) = signal {
                    handle_signal(&mut ids, event);
                } else {
                    ids.clear();
                }
            }
        }
    }
}

fn handle_signal(
    ids: &mut std::collections::VecDeque<Active>,
    event: notify41::Event,
) {
    let notify41::Event { id, kind } = event;
    let button = match kind {
        EventKind::Closed => None,
        EventKind::Activated => Some(0),
        EventKind::Button(index) => Some(index.get()),
    };
    let Some(index) = ids.iter().position(|item| item.id == id) else {
        return;
    };
    let item = &mut ids[index];
    if let Some(target) = &item.recipient
        && let Some(reply) = item.options.response(&item.key.1, button)
    {
        item.options.report = false;
        target.proxy.send_tab_event(
            item.key.0,
            TabMessage::NotificationReply {
                group: target.group,
                bytes: reply,
            },
        );
    }
    if kind == EventKind::Closed {
        ids.remove(index);
    }
}

async fn show_notification(
    service: &mut notify41::Service,
    ids: &mut std::collections::VecDeque<Active>,
    message: Request,
) -> notify41::Result<()> {
    let (key, banner) = match message {
        Request::Close(key) => {
            if let Some(index) = ids.iter().position(|item| item.key == key) {
                service.close(ids[index].id.clone()).await?;
                ids.remove(index);
            }
            return Ok(());
        }
        Request::Show(key, banner) => (key, banner),
    };
    let previous = key
        .as_ref()
        .filter(|key| !key.1.is_empty())
        .and_then(|key| ids.iter().position(|item| &item.key == key));
    let mut options = banner.options;
    let icon = std::mem::take(&mut options.icon);
    let image = if options.icon_name.is_none() {
        decode_notification_icon(icon).await
    } else {
        None
    };
    let id = service
        .show(
            previous.map(|index| ids[index].id.clone()),
            notify41::Banner {
                title: banner.title,
                body: banner.body,
                urgency: banner.urgency,
                report: options.report && banner.recipient.is_some(),
                buttons: options.buttons.clone(),
                icon: image,
                icon_name: options.icon_name.take(),
                timeout_ms: options.timeout_ms,
            },
        )
        .await?;
    if let Some(key) = key {
        if let Some(index) = previous {
            ids.remove(index);
        }
        if ids.len() == 128 {
            ids.pop_front();
        }
        ids.push_back(Active {
            key,
            id,
            recipient: banner.recipient,
            options,
        });
    }
    Ok(())
}

async fn decode_notification_icon(icon: Vec<u8>) -> Option<notify41::Icon> {
    if !icon.starts_with(b"\x89PNG\r\n\x1a\n") && !icon.starts_with(b"\xff\xd8\xff") {
        return None;
    }
    match tokio::task::spawn_blocking(move || {
        let (width, height, rgba) = image41::decode_static_rgba(&icon, 1024 * 1024)?;
        Some(notify41::Icon {
            width,
            height,
            rgba,
        })
    })
    .await
    {
        Ok(icon) => icon,
        Err(error) => {
            log::warn!("Could not decode desktop notification icon: {error}");
            None
        }
    }
}

pub(crate) fn send(message: String) {
    enqueue(Request::Show(
        None,
        Banner {
            title: "term41".into(),
            body: message,
            urgency: Urgency::Normal,
            options: Default::default(),
            recipient: None,
        },
    ));
}

pub(crate) fn enqueue(request: Request) {
    let worker = NOTIFICATIONS.get_or_init(|| match NotificationWorker::start() {
        Ok(worker) => Some(worker),
        Err(error) => {
            log::warn!("Could not start notification worker: {error}");
            None
        }
    });
    if let Some(worker) = worker
        && let Err(error) = worker.sender.try_send(request)
    {
        log::debug!("Dropped command notification: {error}");
    }
}

#[test]
fn notification_icons_decode_only_supported_images_within_the_budget() {
    fn rgba_png(size: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, size, size);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[13, 42, 77, 120].repeat(size as usize * size as usize))
            .unwrap();
        writer.finish().unwrap();
        bytes
    }

    runtime41::io_runtime().unwrap().block_on(async {
        let icon = decode_notification_icon(rgba_png(1)).await.unwrap();
        assert_eq!((icon.width, icon.height), (1, 1));
        assert_eq!(icon.rgba, [13, 42, 77, 120]);
        assert!(decode_notification_icon(rgba_png(513)).await.is_none());
        assert!(
            decode_notification_icon(b"\x89PNG\r\n\x1a\n".to_vec())
                .await
                .is_none()
        );
        assert!(decode_notification_icon(b"GIF89a".to_vec()).await.is_none());
    });
}

#[test]
fn stopping_notifications_closes_the_request_channel() {
    let worker = NotificationWorker::start().unwrap();
    worker.stop();
    assert!(worker.sender.is_closed());
    worker.stop();
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run with python3 scripts/test_notifications.py"]
    fn named_notifications_are_scoped_to_the_tab() {
        use crate::window_host::test_support::capture_pty_input;
        use crate::window_host::test_support::echo_editor_pty;
        assert!(std::env::var_os("TERM41_MOCK_NOTIFICATIONS").is_some());
        let tab = ViewId(1);
        let (mut host, events, _pty, mut reader) = echo_editor_pty(tab);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        endpoint
            .terminal
            .lock()
            .protocol
            .feature_permissions
            .notifications = true;
        runtime41::io_runtime().unwrap().block_on(async {
            let mut bus = notify41::Service::default();
            let mut ids = std::collections::VecDeque::new();
            let key = |tab| (ViewId(tab), "build".to_owned());
            for (tab, rejected) in [(1, false), (2, false), (1, false), (1, true)] {
                let request = Request::Show(
                    Some(key(tab)),
                    Banner {
                        title: "term41: Build".into(),
                        body: "A < B & C".into(),
                        urgency: Urgency::Critical,
                        options: terminal41::NotificationOptions {
                            timeout_ms: rejected.then_some(123),
                            ..Default::default()
                        },
                        recipient: None,
                    },
                );
                let result = show_notification(&mut bus, &mut ids, request).await;
                if rejected {
                    let error = result.unwrap_err();
                    assert!(
                        error.to_string().contains("mock replacement rejected"),
                        "{error}"
                    );
                } else {
                    result.unwrap();
                }
            }
            assert_eq!(ids.len(), 2);
            let error = show_notification(&mut bus, &mut ids, Request::Close(key(1)))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("mock close rejected"), "{error}");
            assert_eq!(ids.len(), 2);
            for tab in [1, 1, 2] {
                show_notification(&mut bus, &mut ids, Request::Close(key(tab)))
                    .await
                    .unwrap();
            }
            assert!(ids.is_empty());
            let request = Request::Show(
                Some(key(1)),
                Banner {
                    title: "term41: Build".into(),
                    body: "A < B & C".into(),
                    urgency: Urgency::Critical,
                    options: terminal41::NotificationOptions {
                        report: true,
                        close_report: true,
                        icon_name: Some("dialog-information".into()),
                        buttons: vec!["Details".into()],
                        mode: Some(terminal41::C1Mode::SevenBit),
                        ..Default::default()
                    },
                    recipient: Some(Box::new(Recipient {
                        proxy: host.render.event_proxy.clone(),
                        group: endpoint.foreground.process_group().unwrap(),
                    })),
                },
            );
            show_notification(&mut bus, &mut ids, request)
                .await
                .unwrap();
            for _ in 0..2 {
                let signal = tokio::time::timeout(Duration::from_secs(5), bus.next_event())
                    .await
                    .unwrap()
                    .unwrap();
                handle_signal(&mut ids, signal);
            }
            assert!(ids.is_empty());

            let request = |timeout_ms| {
                Request::Show(
                    Some(key(1)),
                    Banner {
                        title: "term41: Build".into(),
                        body: "A < B & C".into(),
                        urgency: Urgency::Critical,
                        options: terminal41::NotificationOptions {
                            timeout_ms,
                            ..Default::default()
                        },
                        recipient: None,
                    },
                )
            };
            show_notification(&mut bus, &mut ids, request(None))
                .await
                .unwrap();
            let old_id = ids[0].id.clone();
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                show_notification(&mut bus, &mut ids, request(Some(124))),
            )
            .await
            .expect("notification delivery must have its own deadline")
            .unwrap_err();
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::TimedOut
            );
            assert!(!bus.is_current(&old_id));
            // Pass the old ID back in to exercise the replacement path after
            // reconnecting.
            show_notification(&mut bus, &mut ids, request(None))
                .await
                .unwrap();
            assert!(bus.is_current(&ids[0].id));
        });
        for _ in 0..2 {
            let crate::app_events::AppEvent::Tab(id, message) =
                events.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected tab reply")
            };
            assert_eq!(id, tab);
            host.handle_tab_message(id, message);
        }
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
            b"\x1b]99;i=build;1\x1b\\\x1b]99;i=build:p=close;\x1b\\|"
        );
    }
}
