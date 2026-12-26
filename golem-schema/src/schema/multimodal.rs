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

//! Detectors for the multimodal schema shapes `list<variant<…>>` marked with
//! `Role::Multimodal` or `Role::StandardMultimodal`, and the single definition
//! of the standard multimodal value and the task update.

#[cfg(all(feature = "guest", not(feature = "host")))]
mod direct_wire;
#[cfg(all(feature = "guest", not(feature = "host")))]
pub use direct_wire::append_standard_multimodal_schema;

use crate::schema::conversion::{FromSchema, FromSchemaError, IntoSchema, SchemaBuilder};
use crate::schema::graph::{RefResolutionError, SchemaGraph};
use crate::schema::metadata::{Role, TypeId};
use crate::schema::schema_type::{SchemaType, VariantCaseType};
use crate::schema::schema_value::{BinaryValuePayload, SchemaValue, VariantValuePayload};

/// If `ty` (resolved against `graph`) is a multimodal list
/// `list<variant<…>>` marked with `Role::Multimodal` or
/// `Role::StandardMultimodal`, return the variant's cases (one per named
/// alternative, with the case `name` carrying the alternative name).
pub fn multimodal_variant_cases<'a>(
    graph: &'a SchemaGraph,
    ty: &'a SchemaType,
) -> Result<Option<&'a [VariantCaseType]>, RefResolutionError> {
    as_multimodal_list_variant(graph, ty)
}

/// Whether `ty` (resolved against `graph`) is a multimodal list marked with
/// `Role::Multimodal` or `Role::StandardMultimodal`.
pub fn is_multimodal_schema_type(
    graph: &SchemaGraph,
    ty: &SchemaType,
) -> Result<bool, RefResolutionError> {
    Ok(as_multimodal_list_variant(graph, ty)?.is_some())
}

/// If `ty` (resolved against `graph`) is a multimodal list, return the
/// variant's cases.
fn as_multimodal_list_variant<'a>(
    graph: &'a SchemaGraph,
    ty: &'a SchemaType,
) -> Result<Option<&'a [VariantCaseType]>, RefResolutionError> {
    if let SchemaType::List { element, metadata } = graph.resolve_ref(ty)?
        && matches!(
            metadata.role,
            Some(Role::Multimodal | Role::StandardMultimodal)
        )
        && let SchemaType::Variant { cases, .. } = graph.resolve_ref(element)?
    {
        return Ok(Some(cases));
    }
    Ok(None)
}

/// Case and field names of the standard multimodal value and the task update.
///
/// [`standard_multimodal_schema_type`] and [`task_update_schema_type`] are the
/// single definition every SDK is checked against; these names are their
/// spelling.
pub mod names {
    pub const TEXT_CASE: &str = "text";
    pub const BINARY_CASE: &str = "binary";
    pub const DATA_CASE: &str = "data";

    pub const TEXT_FIELD: &str = "text";
    pub const CONTENT_FIELD: &str = "content";
    pub const DATA_FIELD: &str = "data";
    pub const MEDIA_TYPE_FIELD: &str = "media-type";
    pub const FILENAME_FIELD: &str = "filename";
    pub const METADATA_FIELD: &str = "metadata";

    pub const INLINE_CASE: &str = "inline";
    pub const URL_CASE: &str = "url";

    pub const PROGRESS_CASE: &str = "progress";
    pub const ARTIFACT_CASE: &str = "artifact";

    pub const ID_FIELD: &str = "id";
    pub const PARTS_FIELD: &str = "parts";
    pub const APPEND_FIELD: &str = "append";
    pub const LAST_FIELD: &str = "last";
}

/// Case indices of a standard part.
pub const TEXT_PART_CASE: u32 = 0;
pub const BINARY_PART_CASE: u32 = 1;
pub const DATA_PART_CASE: u32 = 2;

/// Case indices of a binary part's `content`.
pub const BINARY_INLINE_CASE: u32 = 0;
pub const BINARY_URL_CASE: u32 = 1;

/// Case indices of a task update.
pub const PROGRESS_CASE: u32 = 0;
pub const ARTIFACT_CASE: u32 = 1;

