//! What an action will touch, as the product's policy resolved it for an
//! approval: [`ApprovalTarget`], and [`TargetCheck`], what the policy hands
//! the handler.
//!
//! The kernel never looks inside a target. The product's approval policy
//! (its resolver) builds one from its own type, without touching any
//! secret; approvals show it to people and the handler gets it back,
//! typed, to make sure it does what was approved.

use std::any::Any;
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use serde::de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::SideEffect;

/// What an invocation will touch (a remote endpoint, a database, a file),
/// resolved far enough for a person to read and a policy to match.
///
/// It carries the product's own typed value ([`get`](Self::get)) and its
/// JSON, shown in approvals under the key [`key`](Self::key) of
/// [`ApprovalContext`](super::ApprovalContext). The JSON keeps the typed
/// value's field order, on the wire and after a round trip. A target read
/// back from JSON has no typed value; [`parse`](Self::parse) it.
#[derive(Clone)]
pub struct ApprovalTarget {
    key: Cow<'static, str>,
    json: Json,
    typed: Option<Arc<dyn Any + Send + Sync>>,
    effect: Option<SideEffect>,
}

impl ApprovalTarget {
    /// A target from the product's typed value, shown under `key`. A
    /// value that can't be written as JSON (a map with non-string keys,
    /// say) shows as `null`.
    pub fn new<T>(key: &'static str, value: T) -> Self
    where
        T: Serialize + Send + Sync + 'static,
    {
        let json = serde_json::to_string(&value)
            .ok()
            .and_then(|text| serde_json::from_str::<Json>(&text).ok())
            .unwrap_or(Json::Null);
        Self {
            key: Cow::Borrowed(key),
            json,
            typed: Some(Arc::new(value)),
            effect: None,
        }
    }

    /// A target known only as JSON (read back from the wire).
    pub fn from_json(key: impl Into<Cow<'static, str>>, json: serde_json::Value) -> Self {
        Self {
            key: key.into(),
            json: Json::from(json),
            typed: None,
            effect: None,
        }
    }

    pub(crate) fn from_parts(key: Cow<'static, str>, json: Json) -> Self {
        Self {
            key,
            json,
            typed: None,
            effect: None,
        }
    }

    /// What this call does to the target, when it is known per call and
    /// can be stronger than the action's declared side effect: a statement
    /// that writes, run by an action declared `Read`. The registry hands the
    /// policy and the audit the stronger of the two; the declared value in
    /// the spec stays as it is. Not part of the JSON.
    #[must_use]
    pub fn with_effect(mut self, effect: SideEffect) -> Self {
        self.effect = Some(effect);
        self
    }

    /// The per-call side effect set with [`with_effect`](Self::with_effect).
    pub fn effect(&self) -> Option<SideEffect> {
        self.effect
    }

    /// The key it is shown under in an [`ApprovalContext`](super::ApprovalContext).
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The typed value it was built from, if it is a `T` and was built in
    /// this process.
    pub fn get<T: Any>(&self) -> Option<&T> {
        self.typed.as_deref()?.downcast_ref::<T>()
    }

    /// The typed value, or else the JSON read as a `T`.
    pub fn parse<T: Any + Clone + DeserializeOwned>(&self) -> Option<T> {
        match self.get::<T>() {
            Some(value) => Some(value.clone()),
            None => serde_json::from_value(self.to_json()).ok(),
        }
    }

    /// The JSON value.
    pub fn to_json(&self) -> serde_json::Value {
        self.json.to_value()
    }

    pub(crate) fn json(&self) -> &Json {
        &self.json
    }
}

impl fmt::Debug for ApprovalTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovalTarget")
            .field("key", &self.key)
            .field("json", &self.to_json())
            .field("effect", &self.effect)
            .finish_non_exhaustive()
    }
}

/// Equal when the key, the JSON and the effect are (the typed value is
/// not compared).
impl PartialEq for ApprovalTarget {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.to_json() == other.to_json() && self.effect == other.effect
    }
}

impl Eq for ApprovalTarget {}

/// What an approval policy found out about the target of an invocation,
/// handed to the handler
/// ([`ActionContext::policy_check`](super::ActionContext::policy_check)).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TargetCheck {
    /// The policy doesn't resolve targets, or the action has none.
    #[default]
    NotApplicable,
    /// The action has a target, but it couldn't be worked out (what it
    /// names didn't exist yet, say).
    Unresolved,
    /// The target the policy decided on.
    Resolved(ApprovalTarget),
}

impl TargetCheck {
    /// The resolved target, if any.
    pub fn target(&self) -> Option<&ApprovalTarget> {
        match self {
            Self::Resolved(t) => Some(t),
            Self::NotApplicable | Self::Unresolved => None,
        }
    }

    /// The resolved target's per-call side effect, if it has one.
    pub fn effect(&self) -> Option<SideEffect> {
        self.target()?.effect()
    }

