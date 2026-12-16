//! Redaction of sensitive values in logs.
//!
//! [`Redacted`] wraps a value and, when it's formatted (via either [`Display`] or [`Debug`]) as
//! part of a log record at level `ERROR`, `WARN` or `INFO`, outputs an opaque token instead of the
//! value itself. At levels `DEBUG` and `TRACE` the value is output unredacted.
//!
//! ```
//! use ouisync_redact::Redacted;
//! use std::net::Ipv4Addr;
//!
//! let addr = Redacted::new(Ipv4Addr::new(192, 168, 1, 1));
//!
//! tracing::info!(%addr, "connected");  // addr=<7a3f09c2e14b> (for example)
//! tracing::debug!(%addr, "connected"); // addr=192.168.1.1
//! ```
//!
//! # Level detection
//!
//! A `Display`/`Debug` impl can't see the level of the record it's being formatted for. Instead,
//! the level is communicated through a thread-local that is set while the record is being
//! formatted:
//!
//! - Wrap the formatting layer of the subscriber in [`RedactLayer`] (requires the `layer`
//!   feature). It sets the level of the event (or span) while the inner layer processes it.
//! - Or set the level manually for a custom sink using [`with_level`].
//!
//! When no level is set (e.g. the value is formatted with `to_string()`, `println!`, or by a
//! subscriber that is not wrapped in [`RedactLayer`]), the value is **redacted**.
//!
//! Note that span fields are formatted (and cached) when the span is created or recorded, so they
//! are redacted according to the level of the span, not of the events inside it.
//!
//! # The token
//!
//! - The same value always maps to the same token (within one process), so log lines about the
//!   same entity can still be correlated.
//! - Different values map to different tokens (up to the negligible probability of a collision
//!   of the truncated hash).
//! - The token is a keyed hash of the value's formatted output, using the same trait the
//!   [`Redacted`] wrapper is formatted with: [`Display`] for [`Display`], [`Debug`] for [`Debug`].
//!   So formatting a [`Redacted`] value via one of these traits requires only that trait to be
//!   implemented by the inner value. The key is generated randomly when the process starts and is
//!   never persisted or logged. Without the key the token can't be reversed, even for values from a
//!   small domain (e.g. IPv4 addresses) that could otherwise be found by enumeration.
//! - Because the key changes on every restart, tokens from different runs (or different devices)
//!   can't be correlated with each other.
//! - Only the formatted output is hashed, not the type. Values of different types with the same
//!   textual representation (e.g. `5u32` and `"5"` via `Display`) therefore map to the same token.
//! - Conversely, the [`Display`] and [`Debug`] tokens of the same value are the same only if its
//!   [`Display`] and [`Debug`] outputs are the same. For example, they are for integers and IP
//!   addresses, but not for strings (whose [`Debug`] output is quoted). Use the same trait
//!   consistently when logging a given kind of value to keep its tokens correlatable.

#[cfg(feature = "layer")]
mod layer;

#[cfg(feature = "layer")]
pub use layer::RedactLayer;

use std::{
    cell::Cell,
    fmt::{self, Debug, Display, Write},
    sync::LazyLock,
};
use tracing::Level;

/// Number of bytes of the keyed hash included in the token.
const TOKEN_LEN: usize = 6;

/// Random per-process key. Kept in memory only, regenerated on every restart.
static KEY: LazyLock<[u8; blake3::KEY_LEN]> = LazyLock::new(rand::random);

thread_local! {
    /// Level of the log record currently being formatted on this thread, if any.
    static LEVEL: Cell<Option<Level>> = const { Cell::new(None) };
}

/// Runs `f` with the current log level set to `level`. Any [`Redacted`] value formatted inside
/// `f` (on the current thread) is redacted or not according to this level. The previous level is
/// restored afterwards (also on panic).
pub fn with_level<R>(level: Level, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Level>);

    impl Drop for Restore {
        fn drop(&mut self) {
            LEVEL.set(self.0);
        }
    }

    let _restore = Restore(LEVEL.replace(Some(level)));
    f()
}

