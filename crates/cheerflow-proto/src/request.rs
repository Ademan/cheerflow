//! The cheer request (`kind:2842`): a rumor from the payer key to the
//! service key.

use nostr::event::{EventId, UnsignedEvent};
use nostr::key::PublicKey;
use nostr::nips::nip01::Coordinate;
use nostr::types::Timestamp;

use crate::amount::Amount;
use crate::endpoint::Endpoint;
use crate::error::Error;
use crate::kind;
use crate::tags::{TagList, at_most_one, format_coordinate, tag};

/// How far a request's `created_at` may be from the service's clock, in
/// seconds.
pub const MAX_CLOCK_DIFFERENCE: u64 = 5 * 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The payer key: the seal's author.
    pub payer: PublicKey,
    pub created_at: Timestamp,
    /// The service key (`p`).
    pub service: PublicKey,
    /// The endpoint the request is made against (`a`, kind 32842).
    pub endpoint: Coordinate,
    /// The key to wrap replies to (`reply`).
    pub reply_key: PublicKey,
    pub amount: Amount,
    pub name: Option<String>,
    /// The live event the payer is cheering from (`a`, kind 30311).
    pub live_event: Option<Coordinate>,
    /// `content`.
    pub message: String,
}

/// A request as received, with the id the receiver computed for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceivedRequest {
    /// The request id: the rumor's id, computed from the rumor as received.
    pub id: EventId,
    pub request: Request,
}

/// Where replies to a request go, and what they must name: everything a
/// service needs to reply, even to a request it can't otherwise parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplyTarget {
    /// The request id, for the reply's `e` tag.
    pub request: EventId,
    /// The payer key, for the reply's `p` tag.
    pub payer: PublicKey,
    /// The key to wrap replies to.
    pub reply_key: PublicKey,
    /// The service key the request is for (its `p` tag).
    pub service: PublicKey,
}

impl ReplyTarget {
    /// Reads just what's needed to reply to a request rumor, whose `pubkey`
    /// is the seal's author. A service sends nothing back if this fails or
    /// `service` isn't its key, and otherwise replies to every request,
    /// valid or not, through the target.
    pub fn from_rumor(rumor: &UnsignedEvent) -> Result<ReplyTarget, Error> {
        if rumor.kind != kind::REQUEST {
            return Err(Error::WrongKind(rumor.kind.as_u16()));
        }
        let tags = TagList::new(&rumor.tags);
        let reply_key = tags.one("reply")?.public_key(1)?;
        Ok(ReplyTarget {
            request: rumor.compute_id(),
            payer: rumor.pubkey,
            reply_key,
            service: tags.one("p")?.public_key(1)?,
        })
    }
}

impl ReceivedRequest {
    pub fn reply_target(&self) -> ReplyTarget {
        ReplyTarget {
            request: self.id,
            payer: self.request.payer,
            reply_key: self.request.reply_key,
            service: self.request.service,
        }
    }
}

impl Request {
    /// Parses a request rumor whose `pubkey` is the seal's author; see
    /// [`crate::wrap`], which checks that. The request id is computed from
    /// the rumor; any `id` field it carries is ignored.
    ///
    /// A service reads the [`ReplyTarget`] first. If that succeeds and this
    /// fails, [`Error::AmountOutOfRange`] means replying
    /// `amount_out_of_range`, and any other error means replying `invalid`.
    /// Whether the currency is supported is the service's decision: it
    /// replies `unsupported_currency` to one it has no rate for.
    pub fn from_rumor(rumor: &UnsignedEvent) -> Result<ReceivedRequest, Error> {
        let target = ReplyTarget::from_rumor(rumor)?;
        let tags = TagList::new(&rumor.tags);

        let (endpoint, live_event) = coordinates(&tags)?;

        let amount = tags.one("amount")?.amount(1)?;
        if amount.is_zero() {
            return Err(Error::AmountOutOfRange("amount"));
        }
        let name = tags.optional("name")?.map(|name| name.get(1)).transpose()?;

        Ok(ReceivedRequest {
            id: target.request,
            request: Request {
                payer: rumor.pubkey,
                created_at: rumor.created_at,
                service: target.service,
                endpoint,
                reply_key: target.reply_key,
                amount,
                name: name.map(str::to_owned),
                live_event,
                message: rumor.content.clone(),
            },
        })
    }

