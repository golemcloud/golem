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
use golem_cli::fs;
use golem_cli::versions::sdk::MANIFEST;
use serde_json::Value;
use test_r::{inherit_test_dep, test, timeout};
use url::Url;

inherit_test_dep!(Tracing);

const SECRET_VALUE: &str = "fixture-secret-access-key";

fn single_json(output: Output) -> Value {
    assert!(output.success_or_dump());
    assert!(!output.stdout_contains(SECRET_VALUE));
    assert!(!output.stderr_contains(SECRET_VALUE));
    let mut documents = output.stdout_json::<Value>();
    assert_eq!(documents.len(), 1);
    documents.remove(0)
}

#[test]
#[timeout("2m")]
async fn volume_catalog_cli_round_trip(_tracing: &Tracing) -> anyhow::Result<()> {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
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

    assert!(
        ctx.cli([
            "-E",
            env,
            "secret",
            "create",
            "corpus-reader",
            "--type",
            "String",
            "--value",
            SECRET_VALUE,
        ])
        .await
        .success_or_dump()
    );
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
            "--auth",
            "corpus-reader",
        ])
        .await,
    );
    assert_eq!(created["$type"], "volume.entry");
    assert_eq!(created["config"]["bucket"], "first-bucket");
    assert_eq!(created["config"]["auth"], "corpus-reader");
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
            "us-east-1",
            "--auth",
            "corpus-reader",
        ])
        .await,
    );
    assert_eq!(updated["id"], created["id"]);
    assert_eq!(updated["revision"], 1);
    assert_eq!(updated["config"]["bucket"], "next-bucket");

    let listed = single_json(
        ctx.cli(["-E", env, "--format", "json", "volume", "list"])
            .await,
    );
    assert_eq!(listed["volumes"].as_array().unwrap().len(), 1);
    assert_eq!(listed["volumes"][0]["config"], updated["config"]);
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
    Ok(())
}
