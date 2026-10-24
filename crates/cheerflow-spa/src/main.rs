use dioxus::prelude::*;

#[cfg(target_arch = "wasm32")]
mod clock;
mod pow_bench;
mod size_probe;

fn main() {
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    rsx! {
        h1 { "Cheerflow" }
        pow_bench::PowBench {}
        size_probe::SizeProbe {}
    }
}
