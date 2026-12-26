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

//! Conversions between the recursive in-memory schema model and its protobuf
//! mirror in the `golem.schema` package.

#[cfg(not(all(feature = "guest", not(feature = "host"))))]
use crate::model::EnvironmentId;
use crate::proto::golem::common::Empty as ProtoEmpty;
use crate::proto::golem::schema as proto;
use crate::proto::golem::schema::result_value::Result as ResultBody;
use crate::proto::golem::schema::schema_type::Body;
use crate::proto::golem::schema::schema_value::Value as ValueBody;
use crate::schema::graph::{SchemaGraph, SchemaTypeDef, TypedSchemaValue};
use crate::schema::metadata::{MetadataEnvelope, Role, TypeId};
use crate::schema::schema_type::{
    BinaryRestrictions, DiscriminatorRule, FieldDiscriminator, NamedFieldType, NumericBound,
    NumericRestrictions, PathDirection, PathKind, PathSpec, PermissionCardSpec, QuantitySpec,
    QuantityValue, QuotaTokenSpec, ResultSpec, SchemaType, SecretSpec, TextRestrictions,
    UnionBranch, UnionSpec, UrlRestrictions, VariantCaseType,
};
use crate::schema::schema_value::{
    BinaryValuePayload, DurationValuePayload, PermissionCardValuePayload, ResultValuePayload,
    SchemaValue, SecretOwner, TextValuePayload, UnionValuePayload, VariantValuePayload,
};
#[cfg(not(all(feature = "guest", not(feature = "host"))))]
use crate::schema::schema_value::{QuotaTokenValuePayload, SecretValuePayload};
use crate::schema::stream::SchemaValueStream;
use jiff::Timestamp;

// --- small helpers -----------------------------------------------------------

fn optional_meta(meta: MetadataEnvelope) -> Option<proto::MetadataEnvelope> {
    if meta.is_empty() {
        None
    } else {
        Some(meta.into())
    }
}

fn meta_from_proto(meta: Option<proto::MetadataEnvelope>) -> Result<MetadataEnvelope, String> {
    match meta {
        None => Ok(MetadataEnvelope::default()),
        Some(m) => m.try_into(),
    }
}

fn string_list_to_proto(value: Option<Vec<String>>) -> Option<proto::StringList> {
    value.map(|items| proto::StringList { items })
}

fn string_list_from_proto(value: Option<proto::StringList>) -> Option<Vec<String>> {
    value.map(|sl| sl.items)
}

impl From<SecretOwner> for proto::SecretOwner {
    fn from(value: SecretOwner) -> Self {
        use proto::secret_owner::{Agent, Owner};
        Self {
            owner: Some(match value {
                SecretOwner::Environment => Owner::Environment(ProtoEmpty {}),
                SecretOwner::Agent {
                    agent_id,
                    fingerprint,
                } => Owner::Agent(Agent {
                    agent_id: Some(agent_id.into()),
                    fingerprint: Some(fingerprint.into()),
                }),
                SecretOwner::Tool { tool_name } => Owner::ToolName(tool_name),
            }),
        }
    }
}

impl TryFrom<proto::SecretOwner> for SecretOwner {
    type Error = String;

    fn try_from(value: proto::SecretOwner) -> Result<Self, Self::Error> {
        use proto::secret_owner::Owner;
        Ok(match value.owner.ok_or("Missing secret owner")? {
            Owner::Environment(_) => Self::Environment,
            Owner::Agent(agent) => Self::Agent {
                agent_id: agent
                    .agent_id
                    .ok_or("Missing secret owner agent ID")?
                    .into(),
                fingerprint: agent
                    .fingerprint
                    .ok_or("Missing secret owner fingerprint")?
                    .into(),
            },
            Owner::ToolName(tool_name) => Self::Tool { tool_name },
        })
    }
}

fn box_to_proto(value: Box<SchemaType>) -> Box<proto::SchemaType> {
    Box::new((*value).into())
}

fn box_from_proto(value: Box<proto::SchemaType>) -> Result<Box<SchemaType>, String> {
    Ok(Box::new((*value).try_into()?))
}

fn opt_box_to_proto(value: Option<Box<SchemaType>>) -> Option<Box<proto::SchemaType>> {
    value.map(box_to_proto)
}

fn opt_box_from_proto(
    value: Option<Box<proto::SchemaType>>,
) -> Result<Option<Box<SchemaType>>, String> {
    value.map(box_from_proto).transpose()
}

fn req_box_from_proto(
    value: Option<Box<proto::SchemaType>>,
    ctx: &str,
) -> Result<Box<SchemaType>, String> {
    box_from_proto(value.ok_or_else(|| format!("Missing field: {ctx}"))?)
}

fn opt_box_value_from_proto(
    value: Option<Box<proto::SchemaValue>>,
) -> Result<Option<Box<SchemaValue>>, String> {
    value
        .map(|b| Ok::<_, String>(Box::new((*b).try_into()?)))
        .transpose()
}

fn req_box_value_from_proto(
    value: Option<Box<proto::SchemaValue>>,
    ctx: &str,
) -> Result<Box<SchemaValue>, String> {
    let b = value.ok_or_else(|| format!("Missing field: {ctx}"))?;
    Ok(Box::new((*b).try_into()?))
}

fn datetime_to_proto(dt: Timestamp) -> proto::DatetimeValue {
    proto::DatetimeValue {
        seconds: dt.as_nanosecond().div_euclid(1_000_000_000) as i64,
        nanoseconds: dt.as_nanosecond().rem_euclid(1_000_000_000) as u32,
    }
}

fn datetime_from_proto(d: proto::DatetimeValue) -> Result<Timestamp, String> {
    if d.nanoseconds >= 1_000_000_000 {
        return Err(format!(
            "Invalid datetime: {}s {}ns",
            d.seconds, d.nanoseconds
        ));
    }
    Timestamp::new(d.seconds, d.nanoseconds as i32)
        .map_err(|_| format!("Invalid datetime: {}s {}ns", d.seconds, d.nanoseconds))
}

fn map_entry_from_proto(e: proto::MapEntry) -> Result<(SchemaValue, SchemaValue), String> {
    let key = e
        .key
        .ok_or_else(|| "Missing field: MapEntry.key".to_string())?
        .try_into()?;
    let value = e
        .value
        .ok_or_else(|| "Missing field: MapEntry.value".to_string())?
        .try_into()?;
    Ok((key, value))
}

fn result_value_from_proto(rv: proto::ResultValue) -> Result<ResultValuePayload, String> {
    let r = rv
        .result
        .ok_or_else(|| "Missing field: ResultValue.result".to_string())?;
    Ok(match r {
        ResultBody::Ok(v) => ResultValuePayload::Ok {
            value: Some(Box::new((*v).try_into()?)),
        },
        ResultBody::Err(v) => ResultValuePayload::Err {
            value: Some(Box::new((*v).try_into()?)),
        },
        ResultBody::OkUnit(_) => ResultValuePayload::Ok { value: None },
        ResultBody::ErrUnit(_) => ResultValuePayload::Err { value: None },
    })
}

