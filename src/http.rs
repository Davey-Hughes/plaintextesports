//! Shared HTTP plumbing (server-only): the project's outbound User-Agent and the
//! boxed error alias every network-facing helper returns.
//!
//! Many of the keyless public APIs we poll (Jolpica, OpenF1, ocblacktop,
//! Liquipedia, …) expect a real User-Agent with contact info, and a few rate-
//! limit by it. Keeping one copy here stops the feeds from drifting apart.

/// User-Agent sent on every outbound API request. Single source of truth.
pub const USER_AGENT: &str =
    "plaintextesports/0.1 (https://github.com/ralphpotato/plaintextesports; ralphpotato@gmail.com)";

/// Deserialize a field the feed may send as JSON `null` (a DNS/DNF row's
/// `stageTime`, a soccer box score's `players`, etc.) into `T::default()`.
/// `#[serde(default)]` alone only covers an *absent* field; a present `null`
/// would otherwise error and fail the whole document. Pair with `default` so
/// absent fields still work too.
///
/// # Errors
///
/// Returns the deserializer's error when the value is present but not a `T`.
pub fn de_null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    use serde::Deserialize as _;
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Boxed, thread-safe error returned by the network/IO helpers across the feed
/// and push modules.
pub type DynError = Box<dyn std::error::Error + Send + Sync>;
