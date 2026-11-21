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

/// `csp.txt` is the page's Content Security Policy (`cheerflow-spa.md`
/// §3.12), one directive a line; the release build (`contrib/spa`) puts it
/// in the page. The page reaches its own origin (the clock check), relays
/// over `wss:`, and the rate sources, which this keeps in step.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod csp {
    const CSP: &str = include_str!("../csp.txt");

    #[test]
    fn allows_the_page_s_rate_sources() {
        let connect = CSP
            .lines()
            .find_map(|line| line.strip_prefix("connect-src "))
            .expect("csp.txt has connect-src");
        let allowed: Vec<&str> = connect.split(' ').collect();
        let all: Vec<_> = cheerflow_proto::currency::Currency::all().collect();
        for source in cheerflow_rates::Source::browser_defaults() {
            for request in source.requests(&all) {
                let rest = request.url.strip_prefix("https://").expect("https");
                let origin = format!("https://{}", rest.split('/').next().unwrap());
                assert!(
                    allowed.contains(&origin.as_str()),
                    "csp.txt's connect-src lacks {origin}, for {}",
                    source.name()
                );
            }
        }
    }
}
