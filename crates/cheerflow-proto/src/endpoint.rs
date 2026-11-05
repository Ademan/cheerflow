//! The cheer endpoint (`kind:32842`), signed by the recipient's identity key.

use nostr::event::{Event, Tag, UnsignedEvent};
use nostr::key::PublicKey;
use nostr::nips::nip01::Coordinate;
use nostr::types::{RelayUrl, Timestamp};

use crate::amount::{Amount, Denomination, Limit, LimitKind, Rate, Sats};
use crate::currency::Currency;
use crate::error::Error;
use crate::kind;
use crate::method::Method;
use crate::tags::{TagList, at_most_one, tag};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// The recipient's identity key: the event's author.
    pub identity: PublicKey,
    pub created_at: Timestamp,
    /// The `d` tag; `""` is the recipient's default endpoint.
    pub identifier: String,
    /// The service key, from the `p` tag marked `service`.
    pub service: PublicKey,
    pub relays: Vec<RelayUrl>,
    /// The methods this crate knows, in tag order. Unknown ones are left out,
    /// so this can be empty.
    pub methods: Vec<Method>,
    /// Limits in known denominations, for no method or a known one.
    pub limits: Vec<Limit>,
    /// `min_vtxo`: the smallest Ark VTXO that counts toward a request, if
    /// given. See [`Endpoint::vtxo_limits`] for the default.
    pub min_vtxo: Option<Sats>,
    /// `max_vtxos`: the most Ark VTXOs that count toward one request, if
    /// given; at least 1.
    pub max_vtxos: Option<u32>,
    /// The preferred denomination for quotes and display, if one is given:
    /// a fiat currency, or `BTC` to show amounts in bitcoin.
    pub currency: Option<Denomination>,
    pub max_len_message: Option<u32>,
    pub max_len_name: Option<u32>,
    /// The proof of work, in bits, that may get a request prioritised.
    pub pow: Option<u8>,
    pub expiration: Option<Timestamp>,
    /// `content`: an optional short description.
    pub description: String,
}

impl Endpoint {
    /// Parses and verifies an endpoint event. Doesn't check expiry: when
    /// resolving, pick the version with the greatest `created_at` first,
    /// then check that one with [`Endpoint::is_expired`].
    pub fn from_event(event: &Event) -> Result<Endpoint, Error> {
        if event.kind != kind::ENDPOINT {
            return Err(Error::WrongKind(event.kind.as_u16()));
        }
        event.verify().map_err(|_| Error::BadSignature)?;
        let tags = TagList::new(&event.tags);

        let d = tags.one("d")?;
        let identifier = d.get(1)?.to_owned();
        // So that every library's coordinate parser reads it correctly.
        if identifier.contains(':') {
            return Err(d.malformed());
        }
        let service_tags = tags
            .all("p")
            .filter(|p| p.get_optional(3) == Some("service"));
        let service = at_most_one("p", service_tags)?
            .ok_or(Error::MissingTag("p"))?
            .public_key(1)?;

        let relays = tags
            .all("relay")
            .map(|relay| RelayUrl::parse(relay.get(1)?).map_err(|_| relay.malformed()))
            .collect::<Result<Vec<_>, _>>()?;
        if relays.is_empty() {
            return Err(Error::MissingTag("relay"));
        }

        let method_names = tags
            .all("method")
            .map(|method| method.get(1))
            .collect::<Result<Vec<_>, _>>()?;
        if method_names.is_empty() {
            return Err(Error::MissingTag("method"));
        }
        let mut methods = Vec::new();
        for method in method_names
            .iter()
            .filter_map(|name| Method::from_name(name))
        {
            // A repeated method adds nothing; ignore it.
            if !methods.contains(&method) {
                methods.push(method);
            }
        }

        let mut limits: Vec<Limit> = Vec::new();
        for (name, kind) in [("min", LimitKind::Min), ("max", LimitKind::Max)] {
            for values in tags.all(name) {
                let amount = values.amount(1)?;
                let method = match values.get_optional(3) {
                    None => None,
                    Some(name) => match Method::from_name(name) {
                        Some(method) => Some(method),
                        // Limits only an unknown method.
                        None => continue,
                    },
                };
                limits.push(Limit {
                    kind,
                    amount,
                    method,
                });
            }
        }

        // Repeated, the most restrictive applies. A `min_vtxo` in fiat is
        // ignored.
        let mut min_vtxo: Option<Sats> = None;
        for values in tags.all("min_vtxo") {
            if let Amount::Btc(sats) = values.amount(1)? {
                min_vtxo = min_vtxo.max(Some(sats));
            }
        }
        let mut max_vtxos: Option<u32> = None;
        for values in tags.all("max_vtxos") {
            let n: u32 = values.uint(1)?;
            if n == 0 {
                return Err(values.malformed());
            }
            max_vtxos = Some(max_vtxos.map_or(n, |max| max.min(n)));
        }

        let currency = match tags.optional("currency")? {
            None => None,
            Some(values) => match Denomination::parse(values.get(1)?) {
                Ok(denomination) => Some(denomination),
                Err(_) => return Err(values.malformed()),
            },
        };

        let mut max_len_message = None;
        let mut max_len_name = None;
        for values in tags.all("max_len") {
            let slot = match values.get(1)? {
                "message" => &mut max_len_message,
                "name" => &mut max_len_name,
                _ => continue,
            };
            if slot.replace(values.uint(2)?).is_some() {
                return Err(Error::DuplicateTag("max_len"));
            }
        }

        let pow = tags.optional("pow")?.map(|pow| pow.uint(1)).transpose()?;
        let expiration = tags
            .optional("expiration")?
            .map(|expiration| expiration.timestamp(1))
            .transpose()?;

        Ok(Endpoint {
            identity: event.pubkey,
            created_at: event.created_at,
            identifier,
            service,
            relays,
            methods,
            limits,
            min_vtxo,
            max_vtxos,
            currency,
            max_len_message,
            max_len_name,
            pow,
            expiration,
            description: event.content.clone(),
        })
    }