fn part_record(first: (&str, SchemaType)) -> SchemaType {
    SchemaType::record_from_fields([
        first,
        (
            names::MEDIA_TYPE_FIELD,
            SchemaType::option(SchemaType::string()),
        ),
        (
            names::FILENAME_FIELD,
            SchemaType::option(SchemaType::string()),
        ),
        (
            names::METADATA_FIELD,
            SchemaType::option(SchemaType::map(SchemaType::string(), SchemaType::json())),
        ),
    ])
}

pub(super) fn case(name: &str, payload: SchemaType) -> VariantCaseType {
    VariantCaseType {
        name: name.to_string(),
        payload: Some(payload),
        metadata: Default::default(),
    }
}

/// One part of the standard multimodal value:
///
/// ```text
/// variant {
///   text({ text: string, media-type, filename, metadata }),
///   binary({ content: variant { inline(binary), url(url) }, media-type, filename, metadata }),
///   data({ data: json, media-type, filename, metadata }),
/// }
/// ```
///
/// where `media-type` and `filename` are `option<string>` and `metadata` is
/// `option<map<string, json>>`.
pub fn standard_part_schema_type() -> SchemaType {
    SchemaType::variant(vec![
        case(
            names::TEXT_CASE,
            part_record((names::TEXT_FIELD, SchemaType::string())),
        ),
        case(
            names::BINARY_CASE,
            part_record((
                names::CONTENT_FIELD,
                SchemaType::variant(vec![
                    case(names::INLINE_CASE, SchemaType::binary(Default::default())),
                    case(names::URL_CASE, SchemaType::url(Default::default())),
                ]),
            )),
        ),
        case(
            names::DATA_CASE,
            part_record((names::DATA_FIELD, SchemaType::json())),
        ),
    ])
}

/// The standard multimodal value: a `list<part>` marked with
/// [`Role::StandardMultimodal`].
pub fn standard_multimodal_schema_type() -> SchemaType {
    let mut ty = SchemaType::list(standard_part_schema_type());
    ty.metadata_mut().role = Some(Role::StandardMultimodal);
    ty
}

/// The task update, marked with [`Role::TaskUpdate`]:
///
/// ```text
/// variant {
///   progress(standard-multimodal),
///   artifact({ id: string, parts: standard-multimodal, append: bool, last: bool }),
/// }
/// ```
pub fn task_update_schema_type() -> SchemaType {
    let mut ty = SchemaType::variant(vec![
        case(names::PROGRESS_CASE, standard_multimodal_schema_type()),
        case(
            names::ARTIFACT_CASE,
            SchemaType::record_from_fields([
                (names::ID_FIELD, SchemaType::string()),
                (names::PARTS_FIELD, standard_multimodal_schema_type()),
                (names::APPEND_FIELD, SchemaType::bool()),
                (names::LAST_FIELD, SchemaType::bool()),
            ]),
        ),
    ]);
    ty.metadata_mut().role = Some(Role::TaskUpdate);
    ty
}

/// Whether `ty` (resolved against `graph`) carries [`Role::StandardMultimodal`].
pub fn is_standard_multimodal_schema_type(
    graph: &SchemaGraph,
    ty: &SchemaType,
) -> Result<bool, RefResolutionError> {
    has_role(graph, ty, &Role::StandardMultimodal)
}

/// Whether `ty` (resolved against `graph`) carries [`Role::TaskUpdate`].
pub fn is_task_update_schema_type(
    graph: &SchemaGraph,
    ty: &SchemaType,
) -> Result<bool, RefResolutionError> {
    has_role(graph, ty, &Role::TaskUpdate)
}

pub(super) fn has_role(
    graph: &SchemaGraph,
    ty: &SchemaType,
    role: &Role,
) -> Result<bool, RefResolutionError> {
    Ok(ty.metadata().role.as_ref() == Some(role)
        || graph.resolve_ref(ty)?.metadata().role.as_ref() == Some(role))
}

