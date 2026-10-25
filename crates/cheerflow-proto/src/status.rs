//! The cheer status (`kind:12842`), signed by the service key.

use nostr::event::{Event, UnsignedEvent};
use nostr::key::PublicKey;
use nostr::nips::nip01::Coordinate;
use nostr::types::Timestamp;

use crate::error::Error;
use crate::kind;
use crate::tags::{TagList, format_coordinate, tag};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    Accepting,
    Paused,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// The service key: the event's author.
    pub service: PublicKey,
    pub created_at: Timestamp,
    pub state: State,
    /// Live events (`kind:30311`) in progress for the recipient. `a` tags of
    /// other kinds are ignored.
    pub live_events: Vec<Coordinate>,
    /// Required when accepting.
    pub expiration: Option<Timestamp>,
}

impl Status {
    pub fn accepting(
        service: PublicKey,
        created_at: Timestamp,
        live_events: Vec<Coordinate>,
        expiration: Timestamp,
    ) -> Status {
        Status {
            service,
            created_at,
            state: State::Accepting,
            live_events,
            expiration: Some(expiration),
        }
    }

    pub fn paused(service: PublicKey, created_at: Timestamp) -> Status {
        Status {
            service,
            created_at,
            state: State::Paused,
            live_events: Vec::new(),
            expiration: None,
        }
    }

    /// Parses and verifies a status event. An unknown `state` is malformed;
    /// either way, a client treats a status it can't parse as "probably not
    /// accepting".
    pub fn from_event(event: &Event) -> Result<Status, Error> {
        if event.kind != kind::STATUS {
            return Err(Error::WrongKind(event.kind.as_u16()));
        }
        event.verify().map_err(|_| Error::BadSignature)?;
        let tags = TagList::new(&event.tags);

        let state = tags.one("state")?;
        let state = match state.get(1)? {
            "accepting" => State::Accepting,
            "paused" => State::Paused,
            _ => return Err(state.malformed()),
        };
        let mut live_events = Vec::new();
        for a in tags.all("a") {
            let coordinate = a.coordinate(1)?;
            if coordinate.kind == kind::LIVE_EVENT {
                live_events.push(coordinate);
            }
        }
        let expiration = tags
            .optional("expiration")?
            .map(|expiration| expiration.timestamp(1))
            .transpose()?;
        if state == State::Accepting && expiration.is_none() {
            return Err(Error::MissingTag("expiration"));
        }

        Ok(Status {
            service: event.pubkey,
            created_at: event.created_at,
            state,
            live_events,
            expiration,
        })
    }

    /// The event to sign with the service key.
    pub fn to_unsigned(&self) -> UnsignedEvent {
        let state = match self.state {
            State::Accepting => "accepting",
            State::Paused => "paused",
        };
        let mut tags = vec![tag(["state", state])];
        tags.extend(
            self.live_events
                .iter()
                .map(|coordinate| tag(["a".to_owned(), format_coordinate(coordinate)])),
        );
        if let Some(expiration) = self.expiration {
            tags.push(tag(["expiration", &expiration.as_secs().to_string()]));
        }
        tags.push(tag(["alt", "Cheer status"]));
        UnsignedEvent::new(self.service, self.created_at, kind::STATUS, tags, "")
    }

    /// Accepting, with an `expiration` that hasn't passed. Anything else
    /// (paused, expired, or no status at all) means "probably not accepting".
    pub fn is_accepting(&self, now: Timestamp) -> bool {
        self.state == State::Accepting
            && self.expiration.is_some_and(|expiration| now <= expiration)
    }
}

#[cfg(test)]
mod tests {
    use nostr::event::{SignEvent, Tags};

    use super::*;
    use crate::test_keys;

    #[test]
    fn round_trips() {
        let service = test_keys(2);
        let live =
            Coordinate::new(kind::LIVE_EVENT, test_keys(1).public_key()).identifier("stream");
        let now = Timestamp::from_secs(1_761_068_700);
        for status in [
            Status::accepting(service.public_key(), now, vec![live.clone()], now + 900),
            Status::paused(service.public_key(), now),
        ] {
            let event = service.sign_event(status.to_unsigned()).unwrap();
            assert_eq!(Status::from_event(&event), Ok(status));
        }
    }

    #[test]
    fn rules() {
        let service = test_keys(2);
        let now = Timestamp::from_secs(1_761_068_700);
        let parse = |tags: Vec<Vec<String>>| {
            let mut unsigned = Status::paused(service.public_key(), now).to_unsigned();
            unsigned.tags = Tags::from_list(tags.into_iter().map(tag).collect());
            Status::from_event(&service.sign_event(unsigned).unwrap())
        };
        let t = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();

        assert_eq!(
            parse(vec![t(&["state", "accepting"])]),
            Err(Error::MissingTag("expiration"))
        );
        assert_eq!(
            parse(vec![t(&["state", "busy"])]),
            Err(Error::MalformedTag("state"))
        );
        assert_eq!(parse(vec![]), Err(Error::MissingTag("state")));
        assert_eq!(
            parse(vec![t(&["state", "paused"]), t(&["state", "paused"])]),
            Err(Error::DuplicateTag("state"))
        );
        // A paused status may carry an expiration (it SHOULD NOT).
        assert!(parse(vec![t(&["state", "paused"]), t(&["expiration", "1"])]).is_ok());
        // `a` tags of other kinds are ignored.
        let other = format!("30023:{}:post", test_keys(1).public_key().to_hex());
        let parsed = parse(vec![t(&["state", "paused"]), t(&["a", &other])]).unwrap();
        assert!(parsed.live_events.is_empty());
        assert_eq!(
            parse(vec![t(&["state", "paused"]), t(&["a", "nonsense"])]),
            Err(Error::MalformedTag("a"))
        );
    }

    #[test]
    fn accepting() {
        let service = test_keys(2).public_key();
        let now = Timestamp::from_secs(1_761_068_700);
        let status = Status::accepting(service, now, Vec::new(), now + 900);
        assert!(status.is_accepting(now));
        assert!(status.is_accepting(now + 900));
        assert!(!status.is_accepting(now + 901));
        assert!(!Status::paused(service, now).is_accepting(now));
    }
}