    /// Reads just the endpoint a request rumor names, so a service can
    /// check it before the rest of the request. Fails exactly when
    /// [`Request::from_rumor`] fails on the `a` tags, which it reads first.
    pub fn endpoint_of(rumor: &UnsignedEvent) -> Result<Coordinate, Error> {
        coordinates(&TagList::new(&rumor.tags)).map(|(endpoint, _)| endpoint)
    }

    /// The rumor to seal with the payer key.
    pub fn to_rumor(&self) -> UnsignedEvent {
        let mut tags = vec![
            tag(["p", &self.service.to_hex()]),
            tag(["a".to_owned(), format_coordinate(&self.endpoint)]),
            tag(["reply", &self.reply_key.to_hex()]),
            tag([
                "amount",
                &self.amount.to_value_string(),
                self.amount.denomination().code(),
            ]),
        ];
        if let Some(name) = &self.name {
            tags.push(tag(["name", name.as_str()]));
        }
        if let Some(live_event) = &self.live_event {
            tags.push(tag(["a".to_owned(), format_coordinate(live_event)]));
        }
        let mut rumor = UnsignedEvent::new(
            self.payer,
            self.created_at,
            kind::REQUEST,
            tags,
            self.message.as_str(),
        );
        rumor.ensure_id();
        rumor
    }

    /// Whether `created_at` is within 5 minutes of `now`, either way. A
    /// service SHOULD ignore requests that aren't.
    pub fn is_timely(&self, now: Timestamp) -> bool {
        self.created_at.as_secs().abs_diff(now.as_secs()) <= MAX_CLOCK_DIFFERENCE
    }

    /// The service's checks against the endpoint the request names, other
    /// than expiry: the endpoint is the one named, and names this service key.
    /// Also `max_len`, which a service MAY enforce. Lengths are in Unicode
    /// code points.
    pub fn check_endpoint(&self, endpoint: &Endpoint) -> Result<(), Error> {
        if endpoint.coordinate() != self.endpoint {
            return Err(Error::Invalid("not the endpoint the request names"));
        }
        if endpoint.service != self.service {
            return Err(Error::Invalid("the endpoint doesn't name this service key"));
        }
        let too_long = |text: &str, max_len: Option<u32>| {
            max_len.is_some_and(|max| text.chars().count() > max as usize)
        };
        if too_long(&self.message, endpoint.max_len_message)
            || self
                .name
                .as_deref()
                .is_some_and(|name| too_long(name, endpoint.max_len_name))
        {
            return Err(Error::Invalid("the name or message is too long"));
        }
        Ok(())
    }
}

/// The endpoint (required) and live event (optional) a request names.
fn coordinates(tags: &TagList<'_>) -> Result<(Coordinate, Option<Coordinate>), Error> {
    let coordinates = tags
        .all("a")
        .map(|a| a.coordinate(1))
        .collect::<Result<Vec<_>, _>>()?;
    let of_kind = |kind| coordinates.iter().filter(move |c| c.kind == kind).cloned();
    let endpoint = at_most_one("a", of_kind(kind::ENDPOINT))?.ok_or(Error::MissingTag("a"))?;
    let live_event = at_most_one("a", of_kind(kind::LIVE_EVENT))?;
    Ok((endpoint, live_event))
}

#[cfg(test)]
mod tests {
    use nostr::event::Tags;

    use super::*;
    use crate::amount::FiatAmount;
    use crate::currency::Currency;
    use crate::test_keys;

