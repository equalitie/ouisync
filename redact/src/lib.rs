//! Redaction of sensitive values in logs.
//!
//! [`Redacted`] wraps a value and, when it's formatted (via either [`Display`] or [`Debug`]),
//! outputs either its redacted form (redacted mode, the default) or the value itself (unredacted
//! mode).
//!
//! ```
//! use ouisync_redact::{Redacted, with_redaction};
//! use std::net::{Ipv4Addr, SocketAddr};
//!
//! let ip = Redacted::new(Ipv4Addr::new(192, 168, 1, 1));
//!
//! assert_ne!(ip.to_string(), "192.168.1.1"); // e.g. "<7a3f09c2e14b>"
//! assert_eq!(with_redaction(false, || ip.to_string()), "192.168.1.1");
//!
//! // Only the IP address of a socket address is redacted, not the port:
//! let addr = Redacted::new(SocketAddr::from(([192, 168, 1, 1], 1234)));
//!
//! assert_eq!(addr.to_string(), format!("{ip}:1234")); // e.g. "<7a3f09c2e14b>:1234"
//! ```
//!
//! # Redaction mode
//!
//! Whether values are redacted is controlled by a thread-local flag, which is on by default:
//!
//! - Wrap the formatting layer of a `tracing` subscriber in `RedactLayer` (requires the `layer`
//!   feature). It turns redaction on or off (as configured at its construction) for everything
//!   the wrapped layer outputs.
//! - Or set the mode manually for a custom sink using [`with_redaction`].
//!
//! Outside of those (e.g. the value is formatted with `to_string()`, `println!`, or by a
//! subscriber that is not wrapped in `RedactLayer`), the value is **redacted**.
//!
//! # The redacted form
//!
//! The redacted form of a value is defined by its [`RedactDisplay`] (used by the [`Display`] impl
//! of [`Redacted`]) and [`RedactDebug`] (used by the [`Debug`] impl) impls. Formatting a
//! [`Redacted`] value via one of these traits requires only that trait (and the corresponding
//! standard formatting trait, for the unredacted mode) to be implemented by the inner value.
//!
//! This crate implements them for:
//!
//! - [`str`], [`String`], [`Path`], [`PathBuf`], [`IpAddr`], [`Ipv4Addr`] and [`Ipv6Addr`]: the
//!   whole value is replaced with a token.
//! - The primitive integer types (e.g. for sizes): the whole value is replaced with the constant
//!   string `<redacted>`, as there is little use in correlating them.
//! - [`SocketAddr`], [`SocketAddrV4`] and [`SocketAddrV6`]: only the IP address is replaced with
//!   a token, the port (and the IPv6 scope id) is kept.
//! - References to any of the above.
//! - `U16CStr` and `U16CString` (with the `widestring` feature), `Utf8Path` and `Utf8PathBuf`
//!   (with the `camino` feature): the whole value is replaced with a token.
//!
//! Other types can implement the traits to define their own redacted form, typically by writing
//! the non-sensitive parts as is and the sensitive parts with [`write_redacted_display`] /
//! [`write_redacted_debug`] (which replace a value with the token of its [`Display`] / [`Debug`]
//! output) or with the [`RedactDisplay`] / [`RedactDebug`] impls of the parts.
//!
//! # The token
//!
//! - The same value always maps to the same token (within one process), so log lines about the
//!   same entity can still be correlated.
//! - Different values map to different tokens (up to the negligible probability of a collision
//!   of the truncated hash).
//! - The token is a keyed hash of the value's formatted output: its [`Display`] output in the
//!   [`RedactDisplay`] impls and its [`Debug`] output in the [`RedactDebug`] impls. The key is
//!   generated randomly when the process starts and is never persisted or logged. Without the key
//!   the token can't be reversed, even for values from a small domain (e.g. IPv4 addresses) that
//!   could otherwise be found by enumeration.
//! - Because the key changes on every restart, tokens from different runs (or different devices)
//!   can't be correlated with each other.
//! - Only the formatted output is hashed, not the type. Values of different types with the same
//!   textual representation therefore map to the same token. For example, an IP address has the
//!   same token on its own and as part of a socket address, and a string has the same [`Debug`]
//!   token as a path with the same content.
//! - Conversely, the [`Display`] and [`Debug`] tokens of the same value are the same only if its
//!   [`Display`] and [`Debug`] outputs are the same. For example, they are for IP addresses, but
//!   not for strings (whose [`Debug`] output is quoted). Use the same trait consistently when
//!   logging a given kind of value to keep its tokens correlatable.

