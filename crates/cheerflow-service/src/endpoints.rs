//! The settings of the endpoints this installation publishes, kept in the
//! ledger (schema version 7): what a run of the service publishes when
//! nothing is changed, and every relay an endpoint has ever listed.
//!
//! A cheer link names its endpoint's relays as hints, and links outlive any
//! one set of relays. So a relay dropped from an endpoint keeps its row, and
//! the endpoint goes on being published there: old links then find the new
//! version, which names the new relays (`design.md` §3.2).

use anyhow::Context;
use cheerflow_proto::amount::{Amount, Limit, LimitKind};
use cheerflow_proto::currency::Currency;
use cheerflow_proto::method::Method;
use nostr::types::{RelayUrl, Timestamp};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::ledger::Ledger;

/// The `d` tag of the default endpoint.
pub const DEFAULT: &str = "";

/// What an endpoint is published with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointSettings {
    /// The display currency; `None` for BTC only.
    pub currency: Option<Currency>,
    /// The streamer's name, for Lightning invoice memos.
    pub name: String,
    pub limits: Vec<Limit>,
    /// The relays the endpoint lists, in the order they were added.
    pub relays: Vec<RelayUrl>,
}

/// Where to publish an endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishTo {
    /// The relays it lists.
    pub listed: Vec<RelayUrl>,
    /// Relays it no longer lists but that once took it, for links that
    /// still name them. A relay that never took it serves no link.
    pub removed: Vec<RelayUrl>,
}