/// Whether values should be redacted given the current level.
fn should_redact() -> bool {
    match LEVEL.get() {
        Some(level) => level != Level::DEBUG && level != Level::TRACE,
        None => true,
    }
}

/// Wrapper whose [`Display`] and [`Debug`] impls output an opaque token instead of the wrapped
/// value when formatted at levels `ERROR`, `WARN` or `INFO` (or outside of any log record), and
/// the value itself at levels `DEBUG` and `TRACE`. Each impl uses only the corresponding impl of
/// the inner value, both for the token and for the unredacted output. See the [crate docs](crate)
/// for details.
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
        if should_redact() {
            write_token(format_args!("{}", self.0), f)
        } else {
            Display::fmt(&self.0, f)
        }
    }
}

impl<T: Debug> Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if should_redact() {
            write_token(format_args!("{:?}", self.0), f)
        } else {
            Debug::fmt(&self.0, f)
        }
    }
}

/// Writes the redaction token of the formatted `value` into `f`.
fn write_token(value: fmt::Arguments<'_>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut hasher = blake3::Hasher::new_keyed(&KEY);
    HashWriter(&mut hasher).write_fmt(value)?;

    let hash = hasher.finalize();

    f.write_char('<')?;
    for byte in &hash.as_bytes()[..TOKEN_LEN] {
        write!(f, "{byte:02x}")?;
    }
    f.write_char('>')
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
    fn redacted_debug_hashes_debug_output() {
        // Same `Display` and `Debug` output -> same token.
        let r = redact(42u32);
        assert_eq!(format!("{r:?}"), format!("{r}"));

        // Different `Display` and `Debug` output -> different tokens.
        let r = redact("secret");
        assert_ne!(format!("{r:?}"), format!("{r}"));
        assert_eq!(format!("{r:?}"), redact("\"secret\"").to_string());
    }

    #[test]
    fn requires_only_the_used_trait() {
        #[derive(Debug)]
        struct OnlyDebug(#[allow(dead_code)] u32);

        struct OnlyDisplay(u32);

        impl Display for OnlyDisplay {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        let debug = redact(OnlyDebug(1));
        let display = redact(OnlyDisplay(1));

        assert_eq!(format!("{debug:?}"), redact("OnlyDebug(1)").to_string());
        assert_eq!(format!("{display}"), redact(1).to_string());

        with_level(Level::DEBUG, || {
            assert_eq!(format!("{debug:?}"), "OnlyDebug(1)");
            assert_eq!(format!("{display}"), "1");
        });
    }

    #[test]
    fn unredacted_uses_inner_display_and_debug() {
        let r = redact("secret");

        with_level(Level::DEBUG, || {
            assert_eq!(format!("{r}"), "secret");
            assert_eq!(format!("{r:?}"), "\"secret\"");
        });
    }

    #[test]
    fn unredacted_forwards_format_flags() {
        let r = redact(42u32);

        with_level(Level::DEBUG, || {
            assert_eq!(format!("{r:>5}"), "   42");
            assert_eq!(format!("{r:#?}"), format!("{:#?}", 42u32));
        });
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

    #[test]
    fn redacted_by_level() {
        let value = redact("192.168.1.1");
        let token = value.to_string();

        for level in [Level::ERROR, Level::WARN, Level::INFO] {
            assert_eq!(with_level(level, || value.to_string()), token, "{level}");
        }

        for level in [Level::DEBUG, Level::TRACE] {
            assert_eq!(
                with_level(level, || value.to_string()),
                "192.168.1.1",
                "{level}"
            );
        }
    }

    #[test]
    fn with_level_nests_and_restores() {
        let value = redact("foo");
        let token = value.to_string();

        with_level(Level::DEBUG, || {
            assert_eq!(value.to_string(), "foo");

            with_level(Level::INFO, || {
                assert_eq!(value.to_string(), token);
            });

            assert_eq!(value.to_string(), "foo");
        });

        assert_eq!(value.to_string(), token);
    }

    #[test]
    fn with_level_restores_on_panic() {
        let result = std::panic::catch_unwind(|| with_level(Level::DEBUG, || panic!()));
        assert!(result.is_err());
        assert!(should_redact());
    }
}