#[cfg(feature = "layer")]
mod layer;

#[cfg(feature = "layer")]
pub use layer::RedactLayer;

use std::{
    cell::Cell,
    fmt::{self, Debug, Display, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    path::{Path, PathBuf},
    sync::LazyLock,
};

/// Number of bytes of the keyed hash included in the token.
const TOKEN_LEN: usize = 6;

/// Random per-process key. Kept in memory only, regenerated on every restart.
static KEY: LazyLock<[u8; blake3::KEY_LEN]> = LazyLock::new(rand::random);

thread_local! {
    /// Whether `Redacted` values formatted on this thread are currently redacted.
    static REDACT: Cell<bool> = const { Cell::new(true) };
}

/// Runs `f` with redaction turned on (`redact == true`) or off (`redact == false`) for any
/// [`Redacted`] value formatted inside `f` on the current thread. The previous mode is restored
/// afterwards (also on panic).
pub fn with_redaction<R>(redact: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            REDACT.set(self.0);
        }
    }

    let _restore = Restore(REDACT.replace(redact));
    f()
}

/// Whether values are currently redacted on this thread.
fn should_redact() -> bool {
    REDACT.get()
}

/// Wrapper whose [`Display`] and [`Debug`] impls output either the redacted form of the wrapped
/// value (when redaction is on, the default) or the value itself (when redaction is off). The
/// redacted form is defined by the [`RedactDisplay`] and [`RedactDebug`] impls of the value. See
/// the [crate docs](crate) for details.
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

impl<T: Display + RedactDisplay> Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if should_redact() {
            RedactDisplay::fmt(&self.0, f)
        } else {
            Display::fmt(&self.0, f)
        }
    }
}

impl<T: Debug + RedactDebug> Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if should_redact() {
            RedactDebug::fmt(&self.0, f)
        } else {
            Debug::fmt(&self.0, f)
        }
    }
}

/// Defines the redacted form of a value used by the [`Display`] impl of [`Redacted`].
pub trait RedactDisplay {
    /// Writes the redacted form of `self` into `f`. Called only when redaction is on.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}

/// Defines the redacted form of a value used by the [`Debug`] impl of [`Redacted`].
pub trait RedactDebug {
    /// Writes the redacted form of `self` into `f`. Called only when redaction is on.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}

/// Writes the token of the [`Display`] output of `value` into `f`, regardless of the redaction
/// mode. Useful for writing the sensitive parts of a value when implementing [`RedactDisplay`] or
/// [`RedactDebug`] for it.
pub fn write_redacted_display<T>(value: &T, f: &mut fmt::Formatter<'_>) -> fmt::Result
where
    T: Display + ?Sized,
{
    write_token(format_args!("{value}"), f)
}

/// Writes the token of the [`Debug`] output of `value` into `f`, regardless of the redaction mode.
/// Useful for writing the sensitive parts of a value when implementing [`RedactDisplay`] or
/// [`RedactDebug`] for it.
pub fn write_redacted_debug<T>(value: &T, f: &mut fmt::Formatter<'_>) -> fmt::Result
where
    T: Debug + ?Sized,
{
    write_token(format_args!("{value:?}"), f)
}

impl<T: RedactDisplay + ?Sized> RedactDisplay for &T {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDisplay::fmt(&**self, f)
    }
}

impl<T: RedactDebug + ?Sized> RedactDebug for &T {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDebug::fmt(&**self, f)
    }
}

impl<T: RedactDisplay + ?Sized> RedactDisplay for &mut T {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDisplay::fmt(&**self, f)
    }
}

impl<T: RedactDebug + ?Sized> RedactDebug for &mut T {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDebug::fmt(&**self, f)
    }
}