/// Check that a type marked with [`Role::StandardMultimodal`] or
/// [`Role::TaskUpdate`] has that role's shape. Case and field names, their
/// order, and payload structure must match; metadata other than the role and
/// the restrictions of `binary` and `url` are not compared. Returns `Ok` for
/// any other role.
pub fn check_role_shape(graph: &SchemaGraph, ty: &SchemaType) -> Result<(), String> {
    let expected = match &ty.metadata().role {
        Some(Role::StandardMultimodal) => standard_multimodal_schema_type(),
        Some(Role::TaskUpdate) => task_update_schema_type(),
        _ => return Ok(()),
    };
    let actual = graph.resolve_ref(ty).map_err(|e| e.to_string())?;
    compare_shape(graph, &expected, actual, &mut Vec::new())
}

pub(super) fn compare_shape(
    graph: &SchemaGraph,
    expected: &SchemaType,
    actual: &SchemaType,
    path: &mut Vec<String>,
) -> Result<(), String> {
    let actual_role = actual.metadata().role.clone();
    let actual = graph.resolve_ref(actual).map_err(|e| e.to_string())?;
    let actual_role = actual_role.or_else(|| actual.metadata().role.clone());
    let at = |path: &Vec<String>| {
        if path.is_empty() {
            "the root".to_string()
        } else {
            format!("`{}`", path.join("."))
        }
    };
    // The root carries the role being checked, so only nested roles are compared.
    if !path.is_empty() && expected.metadata().role != actual_role {
        return Err(format!(
            "{} must have role {:?}, found {:?}",
            at(path),
            expected.metadata().role,
            actual_role
        ));
    }
    match (expected, actual) {
        (SchemaType::Record { fields: e, .. }, SchemaType::Record { fields: a, .. }) => {
            let e_names: Vec<&str> = e.iter().map(|f| f.name.as_str()).collect();
            let a_names: Vec<&str> = a.iter().map(|f| f.name.as_str()).collect();
            if e_names != a_names {
                return Err(format!(
                    "{} must have the fields {e_names:?}, found {a_names:?}",
                    at(path)
                ));
            }
            for (e, a) in e.iter().zip(a) {
                path.push(e.name.clone());
                compare_shape(graph, &e.body, &a.body, path)?;
                path.pop();
            }
            Ok(())
        }
        (SchemaType::Variant { cases: e, .. }, SchemaType::Variant { cases: a, .. }) => {
            let e_names: Vec<&str> = e.iter().map(|c| c.name.as_str()).collect();
            let a_names: Vec<&str> = a.iter().map(|c| c.name.as_str()).collect();
            if e_names != a_names {
                return Err(format!(
                    "{} must have the cases {e_names:?}, found {a_names:?}",
                    at(path)
                ));
            }
            for (e, a) in e.iter().zip(a) {
                path.push(e.name.clone());
                match (&e.payload, &a.payload) {
                    (Some(e), Some(a)) => compare_shape(graph, e, a, path)?,
                    (None, None) => {}
                    _ => {
                        return Err(format!("{} has a different payload", at(path)));
                    }
                }
                path.pop();
            }
            Ok(())
        }
        (SchemaType::List { element: e, .. }, SchemaType::List { element: a, .. })
        | (SchemaType::Option { inner: e, .. }, SchemaType::Option { inner: a, .. }) => {
            compare_shape(graph, e, a, path)
        }
        (
            SchemaType::Map {
                key: ek, value: ev, ..
            },
            SchemaType::Map {
                key: ak, value: av, ..
            },
        ) => {
            compare_shape(graph, ek, ak, path)?;
            compare_shape(graph, ev, av, path)
        }
        (SchemaType::String { .. }, SchemaType::String { .. })
        | (SchemaType::Bool { .. }, SchemaType::Bool { .. })
        | (SchemaType::Json { .. }, SchemaType::Json { .. })
        | (SchemaType::Binary { .. }, SchemaType::Binary { .. })
        | (SchemaType::Url { .. }, SchemaType::Url { .. }) => Ok(()),
        _ => Err(format!(
            "{} must be {}, found {}",
            at(path),
            kind_name(expected),
            kind_name(actual)
        )),
    }
}

fn kind_name(ty: &SchemaType) -> &'static str {
    match ty {
        SchemaType::Record { .. } => "a record",
        SchemaType::Variant { .. } => "a variant",
        SchemaType::List { .. } => "a list",
        SchemaType::Option { .. } => "an option",
        SchemaType::Map { .. } => "a map",
        SchemaType::String { .. } => "a string",
        SchemaType::Bool { .. } => "a bool",
        SchemaType::Json { .. } => "json",
        SchemaType::Binary { .. } => "binary",
        SchemaType::Url { .. } => "a url",
        _ => "another type",
    }
}