// --- MetadataEnvelope / Role -------------------------------------------------

impl From<MetadataEnvelope> for proto::MetadataEnvelope {
    fn from(value: MetadataEnvelope) -> Self {
        Self {
            doc: value.doc,
            aliases: value.aliases,
            examples: value.examples,
            deprecated: value.deprecated,
            role: value.role.map(Into::into),
        }
    }
}

impl TryFrom<proto::MetadataEnvelope> for MetadataEnvelope {
    type Error = String;

    fn try_from(value: proto::MetadataEnvelope) -> Result<Self, Self::Error> {
        Ok(Self {
            doc: value.doc,
            aliases: value.aliases,
            examples: value.examples,
            deprecated: value.deprecated,
            role: value.role.map(TryInto::try_into).transpose()?,
        })
    }
}

impl From<Role> for proto::Role {
    fn from(value: Role) -> Self {
        let inner = match value {
            Role::Multimodal => proto::role::Value::Multimodal(ProtoEmpty {}),
            Role::UnstructuredText => proto::role::Value::UnstructuredText(ProtoEmpty {}),
            Role::UnstructuredBinary => proto::role::Value::UnstructuredBinary(ProtoEmpty {}),
            Role::StandardMultimodal => proto::role::Value::StandardMultimodal(ProtoEmpty {}),
            Role::TaskUpdate => proto::role::Value::TaskUpdate(ProtoEmpty {}),
            Role::Other(s) => proto::role::Value::Other(s),
        };
        Self { value: Some(inner) }
    }
}

impl TryFrom<proto::Role> for Role {
    type Error = String;

    fn try_from(value: proto::Role) -> Result<Self, Self::Error> {
        match value.value {
            Some(proto::role::Value::Multimodal(_)) => Ok(Role::Multimodal),
            Some(proto::role::Value::UnstructuredText(_)) => Ok(Role::UnstructuredText),
            Some(proto::role::Value::UnstructuredBinary(_)) => Ok(Role::UnstructuredBinary),
            Some(proto::role::Value::StandardMultimodal(_)) => Ok(Role::StandardMultimodal),
            Some(proto::role::Value::TaskUpdate(_)) => Ok(Role::TaskUpdate),
            Some(proto::role::Value::Other(s)) => Ok(Role::Other(s)),
            None => Err("Missing field: Role.value".to_string()),
        }
    }
}

// --- SchemaType --------------------------------------------------------------

impl From<SchemaType> for proto::SchemaType {
    fn from(value: SchemaType) -> Self {
        let metadata = optional_meta(value.metadata().clone());
        let body = match value {
            SchemaType::Ref { id, .. } => Body::RefType(id.0),
            SchemaType::Bool { .. } => Body::BoolType(ProtoEmpty {}),
            SchemaType::S8 { restrictions, .. } => Body::S8Type(numeric_to_proto(restrictions)),
            SchemaType::S16 { restrictions, .. } => Body::S16Type(numeric_to_proto(restrictions)),
            SchemaType::S32 { restrictions, .. } => Body::S32Type(numeric_to_proto(restrictions)),
            SchemaType::S64 { restrictions, .. } => Body::S64Type(numeric_to_proto(restrictions)),
            SchemaType::U8 { restrictions, .. } => Body::U8Type(numeric_to_proto(restrictions)),
            SchemaType::U16 { restrictions, .. } => Body::U16Type(numeric_to_proto(restrictions)),
            SchemaType::U32 { restrictions, .. } => Body::U32Type(numeric_to_proto(restrictions)),
            SchemaType::U64 { restrictions, .. } => Body::U64Type(numeric_to_proto(restrictions)),
            SchemaType::F32 { restrictions, .. } => Body::F32Type(numeric_to_proto(restrictions)),
            SchemaType::F64 { restrictions, .. } => Body::F64Type(numeric_to_proto(restrictions)),
            SchemaType::Char { .. } => Body::CharType(ProtoEmpty {}),
            SchemaType::String { .. } => Body::StringType(ProtoEmpty {}),
            SchemaType::Record { fields, .. } => Body::RecordType(proto::RecordType {
                fields: fields.into_iter().map(Into::into).collect(),
            }),
            SchemaType::Variant { cases, .. } => Body::VariantType(proto::VariantType {
                cases: cases.into_iter().map(Into::into).collect(),
            }),
            SchemaType::Enum { cases, .. } => Body::EnumType(proto::EnumType { cases }),
            SchemaType::Flags { flags, .. } => Body::FlagsType(proto::FlagsType { flags }),
            SchemaType::Tuple { elements, .. } => Body::TupleType(proto::TupleType {
                elements: elements.into_iter().map(Into::into).collect(),
            }),
            SchemaType::List { element, .. } => Body::ListType(Box::new(proto::ListType {
                element: Some(box_to_proto(element)),
            })),
            SchemaType::FixedList {
                element, length, ..
            } => Body::FixedListType(Box::new(proto::FixedListType {
                element: Some(box_to_proto(element)),
                length,
            })),
            SchemaType::Map { key, value, .. } => Body::MapType(Box::new(proto::MapType {
                key: Some(box_to_proto(key)),
                value: Some(box_to_proto(value)),
            })),
            SchemaType::Option { inner, .. } => Body::OptionType(Box::new(proto::OptionType {
                inner: Some(box_to_proto(inner)),
            })),
            SchemaType::Result { spec, .. } => Body::ResultType(Box::new(proto::ResultType {
                ok: opt_box_to_proto(spec.ok),
                err: opt_box_to_proto(spec.err),
            })),
            SchemaType::Text { restrictions, .. } => Body::TextType(restrictions.into()),
            SchemaType::Binary { restrictions, .. } => Body::BinaryType(restrictions.into()),
            SchemaType::Path { spec, .. } => Body::PathType(spec.into()),
            SchemaType::Url { restrictions, .. } => Body::UrlType(restrictions.into()),
            SchemaType::Uuid { .. } => Body::UuidType(ProtoEmpty {}),
            SchemaType::Json { .. } => Body::JsonType(ProtoEmpty {}),
            SchemaType::Datetime { .. } => Body::DatetimeType(ProtoEmpty {}),
            SchemaType::Duration { .. } => Body::DurationType(ProtoEmpty {}),
            SchemaType::Quantity { spec, .. } => Body::QuantityType(spec.into()),
            SchemaType::Union { spec, .. } => Body::UnionType(spec.into()),
            SchemaType::Secret { spec, .. } => Body::SecretType(Box::new(spec.into())),
            SchemaType::QuotaToken { spec, .. } => Body::QuotaTokenType(spec.into()),
            SchemaType::PermissionCard { spec, .. } => Body::PermissionCardType(spec.into()),
            SchemaType::Future { inner, .. } => Body::FutureType(Box::new(proto::WasiStubType {
                element: opt_box_to_proto(inner),
            })),
            SchemaType::Stream { inner, .. } => Body::StreamType(Box::new(proto::WasiStubType {
                element: opt_box_to_proto(inner),
            })),
        };
        Self {
            metadata,
            body: Some(body),
        }
    }
}

