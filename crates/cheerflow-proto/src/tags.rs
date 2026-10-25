//! Reading and writing tags strictly: required tags must appear exactly once
//! and be well formed, unknown tags are ignored, and so are extra trailing
//! values in known ones.

use nostr::event::{EventId, Kind, Tag};
use nostr::key::PublicKey;
use nostr::nips::nip01::Coordinate;
use nostr::types::Timestamp;

use crate::amount::Amount;
use crate::error::Error;

/// The tags of one event, looked up by name.
#[derive(Clone, Copy)]
pub(crate) struct TagList<'a>(&'a [Tag]);

impl<'a> TagList<'a> {
    pub(crate) fn new(tags: &'a [Tag]) -> TagList<'a> {
        TagList(tags)
    }

    /// Every tag named `name`, as its values (the name is element 0).
    pub(crate) fn all(self, name: &'static str) -> impl Iterator<Item = Values<'a>> {
        self.0
            .iter()
            .map(Tag::as_slice)
            .filter(move |tag| tag[0] == name)
            .map(move |tag| Values { name, tag })
    }

    /// The tag named `name`, which must appear exactly once.
    pub(crate) fn one(self, name: &'static str) -> Result<Values<'a>, Error> {
        self.optional(name)?.ok_or(Error::MissingTag(name))
    }

    /// The tag named `name`, which may appear at most once.
    pub(crate) fn optional(self, name: &'static str) -> Result<Option<Values<'a>>, Error> {
        at_most_one(name, self.all(name))
    }
}

/// The only item of `items`, if any; more than one is a duplicate `name`.
pub(crate) fn at_most_one<T>(
    name: &'static str,
    mut items: impl Iterator<Item = T>,
) -> Result<Option<T>, Error> {
    let first = items.next();
    match items.next() {
        Some(_) => Err(Error::DuplicateTag(name)),
        None => Ok(first),
    }
}

/// One tag's values, for parsing; errors name the tag.
#[derive(Clone, Copy)]
pub(crate) struct Values<'a> {
    name: &'static str,
    tag: &'a [String],
}

impl<'a> Values<'a> {
    /// Value `index`, counting the tag's name as 0.
    pub(crate) fn get(self, index: usize) -> Result<&'a str, Error> {
        self.tag
            .get(index)
            .map(String::as_str)
            .ok_or(self.malformed())
    }

    /// Value `index`, if present.
    pub(crate) fn get_optional(self, index: usize) -> Option<&'a str> {
        self.tag.get(index).map(String::as_str)
    }

    pub(crate) fn malformed(self) -> Error {
        Error::MalformedTag(self.name)
    }

    pub(crate) fn public_key(self, index: usize) -> Result<PublicKey, Error> {
        parse_public_key(self.get(index)?).ok_or(self.malformed())
    }

    pub(crate) fn event_id(self, index: usize) -> Result<EventId, Error> {
        let value = self.get(index)?;
        if !is_lower_hex(value, 64) {
            return Err(self.malformed());
        }
        EventId::from_hex(value).map_err(|_| self.malformed())
    }

    pub(crate) fn coordinate(self, index: usize) -> Result<Coordinate, Error> {
        parse_coordinate(self.get(index)?).ok_or(self.malformed())
    }

    pub(crate) fn timestamp(self, index: usize) -> Result<Timestamp, Error> {
        self.uint(index).map(Timestamp::from_secs)
    }

    /// A canonical decimal integer: digits only, no leading zeros.
    pub(crate) fn uint<T: TryFrom<u64>>(self, index: usize) -> Result<T, Error> {
        parse_uint(self.get(index)?)
            .and_then(|n| T::try_from(n).ok())
            .ok_or(self.malformed())
    }

    /// An amount as values `index` (the value) and `index + 1` (the
    /// denomination).
    pub(crate) fn amount(self, index: usize) -> Result<Amount, Error> {
        Amount::parse(self.get(index)?, self.get(index + 1)?)
            .map_err(|e| Error::amount(self.name, e))
    }
}

/// Exactly `len` lower-case hex digits, the only spelling NIP-01 allows.
pub(crate) fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A public key as NIP-01 writes it: 64 lower-case hex digits, which must
/// be the x coordinate of a point on the curve.
pub(crate) fn parse_public_key(value: &str) -> Option<PublicKey> {
    if !is_lower_hex(value, 64) {
        return None;
    }
    let key = PublicKey::from_hex(value).ok()?;
    key.xonly().ok()?;
    Some(key)
}

fn parse_uint(value: &str) -> Option<u64> {
    let canonical = !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && (value == "0" || !value.starts_with('0'));
    if canonical { value.parse().ok() } else { None }
}

/// `<kind>:<pubkey>:<d>`, where `<d>` is everything after the second colon.
pub(crate) fn parse_coordinate(value: &str) -> Option<Coordinate> {
    let mut parts = value.splitn(3, ':');
    let kind = parse_uint(parts.next()?).and_then(|k| u16::try_from(k).ok())?;
    let public_key = parse_public_key(parts.next()?)?;
    let identifier = parts.next()?;
    Some(Coordinate::new(Kind::from_u16(kind), public_key).identifier(identifier))
}

pub(crate) fn format_coordinate(coordinate: &Coordinate) -> String {
    format!(
        "{}:{}:{}",
        coordinate.kind.as_u16(),
        coordinate.public_key.to_hex(),
        coordinate.identifier
    )
}

/// Builds a tag from its name and values.
pub(crate) fn tag<I, S>(values: I) -> Tag
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    Tag::parse(values).expect("a tag always has a name")
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    #[test]
    fn public_keys() {
        assert!(parse_public_key(KEY).is_some());
        assert!(parse_public_key(&KEY.to_uppercase()).is_none());
        assert!(parse_public_key(&KEY[1..]).is_none());
        assert!(parse_public_key(&format!("{KEY}00")).is_none());
        // x = 5 isn't on the curve.
        let off_curve = format!("{:064x}", 5);
        assert!(parse_public_key(&off_curve).is_none());
    }

