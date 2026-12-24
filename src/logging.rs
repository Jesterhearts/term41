use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use log::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Registry;
use tracing_subscriber::reload;
use winit::event_loop::EventLoopProxy;

use crate::app::AppEvent;

static FILTER: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

fn default_filter(level: LevelFilter) -> EnvFilter {
    EnvFilter::builder()
        .with_default_directive(level.as_str().parse().expect("valid log level"))
        .from_env_lossy()
}

pub(crate) fn filter_layer() -> reload::Layer<EnvFilter, Registry> {
    // Logging starts before the event loop loads config.toml.
    let (layer, handle) = reload::Layer::new(default_filter(LevelFilter::Warn));
    FILTER.set(handle).expect("logging initialized twice");
    layer
}

pub(crate) fn apply_config(level: LevelFilter) {
    if let Err(error) = replace_filter(default_filter(level)) {
        eprintln!("Could not apply configured log level: {error}");
    }
}

pub(crate) fn set_override(level: Option<LevelFilter>) -> Result<String, String> {
    let filter = match level {
        Some(level) => EnvFilter::new(level.as_str()),
        None => default_filter(config41::config().log_level),
    };
    let message = format!("Log filter: {filter}");
    replace_filter(filter)?;
    Ok(message)
}

fn replace_filter(filter: EnvFilter) -> Result<(), String> {
    let handle = FILTER.get().ok_or("Logging is not initialized")?;
    handle
        .reload(filter)
        .map_err(|error| format!("Could not change log level: {error}"))
}

static LOG_TOAST_PROXY: OnceLock<EventLoopProxy<AppEvent>> = OnceLock::new();
static HAS_PENDING_LOG_TOAST: AtomicBool = AtomicBool::new(false);
static PENDING_LOG_TOAST: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

#[derive(Default)]
struct LogToastVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

struct LogToastLayer;

impl tracing::field::Visit for LogToastVisitor {
    fn record_debug(
        &mut self,
        field: &tracing::field::Field,
        value: &dyn fmt::Debug,
    ) {
        let value = clean_log_field_value(format!("{value:?}"));
        if field.name() == "message" {
            self.message = Some(value);
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

impl<S> tracing_subscriber::Layer<S> for LogToastLayer
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let level = *event.metadata().level();
        if !event.metadata().target().eq("term41::user_notification") {
            return;
        }

        let mut visitor = LogToastVisitor::default();
        event.record(&mut visitor);
        let message = log_toast_message(visitor, event.metadata().target());
        enqueue_log_toast(format!("{level}: {message}"));
    }
}

fn clean_log_field_value(value: String) -> String {
    let Some(trimmed) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return value;
    };
    trimmed.to_string()
}

fn log_toast_message(
    visitor: LogToastVisitor,
    target: &str,
) -> String {
    if let Some(message) = visitor.message {
        return message;
    }
    if !visitor.fields.is_empty() {
        return visitor.fields.join(" ");
    }
    target.to_string()
}

fn enqueue_log_toast(mut message: String) {
    let Some(proxy) = LOG_TOAST_PROXY.get() else {
        return;
    };
    message.truncate(message.floor_char_boundary(4096));
    let notify = {
        let mut pending = PENDING_LOG_TOAST.lock();
        let notify = pending.replace(message).is_none();
        HAS_PENDING_LOG_TOAST.store(true, Ordering::Relaxed);
        notify
    };
    if notify && proxy.send_event(AppEvent::LogToast).is_err() {
        take_log_toast();
    }
}

pub(crate) fn install_log_toast_forwarder(proxy: EventLoopProxy<AppEvent>) {
    let _ = LOG_TOAST_PROXY.set(proxy);
}

pub(crate) fn has_pending_log_toast() -> bool {
    HAS_PENDING_LOG_TOAST.load(Ordering::Relaxed)
}

pub(crate) fn take_log_toast() -> Option<String> {
    let mut pending = PENDING_LOG_TOAST.lock();
    HAS_PENDING_LOG_TOAST.store(false, Ordering::Relaxed);
    pending.take()
}

pub(crate) fn start_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::fmt::format::FmtSpan;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let (file_writer, log_guard) = crate::file_log::open().unzip();
    tracing_subscriber::registry()
        .with(filter_layer())
        .with(file_writer.map(|writer| {
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer)
                .with_span_events(FmtSpan::CLOSE)
        }))
        .with(tracing_subscriber::fmt::layer().with_span_events(FmtSpan::CLOSE))
        .with(LogToastLayer)
        .init();

    log_guard
}
