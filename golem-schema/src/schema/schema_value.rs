// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::model::EnvironmentId;
use crate::schema::schema_type::QuantityValue;
use crate::schema::stream::SchemaValueStream;
use golem_schema_derive::{FromSchema, IntoSchema};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// The payload carried by [`SchemaValue::Secret`].
///
/// Like quota tokens, secrets are opaque capabilities. On the host (and in
/// feature-neutral builds) the value is a trusted snapshot that contains only
/// stable identity and metadata; plaintext is never stored here. On a guest it
/// is an opaque, affine, take-once owned handle.
#[cfg(not(all(feature = "guest", not(feature = "host"))))]
pub type SecretVariantValue = SecretValuePayload;

/// The payload carried by [`SchemaValue::Secret`] on a guest: an opaque,
/// affine owned handle. See [`SecretVariantValue`] (host build) for details.
#[cfg(all(feature = "guest", not(feature = "host")))]
pub type SecretVariantValue = crate::schema::wit::GuestSecretHandle;

/// The payload carried by [`SchemaValue::QuotaToken`].
///
/// A quota-token is an opaque, unforgeable capability. The representation
/// differs by build target so that the value can never be inspected or
/// fabricated by a guest:
///
/// - On the host (and in feature-neutral builds) it is the trusted internal
///   snapshot [`QuotaTokenValuePayload`], converted to/from an owned
///   `quota-token` handle by a `QuotaTokenResolver` at the WIT boundary.
/// - On a guest it is an opaque, affine, take-once owned handle
///   ([`crate::schema::wit::GuestQuotaTokenHandle`]) that the guest can only
///   hold and transfer, never read.
#[cfg(not(all(feature = "guest", not(feature = "host"))))]
pub type QuotaTokenVariantValue = QuotaTokenValuePayload;

/// The payload carried by [`SchemaValue::QuotaToken`] on a guest: an opaque,
/// affine owned handle. See [`QuotaTokenVariantValue`] (host build) for details.
#[cfg(all(feature = "guest", not(feature = "host")))]
pub type QuotaTokenVariantValue = crate::schema::wit::GuestQuotaTokenHandle;

/// The payload carried by [`SchemaValue::PermissionCard`].
///
/// A permission-card is an opaque, unforgeable capability, exactly like a
/// secret or quota-token. The representation differs by build target:
///
/// - On the host (and in feature-neutral builds) it is the trusted internal
///   snapshot [`PermissionCardValuePayload`], converted to/from an owned
///   `permission-card` handle by a `PermissionCardResolver` at the WIT
///   boundary. The `card_id` field is the only authoritative identity; the
///   other fields are trusted cache verified against the card store.
/// - On a guest it is an opaque, affine, take-once owned handle
///   ([`crate::schema::wit::GuestPermissionCardHandle`]) that the guest can
///   only hold and transfer, never read.
#[cfg(not(all(feature = "guest", not(feature = "host"))))]
pub type PermissionCardVariantValue = PermissionCardValuePayload;

/// The payload carried by [`SchemaValue::PermissionCard`] on a guest: an
/// opaque, affine owned handle. See [`PermissionCardVariantValue`] (host
/// build) for details.
#[cfg(all(feature = "guest", not(feature = "host")))]
pub type PermissionCardVariantValue = crate::schema::wit::GuestPermissionCardHandle;

