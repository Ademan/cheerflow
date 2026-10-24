use dioxus::prelude::*;

mod pow_bench;

fn main() {
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    rsx! {
        h1 { "Cheerflow" }
        pow_bench::PowBench {}
    }
}