impl TryFrom<proto::SchemaType> for SchemaType {
    type Error = String;

    fn try_from(value: proto::SchemaType) -> Result<Self, Self::Error> {
        let metadata = meta_from_proto(value.metadata)?;
        let body = value
            .body
            .ok_or_else(|| "Missing field: SchemaType.body".to_string())?;
        let result = match body {
            Body::RefType(id) => SchemaType::Ref {
                id: TypeId(id),
                metadata,
            },
            Body::BoolType(_) => SchemaType::Bool { metadata },
            Body::S8Type(r) => SchemaType::S8 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::S16Type(r) => SchemaType::S16 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::S32Type(r) => SchemaType::S32 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::S64Type(r) => SchemaType::S64 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::U8Type(r) => SchemaType::U8 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::U16Type(r) => SchemaType::U16 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::U32Type(r) => SchemaType::U32 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::U64Type(r) => SchemaType::U64 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::F32Type(r) => SchemaType::F32 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::F64Type(r) => SchemaType::F64 {
                restrictions: numeric_from_proto(r)?,
                metadata,
            },
            Body::CharType(_) => SchemaType::Char { metadata },
            Body::StringType(_) => SchemaType::String { metadata },
            Body::RecordType(rt) => SchemaType::Record {
                fields: rt
                    .fields
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
                metadata,
            },
            Body::VariantType(vt) => SchemaType::Variant {
                cases: vt
                    .cases
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
                metadata,
            },
            Body::EnumType(et) => SchemaType::Enum {
                cases: et.cases,
                metadata,
            },
            Body::FlagsType(ft) => SchemaType::Flags {
                flags: ft.flags,
                metadata,
            },
            Body::TupleType(tt) => SchemaType::Tuple {
                elements: tt
                    .elements
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
                metadata,
            },
            Body::ListType(lt) => SchemaType::List {
                element: req_box_from_proto(lt.element, "ListType.element")?,
                metadata,
            },
            Body::FixedListType(ft) => SchemaType::FixedList {
                element: req_box_from_proto(ft.element, "FixedListType.element")?,
                length: ft.length,
                metadata,
            },
            Body::MapType(mt) => SchemaType::Map {
                key: req_box_from_proto(mt.key, "MapType.key")?,
                value: req_box_from_proto(mt.value, "MapType.value")?,
                metadata,
            },
            Body::OptionType(ot) => SchemaType::Option {
                inner: req_box_from_proto(ot.inner, "OptionType.inner")?,
                metadata,
            },
            Body::ResultType(rt) => SchemaType::Result {
                spec: ResultSpec {
                    ok: opt_box_from_proto(rt.ok)?,
                    err: opt_box_from_proto(rt.err)?,
                },
                metadata,
            },
            Body::TextType(t) => SchemaType::Text {
                restrictions: t.into(),
                metadata,
            },
            Body::BinaryType(b) => SchemaType::Binary {
                restrictions: b.into(),
                metadata,
            },
            Body::PathType(p) => SchemaType::Path {
                spec: p.try_into()?,
                metadata,
            },
            Body::UrlType(u) => SchemaType::Url {
                restrictions: u.into(),
                metadata,
            },
            Body::UuidType(_) => SchemaType::Uuid { metadata },
            Body::JsonType(_) => SchemaType::Json { metadata },
            Body::DatetimeType(_) => SchemaType::Datetime { metadata },
            Body::DurationType(_) => SchemaType::Duration { metadata },
            Body::QuantityType(q) => SchemaType::Quantity {
                spec: q.into(),
                metadata,
            },
            Body::UnionType(u) => SchemaType::Union {
                spec: u.try_into()?,
                metadata,
            },
            Body::SecretType(s) => SchemaType::Secret {
                spec: (*s).try_into()?,
                metadata,
            },
            Body::QuotaTokenType(q) => SchemaType::QuotaToken {
                spec: q.into(),
                metadata,
            },
            Body::PermissionCardType(p) => SchemaType::PermissionCard {
                spec: p.into(),
                metadata,
            },
            Body::FutureType(w) => SchemaType::Future {
                inner: opt_box_from_proto(w.element)?,
                metadata,
            },
            Body::StreamType(w) => SchemaType::Stream {
                inner: opt_box_from_proto(w.element)?,
                metadata,
            },
        };
        Ok(result)
    }
}

// --- structural composite helpers -------------------------------------------

impl From<NamedFieldType> for proto::NamedFieldType {
    fn from(value: NamedFieldType) -> Self {
        Self {
            name: value.name,
            body: Some(value.body.into()),
            metadata: optional_meta(value.metadata),
        }
    }
}

impl TryFrom<proto::NamedFieldType> for NamedFieldType {
    type Error = String;

    fn try_from(value: proto::NamedFieldType) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name,
            body: value
                .body
                .ok_or_else(|| "Missing field: NamedFieldType.body".to_string())?
                .try_into()?,
            metadata: meta_from_proto(value.metadata)?,
        })
    }
}

impl From<VariantCaseType> for proto::VariantCaseType {
    fn from(value: VariantCaseType) -> Self {
        Self {
            name: value.name,
            payload: value.payload.map(Into::into),
            metadata: optional_meta(value.metadata),
        }
    }
}

impl TryFrom<proto::VariantCaseType> for VariantCaseType {
    type Error = String;

    fn try_from(value: proto::VariantCaseType) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name,
            payload: value.payload.map(TryInto::try_into).transpose()?,
            metadata: meta_from_proto(value.metadata)?,
        })
    }
}

// --- rich scalar specs -------------------------------------------------------

fn numeric_to_proto(r: Option<NumericRestrictions>) -> proto::NumericRestrictions {
    match r {
        Some(r) => proto::NumericRestrictions {
            min: r.min.map(numeric_bound_to_proto),
            max: r.max.map(numeric_bound_to_proto),
            unit: r.unit,
        },
        None => proto::NumericRestrictions::default(),
    }
}

fn numeric_bound_to_proto(b: NumericBound) -> proto::NumericBound {
    use proto::numeric_bound::Bound;
    proto::NumericBound {
        bound: Some(match b {
            NumericBound::Signed(v) => Bound::Signed(v),
            NumericBound::Unsigned(v) => Bound::Unsigned(v),
            NumericBound::FloatBits(bits) => Bound::FloatBits(bits),
        }),
    }
}

