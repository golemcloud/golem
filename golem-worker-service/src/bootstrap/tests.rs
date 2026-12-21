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

#[cfg(unix)]
use futures::StreamExt;
use golem_service_base::storage::blob::memory::InMemoryS3BlobStorageFactory;
#[cfg(unix)]
use golem_service_support::config::DbSqliteConfig;
use test_r::test;

#[test]
fn sqlite_session_state_is_independent_of_the_blob_root() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let state = jail.directory().join("state/new");
        let blobs = jail.directory().join("independent-blobs");
        let settings = format!(
            "state_store = 'sqlite'\nblob_store = 'data_disk'\ndata_dir = {:?}\n[data_disk]\nblob_root = {:?}\n[cache]\nenabled = false\n",
            state.to_str().unwrap(),
            blobs.to_str().unwrap(),
        );
        jail.create_file("settings.toml", &settings)?;
        let config = golem_service_support::config::ConfigLoader::<
            crate::config::WorkerServiceConfig,
        >::new(std::path::Path::new("settings.toml"))
        .for_service("worker_service")
        .load()?;
        assert!(!state.exists());
        assert!(!blobs.starts_with(&state));
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use crate::custom_api::oidc::model::PendingOidcLogin;
                use golem_common::model::security_scheme::SecuritySchemeId;

                let issuer = "https://id.acme.example".parse().unwrap();
                let services = super::Services::new(&config, issuer).await.unwrap();
                let gateway = state.join("gateway-sessions.db");
                assert!(gateway.is_file(), "{}", gateway.display());
                services
                    .session_store
                    .store_pending_oidc_login(
                        "directory-test",
                        PendingOidcLogin {
                            scheme_id: SecuritySchemeId(uuid::Uuid::nil()),
                            original_uri: "/retained-login".to_string(),
                            nonce: openidconnect::Nonce::new("synthetic-nonce".to_string()),
                        },
                    )
                    .await
                    .unwrap();
                drop(services);
                let services =
                    super::Services::new(&config, "https://id.acme.example".parse().unwrap())
                        .await
                        .unwrap();
                let login = services
                    .session_store
                    .take_pending_oidc_login("directory-test")
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(login.original_uri, "/retained-login");
            });
        Ok(())
    });
}

#[test]
fn sqlite_session_database_accepts_a_basename_and_keeps_filesystem_errors() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.create_file("blocked", "not a directory")?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let config = golem_service_support::config::DbSqliteConfig {
                    database: "basename-sessions.db".into(),
                    max_connections: 2,
                    foreign_keys: false,
                };
                let pool = crate::custom_api::oidc::session_store::migrated_sqlite_pool(&config)
                    .await
                    .unwrap();
                assert!(std::path::Path::new("basename-sessions.db").is_file());
                pool.close().await;
                let config = golem_service_support::config::DbSqliteConfig {
                    database: "blocked/new/sessions.db".into(),
                    ..config
                };
                let error = crate::custom_api::oidc::session_store::migrated_sqlite_pool(&config)
                    .await
                    .expect_err("a regular-file ancestor must stop initialization");
                assert!(
                    error.downcast_ref::<std::io::Error>().is_some(),
                    "{error:#}"
                );
                assert!(!std::path::Path::new("blocked/new/sessions.db").exists());
            });
        Ok(())
    });
}

#[cfg(unix)]
#[test]
fn sqlite_session_database_preserves_file_uri_paths() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.create_file("file:", "not a directory")?;
        std::fs::create_dir("sessions").unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                futures::stream::iter([
                    (
                        format!(
                            "file:{}/sessions/%61bsolute.db?mode=rwc",
                            jail.directory().display()
                        ),
                        "absolute.db",
                    ),
                    (
                        "file:sessions/%72elative.db?mode=rwc".to_string(),
                        "relative.db",
                    ),
                ])
                .for_each(|(database, filename)| async move {
                    let config = DbSqliteConfig {
                        database,
                        max_connections: 2,
                        foreign_keys: false,
                    };
                    let pool =
                        crate::custom_api::oidc::session_store::migrated_sqlite_pool(&config)
                            .await
                            .unwrap();
                    assert!(std::path::Path::new("sessions").join(filename).is_file());
                    pool.close().await;
                })
                .await;
            });
        assert_eq!(std::fs::read("file:").unwrap(), b"not a directory");
        Ok(())
    });
}

#[test]
#[test_r::timeout("5s")]
async fn s3_startup_failure_stops_worker_service_construction() {
    let config = crate::config::WorkerServiceConfig {
        blob_storage: golem_service_base::config::BlobStorageConfig::S3(
            golem_service_base::config::S3BlobStorageConfig {
                region: "us-east-1".to_string(),
                aws_endpoint_url: Some("http://s3.test".to_string()),
                initial_agent_files_bucket: "worker-service-startup-only".to_string(),
                object_prefix: "objects-not-the-bucket".to_string(),
                ..Default::default()
            },
        ),
        ..Default::default()
    };
    let failure = std::io::Error::new(
        std::io::ErrorKind::ConnectionRefused,
        "selected bucket transport refusal",
    );
    let factory = InMemoryS3BlobStorageFactory::failed(failure);
    let error = super::Services::new_with_blob_storage_factory(
        &config,
        "https://id.acme.example".parse().unwrap(),
        factory,
    )
    .await
    .err()
    .expect("S3 failure must stop service construction");
    assert_eq!(
        error.to_string(),
        "S3 startup check failed for bucket worker-service-startup-only"
    );
    assert_eq!(
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
            .unwrap()
            .kind(),
        std::io::ErrorKind::ConnectionRefused
    );
    assert_eq!(
        error.root_cause().to_string(),
        "selected bucket transport refusal"
    );
}
