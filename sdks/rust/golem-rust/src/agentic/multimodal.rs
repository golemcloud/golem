// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::SchemaValue;
use crate::agentic::{
    MultimodalSchema, Schema, StructuredSchema, UnstructuredBinary, UnstructuredText,
};
use crate::schema::SchemaGraph;
use crate::schema::VariantValuePayload;
pub use crate::schema::multimodal::{BinaryPartContent, PartAnnotations, StandardPart, TaskUpdate};
use crate::schema::wit::{direct, wire};

#[doc(hidden)]
pub trait MultimodalWire {
    fn append_modality_cases(builder: &mut direct::WireSchemaBuilder)
    -> Vec<wire::VariantCaseType>;

    fn contains_stream(_: &mut std::collections::HashSet<&'static str>) -> bool {
        false
    }
}

/// Represents Multimodal input data for agent functions.
/// Note that you cannot mix a multimodal input with other input types
///
/// # Example
///
/// ```
/// use golem_rust::agentic::{MultimodalAdvanced};
/// use golem_rust::MultimodalSchema;
///
/// // Create a multimodal dataset with text and image inputs
/// let multimodal_data = MultimodalAdvanced::new([
///     Input::Text("foo".to_string()),
///     Input::Image(vec![1, 2, 3])
/// ]);
///
/// #[derive(MultimodalSchema)]
/// enum Input {
///     Text(String),
///     Image(Vec<u8>),
/// }
///
/// // Function that shows how an agent might receive multimodal input
/// fn my_agent_method(input: MultimodalAdvanced<Input>) {
///     // handle the multimodal input here
/// }
///
/// my_agent_method(multimodal_data);
/// ```
///
/// The dynamic representation of this type would have variants corresponding to each variant of the `Input` enum,
/// and they are `text` and `image` holding `String` and `Vec<u8>` respectively.
///
/// # Notes
/// - Each variant of the `Input` enum represents a **modality**.
/// - The `Multimodal` type can take a variable number of such variants.
/// - If `Multimodal` is used in agents, their schema will reflect both
///   the **multimodal structure** and **type of each modality**.
/// - Unlike a plain `Vec<MultimodalInput>`, this type carries additional semantic and schema-level information
///   that indicates the data represents a *multimodal input* — not just a generic list.
///
pub struct MultimodalAdvanced<T> {
    pub items: Vec<T>,
}

impl<T: direct::IntoWire> direct::IntoWire for MultimodalAdvanced<T> {
    fn preflight(&self, resources: &mut direct::WirePreflight) -> Result<(), direct::WireError> {
        self.items.preflight(resources)
    }

    async fn prepare_wire(&self) -> Result<(), direct::WireError> {
        self.items.prepare_wire().await
    }

    fn write_wire(
        &self,
        writer: &mut direct::WireWriter,
    ) -> Result<wire::ValueNodeIndex, direct::WireError> {
        self.items.write_wire(writer)
    }
}

impl<T: direct::FromWire> direct::FromWire for MultimodalAdvanced<T> {
    fn read_wire(
        reader: &mut direct::WireReader,
        index: wire::ValueNodeIndex,
    ) -> Result<Self, direct::WireError> {
        Ok(Self {
            items: Vec::<T>::read_wire(reader, index)?,
        })
    }
}

impl<T: MultimodalWire> direct::WireSchema for MultimodalAdvanced<T> {
    fn contains_stream(seen: &mut std::collections::HashSet<&'static str>) -> bool {
        T::contains_stream(seen)
    }

    fn append_schema(builder: &mut direct::WireSchemaBuilder) -> wire::TypeNodeIndex {
        let cases = T::append_modality_cases(builder);
        let element = builder.push(wire::SchemaTypeBody::VariantType(cases));
        let mut metadata = direct::empty_metadata();
        metadata.role = Some(wire::Role::Multimodal);
        builder.push_with_metadata(wire::SchemaTypeBody::ListType(element), metadata)
    }
}