/// Decode a proto numeric restriction, normalizing a decoded empty restriction
/// set to `None`. A present `NumericBound` with no `bound` arm set is an error.
fn numeric_from_proto(
    r: proto::NumericRestrictions,
) -> Result<Option<NumericRestrictions>, String> {
    let min = r.min.map(numeric_bound_from_proto).transpose()?;
    let max = r.max.map(numeric_bound_from_proto).transpose()?;
    Ok(NumericRestrictions {
        min,
        max,
        unit: r.unit,
    }
    .normalize())
}

fn numeric_bound_from_proto(b: proto::NumericBound) -> Result<NumericBound, String> {
    use proto::numeric_bound::Bound;
    match b.bound {
        Some(Bound::Signed(v)) => Ok(NumericBound::Signed(v)),
        Some(Bound::Unsigned(v)) => Ok(NumericBound::Unsigned(v)),
        Some(Bound::FloatBits(bits)) => Ok(NumericBound::FloatBits(bits)),
        None => Err("numeric bound message has no value set".to_string()),
    }
}

impl From<TextRestrictions> for proto::TextRestrictions {
    fn from(value: TextRestrictions) -> Self {
        Self {
            languages: string_list_to_proto(value.languages),
            min_length: value.min_length,
            max_length: value.max_length,
            regex: value.regex,
        }
    }
}

impl From<proto::TextRestrictions> for TextRestrictions {
    fn from(value: proto::TextRestrictions) -> Self {
        Self {
            languages: string_list_from_proto(value.languages),
            min_length: value.min_length,
            max_length: value.max_length,
            regex: value.regex,
        }
    }
}

impl From<BinaryRestrictions> for proto::BinaryRestrictions {
    fn from(value: BinaryRestrictions) -> Self {
        Self {
            mime_types: string_list_to_proto(value.mime_types),
            min_bytes: value.min_bytes,
            max_bytes: value.max_bytes,
        }
    }
}

impl From<proto::BinaryRestrictions> for BinaryRestrictions {
    fn from(value: proto::BinaryRestrictions) -> Self {
        Self {
            mime_types: string_list_from_proto(value.mime_types),
            min_bytes: value.min_bytes,
            max_bytes: value.max_bytes,
        }
    }
}

impl From<PathDirection> for proto::PathDirection {
    fn from(value: PathDirection) -> Self {
        match value {
            PathDirection::Input => proto::PathDirection::Input,
            PathDirection::Output => proto::PathDirection::Output,
            PathDirection::InOut => proto::PathDirection::InOut,
        }
    }
}

impl TryFrom<proto::PathDirection> for PathDirection {
    type Error = String;

    fn try_from(value: proto::PathDirection) -> Result<Self, Self::Error> {
        match value {
            proto::PathDirection::Input => Ok(PathDirection::Input),
            proto::PathDirection::Output => Ok(PathDirection::Output),
            proto::PathDirection::InOut => Ok(PathDirection::InOut),
            proto::PathDirection::Unspecified => Err("Unspecified PathDirection".to_string()),
        }
    }
}

impl From<PathKind> for proto::PathKind {
    fn from(value: PathKind) -> Self {
        match value {
            PathKind::File => proto::PathKind::File,
            PathKind::Directory => proto::PathKind::Directory,
            PathKind::Any => proto::PathKind::Any,
        }
    }
}

impl TryFrom<proto::PathKind> for PathKind {
    type Error = String;

    fn try_from(value: proto::PathKind) -> Result<Self, Self::Error> {
        match value {
            proto::PathKind::File => Ok(PathKind::File),
            proto::PathKind::Directory => Ok(PathKind::Directory),
            proto::PathKind::Any => Ok(PathKind::Any),
            proto::PathKind::Unspecified => Err("Unspecified PathKind".to_string()),
        }
    }
}

impl From<PathSpec> for proto::PathSpec {
    fn from(value: PathSpec) -> Self {
        Self {
            direction: proto::PathDirection::from(value.direction) as i32,
            kind: proto::PathKind::from(value.kind) as i32,
            allowed_mime_types: string_list_to_proto(value.allowed_mime_types),
            allowed_extensions: string_list_to_proto(value.allowed_extensions),
        }
    }
}

impl TryFrom<proto::PathSpec> for PathSpec {
    type Error = String;

    fn try_from(value: proto::PathSpec) -> Result<Self, Self::Error> {
        Ok(Self {
            direction: value.direction().try_into()?,
            kind: value.kind().try_into()?,
            allowed_mime_types: string_list_from_proto(value.allowed_mime_types),
            allowed_extensions: string_list_from_proto(value.allowed_extensions),
        })
    }
}

impl From<UrlRestrictions> for proto::UrlRestrictions {
    fn from(value: UrlRestrictions) -> Self {
        Self {
            allowed_schemes: string_list_to_proto(value.allowed_schemes),
            allowed_hosts: string_list_to_proto(value.allowed_hosts),
        }
    }
}

impl From<proto::UrlRestrictions> for UrlRestrictions {
    fn from(value: proto::UrlRestrictions) -> Self {
        Self {
            allowed_schemes: string_list_from_proto(value.allowed_schemes),
            allowed_hosts: string_list_from_proto(value.allowed_hosts),
        }
    }
}

impl From<QuantityValue> for proto::QuantityValue {
    fn from(value: QuantityValue) -> Self {
        Self {
            mantissa: value.mantissa,
            scale: value.scale,
            unit: value.unit,
        }
    }
}

impl From<proto::QuantityValue> for QuantityValue {
    fn from(value: proto::QuantityValue) -> Self {
        Self {
            mantissa: value.mantissa,
            scale: value.scale,
            unit: value.unit,
        }
    }
}

impl From<QuantitySpec> for proto::QuantitySpec {
    fn from(value: QuantitySpec) -> Self {
        Self {
            base_unit: value.base_unit,
            allowed_suffixes: value.allowed_suffixes,
            min: value.min.map(Into::into),
            max: value.max.map(Into::into),
        }
    }
}

impl From<proto::QuantitySpec> for QuantitySpec {
    fn from(value: proto::QuantitySpec) -> Self {
        Self {
            base_unit: value.base_unit,
            allowed_suffixes: value.allowed_suffixes,
            min: value.min.map(Into::into),
            max: value.max.map(Into::into),
        }
    }
}

impl From<SecretSpec> for proto::SecretSpec {
    fn from(value: SecretSpec) -> Self {
        Self {
            category: value.category,
            inner: Some(box_to_proto(value.inner)),
        }
    }
}

impl TryFrom<proto::SecretSpec> for SecretSpec {
    type Error = String;

    fn try_from(value: proto::SecretSpec) -> Result<Self, Self::Error> {
        Ok(Self {
            category: value.category,
            inner: match value.inner {
                Some(inner) => box_from_proto(inner)?,
                None => Box::new(SchemaType::string()),
            },
        })
    }
}

