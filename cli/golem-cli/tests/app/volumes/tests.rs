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

use super::super::remote_releases::{
    create_app_and_environment, create_registry_user, registry_client,
};
use super::super::{Output, TestContext};
use crate::Tracing;
use anyhow::Context;
use golem_cli::command::volume::VolumeTargetArgs;
use golem_cli::fs;
use golem_cli::versions::sdk::MANIFEST;
use golem_client::api::{RegistryServiceClient, RegistryServiceClientLive};
use golem_client::model::AgentSecretCreation;
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::model::application::Application;
use golem_common::schema::{NamedFieldType, SchemaGraph, SchemaType, SchemaValue};
use serde_json::{Value, json};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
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
#[timeout("6m")]
async fn volume_catalog_cli_round_trip(_tracing: &Tracing) -> anyhow::Result<()> {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let base = Url::parse(&format!("http://localhost:{}", ctx.router_port()))?;
    let (user, app, environment, client) = tokio::time::timeout(Duration::from_secs(30), async {
        let admin = registry_client(&base, golem_client::LOCAL_WELL_KNOWN_TOKEN);
        let user = create_registry_user(&admin, &base, "volume-user").await?;
        let (app, environment) = create_app_and_environment(&user, "volume-catalog").await?;
        let client = registry_client(&base, user.token.secret());
        let paths = [
            ("corpus-reader", "corpusReader"),
            ("archive-r-a", "archiveRA"),
        ];
        for (path, stored_segment) in paths {
            let created = client
                .create_agent_secret(
                    &environment.id.0,
                    &AgentSecretCreation {
                        path: AgentSecretPath(vec!["aws".into(), path.to_string()]),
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
                        destinations: Vec::new(),
                    },
                )
                .await?;
            assert_eq!(created.path.0, ["aws", stored_segment]);
        }
        Ok::<_, anyhow::Error>((user, app, environment, client))
    })
    .await
    .context("volume catalog fixture setup timed out")??;

    let write_manifest = |app_name: &str, env_name: &str| {
        fs::write_str(
            ctx.cwd_path_join("golem.yaml"),
            format!(
                "manifestVersion: {MANIFEST}\napp: {}\nenvironments:\n  {}:\n    server:\n      url: {base}\n      workerUrl: {base}\n      allowInsecure: true\n      auth:\n        staticToken: {}\n",
                app_name,
                env_name,
                user.token.secret(),
            ),
        )
    };
    let env = environment.name.0.as_str();

    tokio::time::timeout(
        Duration::from_secs(120),
        exercise_catalog(&ctx, &client, &app, env, write_manifest),
    )
    .await?
}