impl<T: MultimodalSchema> MultimodalAdvanced<T> {
    /// Create a Multimodal input data for agent functions.
    /// Note that you cannot mix a multimodal input with other input types
    ///
    /// # Example
    ///
    /// ```
    /// use golem_rust::agentic::{MultimodalAdvanced};
    /// use golem_rust::MultimodalSchema;
    ///
    /// // Create a multimodal dataset with text and image inputs
    /// let multimodal_data = MultimodalAdvanced::new([
    ///     Input::Text("foo".to_string()),
    ///     Input::Image(vec![1, 2, 3])
    /// ]);
    ///
    /// #[derive(MultimodalSchema)]
    /// enum Input {
    ///     Text(String),
    ///     Image(Vec<u8>),
    /// }
    ///
    /// // Function that shows how an agent might receive multimodal input
    /// fn my_agent_method(input: MultimodalAdvanced<Input>) {
    ///     // handle the multimodal input here
    /// }
    ///
    /// my_agent_method(multimodal_data);
    /// ```
    ///
    /// For the standard multimodal value of text, binary and data parts that A2A and MCP share, use `Multimodal`.
    ///
    pub fn new<I>(items: I) -> Self
    where
        I: IntoIterator<Item = T>,
    {
        Self {
            items: items.into_iter().collect(),
        }
    }

    pub fn get_schema() -> Vec<(String, SchemaGraph)> {
        T::get_multimodal_schema()
    }

    // With Multimodal schema we get name and schema value
    pub fn to_name_and_schema_values(self) -> Result<Vec<(String, SchemaValue)>, String> {
        let items = self.items;

        let mut elements = Vec::new();

        for item in items {
            let serialized = <T as MultimodalSchema>::to_schema_value(item)?;
            elements.push(serialized);
        }

        Ok(elements)
    }

    pub fn from_schema_values(
        elems: Vec<(String, SchemaValue)>,
    ) -> Result<MultimodalAdvanced<T>, String> {
        let mut items = Vec::new();

        for (name, value) in elems {
            let item = <T as MultimodalSchema>::from_schema_value(name, value)?;
            items.push(item);
        }

        Ok(MultimodalAdvanced { items })
    }

    pub fn convert_to_schema_value(self) -> Result<SchemaValue, String> {
        let schemas = T::get_multimodal_schema();
        let mut elements = Vec::new();
        for item in self.items {
            let name = <T as MultimodalSchema>::get_name(&item);
            let (value_name, element) = <T as MultimodalSchema>::to_schema_value(item)?;
            if value_name != name {
                return Err(format!(
                    "Multimodal item name mismatch: get_name returned '{name}', to_schema_value returned '{value_name}'"
                ));
            }
            let Some(case) = schemas
                .iter()
                .position(|(schema_name, _)| schema_name == &name)
            else {
                return Err(format!("Unknown multimodal item '{name}'"));
            };
            elements.push(SchemaValue::Variant(VariantValuePayload {
                case: case as u32,
                payload: Some(Box::new(element)),
            }));
        }

        Ok(SchemaValue::List { elements })
    }

    pub fn convert_from_schema_value(
        value: SchemaValue,
        case_names: Vec<String>,
    ) -> Result<Self, String> {
        match value {
            SchemaValue::List { elements } => {
                let mut items = Vec::new();
                for value in elements {
                    let SchemaValue::Variant(VariantValuePayload { case, payload }) = value else {
                        return Err(format!("Expected multimodal variant item, got {value:?}"));
                    };
                    let name = case_names
                        .get(case as usize)
                        .ok_or_else(|| format!("Unknown multimodal case index: {case}"))?;
                    let payload = payload
                        .ok_or_else(|| format!("Missing payload for multimodal item '{name}'"))?;
                    let item = <T as MultimodalSchema>::from_schema_value(name.clone(), *payload)?;
                    items.push(item);
                }
                Ok(MultimodalAdvanced { items })
            }
            other => Err(format!("Expected Multimodal list, got {other:?}")),
        }
    }
}

impl<T: MultimodalSchema> Schema for MultimodalAdvanced<T> {
    fn get_type() -> StructuredSchema {
        StructuredSchema::Default(crate::agentic::multimodal_schema_graph(
            &T::get_multimodal_schema(),
        ))
    }

    fn to_schema_value(self) -> Result<SchemaValue, String> {
        self.convert_to_schema_value()
    }

    fn from_schema_value(value: SchemaValue, schema: StructuredSchema) -> Result<Self, String>
    where
        Self: Sized,
    {
        let StructuredSchema::Default(schema) = schema;
        Self::convert_from_schema_value(
            value,
            multimodal_case_names_from_schema_graph(&schema)
                .ok_or_else(|| "Expected Multimodal schema".to_string())?,
        )
    }
}

fn multimodal_case_names_from_schema_graph(schema: &SchemaGraph) -> Option<Vec<String>> {
    if schema.root.metadata().role.as_ref() != Some(&crate::schema::Role::Multimodal) {
        return None;
    }

    let crate::schema::SchemaType::List { element, .. } = &schema.root else {
        return None;
    };
    let crate::schema::SchemaType::Variant { cases, .. } = element.as_ref() else {
        return None;
    };

    Some(cases.iter().map(|case| case.name.clone()).collect())
}