    fn sample() -> Request {
        let usd = Currency::from_code("USD").unwrap();
        Request {
            payer: test_keys(3).public_key(),
            created_at: Timestamp::from_secs(1_761_068_700),
            service: test_keys(2).public_key(),
            endpoint: Coordinate::new(kind::ENDPOINT, test_keys(1).public_key()),
            reply_key: test_keys(4).public_key(),
            amount: Amount::Fiat(FiatAmount::parse("5.00", usd).unwrap()),
            name: Some("SuchAndSuch".to_owned()),
            live_event: Some(
                Coordinate::new(kind::LIVE_EVENT, test_keys(1).public_key()).identifier("live"),
            ),
            message: "Great stream!".to_owned(),
        }
    }

    fn with_tags(tags: Vec<Vec<String>>) -> Result<ReceivedRequest, Error> {
        let mut rumor = sample().to_rumor();
        rumor.tags = Tags::from_list(tags.into_iter().map(tag).collect());
        Request::from_rumor(&rumor)
    }

    fn base_tags() -> Vec<Vec<String>> {
        let request = sample();
        let strings = |values: &[&str]| values.iter().map(|v| v.to_string()).collect();
        vec![
            strings(&["p", &request.service.to_hex()]),
            strings(&["a", &format_coordinate(&request.endpoint)]),
            strings(&["reply", &request.reply_key.to_hex()]),
            strings(&["amount", "5.00", "USD"]),
        ]
    }

    #[test]
    fn round_trip() {
        let request = sample();
        let rumor = request.to_rumor();
        let received = Request::from_rumor(&rumor).unwrap();
        assert_eq!(received.request, request);
        assert_eq!(Some(received.id), rumor.id);
    }

    #[test]
    fn id_is_computed() {
        let mut rumor = sample().to_rumor();
        let real = rumor.id.unwrap();
        rumor.id = Some(EventId::from_byte_array([0; 32]));
        assert_eq!(Request::from_rumor(&rumor).unwrap().id, real);
    }

    #[test]
    fn rules() {
        assert!(with_tags(base_tags()).is_ok());
        for (index, name) in [(0, "p"), (1, "a"), (2, "reply"), (3, "amount")] {
            let mut tags = base_tags();
            tags.remove(index);
            assert_eq!(with_tags(tags), Err(Error::MissingTag(name)));
        }
        // The reply key may be the payer key: with a fresh payer key, that
        // leaks nothing.
        let mut tags = base_tags();
        tags[2][1] = sample().payer.to_hex();
        assert_eq!(with_tags(tags).unwrap().request.reply_key, sample().payer);

        let mut tags = base_tags();
        tags[2][1] = "nonsense".to_owned();
        assert_eq!(with_tags(tags), Err(Error::MalformedTag("reply")));

        let mut tags = base_tags();
        tags[3][1] = "0.00".to_owned();
        assert_eq!(with_tags(tags), Err(Error::AmountOutOfRange("amount")));

        let mut tags = base_tags();
        tags[3] = vec!["amount".into(), "5.00".into(), "ABC".into()];
        assert!(with_tags(tags).is_ok());

        let mut tags = base_tags();
        tags[3] = vec!["amount".into(), "21000000.00000001".into(), "BTC".into()];
        assert_eq!(with_tags(tags), Err(Error::AmountOutOfRange("amount")));

        let mut tags = base_tags();
        tags[3][1] = "5.".to_owned();
        assert_eq!(with_tags(tags), Err(Error::MalformedTag("amount")));

        // A second endpoint, or a second live event, is a duplicate; other
        // kinds are ignored.
        let mut tags = base_tags();
        tags.push(tags[1].clone());
        assert_eq!(with_tags(tags), Err(Error::DuplicateTag("a")));
        let live = format_coordinate(sample().live_event.as_ref().unwrap());
        let mut tags = base_tags();
        tags.push(vec!["a".into(), live.clone()]);
        tags.push(vec!["a".into(), live]);
        assert_eq!(with_tags(tags), Err(Error::DuplicateTag("a")));
        let mut tags = base_tags();
        tags.push(vec![
            "a".into(),
            format!("30023:{}:post", sample().payer.to_hex()),
        ]);
        tags.push(vec!["unknown".into()]);
        assert!(with_tags(tags).is_ok());

        let mut tags = base_tags();
        tags.push(vec!["name".into(), "a".into()]);
        tags.push(vec!["name".into(), "b".into()]);
        assert_eq!(with_tags(tags), Err(Error::DuplicateTag("name")));

        let mut rumor = sample().to_rumor();
        rumor.kind = kind::REPLY;
        assert_eq!(Request::from_rumor(&rumor), Err(Error::WrongKind(2843)));
    }

