// Copyright 2024 Golem Cloud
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

use crate::printer::*;
use crate::rust::lib_gen::{Module, ModuleDef, ModuleName};
use crate::rust::model_gen::RefCache;
use crate::rust::printer::*;
use crate::rust::types::{
    DataType, RustPrinter, RustResult, escape_keywords, ref_or_box_schema_type, ref_or_schema_type,
};
use crate::{Error, Result};
use convert_case::{Case, Casing};
use indexmap::IndexMap;
use itertools::Itertools;
use openapiv3::{
    OpenAPI, Operation, Parameter, ParameterData, ParameterSchemaOrContent, PathItem, ReferenceOr,
    RequestBody, Response, Schema, SchemaKind, StatusCode, Tag, Type,
};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathElement {
    Const(String),
    Param { name: String },
}

impl PathElement {
    pub fn from_string(p: &str) -> PathElement {
        if p.starts_with('{') && p.ends_with('}') {
            PathElement::Param {
                name: p
                    .strip_prefix('{')
                    .unwrap()
                    .strip_suffix('}')
                    .unwrap()
                    .to_string(),
            }
        } else {
            PathElement::Const(p.to_string())
        }
    }

    pub fn name(&self) -> String {
        match self {
            PathElement::Const(name) => name.to_string(),
            PathElement::Param { name } => name.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
struct Path(Vec<PathElement>);

impl Path {
    pub fn common_prefix(&self, that: Path) -> Path {
        if self.0.starts_with(&that.0) {
            return that;
        }

        let elems: Vec<PathElement> = self
            .0
            .iter()
            .zip(that.0)
            .take_while(|(a, b)| a == &b)
            .map(|(_, e)| e)
            .collect();

        Path(elems)
    }

    pub fn from_string(path: &str) -> Path {
        let elems: Vec<PathElement> = path
            .split('/')
            .filter(|p| !p.trim().is_empty())
            .map(PathElement::from_string)
            .collect();

        Path(elems)
    }

    pub fn strip_prefix(&self, prefix_len: usize) -> Path {
        let slice = &self.0[prefix_len..];
        Path(slice.to_vec())
    }

    pub fn method_name(&self, method: &str) -> String {
        #[allow(unstable_name_collisions)]
        let name: String = self
            .0
            .iter()
            .map(|e| e.name().to_case(Case::Snake))
            .intersperse("_".to_string())
            .collect();

        if name.is_empty() {
            method.to_string()
        } else {
            format!("{name}_{method}")
        }
    }
}

struct PathOperation {
    path: Path,
    original_path: String,
    method: String,
    op: Operation,
}

#[derive(Debug, Clone)]
struct Method {
    name: String,
    path: Path,
    original_path: String,
    http_method: String,
    params: Vec<Param>,
    result: DataType,
    /// The success response is binary and declares response headers, so the method gives the
    /// headers with the bytes.
    result_headers: bool,
    result_status_codes: Vec<StatusCode>,
    errors: MethodErrors,
}

fn error_name(method_name: &str, error_kind: &ErrorKind) -> String {
    match error_kind {
        ErrorKind::Common { name } => name.clone(),
        ErrorKind::Custom { prefix } => {
            format!("{prefix}{}Error", method_name.to_case(Case::UpperCamel))
        }
    }
}

fn client_error() -> RustPrinter {
    rust_name("crate", "Error")
}

impl Method {
    fn render_declaration(&self, error_kind: &ErrorKind) -> RustPrinter {
        let params = self
            .params
            .iter()
            .map(|p| unit() + ", " + p.render_declaration())
            .reduce(|acc, e| acc + e)
            .unwrap_or_else(unit);

        let result = if self.result_headers {
            unit()
                + "("
                + self.result.render_declaration(false)
                + ", "
                + rust_name("reqwest::header", "HeaderMap")
                + ")"
        } else {
            self.result.render_declaration(false)
        };

        #[rustfmt::skip]
        let code = unit() + "async fn " + &self.name + "(&self" + params + ") -> Result<" + result + ", " + client_error() + "<" + error_name(&self.name, error_kind) + ">>";

        code
    }

    fn get_path_param(&self, original_name: &str) -> Option<&Param> {
        self.params
            .iter()
            .find(|p| p.kind == ParamKind::Path && p.original_name == original_name)
    }
}

enum ErrorKind {
    Common { name: String },
    Custom { prefix: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MethodErrors {
    codes: BTreeMap<StatusCode, DataType>,
}

#[derive(Debug, Clone)]
struct Param {
    original_name: String,
    name: String,
    tpe: DataType,
    required: bool,
    kind: ParamKind,
}

#[derive(Debug, Clone)]
pub struct RequestBodyParams {
    params: IndexMap<ContentType, Vec<Param>>,
}

impl RequestBodyParams {
    fn has_single_content_type(&self) -> bool {
        self.params.len() == 1
    }

    fn get_default_request_body_param(&self) -> Option<&Vec<Param>> {
        self.params
            .values()
            .next()
            .filter(|_| self.has_single_content_type())
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct ContentType(pub String);

impl ContentType {
    pub fn is_json(&self) -> bool {
        self.0 == "application/json"
    }

    pub fn is_yaml(&self) -> bool {
        self.0 == "application/x-yaml"
    }
}

impl Param {
    fn render_declaration(&self) -> RustPrinter {
        let type_name = self.tpe.render_declaration(true);

        let type_name = if self.required {
            type_name
        } else {
            unit() + "Option<" + type_name + ">"
        };

        unit() + &self.name + ": " + type_name
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParamKind {
    Path,
    Query,
    Header,
    Cookie,
    Body,
    Multipart,
}

impl ParamKind {
    fn from_parameter(param: &Parameter) -> ParamKind {
        match param {
            Parameter::Query { .. } => ParamKind::Query,
            Parameter::Header { .. } => ParamKind::Header,
            Parameter::Path { .. } => ParamKind::Path,
            Parameter::Cookie { .. } => ParamKind::Cookie,
        }
    }
}

fn tag_operations(
    tag: &Option<Tag>,
    path: &str,
    path_item: &ReferenceOr<PathItem>,
) -> Vec<PathOperation> {
    if let Some(item) = path_item.as_item() {
        if let Some(tag) = tag {
            item.iter()
                .filter(|(_, op)| {
                    op.tags.contains(&tag.name) && !is_websocket_upgrade_operation(op)
                })
                .map(|(method, op)| PathOperation {
                    path: Path::from_string(path),
                    original_path: path.to_string(),
                    method: method.to_string(),
                    op: op.clone(),
                })
                .collect()
        } else {
            item.iter()
                .filter(|(_, op)| op.tags.is_empty() && !is_websocket_upgrade_operation(op))
                .map(|(method, op)| PathOperation {
                    path: Path::from_string(path),
                    original_path: path.to_string(),
                    method: method.to_string(),
                    op: op.clone(),
                })
                .collect()
        }
    } else {
        Vec::new()
    }
}

fn is_websocket_upgrade_operation(operation: &Operation) -> bool {
    operation
        .responses
        .responses
        .contains_key(&StatusCode::Code(101))
}

fn match_tag(tag: &Option<Tag>, path_item: &ReferenceOr<PathItem>) -> bool {
    if let Some(item) = path_item.as_item() {
        if let Some(tag) = tag {
            item.iter().any(|(_, op)| op.tags.contains(&tag.name))
        } else {
            item.iter().any(|(_, op)| op.tags.is_empty())
        }
    } else {
        false
    }
}

fn param_data_to_type(data: &ParameterData, ref_cache: &mut RefCache) -> Result<DataType> {
    match &data.format {
        ParameterSchemaOrContent::Schema(ref_or_schema) => {
            ref_or_schema_type(ref_or_schema, ref_cache, None)
        }
        ParameterSchemaOrContent::Content(_) => {
            Err(Error::unimplemented("Content parameter is not supported."))
        }
    }
}

fn parameter(p: &ReferenceOr<Parameter>, ref_cache: &mut RefCache) -> Result<Param> {
    if let Some(param) = p.as_item() {
        let param_type = param_data_to_type(param.parameter_data_ref(), ref_cache)?;

        Ok(Param {
            original_name: param.parameter_data_ref().name.to_string(),
            name: param.parameter_data_ref().name.to_case(Case::Snake),
            tpe: param_type,
            required: param.parameter_data_ref().required,
            kind: ParamKind::from_parameter(param),
        })
    } else {
        Err(Error::unimplemented("Unexpected ref parameter."))
    }
}

fn request_body_params(
    body: &ReferenceOr<RequestBody>,
    ref_cache: &mut RefCache,
) -> Result<RequestBodyParams> {
    let mut content_type_params = IndexMap::new();

    match body {
        ReferenceOr::Reference { reference } => {
            return Err(Error::unimplemented(format!(
                "Unexpected ref request body: '{reference}'."
            )));
        }
        ReferenceOr::Item(body) => {
            for (content_type, media_type) in &body.content {
                if content_type.starts_with("application/json") || content_type == "*/*" {
                    let schema = match &media_type.schema {
                        None => Err(Error::unimplemented("JSON content without schema.")),
                        Some(schema) => Ok(schema),
                    };

                    content_type_params.insert(
                        ContentType(content_type.clone()),
                        vec![Param {
                            original_name: "".to_string(),
                            name: "value".to_string(),
                            tpe: ref_or_schema_type(
                                schema?,
                                ref_cache,
                                Some(content_type.clone()),
                            )?,
                            required: body.required,
                            kind: ParamKind::Body,
                        }],
                    );
                } else if content_type == "application/octet-stream" {
                    content_type_params.insert(
                        ContentType(content_type.clone()),
                        vec![Param {
                            original_name: "".to_string(),
                            name: "value".to_string(),
                            tpe: DataType::Binary,
                            required: body.required,
                            kind: ParamKind::Body,
                        }],
                    );
                } else if content_type.contains("application/x-yaml") {
                    let schema = match &media_type.schema {
                        None => Err(Error::unimplemented("YAML content without schema.")),
                        Some(schema) => Ok(schema),
                    };

                    let param = Param {
                        original_name: "".to_string(),
                        name: "value".to_string(),
                        tpe: ref_or_schema_type(schema?, ref_cache, Some(content_type.clone()))?,
                        required: body.required,
                        kind: ParamKind::Body,
                    };

                    content_type_params.insert(ContentType(content_type.clone()), vec![param]);
                } else if content_type == "multipart/form-data" {
                    match &media_type.schema {
                        None => {
                            return Err(Error::unimplemented("Multipart content without schema."));
                        }
                        Some(schema) => match schema {
                            ReferenceOr::Reference { reference } => {
                                return Err(Error::unimplemented(format!(
                                    "Unexpected ref multipart schema: '{reference}'."
                                )));
                            }
                            ReferenceOr::Item(schema) => match &schema.schema_kind {
                                SchemaKind::Type(Type::Object(obj)) => {
                                    fn multipart_param(
                                        name: &str,
                                        required: bool,
                                        schema: &ReferenceOr<Box<Schema>>,
                                        ref_cache: &mut RefCache,
                                    ) -> Result<Param> {
                                        Ok(Param {
                                            original_name: name.to_string(),
                                            name: name.to_case(Case::Snake),
                                            tpe: ref_or_box_schema_type(schema, ref_cache)?,
                                            required,
                                            kind: ParamKind::Multipart,
                                        })
                                    }

                                    let params = obj
                                        .properties
                                        .iter()
                                        .map(|(name, schema)| {
                                            multipart_param(
                                                name,
                                                body.required && obj.required.contains(name),
                                                schema,
                                                ref_cache,
                                            )
                                        })
                                        .collect::<Result<Vec<_>>>()?;

                                    content_type_params
                                        .insert(ContentType(content_type.clone()), params);
                                }
                                _ => {
                                    return Err(Error::unimplemented(
                                        "Object schema expected for multipart request body.",
                                    ));
                                }
                            },
                        },
                    }
                } else {
                    return Err(Error::unimplemented(format!(
                        "Request body content type: '{content_type}'."
                    )));
                }
            }
        }
    }

    Ok(RequestBodyParams {
        params: content_type_params,
    })
}

fn parameters(op: &PathOperation, ref_cache: &mut RefCache) -> Result<Vec<Param>> {
    op.op
        .parameters
        .iter()
        .map(|p| parameter(p, ref_cache))
        .collect()
}

fn as_code(code: &StatusCode) -> Option<u16> {
    match code {
        StatusCode::Code(code) => Some(*code),
        StatusCode::Range(_) => None,
    }
}

fn as_range(code: &StatusCode) -> Option<u16> {
    match code {
        StatusCode::Code(_) => None,
        StatusCode::Range(v) => Some(*v),
    }
}

fn is_success_code(code: &StatusCode) -> bool {
    if let Some(code) = as_code(code) {
        (200..300).contains(&code)
    } else {
        false
    }
}

fn is_success_range(code: &StatusCode) -> bool {
    if let Some(v) = as_range(code) {
        v == 2
    } else {
        false
    }
}

fn response_type(response: &ReferenceOr<Response>, ref_cache: &mut RefCache) -> Result<DataType> {
    match response {
        ReferenceOr::Reference { reference } => Err(Error::unimplemented(format!(
            "Reference in response top level: {reference}"
        ))),
        ReferenceOr::Item(resp) => {
            if resp.content.is_empty() {
                // No content case
                Ok(DataType::Unit)
            } else if resp.content.len() == 1 {
                let (content_type, media_type) = resp.content.first().unwrap();

                if content_type.starts_with("application/json") {
                    let schema = match &media_type.schema {
                        None => Err(Error::unimplemented(
                            "JSON response content without schema.",
                        )),
                        Some(schema) => Ok(schema),
                    };

                    Ok(ref_or_schema_type(
                        schema?,
                        ref_cache,
                        Some(content_type.clone()),
                    )?)
                } else if content_type == "application/octet-stream" {
                    Ok(DataType::Binary)
                } else {
                    Err(Error::unimplemented(format!(
                        "Response content type: {content_type}"
                    )))
                }
            } else {
                Err(Error::unimplemented(
                    "Response content with not exactly 1 option.",
                ))
            }
        }
    }
}

/// Whether the success response `response` of type `result` gives its headers: a binary response
/// that declares response headers.
fn result_headers(response: &ReferenceOr<Response>, result: &DataType) -> bool {
    *result == DataType::Binary
        && matches!(response, ReferenceOr::Item(response) if !response.headers.is_empty())
}

fn method_result(
    responses: &IndexMap<StatusCode, ReferenceOr<Response>>,
    ref_cache: &mut RefCache,
) -> Result<(StatusCode, DataType, bool)> {
    let code_res = responses
        .iter()
        .filter(|(code, _)| is_success_code(code))
        .min_by_key(|(code, _)| as_code(code));

    let res = code_res.or_else(|| responses.iter().find(|(code, _)| is_success_range(code)));

    if let Some((code, resp)) = res {
        let result = response_type(resp, ref_cache)?;
        let headers = result_headers(resp, &result);
        Ok((code.clone(), result, headers))
    } else {
        Err(Error::unimplemented("No success results in API."))
    }
}

fn method_errors(
    responses: &IndexMap<StatusCode, ReferenceOr<Response>>,
    result_codes: &[StatusCode],
    ref_cache: &mut RefCache,
) -> Result<MethodErrors> {
    let codes: Result<BTreeMap<StatusCode, DataType>> = responses
        .iter()
        .filter(|(code, _)| !result_codes.contains(code))
        .map(|(code, resp)| response_type(resp, ref_cache).map(|t| (code.clone(), t)))
        .collect();

    Ok(MethodErrors { codes: codes? })
}

fn trait_methods_specific_to_content_type(
    op: &PathOperation,
    prefix_length: usize,
    ref_cache: &mut RefCache,
) -> Result<Vec<Method>> {
    let (result_code, result_type, result_headers) =
        method_result(&op.op.responses.responses, ref_cache)?;

    let name = op
        .op
        .operation_id
        .as_ref()
        .map(|op_id| op_id.to_case(Case::Snake))
        .unwrap_or_else(|| op.path.strip_prefix(prefix_length).method_name(&op.method));

    let mut main_params = parameters(op, ref_cache)?;

    if let Some(body) = &op.op.request_body {
        let content_specific = request_body_params(body, ref_cache)?;

        if let Some(request_body_params) = content_specific.get_default_request_body_param() {
            main_params.extend(request_body_params.iter().cloned());
            return Ok(vec![create_method(
                name,
                op,
                &main_params,
                result_type,
                result_headers,
                result_code,
                ref_cache,
            )?]);
        }

        let mut methods = Vec::new();
        for (content_type, params) in content_specific.params {
            let method_name = match_content_type(content_type, &name)?;
            let new_params = [main_params.clone(), params].concat();
            methods.push(create_method(
                method_name,
                op,
                &new_params,
                result_type.clone(),
                result_headers,
                result_code.clone(),
                ref_cache,
            )?);
        }

        Ok(methods)
    } else {
        Ok(vec![create_method(
            name,
            op,
            &main_params,
            result_type,
            result_headers,
            result_code,
            ref_cache,
        )?])
    }
}

fn create_method(
    name: String,
    op: &PathOperation,
    params: &[Param],
    result_type: DataType,
    result_has_headers: bool,
    result_code: StatusCode,
    ref_cache: &mut RefCache,
) -> Result<Method> {
    let mut result_status_codes = vec![result_code.clone()];
    for (code, response) in &op.op.responses.responses {
        if *code != result_code
            && (is_success_code(code) || is_success_range(code))
            && response_type(response, ref_cache)? == result_type
            && result_headers(response, &result_type) == result_has_headers
        {
            result_status_codes.push(code.clone());
        }
    }
    let errors = method_errors(&op.op.responses.responses, &result_status_codes, ref_cache)?;
    Ok(Method {
        name,
        path: op.path.clone(),
        original_path: op.original_path.clone(),
        http_method: op.method.to_string(),
        params: params.to_vec(),
        result: result_type,
        result_headers: result_has_headers,
        result_status_codes,
        errors,
    })
}

fn match_content_type(content_type: ContentType, base_name: &str) -> Result<String> {
    if content_type.is_json() {
        Ok(format!("{}_json", base_name))
    } else if content_type.is_yaml() {
        Ok(format!("{}_yaml", base_name))
    } else {
        Err(Error::unimplemented(
            "Multiple content types supported only for JSON and YAML",
        ))
    }
}

fn trait_methods(
    operations: &[PathOperation],
    prefix_length: usize,
    ref_cache: &mut RefCache,
) -> Result<Vec<Method>> {
    let res = operations
        .iter()
        .map(|op| trait_methods_specific_to_content_type(op, prefix_length, ref_cache))
        .collect::<Result<Vec<Vec<_>>>>()?;

    Ok(res.into_iter().flatten().collect())
}

#[derive(Debug, Clone)]
enum CodeConvention {
    Absent,
    Required,
}

#[derive(Debug, Clone)]
struct UnionVariant {
    variant_name: String,
    model_name: String,
}

#[derive(Debug, Clone)]
struct AdditionalField {
    wire_name: String,
    rust_name: String,
}

#[derive(Debug, Clone)]
enum ErrorConvention {
    Single {
        code: CodeConvention,
        additional_fields: Vec<AdditionalField>,
    },
    Multiple {
        code: CodeConvention,
        additional_fields: Vec<AdditionalField>,
    },
    Union {
        variants: Vec<UnionVariant>,
    },
    Unknown,
}

fn infer_error_conventions(open_api: &OpenAPI) -> HashMap<String, ErrorConvention> {
    let mut result = HashMap::new();

    if let Some(components) = &open_api.components {
        for (schema_name, schema_ref) in &components.schemas {
            let model_name = schema_name.to_case(Case::UpperCamel);

            let convention = match schema_ref {
                ReferenceOr::Item(schema) => infer_error_convention_for_schema(open_api, schema),
                ReferenceOr::Reference { .. } => ErrorConvention::Unknown,
            };

            result.insert(model_name, convention);
        }
    }

    result
}

fn infer_error_convention_for_schema(open_api: &OpenAPI, schema: &Schema) -> ErrorConvention {
    match &schema.schema_kind {
        SchemaKind::Type(Type::Object(obj)) => {
            let has_error = obj
                .properties
                .get("error")
                .is_some_and(|schema| is_string_schema_ref(open_api, schema));
            let has_errors = obj
                .properties
                .get("errors")
                .is_some_and(|schema| is_array_of_string_schema_ref(open_api, schema));

            let code = infer_code_convention(open_api, obj);

            if has_error {
                ErrorConvention::Single {
                    code,
                    additional_fields: infer_additional_fields(obj, &["code", "error"]),
                }
            } else if has_errors {
                ErrorConvention::Multiple {
                    code,
                    additional_fields: infer_additional_fields(obj, &["code", "errors"]),
                }
            } else {
                ErrorConvention::Unknown
            }
        }
        SchemaKind::Any(any) if !any.one_of.is_empty() => {
            if let Some(discriminator) = &schema.schema_data.discriminator {
                let variants = discriminator
                    .mapping
                    .iter()
                    .filter_map(|(variant_name, case_reference)| {
                        resolve_union_payload_model_name(open_api, case_reference).map(
                            |model_name| UnionVariant {
                                variant_name: variant_name.to_case(Case::UpperCamel),
                                model_name,
                            },
                        )
                    })
                    .collect::<Vec<_>>();

                if variants.is_empty() {
                    ErrorConvention::Unknown
                } else {
                    ErrorConvention::Union { variants }
                }
            } else {
                ErrorConvention::Unknown
            }
        }
        _ => ErrorConvention::Unknown,
    }
}

fn infer_additional_fields(
    object_type: &openapiv3::ObjectType,
    normalized_fields: &[&str],
) -> Vec<AdditionalField> {
    object_type
        .properties
        .keys()
        .filter(|name| !normalized_fields.contains(&name.as_str()))
        .map(|name| AdditionalField {
            wire_name: name.clone(),
            rust_name: escape_keywords(&name.to_case(Case::Snake)),
        })
        .collect()
}

fn resolve_union_payload_model_name(open_api: &OpenAPI, case_reference: &str) -> Option<String> {
    let case_schema_name = case_reference.strip_prefix("#/components/schemas/")?;
    let components = open_api.components.as_ref()?;
    let case_schema = components.schemas.get(case_schema_name)?.as_item()?;

    match &case_schema.schema_kind {
        SchemaKind::AllOf { all_of } => all_of.iter().find_map(|schema| match schema {
            ReferenceOr::Reference { reference } => reference
                .strip_prefix("#/components/schemas/")
                .map(|name| name.to_case(Case::UpperCamel)),
            ReferenceOr::Item(_) => None,
        }),
        _ => None,
    }
}

fn resolve_schema_by_reference<'a>(open_api: &'a OpenAPI, reference: &str) -> Option<&'a Schema> {
    let schema_name = reference.strip_prefix("#/components/schemas/")?;
    open_api
        .components
        .as_ref()?
        .schemas
        .get(schema_name)?
        .as_item()
}

fn resolve_schema_ref<'a>(
    open_api: &'a OpenAPI,
    schema: &'a ReferenceOr<Box<Schema>>,
) -> Option<&'a Schema> {
    match schema {
        ReferenceOr::Reference { reference } => resolve_schema_by_reference(open_api, reference),
        ReferenceOr::Item(schema) => Some(schema),
    }
}

fn is_string_schema(schema: &Schema) -> bool {
    matches!(&schema.schema_kind, SchemaKind::Type(Type::String(_)))
}

fn is_string_schema_ref(open_api: &OpenAPI, schema: &ReferenceOr<Box<Schema>>) -> bool {
    resolve_schema_ref(open_api, schema).is_some_and(is_string_schema)
}

fn is_array_of_string_schema(schema: &Schema) -> bool {
    match &schema.schema_kind {
        SchemaKind::Type(Type::Array(array)) => {
            array.items.as_ref().is_some_and(|items| match items {
                ReferenceOr::Reference { .. } => false,
                ReferenceOr::Item(item) => is_string_schema(item),
            })
        }
        _ => false,
    }
}

fn is_array_of_string_schema_ref(open_api: &OpenAPI, schema: &ReferenceOr<Box<Schema>>) -> bool {
    resolve_schema_ref(open_api, schema).is_some_and(is_array_of_string_schema)
}

fn infer_code_convention(
    open_api: &OpenAPI,
    object_type: &openapiv3::ObjectType,
) -> CodeConvention {
    if object_type
        .properties
        .get("code")
        .is_some_and(|schema| is_string_schema_ref(open_api, schema))
    {
        CodeConvention::Required
    } else {
        CodeConvention::Absent
    }
}

fn render_errors_expr_for_model(
    model_name: &str,
    body_var: &str,
    conventions: &HashMap<String, ErrorConvention>,
    visited: &mut HashSet<String>,
) -> RustPrinter {
    if !visited.insert(model_name.to_string()) {
        return unit() + rust_name("crate", "ErrorMessages") + "::None";
    }

    let result = match conventions
        .get(model_name)
        .unwrap_or(&ErrorConvention::Unknown)
    {
        ErrorConvention::Single { .. } => {
            unit() + rust_name("crate", "ErrorMessages") + "::One(&" + body_var + ".error)"
        }
        ErrorConvention::Multiple { .. } => {
            unit() + rust_name("crate", "ErrorMessages") + "::Many(&" + body_var + ".errors)"
        }
        ErrorConvention::Union { variants } => {
            let cases = variants
                .iter()
                .map(|variant| {
                    let mut branch_visited = visited.clone();
                    let expr = render_errors_expr_for_model(
                        &variant.model_name,
                        "inner",
                        conventions,
                        &mut branch_visited,
                    );

                    unit() + model_name + "::" + &variant.variant_name + "(inner) => " + expr + ","
                })
                .reduce(|acc, e| acc + " " + e)
                .unwrap_or_else(|| {
                    unit() + "_ => " + rust_name("crate", "ErrorMessages") + "::None,"
                });

            unit() + "match " + body_var + " { " + cases + " }"
        }
        ErrorConvention::Unknown => unit() + rust_name("crate", "ErrorMessages") + "::None",
    };

    visited.remove(model_name);
    result
}

fn render_code_expr_for_model(
    model_name: &str,
    body_var: &str,
    conventions: &HashMap<String, ErrorConvention>,
    visited: &mut HashSet<String>,
) -> RustPrinter {
    if !visited.insert(model_name.to_string()) {
        return unit() + "None";
    }

    let result = match conventions
        .get(model_name)
        .unwrap_or(&ErrorConvention::Unknown)
    {
        ErrorConvention::Single { code, .. } | ErrorConvention::Multiple { code, .. } => match code
        {
            CodeConvention::Absent => unit() + "None",
            CodeConvention::Required => unit() + "Some(" + body_var + ".code.as_str())",
        },
        ErrorConvention::Union { variants } => {
            let cases = variants
                .iter()
                .map(|variant| {
                    let mut branch_visited = visited.clone();
                    let expr = render_code_expr_for_model(
                        &variant.model_name,
                        "inner",
                        conventions,
                        &mut branch_visited,
                    );

                    unit() + model_name + "::" + &variant.variant_name + "(inner) => " + expr + ","
                })
                .reduce(|acc, e| acc + " " + e)
                .unwrap_or_else(|| unit() + "_ => None,");

            unit() + "match " + body_var + " { " + cases + " }"
        }
        ErrorConvention::Unknown => unit() + "None",
    };

    visited.remove(model_name);
    result
}

fn render_errors(
    method_name: &str,
    error_kind: &ErrorKind,
    errors: &MethodErrors,
    service_name: &str,
    conventions: &HashMap<String, ErrorConvention>,
) -> RustResult {
    let name = error_name(method_name, error_kind);

    let variant_cases = errors
        .codes
        .iter()
        .map(|(code, model)| {
            line(unit() + "Error" + code.to_string() + "(" + model.render_declaration(false) + "),")
        })
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    let status_cases = errors
        .codes
        .keys()
        .map(|code| {
            line(
                unit()
                    + name.clone()
                    + "::Error"
                    + code.to_string()
                    + "(_) => "
                    + code.to_string()
                    + ",",
            )
        })
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    let errors_cases = errors
        .codes
        .iter()
        .map(|(code, model)| {
            let body_binding = render_errors_case_binding(model, conventions);

            line(
                unit()
                    + name.clone()
                    + "::Error"
                    + code.to_string()
                    + "("
                    + body_binding
                    + ") => "
                    + render_error_body_to_errors(model, conventions)
                    + ",",
            )
        })
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    let code_cases = errors
        .codes
        .iter()
        .map(|(code, model)| {
            let body_binding = render_code_case_binding(model, conventions);

            line(
                unit()
                    + name.clone()
                    + "::Error"
                    + code.to_string()
                    + "("
                    + body_binding
                    + ") => "
                    + render_error_body_to_code(model, conventions)
                    + ",",
            )
        })
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    let display_cases = errors
        .codes
        .keys()
        .map(|code| {
            line(
                unit()
                    + name.clone()
                    + "::Error"
                    + code.to_string()
                    + "(body) => write!(f, \"{}\", format!(\"{body:?}\")),",
            )
        })
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    let status_code_impl = if errors.codes.is_empty() {
        line(unit() + "match *self {}")
    } else {
        line(unit() + "match self {") + indented(status_cases) + line("}")
    };

    let errors_impl = if errors.codes.is_empty() {
        line(unit() + "match *self {}")
    } else {
        line(unit() + "match self {") + indented(errors_cases) + line("}")
    };

    let code_impl = if errors.codes.is_empty() {
        line(unit() + "match *self {}")
    } else {
        line(unit() + "match self {") + indented(code_cases) + line("}")
    };

    let additional_fields_cases = errors
        .codes
        .iter()
        .map(|(code, model)| {
            let body_binding = render_additional_fields_case_binding(model, conventions);

            line(
                unit()
                    + name.clone()
                    + "::Error"
                    + code.to_string()
                    + "("
                    + body_binding
                    + ") => "
                    + render_error_body_to_additional_fields(model, conventions)
                    + ",",
            )
        })
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    let additional_fields_impl = if errors.codes.is_empty() {
        line(unit() + "match *self {}")
    } else {
        line(unit() + "match self {") + indented(additional_fields_cases) + line("}")
    };

    #[rustfmt::skip]
    let res = unit() +
        line(unit() + "#[derive(Debug)]") +
        line(unit() + "pub enum " + name.clone() + " {") +
        indented(
            variant_cases
        ) +
        line(unit() + "}") +
        line(unit() + "impl std::fmt::Display for " + name.clone() + " {") +
        indented(
            line(unit() + "fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {") +
                indented(
                    if !errors.codes.is_empty() {
                         line(unit() + "match self {") +
                         indented(display_cases) +
                         line(unit() + "}")
                       } else { line(unit() + indented(unit() + "write!(f, \"" + name.clone() + "\")")) }
                ) +
                line("}")
        ) +
        line("}") +
        line(unit() + "impl " + rust_name("crate", "ErrorInfo") + " for " + name.clone() + " {") +
        indented(
            line(unit() + "fn service_name() -> &'static str {") +
                indented(
                    line(unit() + "\"" + service_name.to_string() + "\"")
                ) +
            line("}") +
            line(unit() + "fn status_code(&self) -> u16 {") +
                indented(
                    status_code_impl
                ) +
            line("}") +
            line(unit() + "fn errors(&self) -> " + rust_name("crate", "ErrorMessages") + "<'_> {") +
                indented(
                    errors_impl
                ) +
            line("}") +
            line(unit() + "fn code(&self) -> Option<&str> {") +
                indented(
                    code_impl
                ) +
            line("}") +
            line(unit() + "fn additional_fields(&self) -> Option<" + rust_name("serde_json", "Map") + "<String, " + rust_name("serde_json", "Value") + ">> {") +
                indented(
                    additional_fields_impl
                ) +
            line("}")
        ) +
        line("}") +
        unit();

    Ok(res)
}

fn render_error_body_to_additional_fields(
    typ: &DataType,
    conventions: &HashMap<String, ErrorConvention>,
) -> RustPrinter {
    match typ {
        DataType::Model(model) => render_additional_fields_expr_for_model(
            &model.name,
            "body",
            conventions,
            &mut HashSet::new(),
        ),
        _ => unit() + "None",
    }
}

fn render_error_body_to_errors(
    typ: &DataType,
    conventions: &HashMap<String, ErrorConvention>,
) -> RustPrinter {
    match typ {
        DataType::Model(model) => {
            render_errors_expr_for_model(&model.name, "body", conventions, &mut HashSet::new())
        }
        _ => unit() + rust_name("crate", "ErrorMessages") + "::None",
    }
}

fn render_error_body_to_code(
    typ: &DataType,
    conventions: &HashMap<String, ErrorConvention>,
) -> RustPrinter {
    match typ {
        DataType::Model(model) => {
            render_code_expr_for_model(&model.name, "body", conventions, &mut HashSet::new())
        }
        _ => unit() + "None",
    }
}

fn render_code_case_binding(
    typ: &DataType,
    conventions: &HashMap<String, ErrorConvention>,
) -> &'static str {
    match typ {
        DataType::Model(model)
            if code_needs_body_for_model(&model.name, conventions, &mut HashSet::new()) =>
        {
            "body"
        }
        _ => "_",
    }
}

fn render_additional_fields_case_binding(
    typ: &DataType,
    conventions: &HashMap<String, ErrorConvention>,
) -> &'static str {
    match typ {
        DataType::Model(model)
            if additional_fields_needs_body_for_model(
                &model.name,
                conventions,
                &mut HashSet::new(),
            ) =>
        {
            "body"
        }
        _ => "_",
    }
}

fn render_errors_case_binding(
    typ: &DataType,
    conventions: &HashMap<String, ErrorConvention>,
) -> &'static str {
    match typ {
        DataType::Model(model)
            if errors_needs_body_for_model(&model.name, conventions, &mut HashSet::new()) =>
        {
            "body"
        }
        _ => "_",
    }
}

fn errors_needs_body_for_model(
    model_name: &str,
    conventions: &HashMap<String, ErrorConvention>,
    visited: &mut HashSet<String>,
) -> bool {
    if !visited.insert(model_name.to_string()) {
        return false;
    }

    let result = match conventions
        .get(model_name)
        .unwrap_or(&ErrorConvention::Unknown)
    {
        ErrorConvention::Single { .. } | ErrorConvention::Multiple { .. } => true,
        ErrorConvention::Unknown => false,
        ErrorConvention::Union { variants } => variants.iter().any(|variant| {
            errors_needs_body_for_model(&variant.model_name, conventions, &mut visited.clone())
        }),
    };

    visited.remove(model_name);
    result
}

fn code_needs_body_for_model(
    model_name: &str,
    conventions: &HashMap<String, ErrorConvention>,
    visited: &mut HashSet<String>,
) -> bool {
    if !visited.insert(model_name.to_string()) {
        return false;
    }

    let result = match conventions
        .get(model_name)
        .unwrap_or(&ErrorConvention::Unknown)
    {
        ErrorConvention::Single {
            code: CodeConvention::Required,
            ..
        }
        | ErrorConvention::Multiple {
            code: CodeConvention::Required,
            ..
        } => true,
        ErrorConvention::Single {
            code: CodeConvention::Absent,
            ..
        }
        | ErrorConvention::Multiple {
            code: CodeConvention::Absent,
            ..
        }
        | ErrorConvention::Unknown => false,
        ErrorConvention::Union { variants } => variants.iter().any(|variant| {
            code_needs_body_for_model(&variant.model_name, conventions, &mut visited.clone())
        }),
    };

    visited.remove(model_name);
    result
}

fn render_additional_fields_expr_for_model(
    model_name: &str,
    body_var: &str,
    conventions: &HashMap<String, ErrorConvention>,
    visited: &mut HashSet<String>,
) -> RustPrinter {
    if !visited.insert(model_name.to_string()) {
        return unit() + "None";
    }

    let result = match conventions
        .get(model_name)
        .unwrap_or(&ErrorConvention::Unknown)
    {
        ErrorConvention::Single {
            additional_fields, ..
        }
        | ErrorConvention::Multiple {
            additional_fields, ..
        } => render_additional_fields_expr(body_var, additional_fields),
        ErrorConvention::Union { variants } => {
            let cases = variants
                .iter()
                .map(|variant| {
                    let mut branch_visited = visited.clone();
                    let expr = render_additional_fields_expr_for_model(
                        &variant.model_name,
                        "inner",
                        conventions,
                        &mut branch_visited,
                    );

                    unit() + model_name + "::" + &variant.variant_name + "(inner) => " + expr + ","
                })
                .reduce(|acc, e| acc + " " + e)
                .unwrap_or_else(|| unit() + "_ => None,");

            unit() + "match " + body_var + " { " + cases + " }"
        }
        ErrorConvention::Unknown => unit() + "None",
    };

    visited.remove(model_name);
    result
}

fn render_additional_fields_expr(
    body_var: &str,
    additional_fields: &[AdditionalField],
) -> RustPrinter {
    if additional_fields.is_empty() {
        return unit() + "None";
    }

    let insertions = additional_fields
        .iter()
        .map(|field| {
            line(
                unit()
                    + "if let Ok(value) = "
                    + rust_name("serde_json", "to_value")
                    + "(&"
                    + body_var
                    + "."
                    + &field.rust_name
                    + ") {",
            ) + indented(
                line(unit() + "if !value.is_null() {")
                    + indented(line(
                        unit() + "fields.insert(\"" + &field.wire_name + "\".to_string(), value);",
                    ))
                    + line("}"),
            ) + line("}")
        })
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    unit()
        + line("{")
        + indented(
            line(unit() + "let mut fields = " + rust_name("serde_json", "Map") + "::new();")
                + insertions
                + line(unit() + "if fields.is_empty() {")
                + indented(line(unit() + "None"))
                + line(unit() + "} else {")
                + indented(line(unit() + "Some(fields)"))
                + line(unit() + "}"),
        )
        + line("}")
}

fn additional_fields_needs_body_for_model(
    model_name: &str,
    conventions: &HashMap<String, ErrorConvention>,
    visited: &mut HashSet<String>,
) -> bool {
    if !visited.insert(model_name.to_string()) {
        return false;
    }

    let result = match conventions
        .get(model_name)
        .unwrap_or(&ErrorConvention::Unknown)
    {
        ErrorConvention::Single {
            additional_fields, ..
        }
        | ErrorConvention::Multiple {
            additional_fields, ..
        } => !additional_fields.is_empty(),
        ErrorConvention::Unknown => false,
        ErrorConvention::Union { variants } => variants.iter().any(|variant| {
            additional_fields_needs_body_for_model(
                &variant.model_name,
                conventions,
                &mut visited.clone(),
            )
        }),
    };

    visited.remove(model_name);
    result
}

fn async_annotation() -> RustPrinter {
    unit() + "#[" + rust_name("async_trait", "async_trait") + "]"
}

fn render_path_param(method: &Method, name: &str) -> RustResult {
    match method.get_path_param(name) {
        None => Err(Error::unexpected(format!(
            "Can't find path parameter {name}"
        ))),
        Some(param) => match &param.tpe {
            DataType::String => Ok(unit() + &param.name),
            DataType::Uuid => Ok(unit() + "&" + &param.name + ".to_string()"),
            DataType::Model(_) => Ok(unit() + "&" + &param.name + ".to_string()"),
            DataType::Int(_) => Ok(unit() + "&" + &param.name + ".to_string()"),
            _ => Err(Error::unexpected(format!(
                "Unexpected param type {name}: {:?}",
                param.tpe
            ))),
        },
    }
}

fn render_path_element(method: &Method, e: &PathElement) -> RustResult {
    match e {
        PathElement::Const(segment) => Ok(indent() + r#".push(""# + segment + r#"")"#),
        PathElement::Param { name } => {
            Ok(indent() + ".push(" + render_path_param(method, name)? + ")")
        }
    }
}

#[rustfmt::skip]
fn unwrap_optional_param(name: &str, setter: RustPrinter) -> RustPrinter {
    line(unit() + "if let Some(" + name + ") = " + name + " {") +
        indented(
            setter
        ) +
        line("}")
}

#[rustfmt::skip]
fn for_param(name: &str, setter: RustPrinter) -> RustPrinter {
    line(unit() + "for " + name + " in " + name + " {") +
        indented(
            setter
        ) +
        line("}")
}

fn param_to_str(param: &Param) -> RustResult {
    param_tpe_to_str(&param.original_name, &param.name, &param.tpe)
}

fn param_tpe_to_str(original_name: &str, name: &str, tpe: &DataType) -> RustResult {
    match tpe {
        DataType::String => Ok(unit() + name),
        DataType::Uuid => Ok(unit() + name + ".to_string()"),
        DataType::Int(_) => Ok(unit() + name + ".to_string()"),
        DataType::Boolean => Ok(unit() + name + ".to_string()"),
        DataType::DateTime => Ok(unit() + name + ".to_string()"),
        DataType::Model(_) => Ok(unit() + name + ".to_string()"),
        _ => Err(Error::unexpected(format!(
            "Unexpected query param type {}: {:?}",
            original_name, tpe
        ))),
    }
}

fn query_setter(param: &Param) -> RustResult {
    let code = match &param.tpe {
        DataType::Array(tpe) => {
            #[rustfmt::skip] let setter =
                    line(unit() + r#"url.query_pairs_mut().append_pair(""# + &param.original_name + r#"", &"# + param_tpe_to_str(&param.original_name, &param.name, tpe)? + ");");

            for_param(&param.name, setter)
        }
        _ => {
            #[rustfmt::skip] let setter =
                    line(unit() + r#"url.query_pairs_mut().append_pair(""# + &param.original_name + r#"", &"# + param_to_str(param)? + ");");
            setter
        }
    };

    let code = if param.required {
        code
    } else {
        unwrap_optional_param(&param.name, code)
    };

    Ok(code)
}

fn header_setter(param: &Param) -> RustResult {
    #[rustfmt::skip]
    let code =
        line(unit() + r#"headers.append(""# + &param.original_name + r#"", "# + rust_name("reqwest::header", "HeaderValue") + "::from_str(&" + param_to_str(param)? + ")?);");

    let code = if param.required {
        code
    } else {
        unwrap_optional_param(&param.name, code)
    };

    Ok(code)
}

#[rustfmt::skip]
fn make_part(param: &Param) -> RustResult {
    let part_type = rust_name("reqwest::multipart", "Part");

    let inner =
        if param.tpe == DataType::Binary {
            Ok(indent() + r#"form = form.part(""# + &param.original_name + r#"", "# + part_type + "::stream(" + &param.name + r#").mime_str("application/octet-stream")?);"#)
        } else if param.tpe == DataType::String {
            Ok(indent() + r#"form = form.part(""# + &param.original_name + r#"", "# + part_type + "::text(" + &param.name + r#".to_string()).mime_str("text/plain; charset=utf-8")?);"#)
        }
        else if let DataType::Model(_) = param.tpe {
            Ok(indent() + r#"form = form.part(""# + &param.original_name + r#"", "# + part_type + "::text(crate::model::MultipartField::to_multipart_field(" + &param.name + r#")).mime_str(crate::model::MultipartField::mime_type("# + &param.name + r#"))?);"#)
        } else {
            Err(Error::unimplemented(format!("Unsupported multipart part type {:?}", param.tpe)))
        };

    if param.required {
        inner
    } else {
        Ok(
            indent() + line(unit() + r#"if let Some("# + &param.name + r#") = "# + &param.name + " {") +
                indented(inner?) +
            line("}")
        )
    }
}

fn status_match(range_results: bool, code: &StatusCode) -> RustPrinter {
    match code {
        StatusCode::Code(code) => {
            if range_results {
                unit() + "(" + code.to_string() + ", _)"
            } else {
                unit() + code.to_string()
            }
        }
        StatusCode::Range(range) => unit() + "(_, " + range.to_string() + ")",
    }
}

fn response_body_parsing(data_type: &DataType) -> RustPrinter {
    match data_type {
        DataType::Binary => unit() + "response.bytes().await?",
        DataType::Unit => unit() + "()",
        _ => unit() + "response.json::<" + data_type.render_declaration(false) + ">().await?",
    }
}

fn error_case(
    range_results: bool,
    code: &StatusCode,
    data_type: &DataType,
    method_name: &str,
    error_kind: &ErrorKind,
) -> RustPrinter {
    #[rustfmt::skip]
    let res = unit() +
        line(status_match(range_results, code) + " => {") +
        indented(
            line(unit() + "let body = " + response_body_parsing(data_type) + ";") +
            line(unit() + "Err(" + client_error() + "::Item(" + error_name(method_name, error_kind) + "::Error" + code.to_string() + "(body)))")
        ) +
        line("}");

    res
}

fn render_method_implementation(method: &Method, error_kind: &ErrorKind) -> RustResult {
    let path_segments: Result<Vec<RustPrinter>> = method
        .path
        .0
        .iter()
        .map(|s| render_path_element(method, s))
        .collect();

    #[rustfmt::skip]
    let url = unit() +
        line("let mut url = self.context.base_url.clone();") +
        indent() + "url.path_segments_mut().unwrap()" +
        indented(
           path_segments?.into_iter().map(|s| unit() + NewLine + s).reduce(|acc, e| acc + e). unwrap_or_else(unit) + ";" + NewLine
        );

    let query_setters: Result<Vec<RustPrinter>> = method
        .params
        .iter()
        .filter(|p| p.kind == ParamKind::Query)
        .map(query_setter)
        .collect();

    if method.params.iter().any(|p| p.kind == ParamKind::Cookie) {
        return Err(Error::unimplemented("Cookie parameters."));
    }

    let header_setters: Result<Vec<RustPrinter>> = method
        .params
        .iter()
        .filter(|p| p.kind == ParamKind::Header)
        .map(header_setter)
        .collect();

    let header_setters = header_setters?;

    let no_headers = header_setters.is_empty();

    let headers_vec = if no_headers {
        unit()
    } else {
        line(
            r#"let headers_vec: Vec<(&str, String)> = headers.iter().map(|(k, v)| (k.as_str(), format!("{:?}", v))).collect();"#,
        )
    };

    let headers_log = if no_headers {
        unit()
    } else {
        unit() + ", headers=?headers_vec"
    };

    let method_log = unit() + r#"method=""# + &method.http_method + r#"""#;

    let body_param = method.params.iter().find(|p| p.kind == ParamKind::Body);
    let is_multipart = method.params.iter().any(|p| p.kind == ParamKind::Multipart);

    let endpoint_log = unit() + r#", endpoint=""# + &method.original_path + r#"""#;

    let logs = headers_vec
        + line(
            unit()
                + "tracing::info!("
                + method_log
                + endpoint_log
                + ", url=url.to_string()"
                + headers_log
                + r#", ""#
                + &method.name
                + r#"");"#,
        );

    #[rustfmt::skip]
    let headers_and_logs =
        if no_headers {
            logs
        } else {
            unit() +
                line(unit() + "let mut headers = " + rust_name("reqwest::header", "HeaderMap") + "::new();") +
                NewLine +
                header_setters.into_iter().map(|l| l + NewLine).reduce(|acc, e| acc + e). unwrap_or_else(unit) +
                NewLine +
                line("{") +
                indented(logs) +
                line("}") +
                NewLine +
                line("request = request.headers(headers);") +
                NewLine
        };

    let body_setter = match body_param {
        None => unit(),
        Some(param) => {
            if param.tpe == DataType::Binary {
                line(unit() + "request = request.body(" + &param.name + ");")
                    + line(
                        r#"request = request.header(reqwest::header::CONTENT_TYPE, "application/octet-stream");"#,
                    )
                    + NewLine
            } else if param.tpe == DataType::Yaml {
                line(
                    unit()
                        + "request = request.body(serde_yaml::to_string("
                        + &param.name
                        + ").unwrap_or_default().into_bytes());",
                ) + line(
                    r#"request = request.header(reqwest::header::CONTENT_TYPE, "application/x-yaml");"#,
                ) + NewLine
            }
            // Not sure why everything else is assumed to be json (previously)
            else {
                line(unit() + "request = request.json(" + &param.name + ");") + NewLine
            }
        }
    };

    let multipart_parts: Result<Vec<RustPrinter>> = method
        .params
        .iter()
        .filter(|p| p.kind == ParamKind::Multipart)
        .map(make_part)
        .collect();

    let multipart_setter = if is_multipart {
        #[rustfmt::skip]
        let code = unit() +
            indent() + "let mut form = " + rust_name("reqwest::multipart", "Form") + "::new();" +
            (multipart_parts?.into_iter().map(|p| unit() + NewLine + p).reduce(|acc, e| acc + e). unwrap_or_else(unit) + NewLine) +
            NewLine +
            line("request = request.multipart(form);");

        code
    } else {
        unit()
    };

    let range_results = method
        .result_status_codes
        .iter()
        .any(|c| as_range(c).is_some())
        || method.errors.codes.keys().any(|c| as_range(c).is_some());
    let success_pattern = method
        .result_status_codes
        .iter()
        .map(|code| status_match(range_results, code))
        .reduce(|pattern, code| pattern + " | " + code)
        .expect("a method has a success status");

    #[rustfmt::skip]
    let success_result_case = unit() +
        line(success_pattern +  " => {") +
        indented(
            if method.result_headers {
                line("let headers = response.headers().clone();") +
                line(unit() + "Ok((" + response_body_parsing(&method.result) + ", headers))")
            } else {
                line(unit() + "Ok(" + response_body_parsing(&method.result) + ")")
            }
        ) +
        line("}");

    let error_cases = |range| {
        method
            .errors
            .codes
            .iter()
            .filter(|(code, _)| as_range(code).is_some() == range)
            .map(|(code, tpe)| error_case(range_results, code, tpe, &method.name, error_kind))
            .reduce(|acc, e| acc + e)
            .unwrap_or_else(unit)
    };

    #[rustfmt::skip]
    let process_result = unit() +
        if range_results { line("match (status, status / 100) {") } else { line("match status {") } +
        indented(
            error_cases(false) +
            success_result_case +
            error_cases(true) +
            line(unit() + "_ => Err(" + client_error() + "::unexpected(status, response.bytes().await?)),")
        ) +
        line("}");

    #[rustfmt::skip]
    let code = unit() +
        line(method.render_declaration(error_kind) + " {") +
        indented(
            url +
            NewLine +
            query_setters?.into_iter().map(|l| l + NewLine).reduce(|acc, e| acc + e). unwrap_or_else(unit) +
            line("let mut request = self") +
            indented(
                line(".context") +
                line(".client") +
                line(unit() + "." + &method.http_method + "(url.clone());")
            ) +
            NewLine +
            headers_and_logs +
            NewLine +
            line("if let Some(token) = self.context.bearer_token() {") +
            indented(
                line("request = request.bearer_auth(token);")
            ) +
            line("}") +
            NewLine +
            body_setter +
            multipart_setter +
            line("let response = request.send().await?;") +
            NewLine +
            line("let status = response.status().as_u16();") +
            process_result
        ) +
        line("}");

    Ok(code)
}

pub fn client_gen(
    open_api: &OpenAPI,
    tag: Option<Tag>,
    ref_cache: &mut RefCache,
    ignored_paths: &[&str],
) -> Result<Module> {
    let ignored_paths: HashSet<String> =
        HashSet::from_iter(ignored_paths.iter().map(|ip| ip.to_string()));

    let paths: IndexMap<String, ReferenceOr<PathItem>> = open_api
        .paths
        .iter()
        .filter_map(|(path_key, path_item)| {
            if !ignored_paths.contains(path_key) && match_tag(&tag, path_item) {
                Some((path_key.clone(), path_item.clone()))
            } else {
                None
            }
        })
        .collect();

    let common_prefix = paths
        .keys()
        .map(|p| Path::from_string(p))
        .reduce(|acc, e| e.common_prefix(acc));

    let prefix_length = common_prefix.map(|p| p.0.len()).unwrap_or(0);

    let operations: Vec<PathOperation> = paths
        .iter()
        .flat_map(|(path, op)| tag_operations(&tag, path, op))
        .collect();

    let name = tag
        .map(|t| t.name)
        .unwrap_or("Other".to_string())
        .to_case(Case::UpperCamel);

    let methods: Vec<Method> = trait_methods(&operations, prefix_length, ref_cache)
        .map_err(|e| e.extend(format!("In Tag {}.", name)))?;

    let common_error = methods.iter().map(|m| &m.errors).unique().count() == 1;

    let error_kind = if common_error {
        ErrorKind::Common {
            name: format!("{name}Error"),
        }
    } else {
        ErrorKind::Custom {
            prefix: name.clone(),
        }
    };

    let methods_rendered = methods
        .iter()
        .map(|m| line(m.render_declaration(&error_kind) + ";"))
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    let methods_impl: Result<Vec<RustPrinter>> = methods
        .iter()
        .map(|m| render_method_implementation(m, &error_kind))
        .collect();

    let methods_impl = methods_impl?
        .into_iter()
        .reduce(|acc, e| acc + NewLine + e)
        .unwrap_or_else(unit);

    let all_errors: Vec<(String, MethodErrors)> = if common_error {
        methods
            .first()
            .iter()
            .map(|m| (m.name.clone(), m.errors.clone()))
            .collect()
    } else {
        methods
            .iter()
            .map(|m| (m.name.clone(), m.errors.clone()))
            .collect()
    };

    let error_conventions = infer_error_conventions(open_api);

    let rendered_errors: Result<Vec<_>> = all_errors
        .iter()
        .map(|(method_name, errors)| {
            render_errors(method_name, &error_kind, errors, &name, &error_conventions)
        })
        .collect();

    let rendered_errors = rendered_errors?
        .into_iter()
        .map(|p| p + NewLine)
        .reduce(|acc, e| acc + e)
        .unwrap_or_else(unit);

    #[rustfmt::skip]
    let code = unit() +
        rendered_errors +
        line(async_annotation()) +
        line(unit() + "pub trait " + &name + "Client {") +
            indented(methods_rendered) +
        line("}") +
        NewLine +
        line(unit() + "pub struct " + &name + "ClientLive {") +
        indented(
            line(unit() + "pub context: " + rust_name("crate", "Context") + ",")
        ) +
        line("}") +
        NewLine +
        line(async_annotation()) +
        line(unit() + "impl " + &name + "Client for " + &name + "ClientLive {") +
        indented(
            methods_impl
        ) +
        line("}");

    let code = RustContext::new().print_to_string(code);

    let mut exports: Vec<String> = methods
        .iter()
        .map(|m| error_name(&m.name, &error_kind))
        .unique()
        .collect();

    exports.push(name.clone() + "Client");
    exports.push(name.clone() + "ClientLive");

    Ok(Module {
        def: ModuleDef {
            name: ModuleName::new(name.to_case(Case::Snake)),
            exports,
        },
        code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn matching_success_responses_share_the_result() {
        let api: OpenAPI = serde_yaml::from_str(
            r#"
openapi: 3.0.0
info: {title: Invocations, version: '1'}
paths:
  /invocations:
    post:
      operationId: invoke
      responses:
        '200':
          description: Complete
          content:
            application/json: {schema: {type: string}}
        '202':
          description: Accepted
          content:
            application/json: {schema: {type: string}}
        '203':
          description: Different result
          content:
            application/json: {schema: {type: integer}}
        '2XX':
          description: Other successful result
          content:
            application/json: {schema: {type: string}}
        '400':
          description: Rejected with the same body type
          content:
            application/json: {schema: {type: string}}
"#,
        )
        .unwrap();
        let generated = client_gen(&api, None, &mut RefCache::new(), &[])
            .unwrap()
            .code;
        let success = generated.find("(200, _) | (202, _) | (_, 2) =>").unwrap();
        let explicit = generated.find("(203, _) =>").unwrap();
        assert!(explicit < success, "{generated}");
        assert!(!generated.contains("Error202"), "{generated}");
        assert!(!generated.contains("Error2XX"), "{generated}");
        assert!(generated.contains("Error203"), "{generated}");
        assert!(generated.contains("Error400"), "{generated}");
    }

    #[test]
    fn binary_success_responses_keep_the_header_return_mode() {
        for headers in ["{}", "{x-id: {schema: {type: string}}}"] {
            let api: OpenAPI = serde_yaml::from_str(&format!(
                r#"
openapi: 3.0.0
info: {{title: Files, version: '1'}}
paths:
  /files:
    get:
      operationId: download
      responses:
        '200':
          description: Complete
          headers: {headers}
          content:
            application/octet-stream: {{schema: {{type: string, format: binary}}}}
        '202':
          description: Accepted with the same return mode
          headers: {headers}
          content:
            application/octet-stream: {{schema: {{type: string, format: binary}}}}
        '203':
          description: Other return mode
          headers: {other_headers}
          content:
            application/octet-stream: {{schema: {{type: string, format: binary}}}}
"#,
                other_headers = if headers == "{}" {
                    "{x-id: {schema: {type: string}}}"
                } else {
                    "{}"
                },
            ))
            .unwrap();
            let generated = client_gen(&api, None, &mut RefCache::new(), &[])
                .unwrap()
                .code;
            assert!(generated.contains("200 | 202 =>"), "{generated}");
            assert!(!generated.contains("Error202"), "{generated}");
            assert!(generated.contains("Error203"), "{generated}");
            assert_eq!(
                generated.contains("let headers = response.headers().clone();"),
                headers != "{}"
            );
        }
    }

    #[test]
    fn matching_success_responses_preserve_common_errors() {
        let api: OpenAPI = serde_yaml::from_str(
            r#"
openapi: 3.0.0
info: {title: Invocations, version: '1'}
paths:
  /invocations:
    post:
      operationId: invoke
      responses:
        '200':
          description: Complete
          content:
            application/json: {schema: {type: string}}
        '202':
          description: Accepted
          content:
            application/json: {schema: {type: string}}
        '400':
          description: Invalid
          content:
            application/json: {schema: {type: integer}}
    get:
      operationId: get_invocation
      responses:
        '200':
          description: Complete
          content:
            application/json: {schema: {type: string}}
        '400':
          description: Invalid
          content:
            application/json: {schema: {type: integer}}
"#,
        )
        .unwrap();
        let generated = client_gen(&api, None, &mut RefCache::new(), &[])
            .unwrap()
            .code;
        assert!(generated.contains("pub enum OtherError"), "{generated}");
        assert!(!generated.contains("InvokeError"), "{generated}");
        assert!(!generated.contains("Error202"), "{generated}");
        assert!(generated.contains("Error400"), "{generated}");
    }

    #[test]
    fn operations_follow_request_body_content_order() {
        for (content_types, names) in [
            (
                ["application/json", "application/x-yaml"],
                ["put_thing_json", "put_thing_yaml"],
            ),
            (
                ["application/x-yaml", "application/json"],
                ["put_thing_yaml", "put_thing_json"],
            ),
        ] {
            let [first, second] = content_types;
            let api: OpenAPI = serde_yaml::from_str(&format!(
                r#"
openapi: 3.0.0
info: {{title: Ordering, version: '1'}}
paths:
  /thing:
    put:
      operationId: put_thing
      requestBody:
        required: true
        content:
          {first}: {{schema: {{type: string}}}}
          {second}: {{schema: {{type: string}}}}
      responses:
        '204': {{description: Complete}}
"#,
            ))
            .unwrap();

            for _ in 0..16 {
                let generated = client_gen(&api, None, &mut RefCache::new(), &[])
                    .unwrap()
                    .code;
                let methods: Vec<_> = generated
                    .lines()
                    .filter_map(|line| line.trim().strip_prefix("async fn "))
                    .map(|line| line.split('(').next().unwrap())
                    .collect();
                assert_eq!(methods, names.repeat(2), "{generated}");
            }
        }
    }

    #[test]
    fn operations_follow_path_order() {
        let mut api: OpenAPI = serde_yaml::from_str(
            r#"
openapi: 3.0.0
info:
  title: Ordering
  version: '1'
paths:
  /zebra:
    get:
      operationId: fetch_zebra
      responses:
        '204': {description: Complete}
  /alpha:
    get:
      operationId: fetch_alpha
      responses:
        '204': {description: Complete}
  /middle:
    get:
      operationId: fetch_middle
      responses:
        '204': {description: Complete}
"#,
        )
        .unwrap();

        for names in [
            ["fetch_zebra", "fetch_alpha", "fetch_middle"],
            ["fetch_middle", "fetch_alpha", "fetch_zebra"],
        ] {
            for _ in 0..16 {
                let generated = client_gen(&api, None, &mut RefCache::new(), &[])
                    .unwrap()
                    .code;
                let methods: Vec<_> = generated
                    .lines()
                    .filter_map(|line| line.trim().strip_prefix("async fn "))
                    .map(|line| line.split('(').next().unwrap())
                    .collect();
                assert_eq!(methods, names.repeat(2), "{generated}");
            }
            api.paths.paths.reverse();
        }
    }

    #[test]
    fn binary_results_with_response_headers_give_the_headers() {
        let api: OpenAPI = serde_yaml::from_str(
            r#"
openapi: 3.0.0
info: {title: Files, version: '1'}
paths:
  /plain:
    get:
      operationId: get_plain
      responses:
        '200':
          description: Bytes
          content:
            application/octet-stream: {schema: {type: string, format: binary}}
  /described:
    get:
      operationId: get_described
      responses:
        '200':
          description: Bytes
          headers:
            Golem-File-Source:
              required: true
              schema: {type: string}
          content:
            application/octet-stream: {schema: {type: string, format: binary}}
  /json:
    get:
      operationId: get_json
      responses:
        '200':
          description: Text
          headers:
            Golem-Invocation-Id:
              required: true
              schema: {type: string}
          content:
            application/json: {schema: {type: string}}
"#,
        )
        .unwrap();
        let generated = client_gen(&api, None, &mut RefCache::new(), &[])
            .unwrap()
            .code;
        let declaration = |name: &str| {
            generated
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with(&format!("async fn {name}(")))
                .unwrap()
                .to_string()
        };
        assert!(
            declaration("get_plain").contains("-> Result<Bytes, "),
            "{generated}"
        );
        assert!(
            declaration("get_described").contains("-> Result<(Bytes, HeaderMap), "),
            "{generated}"
        );
        assert!(
            declaration("get_json").contains("-> Result<String, "),
            "{generated}"
        );
        assert_eq!(
            generated
                .matches("let headers = response.headers().clone();")
                .count(),
            1,
            "{generated}"
        );
    }

    #[test]
    fn request_bodies_are_sent_but_never_logged() {
        let api: OpenAPI = serde_yaml::from_str(
            r#"
openapi: 3.0.0
info:
  title: Consent
  version: '1'
components:
  schemas:
    Callback:
      type: object
      required: [state, code]
      properties:
        state: {type: string}
        code: {type: string}
paths:
  /consent:
    post:
      operationId: complete_consent
      requestBody:
        required: true
        content:
          application/json:
            schema:
              $ref: '#/components/schemas/Callback'
      responses:
        '204':
          description: Complete
"#,
        )
        .unwrap();
        let generated = client_gen(&api, None, &mut RefCache::new(), &[])
            .unwrap()
            .code;
        assert!(generated.contains("request = request.json("), "{generated}");
        let logs: Vec<_> = generated
            .lines()
            .filter(|line| line.contains("tracing::"))
            .collect();
        assert!(!logs.is_empty());
        assert!(
            logs.iter()
                .all(|line| !line.contains("body") && !line.contains("value")),
            "{logs:?}"
        );
    }
}
