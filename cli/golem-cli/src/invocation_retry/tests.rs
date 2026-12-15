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

use super::*;
use golem_common::schema::IntoTypedSchemaValue;
use test_r::test;

fn placeholder(kind: HostManagedKind) -> SchemaValue {
    SchemaValue::String(kind.redacted_placeholder().to_string())
}

fn native(value: SchemaValue) -> TypedSchemaValue {
    PublicMethodInput::Native {
        value,
        stream_paths: vec![],
        streams: vec![],
    }
    .into_typed_schema_value()
    .unwrap()
}

fn public_json(raw: &str) -> TypedSchemaValue {
    PublicMethodInput::PublicJson(raw.to_string())
        .into_typed_schema_value()
        .unwrap()
}

fn record(fields: Vec<SchemaValue>) -> SchemaValue {
    SchemaValue::Record { fields }
}

#[test]
fn a_request_keeps_its_parameters() {
    let parameters = record(vec![SchemaValue::S64(5), SchemaValue::String("x".into())]);
    assert_eq!(
        method_parameters(&native(parameters.clone())),
        Ok(parameters)
    );
}

#[test]
fn a_public_json_request_keeps_its_parameters() {
    assert_eq!(
        method_parameters(&public_json(
            r#"{"kind":"record","value":{"fields":[{"kind":"string","value":"x"}]}}"#
        )),
        Ok(record(vec![SchemaValue::String("x".into())]))
    );
}

#[test]
fn a_request_with_a_card_needs_cards() {
    let nested = record(vec![SchemaValue::List {
        elements: vec![SchemaValue::Option {
            inner: Some(Box::new(placeholder(HostManagedKind::PermissionCard))),
        }],
    }]);
    assert_eq!(method_parameters(&native(nested)), Err(Unretryable::Cards));
}

#[test]
fn cards_come_before_host_values() {
    let both = record(vec![
        placeholder(HostManagedKind::Secret),
        placeholder(HostManagedKind::PermissionCard),
    ]);
    assert_eq!(method_parameters(&native(both)), Err(Unretryable::Cards));
}

#[test]
fn a_request_with_a_secret_or_a_quota_token_needs_host_values() {
    for kind in [HostManagedKind::Secret, HostManagedKind::QuotaToken] {
        assert_eq!(
            method_parameters(&native(record(vec![placeholder(kind)]))),
            Err(Unretryable::HostValues),
            "{kind:?}"
        );
    }
}

#[test]
fn a_request_with_stream_inputs_needs_stream_input() {
    let streamed = PublicMethodInput::Native {
        value: record(vec![SchemaValue::U32(0)]),
        stream_paths: vec![vec![]],
        streams: vec![None],
    }
    .into_typed_schema_value()
    .unwrap();
    assert_eq!(method_parameters(&streamed), Err(Unretryable::StreamInput));
    assert_eq!(
        method_parameters(&public_json(
            r#"{"kind":"record","value":{"fields":[{"kind":"stream","value":{"provisionalRef":"00000000-0000-4000-8000-000000000011"}}]}}"#
        )),
        Err(Unretryable::StreamInput)
    );
}