/// The standard multimodal value: a list of text, binary and data parts.
///
/// It is the value that A2A, MCP and the other Golem protocols share, and the
/// only multimodal type an A2A handler accepts.
///
/// # Example
/// ```
/// use golem_rust::agentic::*;
///
/// let multimodal_data = Multimodal::new([
///     BasicModality::text("foo"),
///     BasicModality::binary(vec![1, 2, 3], "image/png"),
///     BasicModality::url("https://example.com/report.pdf"),
///     BasicModality::data(r#"{"pages": 3}"#),
/// ]);
///
/// fn my_agent_method(input: Multimodal) {
///     // handle the multimodal input here
/// }
///
/// my_agent_method(multimodal_data);
/// ```
///
/// If you need your own modalities, use `MultimodalCustom<T>` or
/// `MultimodalAdvanced<T>`.
pub struct Multimodal {
    parts: Vec<StandardPart>,
}

/// One part of a [`Multimodal`] value.
pub type BasicModality = StandardPart;

impl Multimodal {
    pub fn new<I>(items: I) -> Self
    where
        I: IntoIterator<Item = StandardPart>,
    {
        Multimodal {
            parts: items.into_iter().collect(),
        }
    }

    pub fn items(&self) -> &Vec<StandardPart> {
        &self.parts
    }

    pub fn into_items(self) -> Vec<StandardPart> {
        self.parts
    }
}

impl direct::IntoWire for Multimodal {
    const NEEDS_PREPARATION: bool = false;

    fn write_wire(
        &self,
        writer: &mut direct::WireWriter,
    ) -> Result<wire::ValueNodeIndex, direct::WireError> {
        self.parts.write_wire(writer)
    }
}

impl direct::FromWire for Multimodal {
    fn read_wire(
        reader: &mut direct::WireReader,
        index: wire::ValueNodeIndex,
    ) -> Result<Self, direct::WireError> {
        Ok(Multimodal {
            parts: Vec::read_wire(reader, index)?,
        })
    }
}

impl direct::WireSchema for Multimodal {
    fn append_schema(builder: &mut direct::WireSchemaBuilder) -> wire::TypeNodeIndex {
        crate::schema::multimodal::append_standard_multimodal_schema(builder)
    }
}

impl Schema for Multimodal {
    fn get_type() -> StructuredSchema {
        StructuredSchema::Default(SchemaGraph {
            defs: vec![],
            root: crate::schema::multimodal::standard_multimodal_schema_type(),
        })
    }

    fn to_schema_value(self) -> Result<SchemaValue, String> {
        Ok(crate::schema::multimodal::standard_multimodal_value(
            &self.parts,
        ))
    }

    fn from_schema_value(value: SchemaValue, _schema: StructuredSchema) -> Result<Self, String>
    where
        Self: Sized,
    {
        Ok(Multimodal {
            parts: crate::schema::multimodal::standard_multimodal_from_value(&value)?,
        })
    }
}

impl<T: Schema + direct::IntoWire> direct::IntoWire for MultimodalCustom<T> {
    fn preflight(&self, resources: &mut direct::WirePreflight) -> Result<(), direct::WireError> {
        direct::IntoWire::preflight(&self.value, resources)
    }

    async fn prepare_wire(&self) -> Result<(), direct::WireError> {
        direct::IntoWire::prepare_wire(&self.value).await
    }

    fn write_wire(
        &self,
        writer: &mut direct::WireWriter,
    ) -> Result<wire::ValueNodeIndex, direct::WireError> {
        direct::IntoWire::write_wire(&self.value, writer)
    }
}

impl<T: Schema + direct::FromWire> direct::FromWire for MultimodalCustom<T> {
    fn read_wire(
        reader: &mut direct::WireReader,
        index: wire::ValueNodeIndex,
    ) -> Result<Self, direct::WireError> {
        Ok(Self {
            value: direct::FromWire::read_wire(reader, index)?,
        })
    }
}

impl<T: Schema + direct::WireSchema> direct::WireSchema for MultimodalCustom<T> {
    fn contains_stream(seen: &mut std::collections::HashSet<&'static str>) -> bool {
        <MultimodalAdvanced<CustomModality<T>> as direct::WireSchema>::contains_stream(seen)
    }

