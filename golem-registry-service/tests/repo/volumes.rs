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

use golem_common::config::DbConfig;
use golem_common::model::agent_secret::{AgentSecretCreation, AgentSecretPath};
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::environment::{EnvironmentCreation, EnvironmentName};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
use golem_registry_service::api::make_open_api_service;
use golem_registry_service::bootstrap::Services;
use golem_registry_service::config::{
    ComponentCompilationConfig, LoginConfig, RegistryServiceConfig,
};
use golem_schema::Empty;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::model::auth::AuthCtx;
use poem::http::{Method, StatusCode, Uri};
use poem::{Endpoint, IntoEndpoint, Request, Response};
use serde_json::{Value, json};
use tokio::task::JoinSet;

async fn request(
    endpoint: &impl Endpoint,
    method: Method,
    uri: &str,
    token: &str,
    body: Value,
) -> Response {
    endpoint
        .get_response(
            Request::builder()
                .method(method)
                .uri(uri.parse::<Uri>().unwrap())
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(body.to_string()),
        )
        .await
}

async fn value_free_body(response: Response, expected: StatusCode) -> Value {
    assert_eq!(response.status(), expected);
    let body = response.into_body().into_string().await.unwrap();
    assert!(!body.contains(SECRET));
    serde_json::from_str(&body).unwrap()
}

const SECRET: &str = "volume-test-secret-value";

pub(super) async fn volume_catalog_rest(db: DbConfig) {
    let config = RegistryServiceConfig {
        db,
        login: LoginConfig::Disabled(Empty {}),
        blob_storage: BlobStorageConfig::default_in_memory(),
        component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
        ..Default::default()
    };
    let mut tasks = JoinSet::new();
    let services = Services::new_without_component_builtins(&config, &mut tasks)
        .await
        .unwrap();
    let owner = &config.initial_accounts["root"];
    let token = owner.token.as_ref().unwrap().secret();
    let outsider = config.initial_accounts["marketing"]
        .token
        .as_ref()
        .unwrap()
        .secret();
    let system = AuthCtx::system();
    let app = services
        .application_service
        .create(
            owner.id,
            ApplicationCreation {
                name: ApplicationName("volume-catalog-rest".to_string()),
            },
            &system,
        )
        .await
        .unwrap();
    let env = services
        .environment_service
        .create(
            app.id,
            EnvironmentCreation {
                name: EnvironmentName("volume-catalog-rest".to_string()),
                compatibility_check: true,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &system,
        )
        .await
        .unwrap();
    services
        .agent_secret_service
        .create(
            env.id,
            AgentSecretCreation {
                path: AgentSecretPath(vec!["aws-keys".to_string()]),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(SchemaValue::String(SECRET.to_string())),
            },
            Vec::new(),
            &system,
        )
        .await
        .unwrap();
    let endpoint = make_open_api_service(&services).into_endpoint();
    let catalog = format!("/v1/envs/{}/volumes", env.id);
    let volume = format!("{catalog}/corpus");
    let config = json!({"kind": "s3", "bucket": "first-bucket", "prefix": "corpus/", "region": "us-east-1", "auth": "aws-keys"});
    let create = json!({"name": "corpus", "config": config});
    let created = value_free_body(
        request(&endpoint, Method::POST, &catalog, token, create.clone()).await,
        StatusCode::OK,
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let put = format!("{volume}?id={id}");
    let update = json!({"currentRevision": 0, "config": config});
    let delete = format!("{put}&revision=0");

    assert_eq!(
        request(&endpoint, Method::POST, &catalog, outsider, create)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&endpoint, Method::PUT, &put, outsider, update.clone())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&endpoint, Method::DELETE, &delete, outsider, Value::Null)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let fetched = value_free_body(
        request(&endpoint, Method::GET, &volume, token, Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(fetched, created);
    let updated = value_free_body(
        request(&endpoint, Method::PUT, &put, token, update).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(updated["revision"], 1);
    assert_eq!(updated["config"]["auth"], "aws-keys");
    let listed = value_free_body(
        request(&endpoint, Method::GET, &catalog, token, Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed, json!([updated]));
}