impl From<QuotaTokenSpec> for proto::QuotaTokenSpec {
    fn from(value: QuotaTokenSpec) -> Self {
        Self {
            resource_name: value.resource_name,
        }
    }
}

impl From<proto::QuotaTokenSpec> for QuotaTokenSpec {
    fn from(value: proto::QuotaTokenSpec) -> Self {
        Self {
            resource_name: value.resource_name,
        }
    }
}

impl From<PermissionCardSpec> for proto::PermissionCardSpec {
    fn from(value: PermissionCardSpec) -> Self {
        Self {
            polymorphic: value.polymorphic,
        }
    }
}

impl From<proto::PermissionCardSpec> for PermissionCardSpec {
    fn from(value: proto::PermissionCardSpec) -> Self {
        Self {
            polymorphic: value.polymorphic,
        }
    }
}

// --- discriminated union -----------------------------------------------------

impl From<UnionSpec> for proto::UnionSpec {
    fn from(value: UnionSpec) -> Self {
        Self {
            branches: value.branches.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<proto::UnionSpec> for UnionSpec {
    type Error = String;

    fn try_from(value: proto::UnionSpec) -> Result<Self, Self::Error> {
        Ok(Self {
            branches: value
                .branches
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<UnionBranch> for proto::UnionBranch {
    fn from(value: UnionBranch) -> Self {
        Self {
            tag: value.tag,
            body: Some(value.body.into()),
            discriminator: Some(value.discriminator.into()),
            metadata: optional_meta(value.metadata),
        }
    }
}

impl TryFrom<proto::UnionBranch> for UnionBranch {
    type Error = String;

    fn try_from(value: proto::UnionBranch) -> Result<Self, Self::Error> {
        Ok(Self {
            tag: value.tag,
            body: value
                .body
                .ok_or_else(|| "Missing field: UnionBranch.body".to_string())?
                .try_into()?,
            discriminator: value
                .discriminator
                .ok_or_else(|| "Missing field: UnionBranch.discriminator".to_string())?
                .try_into()?,
            metadata: meta_from_proto(value.metadata)?,
        })
    }
}

impl From<DiscriminatorRule> for proto::DiscriminatorRule {
    fn from(value: DiscriminatorRule) -> Self {
        use proto::discriminator_rule::Rule;
        let rule = match value {
            DiscriminatorRule::Prefix { prefix } => Rule::Prefix(prefix),
            DiscriminatorRule::Suffix { suffix } => Rule::Suffix(suffix),
            DiscriminatorRule::Contains { substring } => Rule::Contains(substring),
            DiscriminatorRule::Regex { regex } => Rule::Regex(regex),
            DiscriminatorRule::FieldEquals(fd) => Rule::FieldEquals(fd.into()),
            DiscriminatorRule::FieldAbsent { field_name } => Rule::FieldAbsent(field_name),
        };
        Self { rule: Some(rule) }
    }
}

impl TryFrom<proto::DiscriminatorRule> for DiscriminatorRule {
    type Error = String;

    fn try_from(value: proto::DiscriminatorRule) -> Result<Self, Self::Error> {
        use proto::discriminator_rule::Rule;
        match value.rule {
            Some(Rule::Prefix(prefix)) => Ok(DiscriminatorRule::Prefix { prefix }),
            Some(Rule::Suffix(suffix)) => Ok(DiscriminatorRule::Suffix { suffix }),
            Some(Rule::Contains(substring)) => Ok(DiscriminatorRule::Contains { substring }),
            Some(Rule::Regex(regex)) => Ok(DiscriminatorRule::Regex { regex }),
            Some(Rule::FieldEquals(fd)) => Ok(DiscriminatorRule::FieldEquals(fd.into())),
            Some(Rule::FieldAbsent(field_name)) => {
                Ok(DiscriminatorRule::FieldAbsent { field_name })
            }
            None => Err("Missing field: DiscriminatorRule.rule".to_string()),
        }
    }
}

impl From<FieldDiscriminator> for proto::FieldDiscriminator {
    fn from(value: FieldDiscriminator) -> Self {
        Self {
            field_name: value.field_name,
            literal: value.literal,
        }
    }
}

impl From<proto::FieldDiscriminator> for FieldDiscriminator {
    fn from(value: proto::FieldDiscriminator) -> Self {
        Self {
            field_name: value.field_name,
            literal: value.literal,
        }
    }
}

// --- SchemaGraph -------------------------------------------------------------

impl From<SchemaGraph> for proto::SchemaGraph {
    fn from(value: SchemaGraph) -> Self {
        Self {
            defs: value.defs.into_iter().map(Into::into).collect(),
            root: Some(value.root.into()),
        }
    }
}

impl TryFrom<proto::SchemaGraph> for SchemaGraph {
    type Error = String;

    fn try_from(value: proto::SchemaGraph) -> Result<Self, Self::Error> {
        Ok(Self {
            defs: value
                .defs
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            root: value
                .root
                .ok_or_else(|| "Missing field: SchemaGraph.root".to_string())?
                .try_into()?,
        })
    }
}

impl From<SchemaTypeDef> for proto::SchemaTypeDef {
    fn from(value: SchemaTypeDef) -> Self {
        Self {
            id: value.id.0,
            name: value.name,
            body: Some(value.body.into()),
        }
    }
}

impl TryFrom<proto::SchemaTypeDef> for SchemaTypeDef {
    type Error = String;

    fn try_from(value: proto::SchemaTypeDef) -> Result<Self, Self::Error> {
        Ok(Self {
            id: TypeId(value.id),
            name: value.name,
            body: value
                .body
                .ok_or_else(|| "Missing field: SchemaTypeDef.body".to_string())?
                .try_into()?,
        })
    }
}

// --- SchemaValue / TypedSchemaValue ------------------------------------------

/// Converts one level of a value. Each level of a deep value can need many KiB of stack in a debug
/// build, so each level can move to a new stack segment.
pub fn with_value_level_stack<R>(convert: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(128 << 10, 2 << 20, convert)
}

fn schema_value_to_proto(
    value: SchemaValue,
    stream_resolver: &mut impl FnMut(SchemaValueStream) -> Result<u64, String>,
) -> Result<proto::SchemaValue, String> {
    with_value_level_stack(|| schema_value_node_to_proto(value, stream_resolver))
}

fn schema_value_node_to_proto(
    value: SchemaValue,
    stream_resolver: &mut impl FnMut(SchemaValueStream) -> Result<u64, String>,
) -> Result<proto::SchemaValue, String> {
    let body = match value {
        SchemaValue::Bool(b) => ValueBody::BoolValue(b),
        SchemaValue::S8(v) => ValueBody::S8Value(v as i32),
        SchemaValue::S16(v) => ValueBody::S16Value(v as i32),
        SchemaValue::S32(v) => ValueBody::S32Value(v),
        SchemaValue::S64(v) => ValueBody::S64Value(v),
        SchemaValue::U8(v) => ValueBody::U8Value(v as u32),
        SchemaValue::U16(v) => ValueBody::U16Value(v as u32),
        SchemaValue::U32(v) => ValueBody::U32Value(v),
        SchemaValue::U64(v) => ValueBody::U64Value(v),
        SchemaValue::F32(v) => ValueBody::F32Value(v),
        SchemaValue::F64(v) => ValueBody::F64Value(v),
        SchemaValue::Char(c) => ValueBody::CharValue(c as u32),
        SchemaValue::String(s) => ValueBody::StringValue(s),
        SchemaValue::Record { fields } => ValueBody::RecordValue(proto::RecordValue {
            fields: fields
                .into_iter()
                .map(|value| schema_value_to_proto(value, stream_resolver))
                .collect::<Result<_, _>>()?,
        }),
        SchemaValue::Variant(p) => ValueBody::VariantValue(Box::new(proto::VariantValue {
            case: p.case,
            payload: p
                .payload
                .map(|value| schema_value_to_proto(*value, stream_resolver).map(Box::new))
                .transpose()?,
        })),
        SchemaValue::Enum { case } => ValueBody::EnumValue(case),
        SchemaValue::Flags { bits } => ValueBody::FlagsValue(proto::FlagsValue { bits }),
        SchemaValue::Tuple { elements } => ValueBody::TupleValue(proto::TupleValue {
            elements: elements
                .into_iter()
                .map(|value| schema_value_to_proto(value, stream_resolver))
                .collect::<Result<_, _>>()?,
        }),
        SchemaValue::List { elements } => ValueBody::ListValue(proto::ListValue {
            elements: elements
                .into_iter()
                .map(|value| schema_value_to_proto(value, stream_resolver))
                .collect::<Result<_, _>>()?,
        }),
        SchemaValue::FixedList { elements } => ValueBody::FixedListValue(proto::FixedListValue {
            elements: elements
                .into_iter()
                .map(|value| schema_value_to_proto(value, stream_resolver))
                .collect::<Result<_, _>>()?,
        }),
        SchemaValue::Map { entries } => ValueBody::MapValue(proto::MapValue {
            entries: entries
                .into_iter()
                .map(|(k, v)| {
                    Ok(proto::MapEntry {
                        key: Some(schema_value_to_proto(k, stream_resolver)?),
                        value: Some(schema_value_to_proto(v, stream_resolver)?),
                    })
                })
                .collect::<Result<_, String>>()?,
        }),
        SchemaValue::Option { inner } => ValueBody::OptionValue(Box::new(proto::OptionValue {
            inner: inner
                .map(|value| schema_value_to_proto(*value, stream_resolver).map(Box::new))
                .transpose()?,
        })),
        SchemaValue::Result(r) => ValueBody::ResultValue(Box::new(proto::ResultValue {
            result: Some(match r {
                ResultValuePayload::Ok { value } => match value {
                    Some(v) => {
                        ResultBody::Ok(Box::new(schema_value_to_proto(*v, stream_resolver)?))
                    }
                    None => ResultBody::OkUnit(ProtoEmpty {}),
                },
                ResultValuePayload::Err { value } => match value {
                    Some(v) => {
                        ResultBody::Err(Box::new(schema_value_to_proto(*v, stream_resolver)?))
                    }
                    None => ResultBody::ErrUnit(ProtoEmpty {}),
                },
            }),
        })),
        SchemaValue::Text(t) => ValueBody::TextValue(proto::TextValue {
            text: t.text,
            language: t.language,
        }),
        SchemaValue::Binary(b) => ValueBody::BinaryValue(proto::BinaryValue {
            bytes: b.bytes,
            mime_type: b.mime_type,
        }),
        SchemaValue::Path { path } => ValueBody::PathValue(path),
        SchemaValue::Url { url } => ValueBody::UrlValue(url),
        SchemaValue::Uuid(value) => ValueBody::UuidValue(value.into()),
        SchemaValue::Json(value) => ValueBody::JsonValue(value),
        SchemaValue::Datetime { value } => ValueBody::DatetimeValue(datetime_to_proto(value)),
        SchemaValue::Duration(d) => ValueBody::DurationValue(proto::DurationValue {
            nanoseconds: d.nanoseconds,
        }),
        SchemaValue::Quantity(q) => ValueBody::QuantityValue(q.into()),
        SchemaValue::Union(u) => ValueBody::UnionValue(Box::new(proto::UnionValue {
            tag: u.tag,
            body: Some(Box::new(schema_value_to_proto(*u.body, stream_resolver)?)),
        })),
        #[cfg(not(all(feature = "guest", not(feature = "host"))))]
        SchemaValue::Secret(s) => ValueBody::SecretValue(proto::SecretValue {
            secret_id: Some(s.secret_id.into()),
            environment_id: Some(s.environment_id.uuid.into()),
            owner: Some(s.owner.into()),
            config_key: s.config_key.map(|items| proto::StringList { items }),
            resolved_at: Some(datetime_to_proto(s.resolved_at)),
            category: s.category,
        }),
        #[cfg(not(all(feature = "guest", not(feature = "host"))))]
        SchemaValue::QuotaToken(q) => ValueBody::QuotaTokenValue(proto::QuotaTokenValue {
            environment_id: Some(q.environment_id.uuid.into()),
            resource_name: q.resource_name,
            expected_use: q.expected_use,
            last_credit: q.last_credit,
            last_credit_at: Some(datetime_to_proto(q.last_credit_at)),
            transfer_id: q.transfer_id.map(Into::into),
        }),
        #[cfg(all(feature = "guest", not(feature = "host")))]
        SchemaValue::Secret(_) => {
            return Err("live secret handles cannot be converted to protobuf values".to_string());
        }
        #[cfg(all(feature = "guest", not(feature = "host")))]
        SchemaValue::QuotaToken(_) => {
            return Err(
                "live quota-token handles cannot be converted to protobuf values".to_string(),
            );
        }
        SchemaValue::Stream(stream) => {
            ValueBody::StreamReference(proto::SchemaValueStreamReference {
                stream_id: stream_resolver(stream)?,
            })
        }
        SchemaValue::PermissionCard(p) => {
            ValueBody::PermissionCardValue(proto::PermissionCardValue {
                card_id: Some(p.card_id.into()),
                parent_ids: p.parent_ids.into_iter().map(Into::into).collect(),
                expires_at: p.expires_at.map(datetime_to_proto),
                polymorphic: p.polymorphic,
            })
        }
    };
    Ok(proto::SchemaValue { value: Some(body) })
}

/// Converts a schema value to protobuf while transferring every live stream
/// leaf to a runtime-owned numeric transport ID.
pub fn schema_value_to_proto_with_streams(
    value: SchemaValue,
    mut stream_resolver: impl FnMut(SchemaValueStream) -> Result<u64, String>,
) -> Result<proto::SchemaValue, String> {
    schema_value_to_proto(value, &mut stream_resolver)
}

impl TryFrom<SchemaValue> for proto::SchemaValue {
    type Error = String;

    fn try_from(value: SchemaValue) -> Result<Self, Self::Error> {
        schema_value_to_proto(value, &mut |_| {
            Err("live schema value streams cannot be converted to protobuf values".to_string())
        })
    }
}

impl TryFrom<proto::SchemaValue> for SchemaValue {
    type Error = String;

    fn try_from(value: proto::SchemaValue) -> Result<Self, Self::Error> {
        let body = value
            .value
            .ok_or_else(|| "Missing field: SchemaValue.value".to_string())?;
        let result = match body {
            ValueBody::BoolValue(b) => SchemaValue::Bool(b),
            ValueBody::S8Value(v) => {
                SchemaValue::S8(i8::try_from(v).map_err(|_| format!("s8 out of range: {v}"))?)
            }
            ValueBody::S16Value(v) => {
                SchemaValue::S16(i16::try_from(v).map_err(|_| format!("s16 out of range: {v}"))?)
            }
            ValueBody::S32Value(v) => SchemaValue::S32(v),
            ValueBody::S64Value(v) => SchemaValue::S64(v),
            ValueBody::U8Value(v) => {
                SchemaValue::U8(u8::try_from(v).map_err(|_| format!("u8 out of range: {v}"))?)
            }
            ValueBody::U16Value(v) => {
                SchemaValue::U16(u16::try_from(v).map_err(|_| format!("u16 out of range: {v}"))?)
            }
            ValueBody::U32Value(v) => SchemaValue::U32(v),
            ValueBody::U64Value(v) => SchemaValue::U64(v),
            ValueBody::F32Value(v) => SchemaValue::F32(v),
            ValueBody::F64Value(v) => SchemaValue::F64(v),
            ValueBody::CharValue(v) => {
                SchemaValue::Char(char::from_u32(v).ok_or_else(|| format!("invalid char: {v}"))?)
            }
            ValueBody::StringValue(s) => SchemaValue::String(s),
            ValueBody::RecordValue(rv) => SchemaValue::Record {
                fields: rv
                    .fields
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            ValueBody::VariantValue(vv) => {
                let vv = *vv;
                SchemaValue::Variant(VariantValuePayload {
                    case: vv.case,
                    payload: opt_box_value_from_proto(vv.payload)?,
                })
            }
            ValueBody::EnumValue(case) => SchemaValue::Enum { case },
            ValueBody::FlagsValue(fv) => SchemaValue::Flags { bits: fv.bits },
            ValueBody::TupleValue(tv) => SchemaValue::Tuple {
                elements: tv
                    .elements
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            ValueBody::ListValue(lv) => SchemaValue::List {
                elements: lv
                    .elements
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            ValueBody::FixedListValue(fv) => SchemaValue::FixedList {
                elements: fv
                    .elements
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            ValueBody::MapValue(mv) => SchemaValue::Map {
                entries: mv
                    .entries
                    .into_iter()
                    .map(map_entry_from_proto)
                    .collect::<Result<_, _>>()?,
            },
            ValueBody::OptionValue(ov) => SchemaValue::Option {
                inner: opt_box_value_from_proto(ov.inner)?,
            },
            ValueBody::ResultValue(rv) => SchemaValue::Result(result_value_from_proto(*rv)?),
            ValueBody::TextValue(t) => SchemaValue::Text(TextValuePayload {
                text: t.text,
                language: t.language,
            }),
            ValueBody::BinaryValue(b) => SchemaValue::Binary(BinaryValuePayload {
                bytes: b.bytes,
                mime_type: b.mime_type,
            }),
            ValueBody::PathValue(p) => SchemaValue::Path { path: p },
            ValueBody::UrlValue(u) => SchemaValue::Url { url: u },
            ValueBody::UuidValue(value) => SchemaValue::Uuid(value.into()),
            ValueBody::JsonValue(value) => SchemaValue::Json(value),
            ValueBody::DatetimeValue(d) => SchemaValue::Datetime {
                value: datetime_from_proto(d)?,
            },
            ValueBody::DurationValue(d) => SchemaValue::Duration(DurationValuePayload {
                nanoseconds: d.nanoseconds,
            }),
            ValueBody::QuantityValue(q) => SchemaValue::Quantity(q.into()),
            ValueBody::UnionValue(uv) => {
                let uv = *uv;
                SchemaValue::Union(UnionValuePayload {
                    tag: uv.tag,
                    body: req_box_value_from_proto(uv.body, "UnionValue.body")?,
                })
            }
            #[cfg(not(all(feature = "guest", not(feature = "host"))))]
            ValueBody::SecretValue(s) => SchemaValue::Secret(SecretValuePayload {
                secret_id: s
                    .secret_id
                    .ok_or_else(|| "Missing field: SecretValue.secret_id".to_string())?
                    .into(),
                environment_id: EnvironmentId::new(
                    s.environment_id
                        .ok_or("Missing field: SecretValue.environment_id")?
                        .into(),
                ),
                owner: s
                    .owner
                    .ok_or("Missing field: SecretValue.owner")?
                    .try_into()?,
                config_key: s.config_key.map(|sl| sl.items),
                resolved_at: datetime_from_proto(
                    s.resolved_at
                        .ok_or_else(|| "Missing field: SecretValue.resolved_at".to_string())?,
                )?,
                category: s.category,
            }),
            #[cfg(not(all(feature = "guest", not(feature = "host"))))]
            ValueBody::QuotaTokenValue(q) => SchemaValue::QuotaToken(QuotaTokenValuePayload {
                environment_id: EnvironmentId::new(
                    q.environment_id
                        .ok_or_else(|| "Missing field: QuotaTokenValue.environment_id".to_string())?
                        .into(),
                ),
                resource_name: q.resource_name,
                expected_use: q.expected_use,
                last_credit: q.last_credit,
                last_credit_at: datetime_from_proto(
                    q.last_credit_at.ok_or_else(|| {
                        "Missing field: QuotaTokenValue.last_credit_at".to_string()
                    })?,
                )?,
                transfer_id: q.transfer_id.map(Into::into),
            }),
            #[cfg(all(feature = "guest", not(feature = "host")))]
            ValueBody::SecretValue(_) => {
                return Err("protobuf values cannot create live secret handles".to_string());
            }
            #[cfg(all(feature = "guest", not(feature = "host")))]
            ValueBody::QuotaTokenValue(_) => {
                return Err("protobuf values cannot create live quota-token handles".to_string());
            }
            ValueBody::StreamReference(reference) => {
                return Err(format!(
                    "live schema value stream reference {} cannot be decoded outside its session",
                    reference.stream_id
                ));
            }
            ValueBody::PermissionCardValue(p) => {
                SchemaValue::PermissionCard(PermissionCardValuePayload {
                    card_id: p
                        .card_id
                        .ok_or_else(|| "Missing field: PermissionCardValue.card_id".to_string())?
                        .into(),
                    parent_ids: p.parent_ids.into_iter().map(Into::into).collect(),
                    expires_at: match p.expires_at {
                        Some(d) => Some(datetime_from_proto(d)?),
                        None => None,
                    },
                    polymorphic: p.polymorphic,
                })
            }
        };
        Ok(result)
    }
}

impl TryFrom<TypedSchemaValue> for proto::TypedSchemaValue {
    type Error = String;

    fn try_from(value: TypedSchemaValue) -> Result<Self, Self::Error> {
        let (graph, val) = value.into_parts();
        Ok(Self {
            graph: Some(graph.into()),
            value: Some(val.try_into()?),
        })
    }
}

impl TryFrom<proto::TypedSchemaValue> for TypedSchemaValue {
    type Error = String;

    fn try_from(value: proto::TypedSchemaValue) -> Result<Self, Self::Error> {
        let graph = value
            .graph
            .ok_or_else(|| "Missing field: TypedSchemaValue.graph".to_string())?
            .try_into()?;
        let val = value
            .value
            .ok_or_else(|| "Missing field: TypedSchemaValue.value".to_string())?
            .try_into()?;
        Ok(TypedSchemaValue::new(graph, val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn quota_transfer_identity_survives_protobuf() {
        for transfer_id in [None, Some(uuid::Uuid::from_u128(17))] {
            let value = SchemaValue::QuotaToken(QuotaTokenValuePayload {
                environment_id: crate::model::EnvironmentId::new(uuid::Uuid::from_u128(23)),
                resource_name: "api-calls".into(),
                expected_use: 71,
                last_credit: -13,
                last_credit_at: jiff::Timestamp::new(91, 37).unwrap(),
                transfer_id,
            });
            let encoded = proto::SchemaValue::try_from(value.clone()).unwrap();
            assert_eq!(SchemaValue::try_from(encoded).unwrap(), value);
        }
    }

    #[test]
    fn json_contract_and_named_roles_round_trip() {
        let graph = SchemaGraph::anonymous(SchemaType::json());
        assert_eq!(
            SchemaGraph::try_from(proto::SchemaGraph::from(graph.clone())).unwrap(),
            graph
        );
        let value = SchemaValue::Json(r#"{ "b": [1,null,{"x":"y"}], "a": 1.5 }"#.into());
        assert_eq!(
            SchemaValue::try_from(proto::SchemaValue::try_from(value.clone()).unwrap()).unwrap(),
            value
        );
        for inner in [None, Some(Box::new(SchemaValue::Json("null".into())))] {
            let optional = SchemaValue::Option { inner };
            assert_eq!(
                SchemaValue::try_from(proto::SchemaValue::try_from(optional.clone()).unwrap())
                    .unwrap(),
                optional
            );
            #[cfg(feature = "full")]
            {
                let mut bytes = Vec::new();
                desert_rust::serialize(&optional, &mut bytes).unwrap();
                assert_eq!(
                    desert_rust::deserialize::<SchemaValue>(&bytes).unwrap(),
                    optional
                );
            }
        }
        for role in [
            Role::StandardMultimodal,
            Role::TaskUpdate,
            Role::Other("StandardMultimodal".into()),
            Role::Other("standard-multimodal".into()),
            Role::Other("task-update".into()),
        ] {
            assert_eq!(
                Role::try_from(proto::Role::from(role.clone())).unwrap(),
                role
            );
        }
        #[cfg(feature = "full")]
        {
            let mut bytes = Vec::new();
            desert_rust::serialize(&value, &mut bytes).unwrap();
            assert_eq!(
                desert_rust::deserialize::<SchemaValue>(&bytes).unwrap(),
                value
            );
        }
    }

    #[test]
    fn datetime_protobuf_preserves_pre_epoch_nanoseconds() {
        let timestamp = Timestamp::new(-19, 123456789).unwrap();
        let wire = datetime_to_proto(timestamp);
        assert_eq!(wire.seconds, -19);
        assert_eq!(wire.nanoseconds, 123456789);
        assert_eq!(datetime_from_proto(wire).unwrap(), timestamp);
        assert!(
            datetime_from_proto(proto::DatetimeValue {
                seconds: 0,
                nanoseconds: 1_000_000_000,
            })
            .is_err()
        );
    }

    #[cfg(all(feature = "host", not(feature = "guest")))]
    #[test]
    fn generic_protobuf_encoding_rejects_live_streams() {
        let value = SchemaValue::Stream(crate::schema::SchemaValueStream::from_host_endpoint(()));

        let error = proto::SchemaValue::try_from(value).unwrap_err();

        assert_eq!(
            error,
            "live schema value streams cannot be converted to protobuf values"
        );
    }

    #[test]
    fn generic_protobuf_decoding_rejects_live_stream_references() {
        let value = proto::SchemaValue {
            value: Some(ValueBody::StreamReference(
                proto::SchemaValueStreamReference { stream_id: 42 },
            )),
        };

        let error = SchemaValue::try_from(value).unwrap_err();

        assert_eq!(
            error,
            "live schema value stream reference 42 cannot be decoded outside its session"
        );
    }

    #[test]
    fn uuid_type_and_value_round_trip() {
        let uuid = uuid::Uuid::parse_str("dd00721b-3329-4621-a01d-c71f02cd78c6").unwrap();

        let encoded_type = proto::SchemaType::from(SchemaType::uuid());
        assert_eq!(
            SchemaType::try_from(encoded_type).unwrap(),
            SchemaType::uuid()
        );

        let encoded_value = proto::SchemaValue::try_from(SchemaValue::Uuid(uuid)).unwrap();
        assert_eq!(
            SchemaValue::try_from(encoded_value).unwrap(),
            SchemaValue::Uuid(uuid)
        );
    }

    #[test]
    fn proto_secret_spec_defaults_inner_to_string_when_absent() {
        let proto = proto::SchemaType {
            metadata: None,
            body: Some(Body::SecretType(Box::new(proto::SecretSpec {
                category: Some("api-key".to_string()),
                inner: None,
            }))),
        };

        let decoded = SchemaType::try_from(proto).expect("SecretSpec without inner");

        assert_eq!(
            decoded,
            SchemaType::secret(SecretSpec {
                inner: Box::new(SchemaType::string()),
                category: Some("api-key".to_string()),
            })
        );
    }
}

// --- agent input/output layer ------------------------------------------------
