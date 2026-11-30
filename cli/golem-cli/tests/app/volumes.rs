// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::remote_releases::{create_app_and_environment, create_registry_user, registry_client};
use super::{Output, TestContext};
use crate::Tracing;
use golem_cli::command::VolumeTargetArgs;
use golem_cli::fs;
use golem_cli::versions::sdk::MANIFEST;
use golem_client::api::RegistryServiceClient;
use golem_client::model::AgentSecretCreation;
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::schema::{NamedFieldType, SchemaGraph, SchemaType, SchemaValue};
use serde_json::{Value, json};
use std::time::Duration;
use test_r::{inherit_test_dep, test};
use url::Url;

inherit_test_dep!(Tracing);

const KEYS: [(&str, &str); 3] = [
    ("accessKeyId", "fixture-volume-access-key"),
    ("secretAccessKey", "fixture-volume-secret-key"),
    ("sessionToken", "fixture-volume-session-token"),
];

fn assert_value_free(output: &Output) {
    KEYS.iter().for_each(|(_, marker)| {
        assert!(!output.stdout_contains(marker));
        assert!(!output.stderr_contains(marker));
    });
}

fn single_json(output: Output) -> Value {
    assert!(output.success_or_dump());
    assert_value_free(&output);
    let mut documents = output.stdout_json::<Value>();
    assert_eq!(documents.len(), 1);
    documents.remove(0)
}

#[test]
async fn volume_catalog_cli_round_trip(_tracing: &Tracing) -> anyhow::Result<()> {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    tokio::time::timeout(Duration::from_secs(120), exercise_catalog(ctx)).await?
}

async fn exercise_catalog(ctx: TestContext) -> anyhow::Result<()> {
    let base = Url::parse(&format!("http://localhost:{}", ctx.router_port()))?;
    let admin = registry_client(&base, golem_client::LOCAL_WELL_KNOWN_TOKEN);
    let user = create_registry_user(&admin, &base, "volume-user").await?;
    let (app, environment) = create_app_and_environment(&user, "volume-catalog").await?;
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        format!(
            "manifestVersion: {MANIFEST}\napp: {}\nenvironments:\n  {}:\n    server:\n      url: {base}\n      workerUrl: {base}\n      allowInsecure: true\n      auth:\n        staticToken: {}\n",
            app.name.0,
            environment.name.0,
            user.token.secret(),
        ),
    )?;
    let env = environment.name.0.as_str();

    let client = registry_client(&base, user.token.secret());
    for path in ["corpus-reader", "archive-reader"] {
        client
            .create_agent_secret(
                &environment.id.0,
                &AgentSecretCreation {
                    path: AgentSecretPath(vec![path.to_string()]),
                    secret_type: SchemaGraph::anonymous(SchemaType::record(
                        KEYS.iter()
                            .map(|(name, _)| NamedFieldType {
                                name: (*name).into(),
                                body: SchemaType::string(),
                                metadata: Default::default(),
                            })
                            .collect(),
                    )),
                    secret_value: Some(
                        SchemaValue::Record {
                            fields: KEYS
                                .iter()
                                .map(|(_, value)| SchemaValue::String((*value).into()))
                                .collect(),
                        }
                        .try_into()
                        .unwrap(),
                    ),
                },
            )
            .await?;
    }
    let created = single_json(
        ctx.cli([
            "-E",
            env,
            "--format",
            "json",
            "volume",
            "create",
            "corpus",
            "--bucket",
            "first-bucket",
            "--region",
            "us-east-1",
            "--endpoint",
            "https://first.s3.example.test:9443",
            "--prefix",
            "corpus/raw/",
            "--auth",
            "corpus-reader",
        ])
        .await,
    );
    assert_eq!(created["$type"], "volume.entry");
    assert_eq!(
        created["config"],
        json!({"kind":"s3","bucket":"first-bucket","auth":"corpus-reader","endpoint":"https://first.s3.example.test:9443","prefix":"corpus/raw/","region":"us-east-1"})
    );
    assert_eq!(created["revision"], 0);

    let updated = single_json(
        ctx.cli([
            "-E",
            env,
            "--format",
            "json",
            "volume",
            "update",
            "corpus",
            "--bucket",
            "next-bucket",
            "--region",
            "eu-west-2",
            "--endpoint",
            "http://next.s3.example.test:9000",
            "--prefix",
            "archive/2026/",
            "--auth",
            "archive-reader",
        ])
        .await,
    );
    assert_eq!(updated["id"], created["id"]);
    assert_eq!(updated["revision"], 1);
    let expected_config = json!({"kind":"s3","bucket":"next-bucket","auth":"archive-reader","endpoint":"http://next.s3.example.test:9000","prefix":"archive/2026/","region":"eu-west-2"});
    assert_eq!(updated["config"], expected_config);

    let inline_auth = KEYS
        .into_iter()
        .map(|(name, marker)| (name.to_string(), json!(marker)))
        .collect::<serde_json::Map<_, _>>();
    let inline_auth = Value::Object(inline_auth).to_string();
    let bad_endpoint = format!("https://{}@s3.example.test", KEYS[0].1);
    let raw = VolumeTargetArgs {
        bucket: "next-bucket".into(),
        prefix: "".into(),
        region: "eu-west-2".into(),
        endpoint: Some(bad_endpoint),
        auth: inline_auth.clone(),
    };
    let debug = format!("{raw:?}");
    assert!(KEYS.iter().all(|(_, marker)| !debug.contains(marker)));
    let failure = ctx
        .cli([
            "-E",
            env,
            "volume",
            "update",
            "corpus",
            "--bucket",
            "next-bucket",
            "--region",
            "eu-west-2",
            "--auth",
            &inline_auth,
        ])
        .await;
    assert!(!failure.success());
    assert_value_free(&failure);

    let listed = single_json(
        ctx.cli(["-E", env, "--format", "json", "volume", "list"])
            .await,
    );
    assert_eq!(listed["volumes"].as_array().unwrap().len(), 1);
    assert_eq!(listed["volumes"][0]["config"], expected_config);
    assert_eq!(listed["volumes"][0]["revision"], 1);
    let deleted = single_json(
        ctx.cli(["-E", env, "--format", "json", "volume", "delete", "corpus"])
            .await,
    );
    assert_eq!(deleted["$type"], "volume.delete");
    let listed = single_json(
        ctx.cli(["-E", env, "--format", "json", "volume", "list"])
            .await,
    );
    assert_eq!(listed["volumes"], serde_json::json!([]));

    let text = ctx
        .cli([
            "-E",
            env,
            "volume",
            "create",
            "corpus",
            "--bucket",
            "next-bucket",
            "--region",
            "eu-west-2",
            "--auth",
            "archive-reader",
        ])
        .await;
    assert!(text.success_or_dump());
    assert!(text.stdout_contains("archive-reader"));
    assert_value_free(&text);
    Ok(())
}
