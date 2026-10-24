//! Spike A3: uses each large dependency the way the SPA will, so a release
//! build keeps its code and the wasm size can be measured per dependency.
//! Each probe is behind a `probe-*` feature. Temporary.

// With no probe enabled, the collecting code has nothing to collect.
#![allow(unused_mut, unused_variables)]

use dioxus::prelude::*;

#[component]
pub fn SizeProbe() -> Element {
    let mut input = use_signal(String::new);
    let mut output = use_signal(String::new);

    let run = move |_| {
        spawn(async move {
            let text = input();
            let mut lines: Vec<String> = Vec::new();
            #[cfg(feature = "probe-nostr")]
            lines.push(nostr_probe(&text).await);
            #[cfg(feature = "probe-ark")]
            lines.push(ark_probe(&text));
            #[cfg(feature = "probe-bolt11")]
            lines.push(bolt11_probe(&text));
            #[cfg(feature = "probe-bip321")]
            lines.push(bip321_probe(&text));
            #[cfg(feature = "probe-qr")]
            lines.push(qr_probe(&text));
            output.set(lines.join("\n"));
        });
    };

    rsx! {
        h2 { "Size probe" }
        textarea { value: "{input}", oninput: move |e| input.set(e.value()) }
        button { onclick: run, "Probe" }
        pre { "{output}" }
    }
}

/// Resolve an endpoint, then build, seal and open a request, as §3.1 and §3.5
/// of the SPA spec do.
#[cfg(feature = "probe-nostr")]
async fn nostr_probe(text: &str) -> String {
    use std::time::Duration;

    use nostr_sdk::prelude::*;

    let Ok(naddr) = Nip19Coordinate::from_bech32(text.trim()) else {
        return "nostr: not an naddr".to_owned();
    };
    let client = Client::default();
    for relay in &naddr.relays {
        let _ = client.add_relay(relay).await;
    }
    client.connect().await;
    let filter = Filter::new()
        .kind(naddr.kind)
        .author(naddr.public_key)
        .identifier(naddr.identifier.clone());
    let endpoints = client
        .fetch_events(filter)
        .timeout(Duration::from_secs(5))
        .await
        .map(|events| events.into_iter().filter(|e| e.verify().is_ok()).count())
        .unwrap_or(0);

    let viewer = Keys::generate();
    let service = Keys::generate();
    let rumor = UnsignedEvent::new(
        viewer.public_key(),
        Timestamp::now(),
        Kind::Custom(2842),
        [Tag::public_key(service.public_key())],
        text,
    );
    let Ok(seal) = GiftWrapSealBuilder::new(rumor, service.public_key()).finalize(&viewer) else {
        return "nostr: seal failed".to_owned();
    };
    let opened = service
        .nip44_decrypt(&seal.pubkey, &seal.content)
        .ok()
        .and_then(|json| UnsignedEvent::from_json(json).ok())
        .is_some();
    format!("nostr: {endpoints} endpoints, seal opened: {opened}")
}

#[cfg(feature = "probe-ark")]
fn ark_probe(text: &str) -> String {
    match text.trim().parse::<ark::Address>() {
        Ok(address) => format!("ark: testnet {}", address.is_testnet()),
        Err(error) => format!("ark: {error}"),
    }
}

#[cfg(feature = "probe-bolt11")]
fn bolt11_probe(text: &str) -> String {
    match text.trim().parse::<lightning_invoice::Bolt11Invoice>() {
        Ok(invoice) => format!(
            "bolt11: {:?} msat on {:?}, {}",
            invoice.amount_milli_satoshis(),
            invoice.network(),
            invoice.description(),
        ),
        Err(error) => format!("bolt11: {error}"),
    }
}

#[cfg(feature = "probe-bip321")]
fn bip321_probe(text: &str) -> String {
    use bip321::{Bip321Error, Bip321Uri, ExtensionHandler};

    /// Carries `ark=` addresses.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct Ark(Vec<String>);

    impl ExtensionHandler for Ark {
        fn handle_param(&mut self, key: &str, value: &str, _: bool) -> Result<bool, Bip321Error> {
            if key == "ark" {
                self.0.push(value.to_owned());
                return Ok(true);
            }
            Ok(false)
        }

        fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        fn serialize_params(&self) -> Vec<(String, String)> {
            self.0.iter().map(|a| ("ark".to_owned(), a.clone())).collect()
        }
    }

    match text.trim().parse::<Bip321Uri<Ark>>() {
        Ok(mut uri) => {
            uri.extensions_mut().0.push("ark1example".to_owned());
            format!("bip321: {uri}")
        }
        Err(error) => format!("bip321: {error}"),
    }
}

#[cfg(feature = "probe-qr")]
fn qr_probe(text: &str) -> String {
    use qrcode::QrCode;
    use qrcode::render::svg;

    match QrCode::new(text.as_bytes()) {
        Ok(code) => {
            let image = code.render::<svg::Color>().min_dimensions(256, 256).build();
            format!("qr: {} bytes of SVG", image.len())
        }
        Err(error) => format!("qr: {error}"),
    }
}