    fn append_schema(builder: &mut direct::WireSchemaBuilder) -> wire::TypeNodeIndex {
        <MultimodalAdvanced<CustomModality<T>> as direct::WireSchema>::append_schema(builder)
    }
}

/// The text and binary modalities of [`MultimodalCustom`].
#[derive(crate::FromWire, crate::IntoWire)]
pub enum UnstructuredModality {
    Text(UnstructuredText),
    Binary(UnstructuredBinary<String>),
}

impl MultimodalWire for UnstructuredModality {
    fn append_modality_cases(
        builder: &mut direct::WireSchemaBuilder,
    ) -> Vec<wire::VariantCaseType> {
        vec![
            wire::VariantCaseType {
                name: "Text".to_string(),
                payload: Some(<UnstructuredText as direct::WireSchema>::append_schema(
                    builder,
                )),
                metadata: direct::empty_metadata(),
            },
            wire::VariantCaseType {
                name: "Binary".to_string(),
                payload: Some(
                    <UnstructuredBinary<String> as direct::WireSchema>::append_schema(builder),
                ),
                metadata: direct::empty_metadata(),
            },
        ]
    }
}

impl UnstructuredModality {
    pub fn text(text: String) -> UnstructuredModality {
        UnstructuredModality::Text(UnstructuredText::from_inline_any(text))
    }

    pub fn binary<MT: ToString>(data: Vec<u8>, mime_type: MT) -> UnstructuredModality {
        UnstructuredModality::Binary(UnstructuredBinary::from_inline(data, mime_type.to_string()))
    }
}

impl MultimodalSchema for UnstructuredModality {
    fn get_multimodal_schema() -> Vec<(String, SchemaGraph)> {
        vec![
            (
                "Text".to_string(),
                <UnstructuredText>::get_type()
                    .get_schema_graph()
                    .expect("internal error: unable to get schema graph for UnstructuredText"),
            ),
            (
                "Binary".to_string(),
                UnstructuredBinary::<String>::get_type()
                    .get_schema_graph()
                    .expect("internal error: unable to get schema graph for UnstructuredBinary"),
            ),
        ]
    }

    fn get_name(&self) -> String {
        match self {
            UnstructuredModality::Text(_) => "Text".to_string(),
            UnstructuredModality::Binary(_) => "Binary".to_string(),
        }
    }

    fn to_schema_value(self) -> Result<(String, SchemaValue), String>
    where
        Self: Sized,
    {
        match self {
            UnstructuredModality::Text(text) => Ok(("Text".to_string(), text.to_schema_value()?)),
            UnstructuredModality::Binary(binary) => {
                Ok(("Binary".to_string(), binary.to_schema_value()?))
            }
        }
    }

    fn from_schema_value(name: String, value: SchemaValue) -> Result<Self, String>
    where
        Self: Sized,
    {
        match name.as_str() {
            "Text" => {
                let text =
                    UnstructuredText::from_schema_value(value, <UnstructuredText>::get_type())?;
                Ok(UnstructuredModality::Text(text))
            }
            "Binary" => {
                let binary = UnstructuredBinary::<String>::from_schema_value(
                    value,
                    <UnstructuredBinary<String>>::get_type(),
                )?;
                Ok(UnstructuredModality::Binary(binary))
            }
            _ => Err(format!("Unknown modality name: {}", name)),
        }
    }
}

pub struct MultimodalCustom<T: Schema> {
    value: MultimodalAdvanced<CustomModality<T>>,
}

impl<T: Schema> MultimodalCustom<T> {
    /// Create a Multimodal input data for agent functions with basic types: Text and Binary.
    ///
    /// # Example
    /// ```ignore
    /// use golem_rust::agentic::*;
    /// use golem_rust::{FromSchema, IntoSchema, MultimodalSchema};
    ///
    /// // Define a custom type
    /// #[derive(IntoSchema, FromSchema)]
    /// struct MyCustomType {
    ///   x: String,
    ///   y: i32,
    /// }
    ///
    /// // Create a multimodal dataset with text, binary and custom inputs
    /// let multimodal_data: MultimodalCustom<MyCustomType> = MultimodalCustom::new([
    ///     CustomModality::text("foo".to_string()),
    ///     CustomModality::binary(vec![1, 2, 3], "image/png"),
    ///     CustomModality::Custom(MyCustomType { x: "bar".to_string(), y: 42 }),
    /// ]);
    /// // Function that shows how an agent might receive multimodal input
    /// fn my_agent_method(input: MultimodalCustom<MyCustomType>) {
    ///     // handle the multimodal input here
    /// }
    /// my_agent_method(multimodal_data);
    /// ```
    /// The dynamic representation of this type would have three variants: "text", "binary" and "custom"
    /// holding `UnstructuredText`, `UnstructuredBinary`, `CustomType` respectively.
    ///
    pub fn new<I>(items: I) -> Self
    where
        I: IntoIterator<Item = CustomModality<T>>,
    {
        MultimodalCustom {
            value: MultimodalAdvanced::new(items),
        }
    }

