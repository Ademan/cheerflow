//! The review queue (`cheerflow-wallet.md` §3.17, `phase-c-findings.md`
//! C11, C14): what Cheerflow couldn't settle on its own, as a view over the
//! ledger, and the streamer's actions on it. Each action is recorded in the
//! event log.
//!
//! Items: Ark payments matched to no request; donations a sink refused or
//! that are stuck; and credits a sink has waited over an hour to convert,
//! for want of a rate. Only Streamlabs-style sinks (the `deliveries` table)
//! can refuse, get stuck or wait for a rate today; the overlay can't.
//!
//! TODO (C14): an unmatched payment can only be attached to a request or
//! kept undelivered. Delivering it as an anonymous cheer, with no request,
//! is deferred: everything downstream of crediting is keyed to a request.
//! The likely way is a second kind of delivery source, a payment the
//! streamer released, beside credits (option C).

use anyhow::{Context, bail, ensure};
use cheerflow_proto::request::Request;
use nostr::event::UnsignedEvent;
use nostr::types::Timestamp;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::json;

use crate::delivery::{self, streamlabs};
use crate::ledger::{Ledger, UNDELIVERED, secs, settle, undelivered};
use crate::sink::STUCK_AFTER;

/// Something for the streamer to settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// An Ark payment matched to no request.
    Unmatched {
        /// `p<n>` in commands.
        id: i64,
        /// The address it paid, if Bark named one.
        received_on: String,
        sats: u64,
        vtxos: u32,
        first_seen_at: Timestamp,
    },
    /// A donation the sink refused, or one stuck unposted.
    Delivery {
        /// `d<n>` in commands.
        id: i64,
        sink: String,
        stuck: bool,
        request_id: String,
        name: String,
        message: String,
        amount: String,
        currency: String,
        error: Option<String>,
        prepared_at: Timestamp,
    },
    /// A credit the sink can't take until it is converted, waiting over an
    /// hour for a rate. It posts once one is had.
    Waiting {
        /// `c<n>` in commands: the credit's id.
        id: i64,
        sink: String,
        request_id: String,
        name: Option<String>,
        sats: u64,
        /// The currency it waits to be converted to.
        currency: String,
        credited_at: Timestamp,
    },
}

impl Item {
    /// How commands name it: `p12`, `d3` or `c7`.
    pub fn label(&self) -> String {
        match self {
            Item::Unmatched { id, .. } => format!("p{id}"),
            Item::Delivery { id, .. } => format!("d{id}"),
            Item::Waiting { id, .. } => format!("c{id}"),
        }
    }
}

/// A request a payment could be attached to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub request_id: String,
    pub received_at: Timestamp,
    pub name: Option<String>,
    /// As requested, e.g. `5.00 USD`.
    pub amount: String,
    pub invoiced_sats: u64,
    /// Counted so far.
    pub paid_sats: u64,
    /// `expired` (unpaid) or `below_min`.
    pub why: &'static str,
}

/// Which field of a refused donation to edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Message,
}

impl Ledger {
    /// The whole queue: [`Ledger::review_items`], then the credits `sink`
    /// has waited over an hour to convert ([`Ledger::waiting_for_rate`]).
    pub fn review_queue(
        &self,
        sink: &str,
        settings: &delivery::Settings,
        now: Timestamp,
    ) -> anyhow::Result<Vec<Item>> {
        let mut items = self.review_items()?;
        items.extend(self.waiting_for_rate(sink, settings, now)?);
        Ok(items)
    }