/// Implements `RedactDisplay` and `RedactDebug` by replacing the whole value with the token of its
/// `Display` and `Debug` output, respectively.
macro_rules! impl_redact_whole {
    ($($ty:ty),* $(,)?) => {
        $(
            impl RedactDisplay for $ty {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write_redacted_display(self, f)
                }
            }

            impl RedactDebug for $ty {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write_redacted_debug(self, f)
                }
            }
        )*
    };
}

impl_redact_whole!(str, IpAddr, Ipv4Addr, Ipv6Addr);

/// Written in place of values which are redacted without a token.
const REDACTED_PLACEHOLDER: &str = "<redacted>";

macro_rules! impl_redact_placeholder {
    ($($ty:ty),* $(,)?) => {
        $(
            impl RedactDisplay for $ty {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(REDACTED_PLACEHOLDER)
                }
            }

            impl RedactDebug for $ty {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(REDACTED_PLACEHOLDER)
                }
            }
        )*
    };
}

impl_redact_placeholder!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize
);

impl RedactDisplay for String {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDisplay::fmt(self.as_str(), f)
    }
}

impl RedactDebug for String {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDebug::fmt(self.as_str(), f)
    }
}

impl RedactDisplay for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted_display(&self.display(), f)
    }
}

impl RedactDebug for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted_debug(self, f)
    }
}

impl RedactDisplay for PathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDisplay::fmt(self.as_path(), f)
    }
}

impl RedactDebug for PathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactDebug::fmt(self.as_path(), f)
    }
}

// Socket addresses: redact only the IP address, keep the port. The `Debug` output of the socket
// address types is the same as their `Display` output.

impl RedactDisplay for SocketAddrV4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted_display(self.ip(), f)?;
        write!(f, ":{}", self.port())
    }
}

impl RedactDebug for SocketAddrV4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_redacted_debug(self.ip(), f)?;
        write!(f, ":{}", self.port())
    }
}

impl RedactDisplay for SocketAddrV6 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('[')?;
        write_redacted_display(self.ip(), f)?;
        write_v6_suffix(self, f)
    }
}

impl RedactDebug for SocketAddrV6 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('[')?;
        write_redacted_debug(self.ip(), f)?;
        write_v6_suffix(self, f)
    }
}

/// Writes the part of a `SocketAddrV6` after the IP address, matching its `Display` impl.
fn write_v6_suffix(addr: &SocketAddrV6, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if addr.scope_id() != 0 {
        write!(f, "%{}", addr.scope_id())?;
    }

    write!(f, "]:{}", addr.port())
}

impl RedactDisplay for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4(addr) => RedactDisplay::fmt(addr, f),
            Self::V6(addr) => RedactDisplay::fmt(addr, f),
        }
    }
}

impl RedactDebug for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4(addr) => RedactDebug::fmt(addr, f),
            Self::V6(addr) => RedactDebug::fmt(addr, f),
        }
    }
}

#[cfg(feature = "widestring")]
mod widestring_impls {
    use super::{RedactDebug, RedactDisplay, write_redacted_debug, write_redacted_display};
    use std::fmt;
    use widestring::{U16CStr, U16CString};

    impl RedactDisplay for U16CStr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write_redacted_display(&self.display(), f)
        }
    }

    impl RedactDebug for U16CStr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write_redacted_debug(self, f)
        }
    }

    impl RedactDisplay for U16CString {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            RedactDisplay::fmt(self.as_ucstr(), f)
        }
    }

    impl RedactDebug for U16CString {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            RedactDebug::fmt(self.as_ucstr(), f)
        }
    }
}

#[cfg(feature = "camino")]
mod camino_impls {
    use super::{RedactDebug, RedactDisplay, write_redacted_debug, write_redacted_display};
    use camino::{Utf8Path, Utf8PathBuf};
    use std::fmt;