    pub fn items(&self) -> &Vec<CustomModality<T>> {
        &self.value.items
    }
}

impl<T: Schema> Schema for MultimodalCustom<T> {
    fn get_type() -> StructuredSchema {
        MultimodalAdvanced::<CustomModality<T>>::get_type()
    }

    fn to_schema_value(self) -> Result<SchemaValue, String> {
        self.value.to_schema_value()
    }

    fn from_schema_value(value: SchemaValue, schema: StructuredSchema) -> Result<Self, String>
    where
        Self: Sized,
    {
        let advanced = MultimodalAdvanced::<CustomModality<T>>::from_schema_value(value, schema)?;

        Ok(MultimodalCustom { value: advanced })
    }
}

pub enum CustomModality<T: Schema> {
    Basic(UnstructuredModality),
    Custom(T),
}

impl<T: Schema + direct::WireSchema> MultimodalWire for CustomModality<T> {
    fn contains_stream(seen: &mut std::collections::HashSet<&'static str>) -> bool {
        <T as direct::WireSchema>::contains_stream(seen)
    }

    fn append_modality_cases(
        builder: &mut direct::WireSchemaBuilder,
    ) -> Vec<wire::VariantCaseType> {
        let mut cases = UnstructuredModality::append_modality_cases(builder);
        cases.push(wire::VariantCaseType {
            name: "Custom".to_string(),
            payload: Some(T::append_schema(builder)),
            metadata: direct::empty_metadata(),
        });
        cases
    }
}

impl<T: Schema + direct::IntoWire> direct::IntoWire for CustomModality<T> {
    fn preflight(&self, resources: &mut direct::WirePreflight) -> Result<(), direct::WireError> {
        match self {
            Self::Basic(value) => value.preflight(resources),
            Self::Custom(value) => value.preflight(resources),
        }
    }

    async fn prepare_wire(&self) -> Result<(), direct::WireError> {
        match self {
            Self::Basic(value) => value.prepare_wire().await,
            Self::Custom(value) => value.prepare_wire().await,
        }
    }

    fn write_wire(
        &self,
        writer: &mut direct::WireWriter,
    ) -> Result<wire::ValueNodeIndex, direct::WireError> {
        match self {
            Self::Basic(value) => value.write_wire(writer),
            Self::Custom(value) => {
                let payload = value.write_wire(writer)?;
                Ok(writer.push(wire::SchemaValueNode::VariantValue(
                    wire::VariantValuePayload {
                        case: 2,
                        payload: Some(payload),
                    },
                )))
            }
        }
    }
}

impl<T: Schema + direct::FromWire> direct::FromWire for CustomModality<T> {
    fn read_wire(
        reader: &mut direct::WireReader,
        index: wire::ValueNodeIndex,
    ) -> Result<Self, direct::WireError> {
        let wire::SchemaValueNode::VariantValue(variant) = reader.take(index)? else {
            return Err(direct::WireError::Shape("modality variant"));
        };
        let payload = variant
            .payload
            .ok_or(direct::WireError::Shape("modality payload"))?;
        match variant.case {
            0 => Ok(Self::Basic(UnstructuredModality::Text(
                UnstructuredText::read_wire(reader, payload)?,
            ))),
            1 => Ok(Self::Basic(UnstructuredModality::Binary(
                UnstructuredBinary::<String>::read_wire(reader, payload)?,
            ))),
            2 => Ok(Self::Custom(T::read_wire(reader, payload)?)),
            _ => Err(direct::WireError::Shape("modality case")),
        }
    }
}

impl<T: Schema> CustomModality<T> {
    pub fn text(text: String) -> CustomModality<T> {
        CustomModality::Basic(UnstructuredModality::text(text))
    }

    pub fn binary<MT: ToString>(data: Vec<u8>, mime_type: MT) -> CustomModality<T> {
        CustomModality::Basic(UnstructuredModality::binary(data, mime_type.to_string()))
    }

