//! The cheer status (`kind:12842`), signed by the service key.

use nostr::event::{Event, UnsignedEvent};
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::error::Error;
use crate::kind;
use crate::tags::{TagList, tag};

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
    /// Required when accepting.
    pub expiration: Option<Timestamp>,
}

impl Status {
    pub fn accepting(service: PublicKey, created_at: Timestamp, expiration: Timestamp) -> Status {
        Status {
            service,
            created_at,
            state: State::Accepting,
            expiration: Some(expiration),
        }
    }

    pub fn paused(service: PublicKey, created_at: Timestamp) -> Status {
        Status {
            service,
            created_at,
            state: State::Paused,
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
        let now = Timestamp::from_secs(1_761_068_700);
        for status in [
            Status::accepting(service.public_key(), now, now + 900),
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
        // `a` tags have no meaning here, so they are ignored like any other
        // unknown tag.
        assert!(parse(vec![t(&["state", "paused"]), t(&["a", "nonsense"])]).is_ok());
    }

    #[test]
    fn accepting() {
        let service = test_keys(2).public_key();
        let now = Timestamp::from_secs(1_761_068_700);
        let status = Status::accepting(service, now, now + 900);
        assert!(status.is_accepting(now));
        assert!(status.is_accepting(now + 900));
        assert!(!status.is_accepting(now + 901));
        assert!(!Status::paused(service, now).is_accepting(now));
    }
}