async fn exercise_catalog(
    ctx: &TestContext,
    client: &RegistryServiceClientLive,
    app: &Application,
    env: &str,
    write_manifest: impl Fn(&str, &str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let missing_app = "missing-volume-app";
    let missing_env = "missing-volume-env";
    let message = "Supply an auth secret reference, not AWS credentials";
    let invalid_path = "fixture-auth..reader";
    let create_args = |env_name, auth| {
        [
            "-E",
            env_name,
            "volume",
            "create",
            "corpus",
            "--bucket",
            "next-bucket",
            "--region",
            "eu-west-2",
            "--auth",
            auth,
        ]
    };
    for app_name in [missing_app, app.name.0.as_str()] {
        write_manifest(app_name, missing_env)?;
        let failure = ctx.cli(create_args(missing_env, invalid_path)).await;
        assert!(!failure.success());
        assert!(!failure.stdout_contains("fixture-auth"));
        assert!(!failure.stderr_contains("fixture-auth"));
        assert!(failure.stdout_contains(message) || failure.stderr_contains(message));

        let applications = client.list_account_applications(&app.account_id.0).await?;
        assert!(
            applications
                .values
                .iter()
                .all(|app| app.name.0 != missing_app)
        );
        let environments = client.list_application_environments(&app.id.0).await?;
        assert!(
            environments
                .values
                .iter()
                .all(|env| env.name.0 != missing_env)
        );
    }

    write_manifest(missing_app, missing_env)?;
    let qualified = format!("{missing_app}/{missing_env}");
    let failure = ctx
        .cli(["--profile", "local", "-E", &qualified, "volume", "list"])
        .await;
    assert!(!failure.success());
    let not_found = format!("Application {missing_app} not found");
    assert!(failure.stdout_contains(&not_found) || failure.stderr_contains(&not_found));

    let created = ctx.cli(create_args(missing_env, "aws.corpusReader")).await;
    assert!(created.success_or_dump());
    let applications = client.list_account_applications(&app.account_id.0).await?;
    let provisioned_app = applications
        .values
        .iter()
        .find(|app| app.name.0 == missing_app)
        .context("valid create did not provision the application")?;
    let environments = client
        .list_application_environments(&provisioned_app.id.0)
        .await?;
    assert!(
        environments
            .values
            .iter()
            .any(|env| env.name.0 == missing_env)
    );

    let list = ["volume", "list"].as_slice();
    let update = [
        "volume",
        "update",
        "corpus",
        "--bucket",
        "next-bucket",
        "--region",
        "eu-west-2",
        "--auth",
        "aws.corpus-reader",
    ]
    .as_slice();
    let delete = ["volume", "delete", "corpus"].as_slice();
    for args in [list, update, delete] {
        let new_app = format!("volume-parent-{}", args[1]);
        let new_env = format!("volume-env-{}", args[1]);
        for (app_name, env_name) in [
            (new_app.as_str(), missing_env),
            (app.name.0.as_str(), new_env.as_str()),
        ] {
            write_manifest(app_name, env_name)?;
            let output = ctx
                .cli(
                    ["-E", env_name, "--format", "json"]
                        .into_iter()
                        .chain(args.iter().copied()),
                )
                .await;
            if args == list {
                assert_eq!(
                    single_json(output),
                    json!({"$type": "volume.list", "volumes": []})
                );
            } else {
                assert!(!output.success());
                assert!(
                    output.stdout_contains("Volume not found")
                        || output.stderr_contains("Volume not found")
                );
            }

            let apps = client.list_account_applications(&app.account_id.0).await?;
            let provisioned_app = apps
                .values
                .iter()
                .find(|app| app.name.0 == app_name)
                .context("volume command did not provision the application")?;
            let environments = client
                .list_application_environments(&provisioned_app.id.0)
                .await?;
            assert!(environments.values.iter().any(|env| env.name.0 == env_name));
        }
    }

    write_manifest(&app.name.0, env)?;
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
            "aws.corpusReader",
        ])
        .await,
    );
    assert_eq!(created["$type"], "volume.entry");
    assert_eq!(
        created["config"],
        json!({"kind":"s3","bucket":"first-bucket","auth":["aws","corpusReader"],"endpoint":"https://first.s3.example.test:9443","prefix":"corpus/raw/","region":"us-east-1"})
    );
    assert_eq!(created["revision"], 0);

    let update_args = [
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
        "aws.archive-reader",
    ];
    let updated = single_json(ctx.cli(update_args).await);
    assert_eq!(updated["id"], created["id"]);
    assert_eq!(updated["revision"], 1);
    let expected_config = json!({"kind":"s3","bucket":"next-bucket","auth":["aws","archive-reader"],"endpoint":"http://next.s3.example.test:9000","prefix":"archive/2026/","region":"eu-west-2"});
    assert_eq!(updated["config"], expected_config);

    assert_eq!(single_json(ctx.cli(update_args).await), updated);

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
    assert!(!failure.stdout_contains(&inline_auth));
    assert!(!failure.stderr_contains(&inline_auth));
    assert!(failure.stdout_contains(message) || failure.stderr_contains(message));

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
            "final-bucket",
            "--region",
            "ap-southeast-2",
            "--auth",
            "aws.corpusReader",
        ])
        .await,
    );
    let expected_config = json!({"kind":"s3","bucket":"final-bucket","auth":["aws","corpusReader"],"endpoint":null,"prefix":"","region":"ap-southeast-2"});
    assert_eq!(updated["id"], created["id"]);
    assert_eq!(updated["revision"], 2);
    assert_eq!(updated["config"], expected_config);

    let text_list = ctx.cli(["-E", env, "volume", "list"]).await;
    assert!(text_list.success_or_dump());
    assert_value_free(&text_list);
    assert!(text_list.stdout_contains_row_with_cells(&["corpus", "2", "final-bucket"]));

    let listed = single_json(
        ctx.cli(["-E", env, "--format", "json", "volume", "list"])
            .await,
    );
    assert_eq!(listed["$type"], "volume.list");
    assert_eq!(listed["volumes"].as_array().unwrap().len(), 1);
    assert_eq!(listed["volumes"][0]["config"], expected_config);
    assert_eq!(listed["volumes"][0]["revision"], 2);
    assert_eq!(listed["volumes"][0]["id"], created["id"]);
    let deleted = single_json(
        ctx.cli(["-E", env, "--format", "json", "volume", "delete", "corpus"])
            .await,
    );
    assert_eq!(deleted["$type"], "volume.delete");
    assert_eq!(deleted["name"], "corpus");
    let listed = single_json(
        ctx.cli(["-E", env, "--format", "json", "volume", "list"])
            .await,
    );
    assert_eq!(listed["$type"], "volume.list");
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
            "eu-west-2\n\x1b[31m",
            "--endpoint",
            "http://custom.s3.example.test:9123/path\u{202e}\u{85}",
            "--auth",
            "aws.archiveRA",
        ])
        .await;
    assert!(text.success_or_dump());
    assert!(text.stdout_contains("aws.archiveRA"));
    assert!(text.stdout_contains(r"eu-west-2\n\u{1b}[31m"));
    assert!(text.stdout_contains(r"http://custom.s3.example.test:9123/path\u{202e}\u{85}"));
    assert!(!text.stdout_contains("\u{202e}"));
    assert!(!text.stdout_contains("\u{85}"));
    assert_value_free(&text);

    let text = ctx
        .cli([
            "-E",
            env,
            "volume",
            "update",
            "corpus",
            "--bucket",
            "next-bucket",
            "--region",
            "ap-southeast-2",
            "--auth",
            "aws.archiveRA",
        ])
        .await;
    assert!(text.success_or_dump());
    assert!(text.stdout_contains("ap-southeast-2"));
    assert!(text.stdout_contains("AWS SDK default"));
    assert!(!text.stdout_contains("custom.s3.example.test"));
    assert_value_free(&text);
    Ok(())
}
