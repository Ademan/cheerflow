//! Cheer links (`cheerflow-spa.md` §2.1): `?e=<naddr>`, optionally with
//! `&live=<naddr>`, at whatever address the page is hosted.

use cheerflow_proto::kind;
use nostr::key::PublicKey;
use nostr::nips::nip01::Coordinate;
use nostr::nips::nip19::{FromBech32, Nip19, Nip19Coordinate};
use nostr::types::RelayUrl;

/// What a cheer link names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub target: Target,
    /// The live event the viewer is cheering from (`live=`), with its relay
    /// hints.
    pub live: Option<Nip19Coordinate>,
}

/// Which endpoint a link names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// An endpoint by its address (`e=<naddr>`).
    Endpoint(Nip19Coordinate),
    /// A streamer's default endpoint (`d` = `""`), by their key
    /// (`e=<nprofile>`, or `<npub>`, which has no relay hints).
    Default {
        identity: PublicKey,
        relays: Vec<RelayUrl>,
    },
    /// The endpoint the live event (`live=`, with no `e=`) refers to.
    FromLive,
}

/// Why a link can't be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Neither `e=` nor `live=`.
    Missing,
    /// `e=` isn't an endpoint naddr, an nprofile or an npub.
    BadEndpoint,
    /// `live=` isn't the naddr of a live event.
    BadLive,
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LinkError::Missing => "this link names no streamer",
            LinkError::BadEndpoint => "this link's streamer address is malformed",
            LinkError::BadLive => "this link's live event address is malformed",
        })
    }
}

impl std::error::Error for LinkError {}

impl Link {
    /// Reads a link's query string, with or without its leading `?`.
    /// Unknown parameters are ignored; the first of a repeated one counts.
    pub fn parse(query: &str) -> Result<Link, LinkError> {
        let query = query.strip_prefix('?').unwrap_or(query);
        let param = |name: &str| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.trim())
                .filter(|value| !value.is_empty())
        };
        let live = param("live")
            .map(|value| match Nip19Coordinate::from_bech32(value) {
                Ok(naddr) if naddr.kind == kind::LIVE_EVENT => Ok(naddr),
                _ => Err(LinkError::BadLive),
            })
            .transpose()?;
        let target = match param("e") {
            Some(value) => match Nip19::from_bech32(value).map_err(|_| LinkError::BadEndpoint)? {
                Nip19::Coordinate(naddr) if naddr.kind == kind::ENDPOINT => Target::Endpoint(naddr),
                Nip19::Profile(profile) => Target::Default {
                    identity: profile.public_key,
                    relays: profile.relays,
                },
                Nip19::Pubkey(identity) => Target::Default {
                    identity,
                    relays: Vec::new(),
                },
                _ => return Err(LinkError::BadEndpoint),
            },
            None if live.is_some() => Target::FromLive,
            None => return Err(LinkError::Missing),
        };
        Ok(Link { target, live })
    }

    /// The live event's coordinate, if the link names one.
    pub fn live_event(&self) -> Option<&Coordinate> {
        self.live.as_ref().map(|naddr| &naddr.coordinate)
    }
}

#[cfg(test)]
mod tests {
    use nostr::nips::nip19::{Nip19Profile, ToBech32};

    use super::*;
    use crate::test_keys;

    fn naddr(kind: nostr::event::Kind, d: &str) -> String {
        let coordinate = Coordinate::new(kind, test_keys(1).public_key()).identifier(d);
        let relay = RelayUrl::parse("wss://relay.example").unwrap();
        Nip19Coordinate::new(coordinate, [relay])
            .to_bech32()
            .unwrap()
    }

    #[test]
    fn reads_an_endpoint_and_a_live_event() {
        let e = naddr(kind::ENDPOINT, "main");
        let live = naddr(kind::LIVE_EVENT, "stream");
        let link = Link::parse(&format!("?e={e}&x=1&live={live}")).unwrap();
        let Target::Endpoint(endpoint) = &link.target else {
            panic!("{link:?}")
        };
        assert_eq!(endpoint.identifier, "main");
        assert_eq!(endpoint.relays.len(), 1);
        assert_eq!(link.live_event().unwrap().identifier, "stream");
    }

    #[test]
    fn reads_a_streamer_key_as_their_default_endpoint() {
        let identity = test_keys(1).public_key();
        let relay = RelayUrl::parse("wss://relay.example").unwrap();
        let nprofile = Nip19Profile::new(identity, [relay.clone()])
            .to_bech32()
            .unwrap();
        assert_eq!(
            Link::parse(&format!("e={nprofile}")).unwrap().target,
            Target::Default {
                identity,
                relays: vec![relay]
            }
        );
        let npub = identity.to_bech32().unwrap();
        assert_eq!(
            Link::parse(&format!("e={npub}")).unwrap().target,
            Target::Default {
                identity,
                relays: Vec::new()
            }
        );
    }

    #[test]
    fn a_live_event_alone_names_its_endpoint() {
        let live = naddr(kind::LIVE_EVENT, "stream");
        assert_eq!(
            Link::parse(&format!("live={live}")).unwrap().target,
            Target::FromLive
        );
    }

    #[test]
    fn refuses_what_it_cant_use() {
        assert_eq!(Link::parse(""), Err(LinkError::Missing));
        assert_eq!(Link::parse("?e="), Err(LinkError::Missing));
        assert_eq!(Link::parse("e=nonsense"), Err(LinkError::BadEndpoint));
        let live = naddr(kind::LIVE_EVENT, "stream");
        assert_eq!(
            Link::parse(&format!("e={live}")),
            Err(LinkError::BadEndpoint),
            "a live event isn't an endpoint"
        );
        let e = naddr(kind::ENDPOINT, "main");
        assert_eq!(
            Link::parse(&format!("e={e}&live={e}")),
            Err(LinkError::BadLive)
        );
    }
}