/// Optional fields every standard part carries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartAnnotations {
    pub media_type: Option<String>,
    pub filename: Option<String>,
    /// Metadata entries in order; each value is JSON text.
    pub metadata: Option<Vec<(String, String)>>,
}

/// The content of a binary part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BinaryPartContent {
    Inline(Vec<u8>),
    Url(String),
}

/// One part of the standard multimodal value, as a host-side model of
/// [`standard_part_schema_type`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandardPart {
    Text {
        text: String,
        annotations: PartAnnotations,
    },
    Binary {
        content: BinaryPartContent,
        annotations: PartAnnotations,
    },
    /// `data` holds JSON text.
    Data {
        data: String,
        annotations: PartAnnotations,
    },
}

/// A task update, as a host-side model of [`task_update_schema_type`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskUpdate {
    Progress(Vec<StandardPart>),
    Artifact {
        id: String,
        parts: Vec<StandardPart>,
        append: bool,
        last: bool,
    },
}

fn variant_value(case: u32, payload: SchemaValue) -> SchemaValue {
    SchemaValue::Variant(VariantValuePayload {
        case,
        payload: Some(Box::new(payload)),
    })
}

fn option_value(value: Option<SchemaValue>) -> SchemaValue {
    SchemaValue::Option {
        inner: value.map(Box::new),
    }
}

fn expect_variant<'a>(
    value: &'a SchemaValue,
    what: &str,
) -> Result<(u32, &'a SchemaValue), String> {
    match value {
        SchemaValue::Variant(VariantValuePayload {
            case,
            payload: Some(payload),
        }) => Ok((*case, payload)),
        _ => Err(format!("expected {what} as a variant with a payload")),
    }
}

fn expect_record<'a, const N: usize>(
    value: &'a SchemaValue,
    what: &str,
) -> Result<&'a [SchemaValue; N], String> {
    match value {
        SchemaValue::Record { fields } => fields
            .as_slice()
            .try_into()
            .map_err(|_| format!("expected {what} as a record of {N} fields")),
        _ => Err(format!("expected {what} as a record")),
    }
}

fn expect_string(value: &SchemaValue, what: &str) -> Result<String, String> {
    match value {
        SchemaValue::String(s) => Ok(s.clone()),
        _ => Err(format!("expected {what} as a string")),
    }
}

fn expect_option<'a>(
    value: &'a SchemaValue,
    what: &str,
) -> Result<Option<&'a SchemaValue>, String> {
    match value {
        SchemaValue::Option { inner } => Ok(inner.as_deref()),
        _ => Err(format!("expected {what} as an option")),
    }
}

fn expect_list<'a>(value: &'a SchemaValue, what: &str) -> Result<&'a [SchemaValue], String> {
    match value {
        SchemaValue::List { elements } => Ok(elements),
        _ => Err(format!("expected {what} as a list")),
    }
}

impl PartAnnotations {
    fn to_values(&self) -> [SchemaValue; 3] {
        [
            option_value(self.media_type.clone().map(SchemaValue::String)),
            option_value(self.filename.clone().map(SchemaValue::String)),
            option_value(self.metadata.as_ref().map(|entries| {
                SchemaValue::Map {
                    entries: entries
                        .iter()
                        .map(|(k, v)| {
                            (SchemaValue::String(k.clone()), SchemaValue::Json(v.clone()))
                        })
                        .collect(),
                }
            })),
        ]
    }

    fn from_values(values: &[SchemaValue]) -> Result<Self, String> {
        let [media_type, filename, metadata] = values else {
            return Err("expected the media-type, filename and metadata fields".into());
        };
        let string = |v: &SchemaValue, what: &str| {
            expect_option(v, what)?
                .map(|v| expect_string(v, what))
                .transpose()
        };
        let metadata = match expect_option(metadata, names::METADATA_FIELD)? {
            None => None,
            Some(SchemaValue::Map { entries }) => Some(
                entries
                    .iter()
                    .map(|(k, v)| match v {
                        SchemaValue::Json(json) => {
                            Ok((expect_string(k, "a metadata key")?, json.clone()))
                        }
                        _ => Err("expected a metadata value as json".to_string()),
                    })
                    .collect::<Result<_, String>>()?,
            ),
            Some(_) => return Err("expected metadata as a map".into()),
        };
        Ok(Self {
            media_type: string(media_type, names::MEDIA_TYPE_FIELD)?,
            filename: string(filename, names::FILENAME_FIELD)?,
            metadata,
        })
    }
}

