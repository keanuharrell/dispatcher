//! [`InvocationId`]: one call's id, linking its approval, its events and
//! its audit record.

use std::borrow::Cow;
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The id of one invocation, made by [`Invocation::new`](super::Invocation::new)
/// and carried by its [`ActionContext`](super::ActionContext), the policy's
/// [`ResolveContext`](super::ResolveContext), its pending approval, the
/// action and approval events and its audit record.
///
/// A 64-bit number, strictly increasing within a process and ordered by
/// creation time across processes (milliseconds since the Unix epoch in the
/// high bits, a counter in the low 20). Written as 16 lowercase hex digits,
/// a string on the wire (JSON numbers lose precision past 2^53). Eight
/// bytes, so events carrying it stay small.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InvocationId(NonZeroU64);

/// Bits of the counter below the milliseconds.
const COUNTER_BITS: u32 = 20;

impl InvocationId {
    /// A new id, greater than every id this process made before.
    pub fn generate() -> Self {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let floor = super::now_ms() << COUNTER_BITS;
        let mut last = LAST.load(Ordering::Relaxed);
        loop {
            let next = floor.max(last.saturating_add(1)).max(1);
            match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
                // `next` is at least 1.
                Ok(_) => return Self(NonZeroU64::new(next).unwrap_or(NonZeroU64::MIN)),
                Err(seen) => last = seen,
            }
        }
    }

    /// The number.
    pub fn get(self) -> u64 {
        self.0.get()
    }

    /// When it was made, in milliseconds since the Unix epoch.
    pub fn created_ms(self) -> u64 {
        self.0.get() >> COUNTER_BITS
    }
}

impl fmt::Display for InvocationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// Not an invocation id: not 1 to 16 hex digits, or zero.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid invocation id {0:?}: expected up to 16 hex digits")]
pub struct InvalidInvocationId(pub String);

impl FromStr for InvocationId {
    type Err = InvalidInvocationId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || InvalidInvocationId(s.to_owned());
        if s.is_empty() || s.len() > 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let n = u64::from_str_radix(s, 16).map_err(|_| bad())?;
        NonZeroU64::new(n).map(Self).ok_or_else(bad)
    }
}

impl Serialize for InvocationId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for InvocationId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<str>::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for InvocationId {
    fn schema_name() -> Cow<'static, str> {
        "InvocationId".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "An invocation's id: 16 hex digits, ordered by creation time.",
            "type": "string"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_increase_and_are_hex_strings_on_the_wire() {
        let a = InvocationId::generate();
        let b = InvocationId::generate();
        assert!(a < b);
        let text = a.to_string();
        assert_eq!(text.len(), 16);
        assert_eq!(serde_json::to_value(a).unwrap(), serde_json::json!(text));
        assert_eq!(
            serde_json::from_value::<InvocationId>(text.into()).unwrap(),
            a
        );
        assert!(a.created_ms() <= super::super::now_ms());
        assert!("".parse::<InvocationId>().is_err());
        assert!("0".parse::<InvocationId>().is_err());
        assert!("xyz".parse::<InvocationId>().is_err());
        assert!("10000000000000000".parse::<InvocationId>().is_err());
        assert_eq!("2a".parse::<InvocationId>().unwrap().get(), 42);
    }

    #[test]
    fn an_optional_id_is_eight_bytes() {
        assert_eq!(std::mem::size_of::<Option<InvocationId>>(), 8);
    }
}