    impl RedactDisplay for Utf8Path {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write_redacted_display(self, f)
        }
    }

    impl RedactDebug for Utf8Path {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write_redacted_debug(self, f)
        }
    }

    impl RedactDisplay for Utf8PathBuf {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            RedactDisplay::fmt(self.as_path(), f)
        }
    }

    impl RedactDebug for Utf8PathBuf {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            RedactDebug::fmt(self.as_path(), f)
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
    use std::net::Ipv6Addr;

    #[test]
    fn same_value_same_token() {
        let a = Ipv4Addr::new(192, 168, 1, 1);
        let b = Ipv4Addr::new(192, 168, 1, 1);

        assert_eq!(Redacted::new(a).to_string(), Redacted::new(b).to_string());
    }

    #[test]
    fn different_values_different_tokens() {
        let a = Ipv4Addr::new(192, 168, 1, 1);
        let b = Ipv4Addr::new(192, 168, 1, 2);

        assert_ne!(Redacted::new(a).to_string(), Redacted::new(b).to_string());
    }

    #[test]
    fn only_formatted_output_matters() {
        // Same textual representation, different types.
        assert_eq!(
            Redacted::new("foo").to_string(),
            Redacted::new(String::from("foo")).to_string()
        );

        let v4 = Ipv4Addr::new(10, 0, 0, 1);
        assert_eq!(
            Redacted::new(v4).to_string(),
            Redacted::new(IpAddr::V4(v4)).to_string()
        );

        // Same `Debug` output of a string and a path.
        let path = "/foo/bar";
        assert_eq!(
            format!("{:?}", Redacted::new(path)),
            format!("{:?}", Redacted::new(Path::new(path)))
        );
        assert_eq!(
            format!("{:?}", Redacted::new(path)),
            format!("{:?}", Redacted::new(PathBuf::from(path)))
        );
    }

    #[test]
    fn references_are_transparent() {
        let value = Ipv4Addr::new(10, 0, 0, 1);
        let mut value_mut = value;

        let expected = Redacted::new(value).to_string();

        assert_eq!(Redacted::new(&value).to_string(), expected);
        assert_eq!(Redacted::new(&&value).to_string(), expected);
        assert_eq!(Redacted::new(&mut value_mut).to_string(), expected);
    }

    #[test]
    fn redacted_debug_hashes_debug_output() {
        // Same `Display` and `Debug` output -> same token.
        let r = Redacted::new(Ipv4Addr::new(10, 0, 0, 1));
        assert_eq!(format!("{r:?}"), format!("{r}"));

        // Different `Display` and `Debug` output -> different tokens.
        let r = Redacted::new("secret");
        assert_ne!(format!("{r:?}"), format!("{r}"));
        assert_eq!(format!("{r:?}"), Redacted::new("\"secret\"").to_string());
    }

    #[test]
    fn integers() {
        assert_eq!(Redacted::new(1234u64).to_string(), "<redacted>");
        assert_eq!(Redacted::new(5678usize).to_string(), "<redacted>");
        assert_eq!(format!("{:?}", Redacted::new(-1i64)), "<redacted>");
        assert_eq!(
            with_redaction(false, || Redacted::new(1234u64).to_string()),
            "1234"
        );
    }

    #[test]
    fn socket_addr_redacts_only_ip() {
        let ip = Ipv4Addr::new(192, 168, 1, 1);
        let ip_token = Redacted::new(ip).to_string();

        let addr = SocketAddrV4::new(ip, 1234);
        assert_eq!(Redacted::new(addr).to_string(), format!("{ip_token}:1234"));
        assert_eq!(
            format!("{:?}", Redacted::new(addr)),
            format!("{ip_token}:1234")
        );
        assert_eq!(
            Redacted::new(SocketAddr::V4(addr)).to_string(),
            format!("{ip_token}:1234")
        );

        let ip = Ipv6Addr::LOCALHOST;
        let ip_token = Redacted::new(ip).to_string();

        let addr = SocketAddrV6::new(ip, 1234, 0, 0);
        assert_eq!(
            Redacted::new(addr).to_string(),
            format!("[{ip_token}]:1234")
        );
        assert_eq!(
            Redacted::new(SocketAddr::V6(addr)).to_string(),
            format!("[{ip_token}]:1234")
        );

        let addr = SocketAddrV6::new(ip, 1234, 0, 3);
        assert_eq!(
            format!("{:?}", Redacted::new(addr)),
            format!("[{ip_token}%3]:1234")
        );

        // Same IP address -> same token, regardless of the port.
        assert_eq!(
            Redacted::new(IpAddr::V6(ip)).to_string(),
            Redacted::new(SocketAddrV6::new(ip, 5678, 0, 0))
                .to_string()
                .trim_start_matches('[')
                .split(']')
                .next()
                .unwrap()
        );
    }

    #[test]
    fn socket_addr_unredacted() {
        let addr = SocketAddr::from(([192, 168, 1, 1], 1234));
        let r = Redacted::new(addr);

        with_redaction(false, || {
            assert_eq!(r.to_string(), "192.168.1.1:1234");
            assert_eq!(format!("{r:?}"), "192.168.1.1:1234");
        });
    }

    #[test]
    fn custom_impl() {
        // Redacts only the `secret` part.
        struct Labeled {
            label: &'static str,
            secret: &'static str,
        }

        impl Display for Labeled {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}={}", self.label, self.secret)
            }
        }

        impl RedactDisplay for Labeled {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}=", self.label)?;
                write_redacted_display(self.secret, f)
            }
        }

        let r = Redacted::new(Labeled {
            label: "name",
            secret: "foo",
        });

        assert_eq!(r.to_string(), format!("name={}", Redacted::new("foo")));
        assert_eq!(with_redaction(false, || r.to_string()), "name=foo");
    }

    #[test]
    fn unredacted_uses_inner_display_and_debug() {
        let r = Redacted::new("secret");

        with_redaction(false, || {
            assert_eq!(format!("{r}"), "secret");
            assert_eq!(format!("{r:?}"), "\"secret\"");
        });
    }

    #[test]
    fn unredacted_forwards_format_flags() {
        let r = Redacted::new("foo");

        with_redaction(false, || {
            assert_eq!(format!("{r:>5}"), "  foo");
            assert_eq!(format!("{r:#?}"), format!("{:#?}", "foo"));
        });
    }

    #[test]
    fn does_not_contain_value() {
        let token = Redacted::new("192.168.1.1").to_string();
        assert!(!token.contains("192"));
    }

    #[test]
    fn token_format() {
        let token = Redacted::new("foo").to_string();

        assert_eq!(token.len(), 2 + 2 * TOKEN_LEN);
        assert!(token.starts_with('<') && token.ends_with('>'));
        assert!(
            token[1..token.len() - 1]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn redacted_by_default() {
        let value = Redacted::new("192.168.1.1");

        assert!(should_redact());
        assert_ne!(value.to_string(), "192.168.1.1");
        assert_eq!(
            with_redaction(true, || value.to_string()),
            value.to_string()
        );
        assert_eq!(with_redaction(false, || value.to_string()), "192.168.1.1");
    }

    #[test]
    fn with_redaction_nests_and_restores() {
        let value = Redacted::new("foo");
        let token = value.to_string();

        with_redaction(false, || {
            assert_eq!(value.to_string(), "foo");

            with_redaction(true, || {
                assert_eq!(value.to_string(), token);
            });

            assert_eq!(value.to_string(), "foo");
        });

        assert_eq!(value.to_string(), token);
    }

    #[test]
    fn with_redaction_restores_on_panic() {
        let result = std::panic::catch_unwind(|| with_redaction(false, || panic!()));
        assert!(result.is_err());
        assert!(should_redact());
    }

    #[cfg(feature = "widestring")]
    #[test]
    fn widestring() {
        use widestring::U16CString;

        let s = U16CString::from_str("foo").unwrap();
        let r = Redacted::new(s.as_ucstr());

        assert_ne!(format!("{r:?}"), format!("{s:?}"));
        assert_eq!(format!("{r:?}"), format!("{:?}", Redacted::new(&s)));
        assert_eq!(with_redaction(false, || format!("{r:?}")), format!("{s:?}"));
    }

    #[cfg(feature = "camino")]
    #[test]
    fn camino() {
        use camino::{Utf8Path, Utf8PathBuf};

        let path = "/foo/bar";

        assert_eq!(
            Redacted::new(Utf8Path::new(path)).to_string(),
            Redacted::new(path).to_string()
        );
        assert_eq!(
            format!("{:?}", Redacted::new(Utf8PathBuf::from(path))),
            format!("{:?}", Redacted::new(Path::new(path)))
        );
        assert_eq!(
            with_redaction(false, || Redacted::new(Utf8Path::new(path)).to_string()),
            path
        );
    }
}
