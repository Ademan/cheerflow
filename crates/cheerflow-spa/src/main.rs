//! The cheer page (`cheerflow-spa.md`): a static page that asks a
//! streamer's cheer service for an invoice and shows it. The protocol work
//! is in `cheerflow-payer`; this is the browser and the UI.

#[cfg(target_arch = "wasm32")]
mod app;
#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(target_arch = "wasm32")]
mod clock;
#[cfg(target_arch = "wasm32")]
mod history_view;
#[cfg(target_arch = "wasm32")]
mod pay_view;

#[cfg(target_arch = "wasm32")]
fn main() {
    dioxus::launch(app::App);
}

/// The page runs only in the browser; its logic is tested natively in
/// `cheerflow-payer`.
#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("the cheer page runs in a browser: `dx serve` in crates/cheerflow-spa");
}
