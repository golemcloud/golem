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

use super::TestDb;
use futures::{StreamExt, stream};
use golem_common::base_model::card::{EnvironmentVolumeResourcePattern, ResourcePattern};
use golem_common::base_model::error::ErrorsBody;
use golem_common::base_model::volume::VolumeConfigInput;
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
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::model::auth::AuthCtx;
use golem_service_support::config::DbConfig;
use poem::http::{Method, StatusCode, Uri};
use poem::{Endpoint, IntoEndpoint, Request, Response};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use uuid::Uuid;

async fn request(
    endpoint: &impl Endpoint,
    method: Method,
    uri: &str,
    token: &str,
    body: Value,
) -> Response {
    request_with_content_type(endpoint, method, uri, token, body, "application/json").await
}

async fn request_with_content_type(
    endpoint: &impl Endpoint,
    method: Method,
    uri: &str,
    token: &str,
    body: Value,
    content_type: &str,
) -> Response {
    endpoint
        .get_response(
            Request::builder()
                .method(method)
                .uri(uri.parse::<Uri>().unwrap())
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", content_type)
                .body(body.to_string()),
        )
        .await
}

async fn value_free_body(response: Response, expected: StatusCode) -> Value {
    serde_json::from_slice(&value_free_bytes(response, expected).await).unwrap()
}

async fn value_free_bytes(response: Response, expected: StatusCode) -> Vec<u8> {
    assert_eq!(response.status(), expected);
    let check = |bytes: &[u8]| {
        assert!(KEYS.iter().all(|(_, marker)| {
            !bytes
                .windows(marker.len())
                .any(|window| window == marker.as_bytes())
        }));
    };
    response
        .headers()
        .iter()
        .for_each(|(_, value)| check(value.as_bytes()));
    let body = response.into_body().into_vec().await.unwrap();
    check(&body);
    body
}

const KEYS: [(&str, &str); 3] = [
    ("accessKeyId", "volume-fixture-access-key"),
    ("secretAccessKey", "volume-fixture-secret-key"),
    ("sessionToken", "volume-fixture-session-token"),
];