    pub fn custom(value: T) -> CustomModality<T> {
        CustomModality::Custom(value)
    }
}

impl<T: Schema> MultimodalSchema for CustomModality<T> {
    fn get_multimodal_schema() -> Vec<(String, SchemaGraph)> {
        let mut schema = UnstructuredModality::get_multimodal_schema();

        schema.push((
            "Custom".to_string(),
            T::get_type()
                .get_schema_graph()
                .expect("internal error: unable to get schema graph for Custom modality"),
        ));
        schema
    }

    fn get_name(&self) -> String {
        match self {
            CustomModality::Basic(basic) => basic.get_name(),
            CustomModality::Custom(_) => "Custom".to_string(),
        }
    }

    fn to_schema_value(self) -> Result<(String, SchemaValue), String>
    where
        Self: Sized,
    {
        match self {
            CustomModality::Basic(basic) => basic.to_schema_value(),
            CustomModality::Custom(custom) => Ok(("Custom".to_string(), custom.to_schema_value()?)),
        }
    }

    fn from_schema_value(name: String, value: SchemaValue) -> Result<Self, String>
    where
        Self: Sized,
    {
        match name.as_str() {
            "Text" | "Binary" => {
                let basic = UnstructuredModality::from_schema_value(name, value)?;
                Ok(CustomModality::Basic(basic))
            }
            "Custom" => {
                let custom = T::from_schema_value(value, T::get_type())?;
                Ok(CustomModality::Custom(custom))
            }
            _ => Err(format!("Unknown modality name: {}", name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::multimodal::check_role_shape;
    use crate::schema::wit::decode_value;
    use test_r::test;

    fn decoded_schema<T: direct::WireSchema>() -> SchemaGraph {
        crate::schema::wit::decode_graph(&direct::schema::<T>()).unwrap()
    }

    #[test]
    fn standard_wire_schemas_have_the_host_role_shapes() {
        let multimodal = decoded_schema::<Multimodal>();
        assert_eq!(
            multimodal.root.metadata().role,
            Some(crate::schema::Role::StandardMultimodal)
        );
        check_role_shape(&multimodal, &multimodal.root).unwrap();

        let update = decoded_schema::<TaskUpdate>();
        assert_eq!(
            update.root.metadata().role,
            Some(crate::schema::Role::TaskUpdate)
        );
        check_role_shape(&update, &update.root).unwrap();
    }

    #[test]
    fn standard_values_round_trip_through_the_wire() {
        let mut annotated = StandardPart::binary(vec![0, 159, 255], "image/png");
        annotated.annotations_mut().filename = Some("photo.png".to_string());
        annotated.annotations_mut().metadata = Some(vec![
            ("z".to_string(), r#"{"n":[1,null]}"#.to_string()),
            ("a".to_string(), "true".to_string()),
        ]);
        let mut empty_metadata = StandardPart::url("https://example.com/r.pdf");
        empty_metadata.annotations_mut().metadata = Some(vec![]);
        let parts = vec![
            StandardPart::text("hello"),
            annotated,
            empty_metadata,
            StandardPart::data(r#"{"b":[1.5],"a":"x"}"#),
        ];

        let multimodal = Multimodal::new(parts.clone());
        let decoded = decode_value(direct::encode(&multimodal).unwrap()).unwrap();
        assert_eq!(
            decoded,
            crate::schema::multimodal::standard_multimodal_value(&parts)
        );
        let read: Multimodal = direct::decode(direct::encode(&multimodal).unwrap()).unwrap();
        assert_eq!(read.into_items(), parts);

        for update in [
            TaskUpdate::progress([StandardPart::text("working")]),
            TaskUpdate::Artifact {
                id: "summary".to_string(),
                parts: parts.clone(),
                append: true,
                last: false,
            },
            TaskUpdate::Artifact {
                id: "summary".to_string(),
                parts: vec![],
                append: false,
                last: true,
            },
        ] {
            assert_eq!(
                decode_value(direct::encode(&update).unwrap()).unwrap(),
                TaskUpdate::to_schema_value(&update)
            );
            let tree = direct::encode(&update).unwrap();
            assert_eq!(direct::decode::<TaskUpdate>(tree).unwrap(), update);
        }
    }

    #[test]
    fn invalid_json_in_a_data_part_is_rejected_on_write() {
        let multimodal = Multimodal::new([StandardPart::data("{not json")]);
        assert!(matches!(
            direct::encode(&multimodal),
            Err(direct::WireError::InvalidJson(_))
        ));
    }
}