    /// The queue's stored part, oldest first: unmatched payments, then
    /// deliveries.
    pub fn review_items(&self) -> anyhow::Result<Vec<Item>> {
        let mut items: Vec<Item> = self
            .conn
            .prepare(
                "SELECT p.id, p.received_on, p.sats, p.first_seen_at,
                        (SELECT count(*) FROM vtxos v WHERE v.payment = p.id)
                 FROM payments p
                 WHERE p.method = 'ark' AND p.destination_id IS NULL
                   AND p.bark_status = 'successful' AND p.review IS NULL
                 ORDER BY p.first_seen_at, p.id",
            )?
            .query_map([], |row| {
                Ok(Item::Unmatched {
                    id: row.get(0)?,
                    received_on: row.get(1)?,
                    sats: row.get(2)?,
                    first_seen_at: Timestamp::from_secs(row.get(3)?),
                    vtxos: row.get(4)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let deliveries = self
            .conn
            .prepare(
                "SELECT id, sink, state, request_id, name, message, amount, currency,
                        last_error, prepared_at
                 FROM deliveries
                 WHERE review IS NULL
                   AND (state = 'failed'
                        OR (state IN ('pending', 'posting') AND stuck_since IS NOT NULL))
                 ORDER BY id",
            )?
            .query_map([], |row| {
                Ok(Item::Delivery {
                    id: row.get(0)?,
                    sink: row.get(1)?,
                    stuck: row.get::<_, String>(2)? != "failed",
                    request_id: row.get(3)?,
                    name: row.get(4)?,
                    message: row.get(5)?,
                    amount: row.get(6)?,
                    currency: row.get(7)?,
                    error: row.get(8)?,
                    prepared_at: Timestamp::from_secs(row.get(9)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        items.extend(deliveries);
        Ok(items)
    }

    /// Credits with no delivery to `sink` credited over an hour ago that
    /// wait only for a rate to convert them (`streamlabs::decide`'s
    /// `no_rate`), oldest first. Not stored: a wait is a decision not yet
    /// made, so it is worked out again here.
    pub fn waiting_for_rate(
        &self,
        sink: &str,
        settings: &delivery::Settings,
        now: Timestamp,
    ) -> anyhow::Result<Vec<Item>> {
        // Read only, so it is rolled back when dropped.
        let tx = self.conn.unchecked_transaction()?;
        let credits: Vec<(i64, u64)> = tx
            .prepare(&format!(
                "SELECT c.id, c.credited_at FROM credits c
                 WHERE {UNDELIVERED} AND c.credited_at <= ?2 ORDER BY c.id"
            ))?
            .query_map(
                params![sink, now.as_secs().saturating_sub(STUCK_AFTER)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<Result<_, _>>()?;
        let currency = streamlabs::fallback_currency(settings);
        let mut items = Vec::new();
        for (id, credited_at) in credits {
            let u = undelivered(&tx, sink, id, now, crate::reconcile::EXPIRY_GRACE)?;
            if streamlabs::decide(&u, settings, None, now) != streamlabs::Decision::Wait("no_rate")
            {
                continue;
            }
            items.push(Item::Waiting {
                id,
                sink: sink.to_owned(),
                name: u.name,
                sats: u.credit.sats,
                request_id: u.credit.request_id,
                currency: currency.code().to_owned(),
                credited_at: Timestamp::from_secs(credited_at),
            });
        }
        Ok(items)
    }

    /// Drops credit `credit`, waiting for a rate, from `sink`: recorded as
    /// skipped there, so it is never posted. Other sinks are unaffected.
    pub fn drop_waiting(
        &mut self,
        credit: i64,
        sink: &str,
        settings: &delivery::Settings,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let waiting = self.waiting_for_rate(sink, settings, now)?;
        let Some(Item::Waiting { request_id, .. }) = waiting
            .into_iter()
            .find(|item| matches!(item, Item::Waiting { id, .. } if *id == credit))
        else {
            bail!("no credit c{credit} waiting for a rate in the queue");
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // UNIQUE (sink, credit_id): a pass that decided it meanwhile wins.
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO deliveries (credit_id, sink, request_id, state, reason,
                                               prepared_at, review, reviewed_at)
             VALUES (?1, ?2, ?3, 'skipped', 'no_rate', ?4, 'dropped', ?4)",
            params![credit, sink, request_id, secs(now)],
        )?;
        ensure!(inserted == 1, "c{credit} was just decided; see `review`");
        record(
            &tx,
            now,
            Some(&request_id),
            json!({ "action": "dropped", "credit": credit, "sink": sink }),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Requests an unmatched payment most likely belongs to, newest first:
    /// those whose invoice expired unpaid, then those still below `min`.
    /// Only requests offered an Ark address.
    pub fn attach_candidates(&self, limit: u32) -> anyhow::Result<Vec<Candidate>> {
        type Row = (
            String,
            u64,
            String,
            String,
            String,
            u64,
            u64,
            Option<String>,
        );
        let rows: Vec<Row> = self
            .conn
            .prepare(
                "SELECT * FROM (
                     SELECT r.request_id, r.received_at, r.rumor, r.amount, r.denomination,
                            i.sats,
                            (SELECT coalesce(max(c.total_sats), 0) FROM credits c
                             WHERE c.request_id = r.request_id) AS paid,
                            (SELECT c.status FROM credits c WHERE c.request_id = r.request_id
                             ORDER BY c.id DESC LIMIT 1) AS status,
                            r.state
                     FROM requests r JOIN invoices i ON i.request_id = r.request_id
                     WHERE EXISTS (SELECT 1 FROM destinations d
                                   WHERE d.request_id = r.request_id AND d.method = 'ark')
                 )
                 WHERE (state = 'expired' AND status IS NULL) OR status = 'below_min'
                 ORDER BY status IS NOT NULL, received_at DESC
                 LIMIT ?1",
            )?
            .query_map(params![limit], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })?
            .collect::<Result<_, _>>()?;
        rows.into_iter()
            .map(
                |(request_id, received_at, rumor, amount, denomination, invoiced, paid, status)| {
                    Ok(Candidate {
                        name: request_name(&rumor)?,
                        request_id,
                        received_at: Timestamp::from_secs(received_at),
                        amount: format!("{amount} {denomination}"),
                        invoiced_sats: invoiced,
                        paid_sats: paid,
                        why: if status.is_some() {
                            "below_min"
                        } else {
                            "expired"
                        },
                    })
                },
            )
            .collect()
    }

    /// Attaches unmatched payment `payment` to the request whose id starts
    /// with `request` (at least 8 hex digits), as if paid to its Ark
    /// address: the next crediting pass credits it, acknowledges it with a
    /// receipt, and delivers it. Returns the request's id.
    pub fn attach(
        &mut self,
        payment: i64,
        request: &str,
        now: Timestamp,
    ) -> anyhow::Result<String> {
        ensure!(
            request.len() >= 8 && request.bytes().all(|b| b.is_ascii_hexdigit()),
            "a request id, or at least its first 8 hex digits"
        );
        let request = request.to_ascii_lowercase();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (movement_id, received_on, vtxos): (i64, String, u32) = tx
            .query_row(
                "SELECT p.movement_id, p.received_on,
                        (SELECT count(*) FROM vtxos v WHERE v.payment = p.id)
                 FROM payments p
                 WHERE p.id = ?1 AND p.method = 'ark' AND p.destination_id IS NULL
                   AND p.bark_status = 'successful' AND p.review IS NULL",
                params![payment],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .with_context(|| format!("no unmatched payment p{payment} in the queue"))?;
        ensure!(
            vtxos > 0,
            "Bark named none of p{payment}'s VTXOs, and Ark payments are credited by VTXO"
        );
        let matches: Vec<String> = tx
            .prepare("SELECT request_id FROM requests WHERE substr(request_id, 1, ?2) = ?1")?
            .query_map(params![request, request.len()], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let request_id = match matches.as_slice() {
            [one] => one.clone(),
            [] => bail!("no request {request}"),
            _ => bail!("several requests start {request}; give more of the id"),
        };
        let destination: i64 = tx
            .query_row(
                "SELECT id FROM destinations WHERE request_id = ?1 AND method = 'ark'",
                params![request_id],
                |row| row.get(0),
            )
            .optional()?
            .context("that request was offered no Ark address, so it can't take an Ark payment")?;
        tx.execute(
            "UPDATE payments SET destination_id = ?2, review = 'attached', reviewed_at = ?3
             WHERE id = ?1",
            params![payment, destination, secs(now)],
        )?;
        settle(&tx, destination, secs(now))?;
        record(
            &tx,
            now,
            Some(&request_id),
            json!({
                "action": "attach",
                "payment": payment,
                "movement": movement_id,
                "received_on": received_on,
            }),
        )?;
        tx.commit()?;
        Ok(request_id)
    }

    /// Keeps unmatched payment `payment` undelivered; the funds stay in the
    /// wallet.
    pub fn keep_unmatched(&mut self, payment: i64, now: Timestamp) -> anyhow::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: Option<(i64, String)> = tx
            .query_row(
                "UPDATE payments SET review = 'kept', reviewed_at = ?2
                 WHERE id = ?1 AND method = 'ark' AND destination_id IS NULL
                   AND bark_status = 'successful' AND review IS NULL
                 RETURNING movement_id, received_on",
                params![payment, secs(now)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (movement_id, received_on) =
            found.with_context(|| format!("no unmatched payment p{payment} in the queue"))?;
        record(
            &tx,
            now,
            None,
            json!({
                "action": "keep",
                "payment": payment,
                "movement": movement_id,
                "received_on": received_on,
            }),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Edits refused donation `delivery` before posting it again, fitted to
    /// the sink's limits. Changes this sink's post only.
    pub fn edit_delivery(
        &mut self,
        delivery: i64,
        field: Field,
        text: &str,
        now: Timestamp,
    ) -> anyhow::Result<String> {
        let fitted = match field {
            Field::Name => streamlabs::donor_name(Some(text)),
            Field::Message => streamlabs::fit_message(text),
        };
        let column = match field {
            Field::Name => "name",
            Field::Message => "message",
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let request_id: String = tx
            .query_row(
                &format!(
                    "UPDATE deliveries SET {column} = ?2
                     WHERE id = ?1 AND state = 'failed' AND review IS NULL
                     RETURNING request_id"
                ),
                params![delivery, fitted],
                |row| row.get(0),
            )
            .optional()?
            .with_context(|| format!("no refused donation d{delivery} in the queue"))?;
        record(
            &tx,
            now,
            Some(&request_id),
            json!({ "action": "edit", "delivery": delivery, "field": column, "value": fitted }),
        )?;
        tx.commit()?;
        Ok(fitted)
    }

    /// Posts refused or stuck donation `delivery` again, now. A refused one
    /// goes back to pending; a stuck one is tried at the next pass, looked
    /// for first if an earlier post may have reached the sink.
    pub fn retry_delivery(&mut self, delivery: i64, now: Timestamp) -> anyhow::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let request_id: String = tx
            .query_row(
                "UPDATE deliveries
                 SET state = CASE state WHEN 'failed' THEN 'pending' ELSE state END,
                     sent_created_at = CASE state WHEN 'failed' THEN NULL ELSE sent_created_at END,
                     last_attempt = NULL
                 WHERE id = ?1 AND review IS NULL
                   AND (state = 'failed'
                        OR (state IN ('pending', 'posting') AND stuck_since IS NOT NULL))
                 RETURNING request_id",
                params![delivery],
                |row| row.get(0),
            )
            .optional()?
            .with_context(|| format!("no refused or stuck donation d{delivery} in the queue"))?;
        record(
            &tx,
            now,
            Some(&request_id),
            json!({ "action": "retry", "delivery": delivery }),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Settles refused or stuck donation `delivery` without posting it:
    /// `posted`, the streamer found it on the sink, or not, it is dropped.
    pub fn settle_delivery(
        &mut self,
        delivery: i64,
        posted: bool,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let (state, review) = if posted {
            ("posted", "marked_posted")
        } else {
            ("failed", "dropped")
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let request_id: String = tx
            .query_row(
                "UPDATE deliveries
                 SET state = ?2, review = ?3, reviewed_at = ?4,
                     posted_at = CASE WHEN ?2 = 'posted' THEN ?4 ELSE posted_at END
                 WHERE id = ?1 AND review IS NULL
                   AND (state = 'failed'
                        OR (state IN ('pending', 'posting') AND stuck_since IS NOT NULL))
                 RETURNING request_id",
                params![delivery, state, review, secs(now)],
                |row| row.get(0),
            )
            .optional()?
            .with_context(|| format!("no refused or stuck donation d{delivery} in the queue"))?;
        record(
            &tx,
            now,
            Some(&request_id),
            json!({ "action": review, "delivery": delivery }),
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn record(
    tx: &rusqlite::Transaction<'_>,
    now: Timestamp,
    request_id: Option<&str>,
    detail: serde_json::Value,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO events (at, kind, request_id, detail) VALUES (?1, 'review', ?2, ?3)",
        params![secs(now), request_id, detail.to_string()],
    )?;
    Ok(())
}

/// The name a stored request rumor carries.
fn request_name(rumor: &str) -> anyhow::Result<Option<String>> {
    let rumor = UnsignedEvent::from_json(rumor).context("a stored request rumor")?;
    Ok(Request::from_rumor(&rumor)
        .context("a stored request")?
        .request
        .name)
}

/// A review-queue request, as `serve` sends it to the service's loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    List,
    Candidates,
    Attach {
        payment: i64,
        request: String,
    },
    Keep {
        payment: i64,
    },
    Edit {
        delivery: i64,
        field: Field,
        text: String,
    },
    Retry {
        delivery: i64,
    },
    /// Settle without posting: `posted` (found on the sink) or dropped.
    Settle {
        delivery: i64,
        posted: bool,
    },
    /// Drop a credit waiting for a rate from the sink.
    DropWaiting {
        credit: i64,
    },
}

/// What an [`Action`] gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Items(Vec<Item>),
    Candidates(Vec<Candidate>),
    /// Attached to this request.
    Attached(String),
    /// The edited field, as fitted.
    Edited(String),
    Done,
}

impl Action {
    /// What the loop should do after it: credit (an attached payment) or
    /// deliver (a donation to post again).
    pub fn then(&self) -> Then {
        match self {
            Action::Attach { .. } => Then::Credit,
            Action::Retry { .. } => Then::Deliver,
            _ => Then::Nothing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Then {
    Nothing,
    Credit,
    Deliver,
}

impl Ledger {
    /// Carries out `action`. `sink` and `settings` are the delivery sink's,
    /// for credits waiting for a rate.
    pub fn review(
        &mut self,
        action: &Action,
        sink: &str,
        settings: &delivery::Settings,
        now: Timestamp,
    ) -> anyhow::Result<Answer> {
        Ok(match action {
            Action::List => Answer::Items(self.review_queue(sink, settings, now)?),
            Action::Candidates => Answer::Candidates(self.attach_candidates(20)?),
            Action::Attach { payment, request } => {
                Answer::Attached(self.attach(*payment, request, now)?)
            }
            Action::Keep { payment } => {
                self.keep_unmatched(*payment, now)?;
                Answer::Done
            }
            Action::Edit {
                delivery,
                field,
                text,
            } => Answer::Edited(self.edit_delivery(*delivery, *field, text, now)?),
            Action::Retry { delivery } => {
                self.retry_delivery(*delivery, now)?;
                Answer::Done
            }
            Action::Settle { delivery, posted } => {
                self.settle_delivery(*delivery, *posted, now)?;
                Answer::Done
            }
            Action::DropWaiting { credit } => {
                self.drop_waiting(*credit, sink, settings, now)?;
                Answer::Done
            }
        })
    }
}
