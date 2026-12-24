use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;

use super::Banner;
use super::Event;
use super::EventKind;
use super::Result;
use super::Urgency;

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, PartialEq, Eq)]
pub struct Id {
    generation: BusGeneration,
    owner: String,
    number: u32,
}

// Each service and each reconnection needs its own identity.
#[derive(Clone, Default)]
struct BusGeneration(Arc<()>);

impl PartialEq for BusGeneration {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for BusGeneration {}

#[derive(Default)]
pub struct Service {
    bus: Option<Bus>,
    generation: BusGeneration,
}

struct Bus {
    connection: zbus::Connection,
    signals: zbus::MessageStream,
}

impl Service {
    /// Release the D-Bus connection and signal subscription.
    pub async fn shutdown(self) -> Result<()> {
        drop(self);
        Ok(())
    }

    /// A bus restart invalidates all IDs, even if sender names recur.
    pub fn is_current(
        &self,
        id: &Id,
    ) -> bool {
        id.generation == self.generation
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        let Some(bus) = &mut self.bus else {
            return std::future::pending().await;
        };
        while let Some(Ok(signal)) = bus.signals.next().await {
            if let Some(event) = parse_signal(signal, &self.generation) {
                return Some(event);
            }
        }
        self.reset_bus();
        None
    }

    fn reset_bus(&mut self) {
        self.bus = None;
        self.generation = BusGeneration::default();
    }

    fn delivery_result<T>(
        &mut self,
        result: std::result::Result<Result<T>, zruntime::TimedOut>,
    ) -> Result<T> {
        match result {
            Ok(result) => result,
            Err(_) => {
                // The daemon may still act on the timed-out request. Discard
                // its connection and IDs so late signals cannot target a new
                // banner.
                self.reset_bus();
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Desktop notification D-Bus request timed out",
                )
                .into())
            }
        }
    }

    pub async fn close(
        &mut self,
        id: Id,
    ) -> Result<()> {
        if !self.is_current(&id) {
            return Ok(());
        }
        let runtime = zruntime::SharedRuntime::current()?;
        let result = runtime
            .timeout(DELIVERY_TIMEOUT, self.close_on_bus(id))
            .await;
        self.delivery_result(result)
    }

    async fn close_on_bus(
        &self,
        id: Id,
    ) -> Result<()> {
        if let Some(bus) = &self.bus {
            bus.connection
                .call_method(
                    Some(id.owner.as_str()),
                    PATH,
                    Some(SERVICE),
                    "CloseNotification",
                    &(id.number,),
                )
                .await?;
        }
        Ok(())
    }

    pub async fn show(
        &mut self,
        previous: Option<Id>,
        banner: Banner,
    ) -> Result<Id> {
        let runtime = zruntime::SharedRuntime::current()?;
        let result = runtime
            .timeout(DELIVERY_TIMEOUT, self.show_on_bus(previous, banner))
            .await;
        self.delivery_result(result)
    }

    async fn show_on_bus(
        &mut self,
        previous: Option<Id>,
        banner: Banner,
    ) -> Result<Id> {
        let mut previous = previous.filter(|id| self.is_current(id));
        let connection = &mut self.bus;
        // Even unique sender names can recur after a bus restart.
        let bus = match connection {
            Some(bus) if !bus.connection.is_closed() => &bus.connection,
            _ => {
                previous = None;
                self.generation = BusGeneration::default();
                let conn = zbus::Connection::session().await?;
                let rule = zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(SERVICE)
                    .interface(SERVICE)
                    .path(PATH)
                    .build()?;
                // A burst can contain both an action and a close for every
                // tracked banner before the outstanding method call returns.
                let signals = zbus::MessageStream::for_match_rule(
                    rule,
                    &conn,
                    std::num::NonZeroUsize::new(512),
                )
                .await?;
                &connection
                    .insert(Bus {
                        connection: conn,
                        signals,
                    })
                    .connection
            }
        };

        let urgency = match banner.urgency {
            Urgency::Low => 0_u8,
            Urgency::Normal => 1,
            Urgency::Critical => 2,
        };
        let mut hints = std::collections::HashMap::from([
            (
                "desktop-entry",
                zbus::Variant::from("com.jesterhearts.term41"),
            ),
            ("urgency", zbus::Variant::from(urgency)),
        ]);
        if let Some(icon) = banner.icon {
            let width = icon.width as i32;
            let data = (
                width,
                icon.height as i32,
                width * 4,
                true,
                8i32,
                4i32,
                icon.rgba,
            );
            hints.insert("image-data", zbus::Variant::from(data));
        }
        let body = banner
            .body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let mut actions = Vec::<String>::new();
        if banner.report {
            actions.extend(["default".into(), "Open".into()]);
            for (index, label) in banner.buttons.iter().enumerate() {
                actions.extend([(index + 1).to_string(), label.clone()]);
            }
        }
        let notify = async |destination: &str, replace: u32| {
            bus.call_method(
                Some(destination),
                PATH,
                Some(SERVICE),
                "Notify",
                &(
                    "term41",
                    replace,
                    banner.icon_name.as_deref().unwrap_or("term41"),
                    &banner.title,
                    &body,
                    &actions,
                    &hints,
                    banner.timeout_ms.unwrap_or(-1),
                ),
            )
            .await
        };
        let reply = match previous {
            Some(Id {
                owner, number: id, ..
            }) => match notify(&owner, id).await {
                Ok(reply) => reply,
                Err(error) if replacement_owner_gone(bus, &owner, &error).await => {
                    notify(SERVICE, 0).await?
                }
                Err(error) => return Err(error.into()),
            },
            None => notify(SERVICE, 0).await?,
        };

        let owner = reply
            .header()
            .sender()
            .ok_or("notification reply has no owner")?
            .to_string();
        Ok(Id {
            owner,
            generation: self.generation.clone(),
            number: reply.body().deserialize()?,
        })
    }
}

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

