//! The event kinds this protocol uses.

use nostr::event::Kind;

/// A cheer request: a rumor from the payer key to the service key.
pub const REQUEST: Kind = Kind::from_u16(2842);
/// A cheer invoice or error: a rumor from the service key to the reply key.
pub const REPLY: Kind = Kind::from_u16(2843);
/// A cheer receipt: a signed event, carried in an acknowledgement.
pub const RECEIPT: Kind = Kind::from_u16(2844);
/// A payment acknowledgement: a rumor from the service key to the reply
/// key.
pub const ACKNOWLEDGEMENT: Kind = Kind::from_u16(2845);
/// The service's status: replaceable, signed by the service key.
pub const STATUS: Kind = Kind::from_u16(12842);
/// A cheer endpoint: addressable, signed by the recipient's identity key.
pub const ENDPOINT: Kind = Kind::from_u16(32842);
/// The ephemeral gift wrap that carries requests, invoices and errors.
pub const WRAP: Kind = Kind::from_u16(21059);
/// The stored gift wrap (NIP-59's own) that carries payment
/// acknowledgements, with an expiration.
pub const STORED_WRAP: Kind = Kind::from_u16(1059);
/// The NIP-59 seal inside a wrap.
pub const SEAL: Kind = Kind::from_u16(13);
/// A NIP-53 live event.
pub const LIVE_EVENT: Kind = Kind::from_u16(30311);