/// One node in the recursive in-memory schema-value tree.
///
/// Always travels paired with a [`super::SchemaGraph`] (see
/// [`super::TypedSchemaValue`]). The value tree is structurally driven by the
/// schema: record-value payload order matches the schema's field order,
/// variant-value carries a case index, enum-value carries a case index,
/// union-value carries the discriminator's literal tag. The value side does
/// not redundantly carry field names, case names, or named-ref identifiers —
/// those come from the schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "kind", content = "value", rename_all = "kebab-case")]
#[schema(named = "schema-value")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub enum SchemaValue {
    // Primitives
    Bool(bool),
    S8(i8),
    S16(i16),
    S32(i32),
    S64(i64),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    F32(f32),
    F64(f64),
    Char(char),
    String(String),

    // Structural composites
    Record {
        fields: Vec<SchemaValue>,
    },
    Variant(VariantValuePayload),
    Enum {
        case: u32,
    },
    Flags {
        bits: Vec<bool>,
    },
    Tuple {
        elements: Vec<SchemaValue>,
    },
    List {
        elements: Vec<SchemaValue>,
    },
    FixedList {
        elements: Vec<SchemaValue>,
    },
    Map {
        entries: Vec<(SchemaValue, SchemaValue)>,
    },
    Option {
        inner: Option<Box<SchemaValue>>,
    },
    Result(ResultValuePayload),

    // Rich semantic
    Text(TextValuePayload),
    Binary(BinaryValuePayload),
    Path {
        path: String,
    },
    Url {
        url: String,
    },
    Uuid(uuid::Uuid),
    /// JSON text, validated against `SchemaType::Json` at acceptance.
    Json(String),
    Datetime {
        value: Timestamp,
    },
    Duration(DurationValuePayload),
    Quantity(QuantityValue),

    // Discriminated union
    Union(UnionValuePayload),

    // Capability nodes
    #[cfg_attr(all(feature = "guest", not(feature = "host")), serde(skip))]
    #[cfg_attr(
        all(feature = "full", feature = "guest", not(feature = "host")),
        transient
    )]
    Secret(SecretVariantValue),
    #[cfg_attr(all(feature = "guest", not(feature = "host")), serde(skip))]
    #[cfg_attr(
        all(feature = "full", feature = "guest", not(feature = "host")),
        transient
    )]
    QuotaToken(QuotaTokenVariantValue),
    PermissionCard(PermissionCardVariantValue),
    #[serde(skip)]
    #[cfg_attr(feature = "full", transient)]
    Stream(SchemaValueStream),
}

impl SchemaValue {
    /// Compares values recursively using float bits: identical NaNs compare equal,
    /// while distinct NaN payloads and positive/negative zero remain distinct.
    /// All other leaves retain their ordinary `PartialEq` semantics.
    pub fn bitwise_eq(&self, other: &Self) -> bool {
        fn seq_eq(a: &[SchemaValue], b: &[SchemaValue]) -> bool {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.bitwise_eq(b))
        }

        fn opt_eq(
            a: std::option::Option<&SchemaValue>,
            b: std::option::Option<&SchemaValue>,
        ) -> bool {
            match (a, b) {
                (None, None) => true,
                (Some(a), Some(b)) => a.bitwise_eq(b),
                _ => false,
            }
        }

        use SchemaValue::*;
        match (self, other) {
            (F32(a), F32(b)) => a.to_bits() == b.to_bits(),
            (F64(a), F64(b)) => a.to_bits() == b.to_bits(),
            (Record { fields: a }, Record { fields: b }) => seq_eq(a, b),
            (Tuple { elements: a }, Tuple { elements: b })
            | (List { elements: a }, List { elements: b })
            | (FixedList { elements: a }, FixedList { elements: b }) => seq_eq(a, b),
            (Map { entries: a }, Map { entries: b }) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|((ak, av), (bk, bv))| ak.bitwise_eq(bk) && av.bitwise_eq(bv))
            }
            (Option { inner: a }, Option { inner: b }) => opt_eq(a.as_deref(), b.as_deref()),
            (Variant(a), Variant(b)) => {
                a.case == b.case && opt_eq(a.payload.as_deref(), b.payload.as_deref())
            }
            (
                Result(ResultValuePayload::Ok { value: a }),
                Result(ResultValuePayload::Ok { value: b }),
            )
            | (
                Result(ResultValuePayload::Err { value: a }),
                Result(ResultValuePayload::Err { value: b }),
            ) => opt_eq(a.as_deref(), b.as_deref()),
            (Union(a), Union(b)) => a.tag == b.tag && a.body.bitwise_eq(&b.body),
            _ => self == other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct VariantValuePayload {
    pub case: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Box<SchemaValue>>,
}

