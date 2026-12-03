//! Software rendering for startup and for sessions without GPU rendering.

#[macro_use]
extern crate log;

mod startup;

pub use startup::StartupPresenter;
