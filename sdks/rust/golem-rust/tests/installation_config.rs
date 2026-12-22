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

test_r::enable!();

use golem_rust::agentic::Config;
use golem_rust::oplog_processor::installation_config_schema;
use golem_rust::schema::wit::{decode_value, wire::SchemaTypeBody};
use golem_rust::{ConfigSchema, SchemaValue};
use test_r::test;

// An oplog processor without the agentic exports still reaches the config through `actor`.
fn _actor_config_is_agentic_config<T>(config: Config<T>) -> golem_rust::actor::Config<T> {
    config
}

#[test]
fn declares_nested_installation_config_with_defaults() {
    #[expect(
        dead_code,
        reason = "The test inspects metadata without invoking the host"
    )]
    #[derive(ConfigSchema)]
    struct Settings {
        #[config_schema(default = "null")]
        optional_label: Option<String>,
        #[config_schema(rename = "retry-count")]
        retries: u32,
    }

    #[expect(
        dead_code,
        reason = "The test inspects metadata without invoking the host"
    )]
    #[derive(ConfigSchema)]
    struct InstallationConfig {
        #[config_schema(nested)]
        worker_settings: Settings,
    }

    let installation = installation_config_schema::<InstallationConfig>();
    let owner = Config::<InstallationConfig>::config_entries();
    let Ok([optional_label, retries]) = <[_; 2]>::try_from(installation.fields) else {
        panic!("expected two installation config fields");
    };
    assert_eq!(optional_label.path, ["workerSettings", "optionalLabel"]);
    assert_eq!(optional_label.path, owner[0].path);
    assert!(matches!(
        installation.schema.type_nodes[optional_label.value_type as usize].body,
        SchemaTypeBody::OptionType(_)
    ));
    assert_eq!(
        decode_value(optional_label.default_value.unwrap()).unwrap(),
        SchemaValue::Option { inner: None }
    );
    assert_eq!(retries.path, ["workerSettings", "retry-count"]);
    assert_eq!(retries.path, owner[1].path);
    assert!(matches!(
        installation.schema.type_nodes[retries.value_type as usize].body,
        SchemaTypeBody::U32Type(_)
    ));
    assert!(retries.default_value.is_none());
}