/// Result payload: exactly one of `Ok` / `Err` is set. Each inner option
/// allows `result<_, _>` cases whose ok/err type is unit (no payload).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "tag", rename_all = "kebab-case")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub enum ResultValuePayload {
    Ok { value: Option<Box<SchemaValue>> },
    Err { value: Option<Box<SchemaValue>> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct TextValuePayload {
    pub text: String,
    /// BCP-47 language tag, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct BinaryValuePayload {
    pub bytes: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Signed duration as total nanoseconds.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct DurationValuePayload {
    pub nanoseconds: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct UnionValuePayload {
    /// Tag of the branch the decoder resolved, matching one of the
    /// [`super::UnionBranch::tag`] values. Carried so receivers do not have
    /// to re-run discriminator rules to know which branch was matched;
    /// encoders must ensure it agrees with the body.
    pub tag: String,
    /// Underlying value. Its shape matches the resolved branch's body type
    /// and (by construction) satisfies the branch's discriminator rule.
    pub body: Box<SchemaValue>,
}

/// Capability value: the trusted host snapshot of a secret handle.
///
/// This contains only identity and metadata needed to deterministically
/// resurrect a handle. Plaintext secret material lives in the host resource
/// representation / registry store and is never carried by `SchemaValue`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct SecretValuePayload {
    pub secret_id: uuid::Uuid,
    pub environment_id: EnvironmentId,
    pub owner: SecretOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_key: Option<Vec<String>>,
    pub resolved_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// The owner of a secret, independent of the holder of its handle.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SecretOwner {
    Environment,
    Agent {
        #[serde(rename = "agentId")]
        agent_id: uuid::Uuid,
        fingerprint: uuid::Uuid,
    },
    Tool {
        #[serde(rename = "toolName")]
        tool_name: String,
    },
}

/// Capability value: the trusted internal/persistent representation of a
/// quota-token, held only inside `SchemaValue::QuotaToken`. Across a WIT
/// boundary the token travels as an opaque, unforgeable owned handle
/// (`quota-token-handle(own<quota-token>)`); the host converts between this
/// snapshot and a handle through a resolver and the receiver re-acquires a live
/// lease against `(environment_id, resource_name)` on demand. This snapshot is
/// never exposed to or constructible by a guest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct QuotaTokenValuePayload {
    pub environment_id: EnvironmentId,
    pub resource_name: String,
    pub expected_use: u64,
    pub last_credit: i64,
    pub last_credit_at: Timestamp,
    /// Successor identity for an affine local transfer. A durable receiving
    /// observation supplies its own identity instead of reusing this one.
    pub transfer_id: Option<uuid::Uuid>,
}

/// Capability value: the trusted internal/persistent representation of a
/// permission-card, held only inside `SchemaValue::PermissionCard`. Across a
/// WIT boundary the card travels as an opaque, unforgeable owned handle
/// (`permission-card-handle(own<permission-card>)`); the host converts between
/// this snapshot and a handle through a resolver and the receiver re-acquires
/// the live card against `card_id` on demand. This snapshot is never exposed
/// to or constructible by a guest.
///
/// Only `card_id` is authoritative identity. The remaining fields are trusted
/// cache verified against the card store on the host side; receivers must not
/// treat them as proof of authorization, only as a hint of the card's last
/// known shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct PermissionCardValuePayload {
    /// Authoritative identity of the card. Survives serialization and is the
    /// only field a receiver may trust without re-validation.
    pub card_id: uuid::Uuid,
    /// Direct parents in the permission DAG. Order is not significant. Trusted
    /// cache only; receivers re-validate by walking the live card store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_ids: Vec<uuid::Uuid>,
    /// Absolute expiry of the card, if any. Trusted cache only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// Whether the card is polymorphic (can spawn scoped child cards). Trusted
    /// cache only; the live card store is the source of truth.
    pub polymorphic: bool,
}
