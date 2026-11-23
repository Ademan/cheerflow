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
}

impl Feeder {
    /// A feeder, and the receivers the server takes.
    pub fn new(
        settings: delivery::Settings,
        last_seq: i64,
    ) -> (
        Feeder,
        watch::Receiver<i64>,
        watch::Receiver<server::Status>,
    ) {
        let (feed, feed_receiver) = watch::channel(last_seq);
        let (status, status_receiver) = watch::channel(server::Status::default());
        (
            Feeder {
                settings,
                feed,
                status,
            },
            feed_receiver,
            status_receiver,
        )
    }
}
