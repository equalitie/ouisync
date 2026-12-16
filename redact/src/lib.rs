//! Redaction of sensitive values in logs.
//!
//! [`Redacted`] wraps a value and formats it (via both [`Display`] and [`Debug`]) as an opaque
//! token instead of the value itself:
//!
//! ```
//! use ouisync_redact::Redacted;
//! use std::net::Ipv4Addr;
//!
//! let addr = Ipv4Addr::new(192, 168, 1, 1);
//! let token = Redacted::new(addr).to_string(); // e.g. "<7a3f09c2e14b>"
//! ```
//!
//! Properties of the token:
//!
//! - The same value always maps to the same token (within one process), so log lines about the
//!   same entity can still be correlated.
//! - Different values map to different tokens (up to the negligible probability of a collision
//!   of the truncated hash).
//! - The token is a keyed hash of the value's [`Display`] output. The key is generated randomly
//!   when the process starts and is never persisted or logged. Without the key the token can't be
//!   reversed, even for values from a small domain (e.g. IPv4 addresses) that could otherwise be
//!   found by enumeration.
//! - Because the key changes on every restart, tokens from different runs (or different devices)
//!   can't be correlated with each other.
//! - Only the [`Display`] output is hashed, not the type. Values of different types with the
//!   same textual representation (e.g. `5u32` and `"5"`) therefore map to the same token.

use std::{
    fmt::{self, Debug, Display, Write},
    sync::LazyLock,
};

/// Number of bytes of the keyed hash included in the token.
const TOKEN_LEN: usize = 6;

/// Random per-process key. Kept in memory only, regenerated on every restart.
static KEY: LazyLock<[u8; blake3::KEY_LEN]> = LazyLock::new(rand::random);

/// Wrapper whose [`Display`] and [`Debug`] impls output an opaque token instead of the wrapped
/// value. See the [crate docs](crate) for details.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// Returns a reference to the wrapped (unredacted) value.
    pub fn get(&self) -> &T {
        &self.0
    }

    /// Returns the wrapped (unredacted) value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> From<T> for Redacted<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T: Display> Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut hasher = blake3::Hasher::new_keyed(&KEY);
        write!(HashWriter(&mut hasher), "{}", self.0)?;

        let hash = hasher.finalize();

        f.write_char('<')?;
        for byte in &hash.as_bytes()[..TOKEN_LEN] {
            write!(f, "{byte:02x}")?;
        }
        f.write_char('>')
    }
}

impl<T: Display> Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(self, f)
    }
}

/// Wraps a value in [`Redacted`].
pub fn redact<T>(value: T) -> Redacted<T> {
    Redacted(value)
}

/// Feeds formatted output into the hasher without allocating.
struct HashWriter<'a>(&'a mut blake3::Hasher);

impl Write for HashWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.update(s.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn same_value_same_token() {
        let a = Ipv4Addr::new(192, 168, 1, 1);
        let b = Ipv4Addr::new(192, 168, 1, 1);

        assert_eq!(redact(a).to_string(), redact(b).to_string());
    }

    #[test]
    fn different_values_different_tokens() {
        let a = Ipv4Addr::new(192, 168, 1, 1);
        let b = Ipv4Addr::new(192, 168, 1, 2);

        assert_ne!(redact(a).to_string(), redact(b).to_string());
    }

    #[test]
    fn only_display_matters() {
        // Same textual representation, different types.
        assert_eq!(redact(5u32).to_string(), redact(5u64).to_string());
        assert_eq!(redact(5u32).to_string(), redact("5").to_string());
        assert_eq!(
            redact("foo").to_string(),
            redact(String::from("foo")).to_string()
        );

        let v4 = Ipv4Addr::new(10, 0, 0, 1);
        assert_eq!(redact(v4).to_string(), redact(IpAddr::V4(v4)).to_string());
    }

    #[test]
    fn references_are_transparent() {
        let value = Ipv4Addr::new(10, 0, 0, 1);
        let mut value_mut = value;

        let expected = redact(value).to_string();

        assert_eq!(redact(&value).to_string(), expected);
        assert_eq!(redact(&&value).to_string(), expected);
        assert_eq!(redact(&mut value_mut).to_string(), expected);
    }

    #[test]
    fn debug_matches_display() {
        let r = redact("secret");
        assert_eq!(format!("{r:?}"), format!("{r}"));
    }

    #[test]
    fn does_not_contain_value() {
        let token = redact("192.168.1.1").to_string();
        assert!(!token.contains("192"));
    }

    #[test]
    fn token_format() {
        let token = redact("foo").to_string();

        assert_eq!(token.len(), 2 + 2 * TOKEN_LEN);
        assert!(token.starts_with('<') && token.ends_with('>'));
        assert!(
            token[1..token.len() - 1]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }
}