    #[test]
    fn coordinates() {
        let coordinate = parse_coordinate(&format!("32842:{KEY}:")).unwrap();
        assert_eq!(coordinate.kind, Kind::from_u16(32842));
        assert_eq!(coordinate.identifier, "");
        assert_eq!(format_coordinate(&coordinate), format!("32842:{KEY}:"));
        // The identifier may contain colons.
        let coordinate = parse_coordinate(&format!("32842:{KEY}:a:b")).unwrap();
        assert_eq!(coordinate.identifier, "a:b");
        assert_eq!(format_coordinate(&coordinate), format!("32842:{KEY}:a:b"));
        for bad in [
            format!("32842:{KEY}"),
            format!("032842:{KEY}:"),
            format!("70000:{KEY}:"),
            format!("32842:{}:", KEY.to_uppercase()),
            "naddr1qqqqqq".to_owned(),
        ] {
            assert!(parse_coordinate(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn uints() {
        assert_eq!(parse_uint("0"), Some(0));
        assert_eq!(parse_uint("1761069600"), Some(1_761_069_600));
        for bad in ["", "01", "-1", "+1", "1.0", " 1", "18446744073709551616"] {
            assert_eq!(parse_uint(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn lookups() {
        let tags = [
            tag(["a", "1"]),
            tag(["b", "1"]),
            tag(["b", "2"]),
            tag(["c"]),
        ];
        let list = TagList::new(&tags);
        assert_eq!(list.one("a").unwrap().get(1), Ok("1"));
        assert_eq!(list.one("b").err(), Some(Error::DuplicateTag("b")));
        assert_eq!(list.one("d").err(), Some(Error::MissingTag("d")));
        assert!(list.optional("d").unwrap().is_none());
        assert_eq!(list.all("b").count(), 2);
        assert_eq!(list.one("c").unwrap().get(1), Err(Error::MalformedTag("c")));
    }
}