    /// The event to sign with the identity key.
    pub fn to_unsigned(&self) -> UnsignedEvent {
        let mut tags = vec![
            tag(["d", self.identifier.as_str()]),
            tag(["p", &self.service.to_hex(), "", "service"]),
        ];
        tags.extend(
            self.relays
                .iter()
                .map(|relay| tag(["relay", relay.as_str()])),
        );
        tags.extend(
            self.methods
                .iter()
                .map(|method| tag(["method", method.name()])),
        );
        tags.extend(self.limits.iter().map(limit_tag));
        if let Some(min_vtxo) = self.min_vtxo {
            let value = Amount::Btc(min_vtxo).to_value_string();
            tags.push(tag(["min_vtxo", &value, "BTC"]));
        }
        if let Some(max_vtxos) = self.max_vtxos {
            tags.push(tag(["max_vtxos", &max_vtxos.to_string()]));
        }
        if let Some(currency) = self.currency {
            tags.push(tag(["currency", currency.code()]));
        }
        for (field, max_len) in [
            ("message", self.max_len_message),
            ("name", self.max_len_name),
        ] {
            if let Some(max_len) = max_len {
                tags.push(tag(["max_len", field, &max_len.to_string()]));
            }
        }
        if let Some(pow) = self.pow {
            tags.push(tag(["pow", &pow.to_string()]));
        }
        if let Some(expiration) = self.expiration {
            tags.push(tag(["expiration", &expiration.as_secs().to_string()]));
        }
        tags.push(tag(["alt", "Cheer endpoint"]));
        UnsignedEvent::new(
            self.identity,
            self.created_at,
            kind::ENDPOINT,
            tags,
            self.description.as_str(),
        )
    }

    /// The endpoint's address, `32842:<identity>:<d>`.
    pub fn coordinate(&self) -> Coordinate {
        Coordinate::new(kind::ENDPOINT, self.identity).identifier(self.identifier.as_str())
    }

    /// Expired once `now` is past the `expiration` (NIP-40).
    pub fn is_expired(&self, now: Timestamp) -> bool {
        self.expiration.is_some_and(|expiration| expiration < now)
    }

    /// Which Ark VTXOs count toward a request, with the defaults for tags
    /// left out.
    pub fn vtxo_limits(&self) -> VtxoLimits {
        VtxoLimits {
            min: self.min_vtxo.unwrap_or(VtxoLimits::DEFAULT_MIN),
            max: self.max_vtxos,
        }
    }

