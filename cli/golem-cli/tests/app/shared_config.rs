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

use crate::Tracing;
use crate::app::secrets::{new_rust_app, single_json};
use crate::app::{TestContext, cmd, flag};
use golem_common::schema::{ExternalSchemaValue, SchemaGraph, SchemaType, SchemaValue, SecretSpec};
use serde_json::{Value, json};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);

#[test]
#[timeout("5m")]
async fn shared_config_create_and_get(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    new_rust_app(&mut ctx).await;

    for (path, value, expected) in [
        ("limits.unset", None, Value::Null),
        (
            "limits.none",
            Some("None"),
            json!({"kind": "option", "value": {"inner": null}}),
        ),
        (
            "limits.maxRetries",
            Some("Some(3)"),
            json!({"kind": "option", "value": {"inner": {"kind": "u32", "value": 3}}}),
        ),
    ] {
        let mut args = vec![cmd::SHARED_CONFIG, "create", path, "--type", "Option<u32>"];
        match value {
            Some(value) => args.extend(["--value", value]),
            None => args.push("--no-value"),
        }
        args.extend([flag::FORMAT, "json"]);
        let mut created = single_json(&ctx.cli(args).await);
        assert_eq!(created["$type"], "shared-config.create");
        assert_eq!(created["path"], json!(path.split('.').collect::<Vec<_>>()));
        assert_eq!(created["revision"], 0);
        assert_eq!(created["value"], expected);

        created["$type"] = json!("shared-config.get");
        let id = created["id"].as_str().unwrap().to_string();
        for selector in [vec![path], vec!["--id", &id]] {
            let args = [cmd::SHARED_CONFIG, cmd::GET]
                .into_iter()
                .chain(selector)
                .chain([flag::FORMAT, "json"]);
            assert_eq!(single_json(&ctx.cli(args).await), created);
        }
    }

    let output = ctx
        .cli([cmd::SHARED_CONFIG, cmd::GET, "limits.unset"])
        .await;
    assert!(output.success_or_dump());
    assert!(output.stdout_contains("(not initialized)"));

    let secret = single_json(
        &ctx.cli([
            cmd::SECRET,
            "create",
            "provider.key",
            "--type",
            "String",
            "--no-value",
            flag::FORMAT,
            "json",
        ])
        .await,
    );
    let secret_id = secret["id"].as_str().unwrap();
    let schema = SchemaGraph::anonymous(SchemaType::record_from_fields([(
        "key",
        SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        }),
    )]));
    let value = SchemaValue::Record {
        fields: vec![SchemaValue::Uuid(secret_id.parse().unwrap())],
    };
    let output = ctx
        .cli([
            cmd::SHARED_CONFIG,
            "create",
            "provider.settings",
            "--type",
            &serde_json::to_string(&schema).unwrap(),
            "--value",
            &serde_json::to_string(&ExternalSchemaValue::try_from(value).unwrap()).unwrap(),
        ])
        .await;
    assert!(output.success_or_dump());
    assert!(output.stdout_contains(secret_id));

    let same_path = ctx
        .cli([
            cmd::SECRET,
            "create",
            "limits.maxRetries",
            "--type",
            "u32",
            "--value",
            "3",
        ])
        .await;
    assert!(!same_path.success());
}
