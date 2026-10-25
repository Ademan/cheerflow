//! Spike A2: the Bark wallet runs on its own thread and tokio runtime, apart
//! from Dioxus's, so wallet work can't stall the window. The UI talks to it
//! through two channels: requests in, updates out.

use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use bark::Wallet;
use bitcoin::Amount;
use cheerflow_service::wallet;
use futures_util::StreamExt;
use tokio::sync::mpsc;

pub enum Request {
    Invoice(Amount),
    Address,
    /// Re-sync with the server and the chain, to load the Bark thread while
    /// the UI is measured.
    Sync,
    /// Stop Bark's daemon; the sender is answered once it has stopped. A std
    /// channel, so the UI thread can wait on it with a timeout outside any
    /// Dioxus task (those stop while the window is hidden).
    Shutdown(std_mpsc::Sender<Duration>),
}

#[derive(Clone, Debug)]
pub enum Update {
    Opened(Duration),
    Balance(String),
    Movement(String),
    Invoice(String),
    Address(String),
    Synced(Duration),
    Error(String),
}

/// Starts the Bark thread, returning the request sender and the update
/// receiver. The thread isn't joined: quitting waits for `Shutdown`'s answer
/// instead, then exits the process.
pub fn start(
    datadir: PathBuf,
) -> (mpsc::UnboundedSender<Request>, mpsc::UnboundedReceiver<Update>) {
    let (requests, request_rx) = mpsc::unbounded_channel();
    let (update_tx, updates) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("bark".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("bark-worker")
                .enable_all()
                .build()
                .expect("failed to build the Bark runtime");
            let error_tx = update_tx.clone();
            if let Err(error) = runtime.block_on(run(datadir, request_rx, update_tx)) {
                let _ = error_tx.send(Update::Error(format!("{error:#}")));
            }
        })
        .expect("failed to start the Bark thread");
    (requests, updates)
}

async fn run(
    datadir: PathBuf,
    mut requests: mpsc::UnboundedReceiver<Request>,
    updates: mpsc::UnboundedSender<Update>,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let wallet = wallet::open(&datadir, true).await?;
    // Subscribe before reading history, so nothing falls between the two:
    // movements can complete while the wallet opens (spike A1).
    let mut notifications = wallet.subscribe_notifications();
    let _ = updates.send(Update::Opened(started.elapsed()));
    for movement in wallet.history().await?.iter().take(10).rev() {
        let _ = updates.send(Update::Movement(wallet::describe_movement(movement)));
    }
    send_balance(&wallet, &updates).await;

    let mut tick = tokio::time::interval(Duration::from_secs(30));
    // Runs until asked to shut down, or until the UI drops its sender.
    let done = loop {
        tokio::select! {
            request = requests.recv() => match request {
                None => break None,
                Some(Request::Shutdown(done)) => break Some(done),
                Some(request) => handle(&wallet, request, &updates).await,
            },
            Some(notification) = notifications.next() => {
                if let Some(movement) = notification.movement() {
                    let _ = updates.send(Update::Movement(wallet::describe_movement(movement)));
                }
                send_balance(&wallet, &updates).await;
            }
            _ = tick.tick() => send_balance(&wallet, &updates).await,
        }
    };
    let stopping = Instant::now();
    wallet.stop_daemon_wait().await?;
    if let Some(done) = done {
        let _ = done.send(stopping.elapsed());
    }
    Ok(())
}

async fn handle(wallet: &Wallet, request: Request, updates: &mpsc::UnboundedSender<Update>) {
    let update = match request {
        Request::Invoice(amount) => wallet
            .bolt11_invoice(amount, Some("Cheerflow spike".to_owned()), None)
            .await
            .map(|invoice| Update::Invoice(invoice.to_string())),
        Request::Address => wallet
            .new_address_with_index()
            .await
            .map(|(address, index)| Update::Address(format!("{address} (index {index})"))),
        Request::Sync => {
            let started = Instant::now();
            async {
                wallet.sync_onchain().await?;
                wallet.sync().await;
                Ok(Update::Synced(started.elapsed()))
            }
            .await
        }
        Request::Shutdown(_) => unreachable!("handled by the loop"),
    };
    let _ = updates.send(update.unwrap_or_else(|error: anyhow::Error| Update::Error(format!("{error:#}"))));
}

async fn send_balance(wallet: &Wallet, updates: &mpsc::UnboundedSender<Update>) {
    let update = match wallet.balance().await {
        Ok(balance) => Update::Balance(format!(
            "spendable {}, pending Lightning receive {}",
            balance.spendable, balance.claimable_lightning_receive,
        )),
        Err(error) => Update::Error(format!("{error:#}")),
    };
    let _ = updates.send(update);
}