    /// Whether a request for `requested`, worth `sats`, passes every limit
    /// applying to `method` (see [`Limit::check`]), and for Ark, is at least
    /// `min_vtxo`. `rate_for` gives the rate for a limit's currency. `None`
    /// if some limit needs a rate it doesn't give and no limit fails.
    pub fn passes_limits(
        &self,
        method: Method,
        requested: &Amount,
        sats: Sats,
        rate_for: impl Fn(Currency) -> Option<Rate>,
    ) -> Option<bool> {
        // No Ark payment of less could count.
        if method == Method::Ark && sats < self.vtxo_limits().min {
            return Some(false);
        }
        let mut result = Some(true);
        for limit in self.limits.iter().filter(|limit| limit.applies_to(method)) {
            let rate = match limit.amount {
                Amount::Fiat(amount) => rate_for(amount.currency()),
                Amount::Btc(_) => None,
            };
            match limit.check(requested, sats, rate) {
                Some(true) => {}
                Some(false) => return Some(false),
                None => result = None,
            }
        }
        result
    }
}

/// Which Ark VTXOs count toward one request: none smaller than `min`, and
/// at most `max` of them, over all the request's payments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VtxoLimits {
    pub min: Sats,
    /// `None`: no limit.
    pub max: Option<u32>,
}

impl VtxoLimits {
    /// `min_vtxo` when an endpoint leaves it out: 330 sats, the dust limit
    /// for a Taproot output.
    pub const DEFAULT_MIN: Sats = Sats::new(330).unwrap();

    /// Whether an Ark VTXO of `sats` counts, when `counted` of the request's
    /// VTXOs already have.
    pub fn counts(&self, sats: Sats, counted: u32) -> bool {
        sats >= self.min && self.max.is_none_or(|max| counted < max)
    }
}

fn limit_tag(limit: &Limit) -> Tag {
    let name = match limit.kind {
        LimitKind::Min => "min",
        LimitKind::Max => "max",
    };
    let value = limit.amount.to_value_string();
    let denomination = limit.amount.denomination();
    match limit.method {
        Some(method) => tag([name, &value, denomination.code(), method.name()]),
        None => tag([name, &value, denomination.code()]),
    }
}

#[cfg(test)]
mod tests {
    use nostr::event::SignEvent;
    use nostr::key::Keys;

    use super::*;
    use crate::amount::FiatAmount;
    use crate::test_keys;

    fn sample(identity: &Keys, service: &Keys) -> Endpoint {
        let usd = Currency::from_code("USD").unwrap();
        Endpoint {
            identity: identity.public_key(),
            created_at: Timestamp::from_secs(1_761_068_000),
            identifier: String::new(),
            service: service.public_key(),
            relays: vec![RelayUrl::parse("wss://relay.example.com").unwrap()],
            methods: vec![Method::Lightning, Method::Ark],
            limits: vec![
                Limit {
                    kind: LimitKind::Min,
                    amount: Amount::Fiat(FiatAmount::parse("1.00", usd).unwrap()),
                    method: None,
                },
                Limit {
                    kind: LimitKind::Max,
                    amount: Amount::Btc(Sats::new(1_000_000).unwrap()),
                    method: Some(Method::Lightning),
                },
            ],
            min_vtxo: Some(Sats::new(1000).unwrap()),
            max_vtxos: Some(5),
            currency: Some(Denomination::Fiat(usd)),
            max_len_message: Some(255),
            max_len_name: Some(25),
            pow: Some(16),
            expiration: Some(Timestamp::from_secs(1_763_660_000)),
            description: "Cheers show up on stream!".to_owned(),
        }
    }

    /// Signs `endpoint` after replacing its tags with `tags`.
    fn with_tags(identity: &Keys, endpoint: &Endpoint, tags: Vec<Vec<&str>>) -> Event {
        let mut unsigned = endpoint.to_unsigned();
        unsigned.tags = nostr::event::Tags::from_list(tags.into_iter().map(tag).collect());
        identity.sign_event(unsigned).unwrap()
    }

    fn base_tags(service: &str) -> Vec<Vec<&str>> {
        vec![
            vec!["d", ""],
            vec!["p", service, "", "service"],
            vec!["relay", "wss://relay.example.com"],
            vec!["method", "lightning"],
        ]
    }

