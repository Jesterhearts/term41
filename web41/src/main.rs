#![forbid(unsafe_code)]
#[cfg(any(test, target_arch = "wasm32"))]
mod app;
#[cfg(target_arch = "wasm32")]
mod browser;
fn main() {
    #[cfg(target_arch = "wasm32")]
    console_error_panic_hook::set_once();
}
