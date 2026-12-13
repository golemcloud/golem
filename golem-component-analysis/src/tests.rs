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
use crate::component_introspection::{ExportedInstance, TopLevelExport};
use test_r::test;

#[test]
fn analysis_preserves_component_config_and_converts_memories_and_producers() {
    let config = ComponentProvisionConfig {
        env: BTreeMap::from([("SHOP".to_string(), "example".to_string())]),
        ..Default::default()
    };
    let metadata = analyse_component_with_config(
        include_bytes!("../../golem-common/wasm/shopping-cart.wasm"),
        config.clone(),
        vec![],
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(metadata.component_provision_config(), &config);
    assert_eq!(
        metadata.initial_linear_memory_bytes(),
        17 * LinearMemory::PAGE_SIZE
    );
    let language = &metadata.producers()[0].fields[0];
    assert_eq!(language.name, "language");
    assert_eq!(language.values[0].name, "Rust");
}

fn instance_export(name: &str) -> TopLevelExport {
    TopLevelExport::Instance(ExportedInstance {
        name: name.to_string(),
        functions: vec![],
    })
}

#[test]
fn extract_known_exports_collects_supported_interfaces() {
    let exports = vec![
        instance_export("example:ignored/foo@1.0.0"),
        instance_export("golem:agent/guest@1.5.0"),
        instance_export("golem:api/save-snapshot@1.5.0"),
        instance_export("golem:api/load-snapshot@1.5.0"),
        instance_export("golem:api/oplog-processor@1.5.0"),
        instance_export("golem:tool/guest@0.1.0"),
        instance_export("golem:tool/tool-middleware-guest@0.1.0"),
    ];

    let known = extract_known_exports(&exports).unwrap();

    assert_eq!(
        known,
        KnownExports {
            agent_guest_interface: Some("golem:agent/guest@1.5.0".to_string()),
            save_snapshot_interface: Some("golem:api/save-snapshot@1.5.0".to_string()),
            load_snapshot_interface: Some("golem:api/load-snapshot@1.5.0".to_string()),
            oplog_processor_interface: Some("golem:api/oplog-processor@1.5.0".to_string()),
            tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
            tool_middleware_guest_interface: Some(
                "golem:tool/tool-middleware-guest@0.1.0".to_string(),
            ),
        }
    );
}

#[test]
fn extract_known_exports_rejects_duplicate_capabilities() {
    let exports = vec![
        instance_export("golem:api/save-snapshot@1.5.0"),
        instance_export("golem:api/save-snapshot@1.6.0"),
    ];

    let error = extract_known_exports(&exports).unwrap_err();

    assert!(error.reason.contains("Duplicate save snapshot export"));
    assert!(error.reason.contains("golem:api/save-snapshot@1.5.0"));
    assert!(error.reason.contains("golem:api/save-snapshot@1.6.0"));
}