impl StandardPart {
    pub fn annotations(&self) -> &PartAnnotations {
        match self {
            StandardPart::Text { annotations, .. }
            | StandardPart::Binary { annotations, .. }
            | StandardPart::Data { annotations, .. } => annotations,
        }
    }

    /// The value of this part under [`standard_part_schema_type`].
    pub fn to_schema_value(&self) -> SchemaValue {
        let (case, first, annotations) = match self {
            StandardPart::Text { text, annotations } => (
                TEXT_PART_CASE,
                SchemaValue::String(text.clone()),
                annotations,
            ),
            StandardPart::Binary {
                content,
                annotations,
            } => {
                let content = match content {
                    BinaryPartContent::Inline(bytes) => variant_value(
                        BINARY_INLINE_CASE,
                        SchemaValue::Binary(BinaryValuePayload {
                            bytes: bytes.clone(),
                            mime_type: None,
                        }),
                    ),
                    BinaryPartContent::Url(url) => {
                        variant_value(BINARY_URL_CASE, SchemaValue::Url { url: url.clone() })
                    }
                };
                (BINARY_PART_CASE, content, annotations)
            }
            StandardPart::Data { data, annotations } => {
                (DATA_PART_CASE, SchemaValue::Json(data.clone()), annotations)
            }
        };
        let [media_type, filename, metadata] = annotations.to_values();
        variant_value(
            case,
            SchemaValue::Record {
                fields: vec![first, media_type, filename, metadata],
            },
        )
    }

    /// Read a value of [`standard_part_schema_type`].
    pub fn from_schema_value(value: &SchemaValue) -> Result<Self, String> {
        let (case, payload) = expect_variant(value, "a standard part")?;
        let [first, rest @ ..] = expect_record::<4>(payload, "a standard part")?;
        let annotations = PartAnnotations::from_values(rest)?;
        match case {
            TEXT_PART_CASE => Ok(StandardPart::Text {
                text: expect_string(first, names::TEXT_FIELD)?,
                annotations,
            }),
            BINARY_PART_CASE => {
                let content = match expect_variant(first, names::CONTENT_FIELD)? {
                    (BINARY_INLINE_CASE, SchemaValue::Binary(payload)) => {
                        BinaryPartContent::Inline(payload.bytes.clone())
                    }
                    (BINARY_URL_CASE, SchemaValue::Url { url }) => {
                        BinaryPartContent::Url(url.clone())
                    }
                    _ => return Err("expected binary content as inline bytes or a url".into()),
                };
                Ok(StandardPart::Binary {
                    content,
                    annotations,
                })
            }
            DATA_PART_CASE => match first {
                SchemaValue::Json(data) => Ok(StandardPart::Data {
                    data: data.clone(),
                    annotations,
                }),
                _ => Err("expected the data of a data part as json".into()),
            },
            other => Err(format!("unknown standard part case {other}")),
        }
    }
}

/// The value of `parts` under [`standard_multimodal_schema_type`].
pub fn standard_multimodal_value(parts: &[StandardPart]) -> SchemaValue {
    SchemaValue::List {
        elements: parts.iter().map(StandardPart::to_schema_value).collect(),
    }
}

/// Read a value of [`standard_multimodal_schema_type`].
pub fn standard_multimodal_from_value(value: &SchemaValue) -> Result<Vec<StandardPart>, String> {
    expect_list(value, "a standard multimodal value")?
        .iter()
        .map(StandardPart::from_schema_value)
        .collect()
}

