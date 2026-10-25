//! Payment methods.

/// A payment method this crate knows. Methods are named in tags; unknown
/// names are ignored wherever they appear.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Method {
    /// A BOLT11 invoice.
    Lightning,
    /// An Ark address (BOAT-001).
    Ark,
}

impl Method {
    /// `None` for a method this crate doesn't know.
    pub fn from_name(name: &str) -> Option<Method> {
        match name {
            "lightning" => Some(Method::Lightning),
            "ark" => Some(Method::Ark),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Method::Lightning => "lightning",
            Method::Ark => "ark",
        }
    }
}