impl Ledger {
    /// The settings of endpoint `identifier`, if any were saved.
    pub fn endpoint_settings(&self, identifier: &str) -> anyhow::Result<Option<EndpointSettings>> {
        let Some((currency, name)) = self
            .conn
            .query_row(
                "SELECT currency, name FROM endpoints WHERE identifier = ?1",
                params![identifier],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let currency = currency
            .map(|code| Currency::from_code(&code).with_context(|| format!("no currency {code}")))
            .transpose()?;

        let mut statement = self.conn.prepare(
            "SELECT kind, amount, denomination, method FROM endpoint_limits
             WHERE identifier = ?1 ORDER BY kind DESC, method",
        )?;
        let rows = statement.query_map(params![identifier], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut limits = Vec::new();
        for row in rows {
            let (kind, amount, denomination, method) = row?;
            limits.push(Limit {
                kind: match kind.as_str() {
                    "min" => LimitKind::Min,
                    _ => LimitKind::Max,
                },
                amount: Amount::parse(&amount, &denomination)
                    .with_context(|| format!("a stored limit of {amount} {denomination}"))?,
                method: method
                    .map(|name| Method::from_name(&name).context("a stored limit's method"))
                    .transpose()?,
            });
        }

        let relays = self.endpoint_relays(identifier, "removed_at IS NULL")?;
        Ok(Some(EndpointSettings {
            currency,
            name,
            limits,
            relays,
        }))
    }

    /// Saves the settings of endpoint `identifier`, replacing what was
    /// saved. Relays it no longer lists are kept, marked removed at `now`;
    /// a relay listed again is no longer removed.
    pub fn save_endpoint_settings(
        &mut self,
        identifier: &str,
        settings: &EndpointSettings,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let now = i64::try_from(now.as_secs())?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO endpoints (identifier, currency, name) VALUES (?1, ?2, ?3)
             ON CONFLICT (identifier) DO UPDATE SET currency = ?2, name = ?3",
            params![
                identifier,
                settings.currency.as_ref().map(Currency::code),
                settings.name
            ],
        )?;
        tx.execute(
            "DELETE FROM endpoint_limits WHERE identifier = ?1",
            params![identifier],
        )?;
        for limit in &settings.limits {
            tx.execute(
                "INSERT INTO endpoint_limits (identifier, kind, amount, denomination, method)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    identifier,
                    match limit.kind {
                        LimitKind::Min => "min",
                        LimitKind::Max => "max",
                    },
                    limit.amount.to_value_string(),
                    limit.amount.denomination().code(),
                    limit.method.map(Method::name),
                ],
            )?;
        }
        tx.execute(
            "UPDATE endpoint_relays SET removed_at = ?2
             WHERE identifier = ?1 AND removed_at IS NULL",
            params![identifier, now],
        )?;
        for relay in &settings.relays {
            tx.execute(
                "INSERT INTO endpoint_relays (identifier, url, added_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (identifier, url) DO UPDATE SET removed_at = NULL",
                params![identifier, relay.as_str(), now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Where to publish endpoint `identifier`.
    pub fn endpoint_publish_to(&self, identifier: &str) -> anyhow::Result<PublishTo> {
        Ok(PublishTo {
            listed: self.endpoint_relays(identifier, "removed_at IS NULL")?,
            removed: self.endpoint_relays(
                identifier,
                "removed_at IS NOT NULL AND published_at IS NOT NULL",
            )?,
        })
    }

    /// Records that `relays` took endpoint `identifier` at `now`.
    pub fn endpoint_published(
        &self,
        identifier: &str,
        relays: &[RelayUrl],
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let now = i64::try_from(now.as_secs())?;
        for relay in relays {
            self.conn.execute(
                "UPDATE endpoint_relays SET published_at = ?3
                 WHERE identifier = ?1 AND url = ?2",
                params![identifier, relay.as_str(), now],
            )?;
        }
        Ok(())
    }

    fn endpoint_relays(&self, identifier: &str, filter: &str) -> anyhow::Result<Vec<RelayUrl>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT url FROM endpoint_relays WHERE identifier = ?1 AND {filter}
             ORDER BY added_at, rowid"
        ))?;
        let urls = statement
            .query_map(params![identifier], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        urls.iter()
            .map(|url| RelayUrl::parse(url).with_context(|| format!("a stored relay {url}")))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{TempLedger, identity};

    fn relay(url: &str) -> RelayUrl {
        RelayUrl::parse(url).unwrap()
    }

    fn settings() -> EndpointSettings {
        let usd = Currency::from_code("USD").unwrap();
        EndpointSettings {
            currency: Some(usd),
            name: "Ada".to_owned(),
            limits: vec![
                Limit {
                    kind: LimitKind::Min,
                    amount: Amount::parse("1.00", "USD").unwrap(),
                    method: None,
                },
                Limit {
                    kind: LimitKind::Max,
                    amount: Amount::parse("0.01", "BTC").unwrap(),
                    method: Some(Method::Lightning),
                },
            ],
            relays: vec![relay("wss://one.example"), relay("wss://two.example")],
        }
    }

    #[test]
    fn reads_back_what_it_saved() {
        let temp = TempLedger::new("endpoints");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        assert_eq!(ledger.endpoint_settings(DEFAULT).unwrap(), None);
        ledger
            .save_endpoint_settings(DEFAULT, &settings(), Timestamp::from_secs(100))
            .unwrap();
        assert_eq!(ledger.endpoint_settings(DEFAULT).unwrap(), Some(settings()));
        assert_eq!(ledger.endpoint_settings("charity").unwrap(), None);

        // Replacing: no currency, no limits.
        let plain = EndpointSettings {
            currency: None,
            name: String::new(),
            limits: Vec::new(),
            ..settings()
        };
        ledger
            .save_endpoint_settings(DEFAULT, &plain, Timestamp::from_secs(200))
            .unwrap();
        assert_eq!(ledger.endpoint_settings(DEFAULT).unwrap(), Some(plain));
    }

    #[test]
    fn keeps_publishing_to_removed_relays() {
        let temp = TempLedger::new("endpoint-relays");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        ledger
            .save_endpoint_settings(DEFAULT, &settings(), Timestamp::from_secs(100))
            .unwrap();
        ledger
            .endpoint_published(DEFAULT, &settings().relays, Timestamp::from_secs(101))
            .unwrap();
        let moved = EndpointSettings {
            relays: vec![relay("wss://two.example"), relay("wss://three.example")],
            ..settings()
        };
        ledger
            .save_endpoint_settings(DEFAULT, &moved, Timestamp::from_secs(200))
            .unwrap();
        assert_eq!(
            ledger.endpoint_settings(DEFAULT).unwrap().unwrap().relays,
            moved.relays
        );
        assert_eq!(
            ledger.endpoint_publish_to(DEFAULT).unwrap(),
            PublishTo {
                listed: moved.relays.clone(),
                removed: vec![relay("wss://one.example")],
            }
        );

        // Listed again: no longer removed, and in its old place. Three never
        // took the endpoint, so isn't published to once removed.
        ledger
            .save_endpoint_settings(DEFAULT, &settings(), Timestamp::from_secs(300))
            .unwrap();
        let publish = ledger.endpoint_publish_to(DEFAULT).unwrap();
        assert_eq!(publish.listed, settings().relays);
        assert_eq!(publish.removed, []);

        ledger
            .endpoint_published(DEFAULT, &publish.listed, Timestamp::from_secs(301))
            .unwrap();
        let published: i64 = ledger
            .conn
            .query_row(
                "SELECT count(*) FROM endpoint_relays WHERE published_at = 301",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(published, 2);
    }

    #[test]
    fn one_limit_of_a_kind_per_method() {
        let temp = TempLedger::new("endpoint-limits");
        let mut ledger = Ledger::open(&temp.path(), &identity()).unwrap();
        let mut twice = settings();
        twice.limits.push(twice.limits[0].clone());
        assert!(
            ledger
                .save_endpoint_settings(DEFAULT, &twice, Timestamp::from_secs(100))
                .is_err()
        );
        assert_eq!(ledger.endpoint_settings(DEFAULT).unwrap(), None);
    }
}