impl TaskUpdate {
    /// The value of this update under [`task_update_schema_type`].
    pub fn to_schema_value(&self) -> SchemaValue {
        match self {
            TaskUpdate::Progress(parts) => {
                variant_value(PROGRESS_CASE, standard_multimodal_value(parts))
            }
            TaskUpdate::Artifact {
                id,
                parts,
                append,
                last,
            } => variant_value(
                ARTIFACT_CASE,
                SchemaValue::Record {
                    fields: vec![
                        SchemaValue::String(id.clone()),
                        standard_multimodal_value(parts),
                        SchemaValue::Bool(*append),
                        SchemaValue::Bool(*last),
                    ],
                },
            ),
        }
    }

    /// Read a value of [`task_update_schema_type`].
    pub fn from_schema_value(value: &SchemaValue) -> Result<Self, String> {
        match expect_variant(value, "a task update")? {
            (PROGRESS_CASE, parts) => {
                Ok(TaskUpdate::Progress(standard_multimodal_from_value(parts)?))
            }
            (ARTIFACT_CASE, artifact) => {
                let [id, parts, append, last] = expect_record::<4>(artifact, "an artifact")?;
                let flag = |v: &SchemaValue, what: &str| match v {
                    SchemaValue::Bool(b) => Ok(*b),
                    _ => Err(format!("expected {what} as a bool")),
                };
                Ok(TaskUpdate::Artifact {
                    id: expect_string(id, names::ID_FIELD)?,
                    parts: standard_multimodal_from_value(parts)?,
                    append: flag(append, names::APPEND_FIELD)?,
                    last: flag(last, names::LAST_FIELD)?,
                })
            }
            (other, _) => Err(format!("unknown task update case {other}")),
        }
    }

    /// A progress update.
    pub fn progress(parts: impl IntoIterator<Item = StandardPart>) -> Self {
        TaskUpdate::Progress(parts.into_iter().collect())
    }

    /// An artifact update with `append` and `last` both `false`.
    pub fn artifact(id: impl Into<String>, parts: impl IntoIterator<Item = StandardPart>) -> Self {
        TaskUpdate::Artifact {
            id: id.into(),
            parts: parts.into_iter().collect(),
            append: false,
            last: false,
        }
    }
}

impl StandardPart {
    /// A text part.
    pub fn text(text: impl Into<String>) -> Self {
        StandardPart::Text {
            text: text.into(),
            annotations: PartAnnotations::default(),
        }
    }

    /// An inline binary part with its media type.
    pub fn binary(bytes: Vec<u8>, media_type: impl Into<String>) -> Self {
        StandardPart::Binary {
            content: BinaryPartContent::Inline(bytes),
            annotations: PartAnnotations {
                media_type: Some(media_type.into()),
                ..PartAnnotations::default()
            },
        }
    }

    /// A binary part that references its content by URL.
    pub fn url(url: impl Into<String>) -> Self {
        StandardPart::Binary {
            content: BinaryPartContent::Url(url.into()),
            annotations: PartAnnotations::default(),
        }
    }

    /// A data part holding JSON text.
    pub fn data(json: impl Into<String>) -> Self {
        StandardPart::Data {
            data: json.into(),
            annotations: PartAnnotations::default(),
        }
    }

    pub fn annotations_mut(&mut self) -> &mut PartAnnotations {
        match self {
            StandardPart::Text { annotations, .. }
            | StandardPart::Binary { annotations, .. }
            | StandardPart::Data { annotations, .. } => annotations,
        }
    }
}

impl IntoSchema for StandardPart {
    fn type_id() -> TypeId {
        TypeId::new("golem.StandardPart")
    }

    fn register_in(_builder: &mut SchemaBuilder) -> SchemaType {
        standard_part_schema_type()
    }

    fn to_value(&self) -> SchemaValue {
        self.to_schema_value()
    }
}

impl FromSchema for StandardPart {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        Self::from_schema_value(value).map_err(FromSchemaError::custom)
    }
}

impl IntoSchema for TaskUpdate {
    fn type_id() -> TypeId {
        TypeId::new("golem.TaskUpdate")
    }

    fn register_in(_builder: &mut SchemaBuilder) -> SchemaType {
        task_update_schema_type()
    }

    fn to_value(&self) -> SchemaValue {
        self.to_schema_value()
    }
}

impl FromSchema for TaskUpdate {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        Self::from_schema_value(value).map_err(FromSchemaError::custom)
    }
}