    #[test]
    fn round_trip() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let endpoint = sample(&identity, &service);
        let event = identity.sign_event(endpoint.to_unsigned()).unwrap();
        assert_eq!(Endpoint::from_event(&event), Ok(endpoint.clone()));
        let tags: Vec<_> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert_eq!(
            tags[1],
            ["p", &service.public_key().to_hex(), "", "service"]
        );
        assert!(tags.contains(&vec![
            "max".into(),
            "0.01000000".into(),
            "BTC".into(),
            "lightning".into()
        ]));
        assert!(tags.contains(&vec!["min_vtxo".into(), "0.00001000".into(), "BTC".into()]));
        assert!(tags.contains(&vec!["max_vtxos".into(), "5".into()]));
        assert_eq!(
            crate::tags::format_coordinate(&endpoint.coordinate()),
            format!("32842:{}:", identity.public_key().to_hex())
        );
    }

    #[test]
    fn rejects_bad_signature_and_kind() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let endpoint = sample(&identity, &service);
        let mut event = identity.sign_event(endpoint.to_unsigned()).unwrap();
        event.content.push('!');
        assert_eq!(Endpoint::from_event(&event), Err(Error::BadSignature));
        let mut unsigned = endpoint.to_unsigned();
        unsigned.kind = kind::STATUS;
        let event = identity.sign_event(unsigned).unwrap();
        assert_eq!(Endpoint::from_event(&event), Err(Error::WrongKind(12842)));
    }

    #[test]
    fn required_tags() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let endpoint = sample(&identity, &service);
        let service_hex = service.public_key().to_hex();
        let other_hex = identity.public_key().to_hex();

        let parse = |tags| Endpoint::from_event(&with_tags(&identity, &endpoint, tags));
        assert!(parse(base_tags(&service_hex)).is_ok());

        for (index, name) in [(0, "d"), (1, "p"), (2, "relay"), (3, "method")] {
            let mut tags = base_tags(&service_hex);
            tags.remove(index);
            assert_eq!(parse(tags), Err(Error::MissingTag(name)));
        }

        let mut tags = base_tags(&service_hex);
        tags.push(vec!["d", "other"]);
        assert_eq!(parse(tags), Err(Error::DuplicateTag("d")));

        let mut tags = base_tags(&service_hex);
        tags[0] = vec!["d", "a:b"];
        assert_eq!(parse(tags), Err(Error::MalformedTag("d")));

        let mut tags = base_tags(&service_hex);
        tags.push(vec!["p", &other_hex, "", "service"]);
        assert_eq!(parse(tags), Err(Error::DuplicateTag("p")));

        // A `p` tag without the marker isn't the service key.
        let mut tags = base_tags(&service_hex);
        tags[1] = vec!["p", &service_hex];
        assert_eq!(parse(tags), Err(Error::MissingTag("p")));
        let mut tags = base_tags(&service_hex);
        tags.push(vec!["p", &other_hex]);
        assert_eq!(parse(tags).unwrap().service, service.public_key());

        let mut tags = base_tags(&service_hex);
        tags[2] = vec!["relay", "https://relay.example.com"];
        assert_eq!(parse(tags), Err(Error::MalformedTag("relay")));
    }

    #[test]
    fn unknown_things_are_ignored() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let endpoint = sample(&identity, &service);
        let service_hex = service.public_key().to_hex();
        let parse = |tags| Endpoint::from_event(&with_tags(&identity, &endpoint, tags));

        let mut tags = base_tags(&service_hex);
        tags.extend([
            vec!["method", "bolt12"],
            vec!["max", "0.01000000", "BTC", "bolt12"],
            vec!["max_len", "comment", "10"],
            vec!["unknown", "tag"],
            vec!["relay", "wss://relay2.example.com", "extra"],
        ]);
        let parsed = parse(tags).unwrap();
        assert_eq!(parsed.methods, [Method::Lightning]);
        assert!(parsed.limits.is_empty());
        assert_eq!((parsed.max_len_message, parsed.max_len_name), (None, None));
        assert_eq!(parsed.relays.len(), 2);

        // Only unknown methods: valid, but no use to this crate.
        let mut tags = base_tags(&service_hex);
        tags[3] = vec!["method", "bolt12"];
        assert!(parse(tags).unwrap().methods.is_empty());
    }

    #[test]
    fn limits_and_other_tags() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let endpoint = sample(&identity, &service);
        let service_hex = service.public_key().to_hex();
        let parse = |extra: Vec<Vec<&str>>| {
            let mut tags = base_tags(&service_hex);
            tags.extend(extra);
            Endpoint::from_event(&with_tags(&identity, &endpoint, tags))
        };

        assert!(
            parse(vec![
                vec!["min", "1.00", "USD"],
                vec!["min", "1.00", "EUR"],
                vec!["min", "0.00001000", "BTC"],
                vec!["min", "0.00002000", "BTC", "ark"],
                vec!["max", "1.00", "USD"],
            ])
            .is_ok()
        );
        // Repeated limits are all kept, and each one applies.
        let parsed = parse(vec![
            vec!["min", "1.00", "USD"],
            vec!["min", "2.00", "USD"],
            vec!["max", "0.00100000", "BTC"],
            vec!["max", "0.00002000", "BTC"],
        ])
        .unwrap();
        assert_eq!(parsed.limits.len(), 4);
        let usd = Currency::from_code("USD").unwrap();
        let requested = |value| Amount::Fiat(FiatAmount::parse(value, usd).unwrap());
        let sats = |n| Sats::new(n).unwrap();
        let passes = |value, n| {
            parsed.passes_limits(Method::Lightning, &requested(value), sats(n), |_| None)
        };
        assert_eq!(passes("1.50", 1500), Some(false));
        assert_eq!(passes("2.00", 2000), Some(true));
        assert_eq!(passes("2.50", 2001), Some(false));
        assert_eq!(
            parse(vec![vec!["min", "1.", "USD"]]),
            Err(Error::MalformedTag("min"))
        );
        // Any three upper-case letters are a currency, listed in ISO 4217
        // or not.
        let parsed = parse(vec![vec!["min", "1.00", "ABC"], vec!["currency", "ABC"]]).unwrap();
        assert_eq!(parsed.limits.len(), 1);
        assert_eq!(parsed.currency, Denomination::parse("ABC").ok());
        assert_eq!(
            parse(vec![vec!["min", "1.00"]]),
            Err(Error::MalformedTag("min"))
        );
        // A repeated method is ignored.
        let parsed = parse(vec![vec!["method", "lightning"]]).unwrap();
        assert_eq!(parsed.methods, [Method::Lightning]);
        // `BTC` asks clients to show amounts in bitcoin.
        let parsed = parse(vec![vec!["currency", "BTC"]]).unwrap();
        assert_eq!(parsed.currency, Some(Denomination::Btc));
        assert_eq!(
            parse(vec![vec!["currency", "usd"]]),
            Err(Error::MalformedTag("currency"))
        );
        assert_eq!(
            parse(vec![
                vec!["max_len", "name", "5"],
                vec!["max_len", "name", "6"]
            ]),
            Err(Error::DuplicateTag("max_len"))
        );
        assert_eq!(
            parse(vec![vec!["max_len", "name", "-1"]]),
            Err(Error::MalformedTag("max_len"))
        );
        assert_eq!(
            parse(vec![vec!["pow", "256"]]),
            Err(Error::MalformedTag("pow"))
        );
        assert_eq!(
            parse(vec![vec!["pow", "16"], vec!["pow", "20"]]),
            Err(Error::DuplicateTag("pow"))
        );
        assert_eq!(
            parse(vec![vec!["expiration", "soon"]]),
            Err(Error::MalformedTag("expiration"))
        );
    }

    #[test]
    fn vtxo_limits() {
        let (identity, service) = (test_keys(1), test_keys(2));
        let endpoint = sample(&identity, &service);
        let service_hex = service.public_key().to_hex();
        let parse = |extra: Vec<Vec<&str>>| {
            let mut tags = base_tags(&service_hex);
            tags.extend(extra);
            Endpoint::from_event(&with_tags(&identity, &endpoint, tags))
        };
        let sats = |n| Sats::new(n).unwrap();

        // Absent: dust, and no cap.
        let parsed = parse(vec![]).unwrap();
        assert_eq!((parsed.min_vtxo, parsed.max_vtxos), (None, None));
        assert_eq!(
            parsed.vtxo_limits(),
            VtxoLimits {
                min: sats(330),
                max: None
            }
        );
        // Repeated: the highest floor and the lowest cap.
        let parsed = parse(vec![
            vec!["min_vtxo", "0.00001", "BTC"],
            vec!["min_vtxo", "0.00000500", "BTC"],
            vec!["max_vtxos", "5"],
            vec!["max_vtxos", "3"],
        ])
        .unwrap();
        assert_eq!(
            parsed.vtxo_limits(),
            VtxoLimits {
                min: sats(1000),
                max: Some(3)
            }
        );
        // A fiat floor is ignored.
        let parsed = parse(vec![vec!["min_vtxo", "1.00", "USD"]]).unwrap();
        assert_eq!(parsed.min_vtxo, None);
        for (tags, error) in [
            (
                vec![vec!["min_vtxo", "0.000000001", "BTC"]],
                Error::MalformedTag("min_vtxo"),
            ),
            (
                vec![vec!["min_vtxo", "0.00001"]],
                Error::MalformedTag("min_vtxo"),
            ),
            (
                vec![vec!["max_vtxos", "0"]],
                Error::MalformedTag("max_vtxos"),
            ),
            (
                vec![vec!["max_vtxos", "05"]],
                Error::MalformedTag("max_vtxos"),
            ),
        ] {
            assert_eq!(parse(tags), Err(error));
        }

        let limits = VtxoLimits {
            min: sats(1000),
            max: Some(2),
        };
        assert!(!limits.counts(sats(999), 0));
        assert!(limits.counts(sats(1000), 1));
        assert!(!limits.counts(sats(1000), 2));
        let uncapped = VtxoLimits {
            max: None,
            ..limits
        };
        assert!(uncapped.counts(sats(1000), u32::MAX));
    }

    #[test]
    fn expiry() {
        let endpoint = sample(&test_keys(1), &test_keys(2));
        let expiration = endpoint.expiration.unwrap();
        assert!(!endpoint.is_expired(expiration));
        assert!(endpoint.is_expired(expiration + 1));
        let forever = Endpoint {
            expiration: None,
            ..endpoint
        };
        assert!(!forever.is_expired(Timestamp::from_secs(u64::MAX)));
    }

    #[test]
    fn method_limits() {
        let endpoint = sample(&test_keys(1), &test_keys(2));
        let usd = Currency::from_code("USD").unwrap();
        let five_usd = Amount::Fiat(FiatAmount::parse("5.00", usd).unwrap());
        let no_rates = |_| None;
        let sats = |n| Sats::new(n).unwrap();
        // Min 1.00 USD for both; max 0.01 BTC for Lightning only.
        assert_eq!(
            endpoint.passes_limits(Method::Lightning, &five_usd, sats(4762), no_rates),
            Some(true)
        );
        assert_eq!(
            endpoint.passes_limits(Method::Lightning, &five_usd, sats(1_000_001), no_rates),
            Some(false)
        );
        assert_eq!(
            endpoint.passes_limits(Method::Ark, &five_usd, sats(1_000_001), no_rates),
            Some(true)
        );
        let point_five = Amount::Fiat(FiatAmount::parse("0.50", usd).unwrap());
        assert_eq!(
            endpoint.passes_limits(Method::Ark, &point_five, sats(476), no_rates),
            Some(false)
        );
        // A BTC request needs the USD rate for the USD minimum.
        let btc = Amount::Btc(sats(1000));
        assert_eq!(
            endpoint.passes_limits(Method::Ark, &btc, sats(1000), no_rates),
            None
        );
        let rate = |_| Some(Rate::parse("100000").unwrap());
        assert_eq!(
            endpoint.passes_limits(Method::Ark, &btc, sats(1000), rate),
            Some(true)
        );
        assert_eq!(
            endpoint.passes_limits(Method::Ark, &btc, sats(999), rate),
            Some(false)
        );
        // No Ark below `min_vtxo` (1,000 sats), whatever the other limits.
        let small = Amount::Btc(sats(999));
        assert_eq!(
            endpoint.passes_limits(Method::Ark, &small, sats(999), rate),
            Some(false)
        );
        assert_eq!(
            endpoint.passes_limits(Method::Lightning, &small, sats(999), rate),
            Some(false),
            "below the 1.00 USD minimum"
        );
        // A failing limit wins over one that can't be checked.
        assert_eq!(
            endpoint.passes_limits(Method::Lightning, &btc, sats(1_000_001), no_rates),
            Some(false)
        );
    }
}
