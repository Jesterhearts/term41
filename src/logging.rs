use std::sync::OnceLock;

use log::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Registry;
use tracing_subscriber::reload;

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
        .map_err(|error| format!("Could not change log level: {error}"))?;
    // Reload resets the log facade's maximum. The picker uses its own
    // subscriber to distinguish failure from cancellation even at level off.
    #[cfg(target_os = "linux")]
    crate::window_host::enable_download_picker_diagnostics();
    Ok(())
}
