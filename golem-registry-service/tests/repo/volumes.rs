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

use golem_common::base_model::volume::VolumeConfig;
use golem_common::config::DbConfig;
use golem_common::model::agent_secret::{AgentSecretCreation, AgentSecretPath};
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::environment::{EnvironmentCreation, EnvironmentName};
use golem_common::model::permission_share::{
    PermissionShareCreation, PermissionShareData, PermissionShareName,
};
use golem_common::schema::{NamedFieldType, SchemaGraph, SchemaType, SchemaValue};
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
    assert!(KEYS.iter().all(|(_, marker)| !body.contains(marker)));
    serde_json::from_str(&body).unwrap()
}

const KEYS: [(&str, &str); 3] = [
    ("accessKeyId", "volume-fixture-access-key"),
    ("secretAccessKey", "volume-fixture-secret-key"),
    ("sessionToken", "volume-fixture-session-token"),
];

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
    let assignee = &config.initial_accounts["marketing"];
    let outsider = assignee.token.as_ref().unwrap().secret();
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
                            .map(|(_, marker)| SchemaValue::String((*marker).into()))
                            .collect(),
                    }
                    .try_into()
                    .unwrap(),
                ),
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
    assert!(created["config"]["endpoint"].is_null());
    let put = format!("{volume}?id={id}");
    let update = json!({"currentRevision": 0, "config": config});
    let delete = format!("{put}&revision=0");

    let record = Value::Object(
        KEYS.into_iter()
            .map(|(name, marker)| (name.to_string(), json!(marker)))
            .collect(),
    );
    let mut invalid_create = json!({"name": "invalid", "config": config});
    invalid_create["config"]["auth"] = record.clone();
    assert_invalid(
        request(
            &endpoint,
            Method::POST,
            &catalog,
            token,
            invalid_create.clone(),
        )
        .await,
    )
    .await;
    invalid_create["config"]["auth"] = json!(record.to_string());
    assert_invalid(request(&endpoint, Method::POST, &catalog, token, invalid_create).await).await;
    let mut invalid_update = update.clone();
    invalid_update["config"]["auth"] = record.clone();
    assert_invalid(request(&endpoint, Method::PUT, &put, token, invalid_update).await).await;
    let mut invalid_update = update.clone();
    invalid_update["config"]["endpoint"] = json!(format!("https://{}@s3.example.test", KEYS[0].1));
    assert_invalid(request(&endpoint, Method::PUT, &put, token, invalid_update.clone()).await)
        .await;
    invalid_update["config"]["auth"] = json!(record.to_string());
    let raw: VolumeConfig = serde_json::from_value(invalid_update["config"].clone()).unwrap();
    let debug = format!("{raw:?}");
    assert!(KEYS.iter().all(|(_, marker)| !debug.contains(marker)));

    let mut invalid = update.clone();
    invalid["currentRevision"] = json!(i64::MAX);
    value_free_body(
        request(&endpoint, Method::PUT, &put, token, invalid.clone()).await,
        StatusCode::CONFLICT,
    )
    .await;
    invalid["currentRevision"] = json!(u64::MAX);
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::PUT, &put, token, invalid).await,
            StatusCode::BAD_REQUEST,
        )
        .await["code"],
        "INVALID_VOLUME"
    );
    let out_of_range_delete = format!("{put}&revision={}", u64::MAX);
    value_free_body(
        request(
            &endpoint,
            Method::DELETE,
            &out_of_range_delete,
            token,
            Value::Null,
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;

    let owner_path = format!("{}/{}/{}", owner.email, app.name, env.name);
    let share = |name: &str, grants: Vec<String>| PermissionShareCreation {
        name: PermissionShareName(name.to_string()),
        target_account_email: assignee.email.clone(),
        data: PermissionShareData {
            lower_positive: grants,
            lower_negative: vec![],
            upper_positive: vec![],
            upper_negative: vec![],
        },
    };
    services
        .permission_share_service
        .create(
            owner.id,
            share(
                "environment-view",
                vec![format!("environment({owner_path}) @ * : view :")],
            ),
            &system,
        )
        .await
        .unwrap();
    let free = json!({"name": "free", "config": config});
    value_free_body(
        request(&endpoint, Method::POST, &catalog, outsider, free.clone()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    value_free_body(
        request(&endpoint, Method::PUT, &put, outsider, update.clone()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    value_free_body(
        request(&endpoint, Method::DELETE, &delete, outsider, Value::Null).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    value_free_body(
        request(&endpoint, Method::GET, &volume, outsider, Value::Null).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::GET, &catalog, outsider, Value::Null).await,
            StatusCode::OK
        )
        .await,
        json!([])
    );

    let sibling = json!({"name": "sibling", "config": config});
    value_free_body(
        request(&endpoint, Method::POST, &catalog, token, sibling).await,
        StatusCode::OK,
    )
    .await;
    services
        .permission_share_service
        .create(
            owner.id,
            share(
                "volume-write",
                ["view", "update", "delete"]
                    .map(|verb| format!("environment.volume({owner_path}) @ * : {verb} : corpus"))
                    .into_iter()
                    .chain([format!(
                        "environment.volume({owner_path}) @ * : create : free"
                    )])
                    .collect(),
            ),
            &system,
        )
        .await
        .unwrap();
    value_free_body(
        request(&endpoint, Method::POST, &catalog, outsider, free).await,
        StatusCode::OK,
    )
    .await;
    value_free_body(
        request(
            &endpoint,
            Method::GET,
            &format!("{catalog}/sibling"),
            outsider,
            Value::Null,
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;

    let other = services
        .environment_service
        .create(
            app.id,
            EnvironmentCreation {
                name: EnvironmentName("other-catalog".into()),
                compatibility_check: true,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &system,
        )
        .await
        .unwrap();
    let other_catalog = format!("/v1/envs/{}/volumes", other.id);
    let other_entry = value_free_body(
        request(
            &endpoint,
            Method::POST,
            &other_catalog,
            token,
            json!({"name":"corpus","config":config}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let wrong_id = format!("{volume}?id={}", other_entry["id"].as_str().unwrap());
    value_free_body(
        request(&endpoint, Method::PUT, &wrong_id, token, update.clone()).await,
        StatusCode::CONFLICT,
    )
    .await;
    value_free_body(
        request(
            &endpoint,
            Method::DELETE,
            &format!("{wrong_id}&revision=0"),
            token,
            Value::Null,
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        value_free_body(
            request(
                &endpoint,
                Method::GET,
                &format!("{other_catalog}/corpus"),
                token,
                Value::Null
            )
            .await,
            StatusCode::OK
        )
        .await,
        other_entry
    );

    let fetched = value_free_body(
        request(&endpoint, Method::GET, &volume, outsider, Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(fetched, created);
    let updated = value_free_body(
        request(&endpoint, Method::PUT, &put, outsider, update).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(updated["revision"], 1);
    assert_eq!(updated["config"]["auth"], "aws-keys");
    let listed = value_free_body(
        request(&endpoint, Method::GET, &catalog, outsider, Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed, json!([updated]));
    assert_eq!(
        request(
            &endpoint,
            Method::DELETE,
            &format!("{put}&revision=1"),
            outsider,
            Value::Null
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    value_free_body(
        request(
            &endpoint,
            Method::GET,
            &format!("{catalog}/invalid"),
            token,
            Value::Null,
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
}

async fn assert_invalid(response: Response) {
    assert_eq!(
        value_free_body(response, StatusCode::BAD_REQUEST).await["code"],
        "INVALID_VOLUME"
    );
}