    #[test]
    fn reply_target_survives_other_errors() {
        let mut tags = base_tags();
        tags[3][1] = "5.".to_owned();
        let mut rumor = sample().to_rumor();
        rumor.tags = Tags::from_list(tags.into_iter().map(tag).collect());
        assert!(Request::from_rumor(&rumor).is_err());
        let target = ReplyTarget::from_rumor(&rumor).unwrap();
        assert_eq!(target.request, rumor.compute_id());
        assert_eq!(target.payer, sample().payer);
        assert_eq!(target.reply_key, sample().reply_key);
        assert_eq!(target.service, sample().service);

        let received = Request::from_rumor(&sample().to_rumor()).unwrap();
        assert_eq!(
            received.reply_target(),
            ReplyTarget::from_rumor(&sample().to_rumor()).unwrap()
        );
    }

    #[test]
    fn endpoint_survives_amount_errors() {
        let mut tags = base_tags();
        tags[3][1] = "0.00".to_owned();
        let mut rumor = sample().to_rumor();
        rumor.tags = Tags::from_list(tags.into_iter().map(tag).collect());
        assert_eq!(
            Request::from_rumor(&rumor),
            Err(Error::AmountOutOfRange("amount"))
        );
        assert_eq!(Request::endpoint_of(&rumor), Ok(sample().endpoint));

        let mut tags = base_tags();
        tags.remove(1);
        let mut rumor = sample().to_rumor();
        rumor.tags = Tags::from_list(tags.into_iter().map(tag).collect());
        assert_eq!(Request::endpoint_of(&rumor), Err(Error::MissingTag("a")));
    }

    #[test]
    fn timeliness() {
        let request = sample();
        let at = request.created_at;
        assert!(request.is_timely(at + 300) && request.is_timely(at - 300));
        assert!(!request.is_timely(at + 301) && !request.is_timely(at - 301));
    }

    #[test]
    fn endpoint_checks() {
        let request = sample();
        let mut endpoint = Endpoint {
            identity: test_keys(1).public_key(),
            created_at: request.created_at,
            identifier: String::new(),
            service: request.service,
            relays: Vec::new(),
            methods: Vec::new(),
            limits: Vec::new(),
            currency: None,
            min_vtxo: None,
            max_vtxos: None,
            max_len_message: Some(13),
            max_len_name: Some(11),
            pow: None,
            expiration: None,
            description: String::new(),
        };
        assert_eq!(request.check_endpoint(&endpoint), Ok(()));
        // Code points, not bytes.
        let accented = Request {
            message: "é".repeat(13),
            ..request.clone()
        };
        assert_eq!(accented.check_endpoint(&endpoint), Ok(()));
        let long = Request {
            message: "Great stream!!".to_owned(),
            ..request.clone()
        };
        assert!(long.check_endpoint(&endpoint).is_err());
        endpoint.max_len_name = Some(10);
        assert!(request.check_endpoint(&endpoint).is_err());
        endpoint.max_len_name = None;
        endpoint.service = test_keys(5).public_key();
        assert!(request.check_endpoint(&endpoint).is_err());
        endpoint.service = request.service;
        endpoint.identifier = "other".to_owned();
        assert!(request.check_endpoint(&endpoint).is_err());
    }
}
