//! The browser clock for rust-nostr. rust-nostr reads the time through
//! `universal-time`, which needs the binary to supply a clock on
//! wasm32-unknown-unknown; without one, the build fails to link.

use std::time::Duration;

use universal_time::{Instant, MonotonicClock, SystemTime, WallClock, define_time_provider};

struct BrowserClock;

impl WallClock for BrowserClock {
    fn system_time(&self) -> SystemTime {
        SystemTime::from_unix_duration(Duration::from_secs_f64(js_sys::Date::now() / 1000.0))
    }
}

impl MonotonicClock for BrowserClock {
    fn instant(&self) -> Instant {
        let millis = web_sys::window()
            .and_then(|window| window.performance())
            .map_or_else(js_sys::Date::now, |performance| performance.now());
        Instant::from_ticks(Duration::from_secs_f64(millis / 1000.0))
    }
}

define_time_provider!(BrowserClock);
