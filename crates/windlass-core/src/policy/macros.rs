//! [`policy_rule!`](crate::policy_rule): a product's rule type with the
//! kernel's fields written for it.
//!
//! Why a declarative macro: the rule needs `#[serde(deny_unknown_fields)]`
//! so a typo in a policy file is an error naming the key and the line, and
//! serde can't combine that with `#[serde(flatten)]` of a shared struct. A
//! generic `Rule<C>` with a hand-written deserializer would lose the TOML
//! error positions and change the "expected one of" list. The macro
//! instead writes one plain struct (the kernel's fields, the product's
//! conditions, then `decision` and `allow_session`), so serde and
//! schemars see exactly what a hand-written rule would be.

/// Serde helpers of the rule fields [`policy_rule!`](crate::policy_rule)
/// writes. Not part of the API.
#[doc(hidden)]
pub mod serde_defaults {
    pub fn star() -> String {
        "*".to_owned()
    }

    pub fn is_star(s: &str) -> bool {
        s == "*"
    }

    pub fn yes() -> bool {
        true
    }

    #[allow(clippy::trivially_copy_pass_by_ref)] // serde's signature
    pub fn is_true(b: &bool) -> bool {
        *b
    }
}

/// Declares a product's rule type: the kernel's fields (`id`, `note`,
/// `caller`, `action`, `effect`, then the product's fields, then
/// `decision` and `allow_session`), with their serde defaults, its schema
/// and [`RuleFields`](crate::policy::RuleFields) (`new`, `head`, `set_id`,
/// `set_note`). The product then implements [`Rule`](crate::policy::Rule):
/// its target and its conditions.
///
/// The struct derives `Debug`, `Clone`, `PartialEq`, `Eq`, `Serialize`,
/// `Deserialize` and `JsonSchema` with `deny_unknown_fields`, so the
/// crate needs `serde` and `schemars`, and the kernel as `windlass_core`.
/// Each product field must implement `Default` (a rule without the key
/// matches any call: usually an `Option`). It also gets an inherent
/// `new(decision)`.
///
/// ```
/// windlass_core::policy_rule! {
///     /// One `[[rule]]`.
///     pub struct NoteRule {
///         /// Any of these tags on the note.
///         #[serde(default, skip_serializing_if = "Option::is_none")]
///         pub tags: Option<Vec<String>>,
///     }
/// }
///
/// let rule: NoteRule = toml::from_str("tags = [\"private\"]\ndecision = \"deny\"").unwrap();
/// assert_eq!(rule.caller, "*");
/// assert!(toml::from_str::<NoteRule>("tag = []\ndecision = \"deny\"").is_err());
/// ```
#[macro_export]
macro_rules! policy_rule {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$field_meta:meta])*
                $field_vis:vis $field:ident : $field_ty:ty
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(
            Debug,
            Clone,
            PartialEq,
            Eq,
            ::serde::Serialize,
            ::serde::Deserialize,
            ::schemars::JsonSchema,
        )]
        #[serde(deny_unknown_fields)]
        $vis struct $name {
            /// A name for the rule, shown in prompts: lowercase letters,
            /// digits, `-` and `_`. Default: `rule-<position>` (1-based).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub id: ::std::option::Option<::std::string::String>,
            /// Why the rule exists; shown in approval prompts.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub note: ::std::option::Option<::std::string::String>,
            /// `any-agent` (or `*`, the default), `agent`, `agent:<session>`,
            /// `mcp`, `mcp:<client>`, `agent-cli` or `agent-cli:<harness>`.
            /// Names are what the client declares, not authentication.
            #[serde(
                default = "windlass_core::policy::serde_defaults::star",
                skip_serializing_if = "windlass_core::policy::serde_defaults::is_star"
            )]
            pub caller: ::std::string::String,
            /// An action id, or a prefix ending in `*`; `*` (the default)
            /// matches every action.
            #[serde(
                default = "windlass_core::policy::serde_defaults::star",
                skip_serializing_if = "windlass_core::policy::serde_defaults::is_star"
            )]
            pub action: ::std::string::String,
            /// The call's side effect: `read`, `write` or `external`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub effect: ::std::option::Option<$crate::policy::EffectMatch>,
            $(
                $(#[$field_meta])*
                $field_vis $field: $field_ty,
            )*
            /// `allow`, `ask` or `deny`.
            pub decision: $crate::policy::RuleDecision,
            /// For `ask`: whether "Allow for session" is offered (default
            /// `true`). `false` asks every time.
            #[serde(
                default = "windlass_core::policy::serde_defaults::yes",
                skip_serializing_if = "windlass_core::policy::serde_defaults::is_true"
            )]
            pub allow_session: bool,
        }

        impl $name {
            /// A rule matching everything with `decision`.
            #[allow(dead_code)]
            pub fn new(decision: $crate::policy::RuleDecision) -> Self {
                Self {
                    id: None,
                    note: None,
                    caller: "*".to_owned(),
                    action: "*".to_owned(),
                    effect: None,
                    $($field: ::std::default::Default::default(),)*
                    decision,
                    allow_session: true,
                }
            }
        }

        impl $crate::policy::RuleFields for $name {
            fn new(decision: $crate::policy::RuleDecision) -> Self {
                $name::new(decision)
            }

            fn head(&self) -> $crate::policy::RuleHead<'_> {
                $crate::policy::RuleHead {
                    id: self.id.as_deref(),
                    note: self.note.as_deref(),
                    caller: &self.caller,
                    action: &self.action,
                    effect: self.effect,
                    decision: self.decision,
                    allow_session: self.allow_session,
                }
            }

            fn set_id(&mut self, id: ::std::option::Option<::std::string::String>) {
                self.id = id;
            }

            fn set_note(&mut self, note: ::std::option::Option<::std::string::String>) {
                self.note = note;
            }
        }
    };
}