    /// The stronger of `declared` and the target's per-call effect.
    pub fn effective(&self, declared: SideEffect) -> SideEffect {
        self.effect().map_or(declared, |e| e.max(declared))
    }
}

/// A JSON value whose objects keep their key order, whatever
/// `serde_json`'s features: what a typed value serialized to is written
/// back exactly.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn to_value(&self) -> serde_json::Value {
        use serde_json::Value;
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Number(n) => Value::Number(n.clone()),
            Self::String(s) => Value::String(s.clone()),
            Self::Array(items) => Value::Array(items.iter().map(Self::to_value).collect()),
            Self::Object(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_value()))
                    .collect(),
            ),
        }
    }
}

impl From<serde_json::Value> for Json {
    fn from(value: serde_json::Value) -> Self {
        use serde_json::Value;
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(b),
            Value::Number(n) => Self::Number(n),
            Value::String(s) => Self::String(s),
            Value::Array(items) => Self::Array(items.into_iter().map(Self::from).collect()),
            Value::Object(map) => {
                Self::Object(map.into_iter().map(|(k, v)| (k, Self::from(v))).collect())
            }
        }
    }
}

impl Serialize for Json {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Number(n) => n.serialize(serializer),
            Self::String(s) => serializer.serialize_str(s),
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsonVisitor)
    }
}

struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = Json;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Json, E> {
        Ok(Json::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Json, E> {
        Ok(Json::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Json, E> {
        Ok(Json::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Json, E> {
        serde_json::Number::from_f64(v)
            .map(Json::Number)
            .ok_or_else(|| E::custom("a JSON number must be finite"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Json, E> {
        Ok(Json::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Json, E> {
        Ok(Json::String(v))
    }

    fn visit_unit<E>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_none<E>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Json, D::Error> {
        Json::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        let mut entries: Vec<(String, Json)> = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, Json>()? {
            // A repeated key: the last one wins, in the first one's place.
            match entries.iter_mut().find(|(k, _)| *k == key) {
                Some(entry) => entry.1 = value,
                None => entries.push((key, value)),
            }
        }
        Ok(Json::Object(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Place {
        zone: String,
        name: String,
        count: u32,
        tags: Vec<String>,
    }

    fn place() -> Place {
        Place {
            zone: "eu".into(),
            name: "db1".into(),
            count: 3,
            tags: vec!["prod".into()],
        }
    }

    #[test]
    fn keeps_the_typed_value_and_its_field_order() {
        let target = ApprovalTarget::new("database", place());
        assert_eq!(target.key(), "database");
        assert_eq!(target.get::<Place>(), Some(&place()));
        assert_eq!(target.get::<String>(), None);
        assert_eq!(
            serde_json::to_string(target.json()).unwrap(),
            r#"{"zone":"eu","name":"db1","count":3,"tags":["prod"]}"#
        );
    }

    #[test]
    fn json_round_trips_in_order() {
        let text = r#"{"zone":"eu","name":"db1","n":-1,"f":0.5,"x":null,"t":true,"a":[{"b":1}]}"#;
        let json: Json = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&json).unwrap(), text);
        let value = serde_json::to_value(&json).unwrap();
        assert_eq!(value["a"][0]["b"], 1);
    }

    #[test]
    fn a_target_from_json_parses_but_has_no_typed_value() {
        let target = ApprovalTarget::from_json("database", serde_json::to_value(place()).unwrap());
        assert_eq!(target.get::<Place>(), None);
        assert_eq!(target.parse::<Place>(), Some(place()));
        assert_eq!(target, ApprovalTarget::new("database", place()));
        assert_ne!(target, ApprovalTarget::from_json("other", json!({})));
    }

    #[test]
    fn a_per_call_effect_only_ever_strengthens_the_declared_one() {
        let write = TargetCheck::Resolved(
            ApprovalTarget::new("database", place()).with_effect(SideEffect::Write),
        );
        assert_eq!(write.effect(), Some(SideEffect::Write));
        assert_eq!(write.effective(SideEffect::Read), SideEffect::Write);
        assert_eq!(write.effective(SideEffect::External), SideEffect::External);
        assert_eq!(
            TargetCheck::Unresolved.effective(SideEffect::Read),
            SideEffect::Read
        );
        // The effect is not part of the JSON, but tells targets apart.
        let plain = ApprovalTarget::new("database", place());
        assert_eq!(write.target().unwrap().to_json(), plain.to_json());
        assert_ne!(write.target().unwrap(), &plain);
    }

    #[test]
    fn check_exposes_only_resolved_targets() {
        let target = ApprovalTarget::new("database", place());
        assert!(TargetCheck::Resolved(target).target().is_some());
        assert!(TargetCheck::Unresolved.target().is_none());
        assert!(TargetCheck::default().target().is_none());
    }
}