async fn replacement_owner_gone(
    bus: &zbus::Connection,
    owner: &str,
    error: &zbus::Error,
) -> bool {
    if !matches!(
        error,
        zbus::Error::FDO(error)
            if matches!(
                error.as_ref(),
                zbus::fdo::Error::NameHasNoOwner(_) | zbus::fdo::Error::ServiceUnknown(_)
            )
    ) {
        return false;
    }
    // A daemon can also return these errors about one of its own dependencies.
    let reply = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(owner,),
        )
        .await;
    reply.is_ok_and(|reply| matches!(reply.body().deserialize::<bool>(), Ok(false)))
}

#[test]
fn a_reused_notification_number_cannot_target_another_service_or_earlier_session() {
    let event = |generation: &BusGeneration| {
        let signal = zbus::Message::signal(PATH, SERVICE, "ActionInvoked")
            .sender(":1.2")
            .build(&(42u32, "default"))
            .unwrap();
        parse_signal(signal, generation).unwrap()
    };
    let mut service = Service::default();
    let other = Service::default();
    let old = event(&service.generation);
    assert_eq!(old.kind, EventKind::Activated);
    assert!(service.is_current(&old.id));
    assert!(!other.is_current(&old.id));
    assert!(old.id != event(&other.generation).id);
    service.reset_bus();
    assert!(!service.is_current(&old.id));
    assert!(old.id != event(&service.generation).id);
}

fn parse_signal(
    signal: zbus::Message,
    generation: &BusGeneration,
) -> Option<Event> {
    let header = signal.header();
    let owner = header.sender()?;
    let (id, kind) = match header.member().map(|s| s.as_str()) {
        Some("ActionInvoked") => {
            let Ok((id, action)) = signal.body().deserialize::<(u32, String)>() else {
                return None;
            };
            if action == "default" {
                (id, EventKind::Activated)
            } else if let Ok(n) = action.parse::<std::num::NonZeroUsize>() {
                (id, EventKind::Button(n))
            } else {
                return None;
            }
        }
        Some("NotificationClosed") => {
            let Ok((id, _)) = signal.body().deserialize::<(u32, u32)>() else {
                return None;
            };
            (id, EventKind::Closed)
        }
        _ => return None,
    };

    Some(Event {
        id: Id {
            generation: generation.clone(),
            owner: owner.to_string(),
            number: id,
        },
        kind,
    })
}
