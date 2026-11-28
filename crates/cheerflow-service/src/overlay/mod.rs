//! The overlay (`browser-source.md` in the planning repository): Cheerflow's
//! own alerts, leaderboards and other widgets, served to OBS as browser
//! sources by the streamer's app.
//!
//! The service prepares the cheers feed on its ledger ([`feed`]) and tells
//! the server, through a [`Feeder`], when it grows and whether cheers are
//! accepted; the server ([`server`]) reads the feed and keeps the alert
//! queues on its own connection ([`store`]).

pub mod assets;
pub mod feed;
pub mod instances;
pub mod rules;
pub mod server;
pub mod store;
pub mod widgets;

use tokio::sync::watch;

use crate::delivery;

/// What the service's loop needs to keep the overlay fed.
pub struct Feeder {
    /// The streamer's currency (for `local` amounts), alert age and salt.
    pub settings: delivery::Settings,
    /// The newest feed position.
    pub feed: watch::Sender<i64>,
    pub status: watch::Sender<server::Status>,
    /// The streamer's settings widgets need, kept to `settings`.
    pub streamer: watch::Sender<server::Streamer>,
}

/// What the server takes from a [`Feeder`]'s channels.
pub struct Receivers {
    pub feed: watch::Receiver<i64>,
    pub status: watch::Receiver<server::Status>,
    pub streamer: watch::Receiver<server::Streamer>,
}

impl Feeder {
    /// A feeder, and the receivers the server takes.
    pub fn new(settings: delivery::Settings, last_seq: i64) -> (Feeder, Receivers) {
        let (feed, feed_receiver) = watch::channel(last_seq);
        let (status, status_receiver) = watch::channel(server::Status::default());
        let (streamer, streamer_receiver) = watch::channel(server::Streamer {
            currency: settings.currency,
        });
        (
            Feeder {
                settings,
                feed,
                status,
                streamer,
            },
            Receivers {
                feed: feed_receiver,
                status: status_receiver,
                streamer: streamer_receiver,
            },
        )
    }

    /// The streamer's currency changed: the feed's `local` amounts and the
    /// pages' `streamer` follow it.
    pub fn set_currency(&mut self, currency: Option<cheerflow_proto::currency::Currency>) {
        self.settings.currency = currency;
        self.streamer.send_replace(server::Streamer { currency });
    }
}