pub(super) async fn volume_catalog_rest(db: DbConfig, history_db: TestDb) {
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
                name: ApplicationName("volume-catalog-owner-app".to_string()),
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
                name: EnvironmentName("volume-catalog-owner-env".to_string()),
                compatibility_check: true,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &system,
        )
        .await
        .unwrap();
    let typed_secret = services
        .agent_secret_service
        .create(
            env.id,
            AgentSecretCreation {
                path: AgentSecretPath(vec!["aws".into(), "reader-a-b".into()]),
                secret_type: SchemaGraph::anonymous(SchemaType::record(
                    KEYS.iter()
                        .map(|(name, _)| NamedFieldType {
                            name: (*name).into(),
                            body: SchemaType::string(),
                            metadata: Default::default(),
                        })
                        .collect(),
                )),
                secret_value: Some(SchemaValue::Record {
                    fields: KEYS
                        .iter()
                        .map(|(_, marker)| SchemaValue::String((*marker).into()))
                        .collect(),
                }),
                oauth: None,
            },
            Vec::new(),
            &system,
        )
        .await
        .unwrap();
    assert_eq!(typed_secret.path.0, ["aws", "reader-a-b"]);
    services
        .agent_secret_service
        .create(
            env.id,
            AgentSecretCreation {
                path: AgentSecretPath(vec!["scalar".into()]),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(SchemaValue::String(KEYS[1].1.into())),
                oauth: None,
            },
            Vec::new(),
            &system,
        )
        .await
        .unwrap();
    let endpoint = make_open_api_service(&services).into_endpoint();
    let catalog = format!("/v1/envs/{}/volumes", env.id);
    let volume = format!("{catalog}/corpus");
    let config = json!({"kind": "s3", "bucket": "first-bucket", "prefix": "corpus/", "region": "us-east-1", "auth": ["aws", "reader-a-b"]});
    let create = json!({"name": "corpus", "config": config});
    let created = value_free_body(
        request(&endpoint, Method::POST, &catalog, token, create.clone()).await,
        StatusCode::OK,
    )
    .await;
    let id = created["id"].as_str().unwrap();
    assert!(created["config"]["endpoint"].is_null());
    let put = format!("/v1/volumes/{id}");
    let update = json!({"currentRevision": 0, "config": config});
    let delete_at = |uri: &str, revision: u64| format!("{uri}?current_revision={revision}");
    let delete = delete_at(&put, 0);

    let unsupported = format!("application/{}", KEYS[0].1);
    futures::future::join_all(
        [
            (Method::POST, &catalog, create.clone()),
            (Method::PUT, &put, update.clone()),
        ]
        .into_iter()
        .map(|(method, uri, data)| {
            let endpoint = &endpoint;
            let unsupported = &unsupported;
            async move {
                let response =
                    request_with_content_type(endpoint, method, uri, token, data, unsupported)
                        .await;
                assert_eq!(
                    value_free_bytes(response, StatusCode::UNSUPPORTED_MEDIA_TYPE).await,
                    b"Unsupported volume request content type"
                );
            }
        }),
    )
    .await;
    let malformed_id = format!("/v1/volumes/{}", KEYS[0].1);
    let bad_catalog = format!("/v1/envs/{}/volumes", KEYS[1].1);
    let bad_volume = format!("{bad_catalog}/corpus");
    let bad_delete = delete_at(&malformed_id, 0);
    futures::future::join_all(
        [
            (Method::PUT, &malformed_id, update.clone()),
            (Method::POST, &bad_catalog, create.clone()),
            (Method::GET, &bad_catalog, Value::Null),
            (Method::GET, &bad_volume, Value::Null),
            (Method::DELETE, &bad_delete, Value::Null),
        ]
        .into_iter()
        .map(|(method, uri, data)| assert_invalid_request(&endpoint, method, uri, token, data)),
    )
    .await;

    let record = Value::Object(
        KEYS.into_iter()
            .map(|(name, marker)| (name.to_string(), json!(marker)))
            .collect(),
    );
    let mut invalid_create = json!({"name": "invalid", "config": config});
    invalid_create["config"]["auth"] = record.clone();
    let body_error = json!({"code":"INVALID_VOLUME","errors":["Invalid volume request body"]});
    assert_eq!(
        value_free_body(
            request(
                &endpoint,
                Method::POST,
                &catalog,
                token,
                invalid_create.clone()
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await,
        body_error
    );
    invalid_create["config"]["auth"] = json!(record.to_string());
    assert_eq!(
        value_free_body(
            request(
                &endpoint,
                Method::POST,
                &catalog,
                token,
                invalid_create.clone()
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await,
        body_error
    );
    let mut invalid_update = update.clone();
    invalid_update["config"]["auth"] = record.clone();
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::PUT, &put, token, invalid_update.clone()).await,
            StatusCode::BAD_REQUEST,
        )
        .await,
        body_error
    );
    let auth_error = json!({"code":"INVALID_VOLUME","errors":["Supply an auth secret reference, not AWS credentials"]});
    stream::iter([
        json!([]),
        json!(["aws", ""]),
        json!(["aws", "_reader"]),
        json!(["aws", "1reader"]),
        json!(["aws", "réader"]),
        json!(["aws", record.to_string()]),
        json!(["aws", format!("{}!", KEYS[0].1)]),
    ])
    .for_each(|path| {
        let endpoint = &endpoint;
        let auth_error = &auth_error;
        stream::iter([
            (Method::POST, &catalog, invalid_create.clone()),
            (Method::PUT, &put, invalid_update.clone()),
        ])
        .for_each(move |(method, uri, mut data)| {
            data["config"]["auth"] = path.clone();
            async move {
                assert_eq!(
                    &value_free_body(
                        request(endpoint, method, uri, token, data).await,
                        StatusCode::BAD_REQUEST,
                    )
                    .await,
                    auth_error
                );
            }
        })
    })
    .await;
    let mut invalid_update = update.clone();
    invalid_update["config"]["endpoint"] = json!(format!("https://{}@s3.example.test", KEYS[0].1));
    assert_invalid(request(&endpoint, Method::PUT, &put, token, invalid_update.clone()).await)
        .await;
    invalid_update["config"]["auth"] = json!([record.to_string()]);
    let raw: VolumeConfigInput = serde_json::from_value(invalid_update["config"].clone()).unwrap();
    let debug = format!("{raw:?}");
    assert!(KEYS.iter().all(|(_, marker)| !debug.contains(marker)));

    futures::future::join_all(
        [
            "http://:80/path",
            "http://[]:80/path",
            "https://s3.example.test:",
            "https://s3.example.test:no-port",
            "https://s3.example.test:65536",
            "https://s3.example.test/#volume-fixture-session-token",
        ]
        .into_iter()
        .map(|bad_endpoint| {
            let mut data = update.clone();
            data["config"]["endpoint"] = json!(bad_endpoint);
            let endpoint = &endpoint;
            let put = &put;
            async move {
                let body = value_free_body(
                    request(endpoint, Method::PUT, put, token, data).await,
                    StatusCode::BAD_REQUEST,
                )
                .await;
                assert_eq!(body["code"], "INVALID_VOLUME");
                assert!(!body.to_string().contains(bad_endpoint));
            }
        }),
    )
    .await;
    let paths = [
        "corpus".into(),
        "corpus/../raw/".into(),
        format!("{}/", "x".repeat(1024)),
    ];
    futures::future::join_all(paths.into_iter().map(|prefix: String| {
        let mut data = json!({"name": "invalid-prefix", "config": config});
        data["config"]["prefix"] = json!(prefix);
        assert_invalid_request(&endpoint, Method::POST, &catalog, token, data)
    }))
    .await;

    let mut invalid = update.clone();
    invalid["config"]["bucket"] = json!("different-bucket");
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
    futures::future::join_all(
        [
            "",
            "?current_revision=-1",
            "?current_revision=9223372036854775808",
        ]
        .into_iter()
        .map(|query| {
            let uri = format!("{put}{query}");
            let endpoint = &endpoint;
            async move {
                let body = value_free_body(
                    request(endpoint, Method::DELETE, &uri, token, Value::Null).await,
                    StatusCode::BAD_REQUEST,
                )
                .await;
                let errors: ErrorsBody = serde_json::from_value(body).unwrap();
                assert_eq!(errors.code, "INVALID_VOLUME");
            }
        }),
    )
    .await;
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::GET, &volume, token, Value::Null).await,
            StatusCode::OK
        )
        .await,
        created
    );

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
    let free = json!({"name": "free", "config": config});
    let forbidden = json!({"code":"AUTH_FORBIDDEN","error":"Access denied"});
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::POST, &catalog, outsider, free.clone()).await,
            StatusCode::FORBIDDEN,
        )
        .await,
        forbidden
    );
    let unknown = format!("/v1/volumes/{}", Uuid::new_v4());
    let not_found = value_free_bytes(
        request(&endpoint, Method::PUT, &unknown, token, update.clone()).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&not_found).unwrap(),
        json!({"code":"VOLUME_NOT_FOUND","error":"Volume not found"})
    );
    let assert_writes_hidden = |uri: &str, actor, data: Value| {
        let endpoint = &endpoint;
        let not_found = &not_found;
        let uri = uri.to_owned();
        async move {
            let revision = data["currentRevision"].as_u64().unwrap();
            let delete = delete_at(&uri, revision);
            assert_eq!(
                value_free_bytes(
                    request(endpoint, Method::PUT, &uri, actor, data).await,
                    StatusCode::NOT_FOUND,
                )
                .await,
                *not_found
            );
            assert_eq!(
                value_free_bytes(
                    request(endpoint, Method::DELETE, &delete, actor, Value::Null).await,
                    StatusCode::NOT_FOUND,
                )
                .await,
                *not_found
            );
        }
    };
    assert_writes_hidden(&unknown, token, update.clone()).await;
    assert_writes_hidden(&put, outsider, update.clone()).await;
    let grant = |name, cards| {
        services
            .permission_share_service
            .create(owner.id, share(name, cards), &system)
    };
    value_free_body(
        request(&endpoint, Method::GET, &volume, outsider, Value::Null).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    let sibling_uri = format!("{catalog}/sibling");
    let mut sibling = json!({"name": "sibling", "config": config});
    sibling["config"]["prefix"] = json!("");
    sibling["config"]["auth"] = json!(typed_secret.path.0);
    let sibling = value_free_body(
        request(&endpoint, Method::POST, &catalog, token, sibling).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(sibling["config"]["prefix"], "");
    assert_eq!(sibling["config"]["auth"], json!(typed_secret.path.0));
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::GET, &catalog, token, Value::Null).await,
            StatusCode::OK
        )
        .await,
        json!([created, sibling])
    );
    let card = |verb, name| format!("environment.volume({owner_path}) @ * : {verb} : {name}");
    grant(
        "environment-view",
        vec![format!("environment({owner_path}) @ * : view :")],
    )
    .await
    .unwrap();
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::GET, &catalog, outsider, Value::Null).await,
            StatusCode::OK
        )
        .await,
        json!([])
    );
    let update_grant = grant("volume-update", vec![card("update", "corpus")])
        .await
        .unwrap();
    assert_writes_hidden(&put, outsider, update.clone()).await;
    grant("volume-view", vec![card("view", "corpus")])
        .await
        .unwrap();
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::DELETE, &delete, outsider, Value::Null).await,
            StatusCode::FORBIDDEN,
        )
        .await,
        forbidden
    );
    let read_owner = |uri| request(&endpoint, Method::GET, uri, token, Value::Null);
    assert_eq!(
        value_free_body(read_owner(&sibling_uri).await, StatusCode::OK).await,
        sibling
    );
    let read_back = value_free_body(read_owner(&volume).await, StatusCode::OK).await;
    assert_eq!(read_back, created);
    let history = || volume_history(&history_db, id.parse().unwrap());
    let before = history().await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].0, 0);
    assert_eq!(before[0].3, owner.id.0);
    assert_ne!(before[0].3, assignee.id.0);
    let replay = json!({"currentRevision": read_back["revision"], "config": read_back["config"]});
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::PUT, &put, outsider, replay).await,
            StatusCode::OK,
        )
        .await,
        created
    );
    assert_eq!(history().await, before);
    assert_eq!(read_back["config"]["auth"], json!(["aws", "reader-a-b"]));
    assert_eq!(
        value_free_body(read_owner(&volume).await, StatusCode::OK).await,
        created
    );
    let change = |mut entry: Value, field: &'static str, value: Value| {
        let endpoint = &endpoint;
        let put = &put;
        async move {
            let revision = entry["revision"].as_u64().unwrap();
            entry["config"][field] = value;
            let data = json!({"currentRevision": revision, "config": entry["config"]});
            entry["revision"] = json!(revision + 1);
            let response = value_free_body(
                request(endpoint, Method::PUT, put, outsider, data).await,
                StatusCode::OK,
            )
            .await;
            assert_eq!(response, entry, "only {field} changed");
            response
        }
    };
    let bucket_updated = change(created.clone(), "bucket", json!("second-bucket")).await;
    let auth_updated = change(bucket_updated, "auth", json!(["aws", "readerAB"])).await;
    assert_code(
        request(
            &endpoint,
            Method::PUT,
            &put,
            outsider,
            json!({"currentRevision": 1, "config": auth_updated["config"]}),
        )
        .await,
        StatusCode::CONFLICT,
        "CONCURRENT_UPDATE",
    )
    .await;

    let updated = change(
        auth_updated,
        "endpoint",
        json!("https://s3.example.test:9443"),
    )
    .await;
    let updated = change(updated, "prefix", json!("corpus/raw/")).await;
    let updated = change(updated, "region", json!("eu-west-2")).await;
    let updated = change(updated, "auth", json!(["scalar"])).await;
    let current_revision = updated["revision"].as_u64().unwrap();
    let stale_delete = delete_at(&put, current_revision - 1);
    assert_eq!(
        value_free_body(
            request(
                &endpoint,
                Method::DELETE,
                &stale_delete,
                outsider,
                Value::Null
            )
            .await,
            StatusCode::FORBIDDEN,
        )
        .await,
        forbidden
    );
    let valid_update = json!({"currentRevision": current_revision, "config": updated["config"]});
    grant(
        "volume-create",
        vec![card("create", "free"), card("create", "scalar")],
    )
    .await
    .unwrap();
    grant("volume-delete", vec![card("delete", "corpus")])
        .await
        .unwrap();
    let mut free = free;
    free["config"]["auth"] = json!(["missing_reader2"]);
    let missing = value_free_body(
        request(&endpoint, Method::POST, &catalog, outsider, free).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(missing["revision"], 0);
    assert_eq!(missing["config"]["auth"], json!(["missing_reader2"]));
    let scalar = value_free_body(
        request(
            &endpoint,
            Method::POST,
            &catalog,
            outsider,
            json!({"name": "scalar", "config": updated["config"]}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(scalar["revision"], 0);
    assert_eq!(scalar["config"], updated["config"]);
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
    let other_uri = format!("{other_catalog}/corpus");
    grant("sibling-delete", vec![card("delete", "sibling")])
        .await
        .unwrap();
    futures::future::join_all(
        [(&sibling_uri, &sibling), (&other_uri, &other_entry)]
            .into_iter()
            .map(|(uri, entry)| {
                let endpoint = &endpoint;
                let assert_writes_hidden = &assert_writes_hidden;
                let mut data = valid_update.clone();
                async move {
                    let id = entry["id"].as_str().unwrap();
                    let revision = entry["revision"].as_u64().unwrap();
                    data["currentRevision"] = json!(revision);
                    assert_writes_hidden(&format!("/v1/volumes/{id}"), outsider, data).await;
                    assert_eq!(
                        &value_free_body(
                            request(endpoint, Method::GET, uri, token, Value::Null).await,
                            StatusCode::OK
                        )
                        .await,
                        entry
                    );
                }
            }),
    )
    .await;
    services
        .environment_service
        .delete(other.id, other.revision, &system)
        .await
        .unwrap();
    let other_id = other_entry["id"].as_str().unwrap();
    assert_writes_hidden(&format!("/v1/volumes/{other_id}"), token, update.clone()).await;
    services
        .permission_share_service
        .delete(update_grant.id, update_grant.revision, &system)
        .await
        .unwrap();

    let fetched = value_free_body(
        request(&endpoint, Method::GET, &volume, outsider, Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(fetched, updated);
    let mut stale_update = valid_update.clone();
    stale_update["currentRevision"] = json!(current_revision - 1);
    assert_eq!(
        value_free_body(
            request(&endpoint, Method::PUT, &put, outsider, stale_update).await,
            StatusCode::FORBIDDEN,
        )
        .await,
        forbidden
    );
    assert_code(
        request(
            &endpoint,
            Method::DELETE,
            &delete_at(&put, current_revision - 1),
            outsider,
            Value::Null,
        )
        .await,
        StatusCode::CONFLICT,
        "CONCURRENT_UPDATE",
    )
    .await;
    assert_eq!(
        value_free_body(read_owner(&sibling_uri).await, StatusCode::OK).await,
        sibling
    );
    assert_eq!(
        value_free_body(read_owner(&volume).await, StatusCode::OK).await,
        updated
    );
    let listed = value_free_body(
        request(&endpoint, Method::GET, &catalog, outsider, Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed, json!([updated]));
    assert!(
        value_free_bytes(
            request(
                &endpoint,
                Method::DELETE,
                &delete_at(&put, current_revision),
                outsider,
                Value::Null
            )
            .await,
            StatusCode::NO_CONTENT
        )
        .await
        .is_empty()
    );
    assert_writes_hidden(&put, token, valid_update.clone()).await;
    let replacement = value_free_body(
        request(&endpoint, Method::POST, &catalog, token, create).await,
        StatusCode::OK,
    )
    .await;
    assert_ne!(replacement["id"], created["id"]);
    assert_eq!(replacement["revision"], 0);
    assert_writes_hidden(
        &put,
        token,
        json!({"currentRevision": 0, "config": updated["config"]}),
    )
    .await;
    assert_eq!(
        value_free_body(read_owner(&volume).await, StatusCode::OK).await,
        replacement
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

pub(super) async fn volume_catalog_rest_config_boundaries(db: DbConfig) {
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
    let system = AuthCtx::system();
    let app = services
        .application_service
        .create(
            owner.id,
            ApplicationCreation {
                name: ApplicationName("volume-config-boundaries-app".to_string()),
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
                name: EnvironmentName("volume-config-boundaries-env".to_string()),
                compatibility_check: true,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &system,
        )
        .await
        .unwrap();
    let endpoint = make_open_api_service(&services).into_endpoint();
    let catalog = format!("/v1/envs/{}/volumes", env.id);
    let config = json!({"kind": "s3", "bucket": "first-bucket", "prefix": "corpus/", "region": "us-east-1", "auth": ["aws", "missing-reader"]});
    let create = async |name: &str| {
        value_free_body(
            request(
                &endpoint,
                Method::POST,
                &catalog,
                token,
                json!({"name": name, "config": config}),
            )
            .await,
            StatusCode::OK,
        )
        .await
    };
    let first = create("corpus").await;
    let second = create("sibling").await;
    let put = async |entry: &Value, field: &str, value: &str| {
        let id = entry["id"].as_str().unwrap();
        let mut config = config.clone();
        config[field] = json!(value);
        request(
            &endpoint,
            Method::PUT,
            &format!("/v1/volumes/{id}"),
            token,
            json!({"currentRevision": entry["revision"], "config": config}),
        )
        .await
    };

    let blank_bucket = put(&first, "bucket", " \t ").await;
    let blank_region = put(&second, "region", " \t ").await;
    assert_eq!(
        [blank_bucket.status(), blank_region.status()],
        [StatusCode::BAD_REQUEST; 2]
    );
    for response in [blank_bucket, blank_region] {
        assert_eq!(
            value_free_body(response, StatusCode::BAD_REQUEST).await,
            json!({"code": "INVALID_VOLUME", "errors": ["Bucket and region must not be empty"]})
        );
    }

    let query_endpoint = "https://s3.example.test:9443/?probe=1";
    let query_marker = "probe";
    let response = put(&first, "endpoint", query_endpoint).await;
    for (_, value) in response.headers() {
        assert!(
            !value
                .as_bytes()
                .windows(query_marker.len())
                .any(|bytes| bytes == query_marker.as_bytes())
        );
    }
    let body = value_free_bytes(response, StatusCode::BAD_REQUEST).await;
    let body = std::str::from_utf8(&body).unwrap();
    assert!(!body.contains(query_endpoint));
    assert!(!body.contains(query_marker));
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({"code": "INVALID_VOLUME", "errors": ["Supply a valid HTTP or HTTPS endpoint without credentials, a query, or a fragment"]})
    );

    let prefix = format!("{}/", "x".repeat(1023));
    let updated = value_free_body(put(&first, "prefix", &prefix).await, StatusCode::OK).await;
    assert_eq!(updated["id"], first["id"]);
    assert_eq!(updated["config"]["prefix"], prefix);
    assert_eq!(updated["revision"], first["revision"].as_u64().unwrap() + 1);
}

pub(super) async fn volume_catalog_rest_name_length(db: DbConfig, rows: TestDb) {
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
    let system = AuthCtx::system();
    let app = services
        .application_service
        .create(
            owner.id,
            ApplicationCreation {
                name: ApplicationName("volume-name-length-app".into()),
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
                name: EnvironmentName("volume-name-length-env".into()),
                compatibility_check: true,
                tool_compatibility_mode: Default::default(),
                version_check: false,
                security_overrides: false,
            },
            &system,
        )
        .await
        .unwrap();
    let endpoint = make_open_api_service(&services).into_endpoint();
    let catalog = format!("/v1/envs/{}/volumes", env.id);
    let post = async |name: &str| {
        request(
            &endpoint,
            Method::POST,
            &catalog,
            token,
            json!({"name": name, "config": {"kind": "s3", "bucket": "first-bucket", "prefix": "corpus/", "region": "us-east-1", "auth": ["aws", "reader"]}}),
        )
        .await
    };

    let boundary = "v".repeat(255);
    assert_eq!(
        value_free_body(post(&boundary).await, StatusCode::OK).await["name"],
        boundary
    );
    assert!(matches!(
        EnvironmentVolumeResourcePattern::parse_resource(&boundary).unwrap(),
        EnvironmentVolumeResourcePattern::Name(name) if name.0 == boundary
    ));
    assert!(matches!(
        EnvironmentVolumeResourcePattern::parse_resource("*"),
        Ok(EnvironmentVolumeResourcePattern::Any)
    ));

    let long_name = format!(
        "v{}",
        (0..250)
            .map(|_| Uuid::new_v4().simple().to_string())
            .collect::<String>()
    );
    for name in ["v".repeat(256), long_name] {
        let response = post(&name).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "POST with a {}-byte volume name",
            name.len()
        );
        assert!(response.headers().values().all(|value| {
            !value
                .as_bytes()
                .windows(name.len())
                .any(|part| part == name.as_bytes())
        }));
        assert_eq!(
            value_free_body(response, StatusCode::BAD_REQUEST).await,
            json!({"code": "INVALID_VOLUME", "errors": ["A volume name must be at most 255 ASCII bytes, start with a letter or underscore, and contain only letters, digits, hyphens or underscores"]})
        );
        assert!(EnvironmentVolumeResourcePattern::parse_resource(&name).is_err());
    }

    let sql = "SELECT name FROM volumes WHERE environment_id = $1";
    let names: Vec<(String,)> = match rows {
        TestDb::Postgres(pool) => pool
            .with_ro("volume-test", "names")
            .fetch_all_as(sqlx::query_as(sql).bind(env.id.0))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("volume-test", "names")
            .fetch_all_as(sqlx::query_as(sql).bind(env.id.0))
            .await
            .unwrap(),
    };
    assert_eq!(names, [(boundary,)]);
}

async fn volume_history(db: &TestDb, id: Uuid) -> Vec<(i64, String, String, Uuid)> {
    let sql = "SELECT revision_id, config, CAST(created_at AS TEXT), created_by FROM volume_revisions WHERE volume_id = $1 ORDER BY revision_id";
    match db {
        TestDb::Postgres(pool) => pool
            .with_ro("volume-test", "history")
            .fetch_all_as(sqlx::query_as(sql).bind(id))
            .await
            .unwrap(),
        TestDb::Sqlite(pool) => pool
            .with_ro("volume-test", "history")
            .fetch_all_as(sqlx::query_as(sql).bind(id))
            .await
            .unwrap(),
    }
}

async fn assert_invalid(response: Response) {
    let errors: ErrorsBody =
        serde_json::from_value(value_free_body(response, StatusCode::BAD_REQUEST).await).unwrap();
    assert_eq!(errors.code, "INVALID_VOLUME");
}

async fn assert_code(response: Response, status: StatusCode, code: &str) {
    assert_eq!(value_free_body(response, status).await["code"], code);
}

async fn assert_invalid_request(
    endpoint: &impl Endpoint,
    method: Method,
    uri: &str,
    token: &str,
    body: Value,
) {
    assert_invalid(request(endpoint, method, uri, token, body).await).await;
}
