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

use golem_cli::{package, versions};
use serde_json::Value;
use std::fs;
use std::io::Cursor;
use std::net::TcpListener;
use std::path::Path;
use test_r::{test, timeout};
use testcontainers::{
    ContainerAsync, GenericImage,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::process::Command;

async fn run_cli(dir: &Path, args: &[&str]) -> std::process::Output {
    run_cli_with_env(dir, args, &[]).await
}

async fn run_cli_with_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_golem-cli"))
        .kill_on_drop(true)
        .current_dir(dir)
        .env("DOCKER_CONFIG", dir.join("isolated-docker-config"))
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "")
        .envs(env.iter().copied())
        .arg("--config-dir")
        .arg(dir.join("isolated-config"))
        .args(["--format", "json"])
        .args(args)
        .output()
        .await
        .unwrap()
}

async fn cli(dir: &Path, args: &[&str]) -> Value {
    cli_with_env(dir, args, &[]).await
}

async fn cli_with_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Value {
    let result = run_cli_with_env(dir, args, env).await;
    assert!(
        result.status.success(),
        "{args:?}: {}\n{}",
        String::from_utf8_lossy(&result.stderr),
        String::from_utf8_lossy(&result.stdout)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
#[timeout("45s")]
async fn install_oci_refuses_authentication_over_loopback_http() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("golem.yaml"),
        format!(
            "manifestVersion: {}\napp: installer\nenvironments:\n  local: {{ server: local }}\n",
            versions::sdk::MANIFEST
        ),
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let host = listener.local_addr()?;
    let docker_config = root.join("isolated-docker-config");
    fs::create_dir(&docker_config)?;
    fs::write(
        docker_config.join("config.json"),
        format!(r#"{{"auths":{{"{host}":{{"auth":"dXNlcjpwYXNz"}}}}}}"#),
    )?;
    let (requests, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| async move {
            let _ = requests.send(headers.contains_key(axum::http::header::AUTHORIZATION));
            (
                axum::http::StatusCode::UNAUTHORIZED,
                [(
                    axum::http::header::WWW_AUTHENTICATE,
                    "Basic realm=\"registry\"",
                )],
            )
        });
        axum::serve(listener, app).await.unwrap();
    });
    let source = format!("oci://{host}/packages/remote:1.0");
    assert_cli_error(root, &["install", &source], "must allow anonymous pulls").await;
    server.abort();
    assert_eq!(seen.try_recv(), Ok(false));
    assert!(seen.try_recv().is_err(), "unexpected authentication retry");
    assert!(!root.join("golem.lock").exists());
    Ok(())
}

#[test]
#[timeout("45s")]
async fn install_url_pins_digest_and_cold_build_rejects_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("golem.yaml"),
        format!(
            "manifestVersion: {}\napp: installer\nenvironments:\n  local: {{ server: local }}\n",
            versions::sdk::MANIFEST
        ),
    )
    .unwrap();
    let archive = root.join("package.tar");
    let digest = write_install_fixture(&archive, "remote", wat::parse_str("(component)").unwrap());
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_requests = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/package.tar", listener.local_addr().unwrap());
    assert_cli_error(
        root,
        &["install", &format!("{url}?token=not-a-real-secret")],
        "no credentials, query string, or fragment",
    )
    .await;
    assert!(!root.join("golem.lock").exists());
    let server = tokio::spawn({
        let serve = axum::Router::new().route(
            "/package.tar",
            axum::routing::get(move || {
                let archive = archive.clone();
                let requests = server_requests.clone();
                async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    fs::read(archive).unwrap()
                }
            }),
        );
        async move { axum::serve(listener, serve).await.unwrap() }
    });
    let result = run_cli(root, &["install", &url]).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let lock = fs::read(root.join("golem.lock")).unwrap();
    let pins: serde_yaml::Value = serde_yaml::from_slice(&lock).unwrap();
    assert_eq!(
        pins["packages"]["remote"]["source"].as_str(),
        Some(url.as_str())
    );
    assert_eq!(
        pins["packages"]["remote"]["digest"].as_str(),
        Some(digest.as_str())
    );
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    let cache = root.join("isolated-config/package-cache");
    if cache.exists() {
        fs::remove_dir_all(&cache).unwrap();
    }
    let manifest = fs::read(root.join("golem.yaml")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(&cache).unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
        let result = run_cli(root, &["build", "--step", "check"]).await;
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Can't open operation lock"));
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(fs::read(root.join("golem.yaml")).unwrap(), manifest);
        assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
        assert!(!root.join("golem-temp/package-unpack").exists());
    }
    cli(root, &["build", "--step", "check"]).await;
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(fs::read(root.join("golem.yaml")).unwrap(), manifest);
    assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
    assert!(!root.join("golem-temp/package-unpack").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let entries = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        for entry in &entries {
            fs::set_permissions(entry, fs::Permissions::from_mode(0o444)).unwrap();
        }
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
        let result = run_cli(root, &["build", "--step", "check"]).await;
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
        for entry in &entries {
            fs::set_permissions(entry, fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(fs::read(root.join("golem.yaml")).unwrap(), manifest);
        assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
        assert!(!root.join("golem-temp/package-unpack").exists());
    }
    assert_eq!(cli(root, &["build"]).await["built"], true);
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);

    let replacement = write_install_fixture(
        &root.join("package.tar"),
        "remote",
        wat::parse_str("(component (core module))").unwrap(),
    );
    assert_ne!(digest, replacement);
    assert_eq!(cli(root, &["build"]).await["built"], true);
    fs::remove_dir_all(&cache).unwrap();
    assert_cli_error(root, &["build"], "Package digest mismatch").await;
    assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
    assert!(!cache.join(digest.strip_prefix("sha256:").unwrap()).exists());
    server.abort();
}

#[test]
#[timeout("2m")]
async fn install_oci_cold_build_fetches_the_pinned_manifest_after_tag_moves() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("golem.yaml"),
        format!(
            "manifestVersion: {}\napp: installer\nenvironments:\n  local: {{ server: local }}\n",
            versions::sdk::MANIFEST
        ),
    )?;
    let (registry, host) = start_registry().await?;
    let reference = format!("{host}/packages/remote:1.0");
    let source = format!("oci://{reference}");
    let archive = root.join("package.tar");
    let digest = write_install_fixture(&archive, "remote", wat::parse_str("(component)")?);
    push_package(&reference, &fs::read(&archive)?).await?;
    let result = run_cli(root, &["install", &source]).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let lock_path = root.join("golem.lock");
    let lock = fs::read(&lock_path)?;
    let pins: serde_yaml::Value = serde_yaml::from_slice(&lock)?;
    assert_eq!(
        pins["packages"]["remote"]["source"].as_str(),
        Some(source.as_str())
    );
    assert_eq!(
        pins["packages"]["remote"]["digest"].as_str(),
        Some(digest.as_str())
    );
    assert_eq!(cli(root, &["build"]).await["built"], true);

    let replacement = write_install_fixture(
        &archive,
        "remote",
        wat::parse_str("(component (core module))")?,
    );
    assert_ne!(replacement, digest);
    push_package(&reference, &fs::read(&archive)?).await?;
    let tag = reqwest::Client::new()
        .get(format!("http://{host}/v2/packages/remote/manifests/1.0"))
        .header(reqwest::header::ACCEPT, package::MANIFEST)
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(tag.headers()["docker-content-digest"], replacement.as_str());
    fs::remove_file(archive)?;
    let cache = root.join("isolated-config/package-cache");
    fs::remove_dir_all(&cache)?;
    fs::remove_dir_all(root.join("golem-temp/package-unpack"))?;
    let before = registry.stderr_to_vec().await?;
    assert_eq!(cli(root, &["build"]).await["built"], true);
    let after = registry.stderr_to_vec().await?;
    let requests = String::from_utf8_lossy(after.strip_prefix(before.as_slice()).unwrap());
    assert!(
        requests.contains(&format!("/manifests/{digest}")),
        "{requests}"
    );
    assert!(!requests.contains("/manifests/1.0"), "{requests}");
    let downloaded = package::read(fs::File::open(
        cache.join(digest.strip_prefix("sha256:").unwrap()),
    )?)?;
    assert_eq!(downloaded.digest(), digest);
    assert_eq!(fs::read(&lock_path)?, lock);

    registry.stop().await?;
    fs::remove_dir_all(cache)?;
    fs::remove_dir_all(root.join("golem-temp/package-unpack"))?;
    let failed = run_cli(root, &["build"]).await;
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&failed.stderr),
        String::from_utf8_lossy(&failed.stdout)
    );
    assert!(
        !failed.status.success()
            && output.contains(&source)
            && output.contains(&format!("Docker credential key {host}")),
        "{output}"
    );
    assert_eq!(fs::read(lock_path)?, lock);
    Ok(())
}

pub(crate) async fn start_registry() -> anyhow::Result<(ContainerAsync<GenericImage>, String)> {
    let registry = GenericImage::new(
        "registry",
        "3.1.2@sha256:82f6ff4a7f982960c8aa51617fea3aabc485df6e55cce80d22deb1de36f1bc3c",
    )
    .with_exposed_port(5000.tcp())
    .with_wait_for(WaitFor::message_on_stderr("listening on"))
    .start()
    .await?;
    let host = format!("127.0.0.1:{}", registry.get_host_port_ipv4(5000).await?);
    Ok((registry, host))
}

#[test]
#[timeout("60s")]
async fn install_oci_reports_signers_without_changing_the_lock() -> anyhow::Result<()> {
    use axum::body::Bytes;
    use axum::http::{StatusCode, Uri};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use sigstore_crypto::KeyPair;
    use std::collections::HashMap;
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    const BUNDLE: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";
    const PAYLOAD: &str = "application/vnd.in-toto+json";
    const INDEX: &str = "application/vnd.oci.image.index.v1+json";

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let archive = root.join("package.tar");
    let digest = write_install_fixture(&archive, "remote", wat::parse_str("(component)")?);
    let mut routes = HashMap::new();
    for entry in tar::Archive::new(fs::File::open(archive)?).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let Some(hex) = path.to_str().and_then(|p| p.strip_prefix("blobs/sha256/")) else {
            continue;
        };
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let path = if format!("sha256:{hex}") == digest {
            "/v2/packages/remote/manifests/1.0".into()
        } else {
            format!("/v2/packages/remote/blobs/sha256:{hex}")
        };
        routes.insert(path, Bytes::from(bytes));
    }

    let key = KeyPair::generate_ecdsa_p256()?;
    let spki = key.public_key_der()?;
    let verified = format!(
        "Package signer \"sha256:{:x}\" verified",
        Sha256::digest(spki.as_bytes())
    );
    fs::write(root.join("signer.pem"), spki.to_pem())?;
    fs::write(
        root.join("other.pem"),
        KeyPair::generate_ecdsa_p256()?.public_key_der()?.to_pem(),
    )?;

    let payload = serde_json::to_vec(&json!({
        "_type": "https://in-toto.io/Statement/v1",
        "predicateType": "https://sigstore.dev/cosign/sign/v1",
        "subject": [{"name": "remote", "digest": {"sha256": digest.strip_prefix("sha256:").unwrap()}}]
    }))?;
    let mut pae = format!("DSSEv1 {} {PAYLOAD} {} ", PAYLOAD.len(), payload.len()).into_bytes();
    pae.extend(&payload);
    let signature = key.sign(&pae)?;
    let mut index_for = |signature: &[u8]| -> anyhow::Result<Bytes> {
        let mut add = |kind, media, value| -> anyhow::Result<Value> {
            let bytes = serde_json::to_vec(&value)?;
            let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
            let descriptor = json!({"mediaType": media, "size": bytes.len(), "digest": digest});
            routes.insert(format!("/v2/packages/remote/{kind}/{digest}"), bytes.into());
            Ok(descriptor)
        };
        let layer = add(
            "blobs",
            BUNDLE,
            json!({
                "mediaType": BUNDLE,
                "verificationMaterial": {"publicKey": {"hint": ""}},
                "dsseEnvelope": {
                    "payloadType": PAYLOAD, "payload": STANDARD.encode(&payload),
                    "signatures": [{"sig": STANDARD.encode(signature)}]
                }
            }),
        )?;
        let mut referrer = add(
            "manifests",
            package::MANIFEST,
            json!({
                "schemaVersion": 2, "mediaType": package::MANIFEST, "artifactType": BUNDLE,
                "subject": {"mediaType": package::MANIFEST, "digest": digest, "size": 0},
                "layers": [layer]
            }),
        )?;
        referrer["artifactType"] = json!(BUNDLE);
        Ok(serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": INDEX, "manifests": [referrer]
        }))?
        .into())
    };
    let signed = index_for(signature.as_bytes())?;
    let mut tampered = signature.as_bytes().to_vec();
    *tampered.last_mut().unwrap() ^= 1;
    let tampered = index_for(&tampered)?;

    let native = format!("/v2/packages/remote/referrers/{digest}");
    let fallback = format!("/v2/packages/remote/manifests/{}", digest.replace(':', "-"));
    let routes = Arc::new(Mutex::new(routes));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let source = format!("oci://{}/packages/remote:1.0", listener.local_addr()?);
    let server_routes = routes.clone();
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let body = server_routes.lock().unwrap().get(uri.path()).cloned();
        async move { body.ok_or(StatusCode::NOT_FOUND) }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let manifest = format!(
        "manifestVersion: {}\napp: installer\nenvironments:\n  local: {{ server: local }}\n",
        versions::sdk::MANIFEST
    );
    let unverifiable =
        "Package signer unverifiable (signature does not verify with a trusted signing key)";
    let mut unsigned_lock = None;
    for (label, index, store, expected) in [
        ("unsigned", None, None, "Package has no Cosign signature"),
        (
            "native",
            Some((&native, &signed)),
            Some("signer.pem"),
            verified.as_str(),
        ),
        (
            "fallback",
            Some((&fallback, &signed)),
            Some("signer.pem"),
            verified.as_str(),
        ),
        (
            "bundled store",
            Some((&native, &signed)),
            None,
            unverifiable,
        ),
        (
            "wrong override",
            Some((&native, &signed)),
            Some("other.pem"),
            unverifiable,
        ),
        (
            "tampered",
            Some((&native, &tampered)),
            Some("signer.pem"),
            unverifiable,
        ),
    ] {
        {
            let mut routes = routes.lock().unwrap();
            routes.remove(&native);
            routes.remove(&fallback);
            if let Some((path, body)) = index {
                routes.insert(path.clone(), body.clone());
            }
        }
        fs::write(root.join("golem.yaml"), &manifest)?;
        let lock = root.join("golem.lock");
        if unsigned_lock.is_some() {
            fs::remove_file(&lock)?;
        }
        let mut args = vec!["install", &source];
        if let Some(store) = store {
            args.extend(["--trust-store", store]);
        }
        let result = run_cli(root, &args).await;
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{label}: {stderr}");
        let reports: Vec<_> = stderr
            .lines()
            .filter(|line| {
                line.starts_with("Package sign")
                    || line.starts_with("Package has no Cosign signature")
            })
            .collect();
        assert_eq!(reports, [expected], "{label}: {stderr}");
        let current = fs::read(&lock)?;
        assert_eq!(
            unsigned_lock.get_or_insert_with(|| current.clone()),
            &current,
            "{label}"
        );
    }
    server.abort();
    Ok(())
}

pub(crate) async fn push_package(reference: &str, archive: &[u8]) -> anyhow::Result<()> {
    use oci_client::{
        Client, Reference,
        client::{ClientConfig, ClientProtocol},
        secrets::RegistryAuth,
    };
    use std::io::Read;

    let reference: Reference = reference.parse()?;
    let client = Client::try_from(ClientConfig {
        protocol: ClientProtocol::Http,
        ..Default::default()
    })?;
    client
        .store_auth_if_needed(reference.resolve_registry(), &RegistryAuth::Anonymous)
        .await;
    let digest = package::read(archive)?.digest().to_owned();
    let mut manifest = None;
    for entry in tar::Archive::new(archive).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let Some(hex) = path
            .to_str()
            .and_then(|path| path.strip_prefix("blobs/sha256/"))
        else {
            continue;
        };
        let blob_digest = format!("sha256:{hex}");
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        if blob_digest == digest {
            manifest = Some(bytes);
        } else {
            client.push_blob(&reference, bytes, &blob_digest).await?;
        }
    }
    client
        .push_manifest_raw(&reference, manifest.unwrap(), package::MANIFEST.parse()?)
        .await?;
    Ok(())
}

#[test]
#[timeout("90s")]
async fn install_file_package_builds_without_instantiating_and_keeps_lock_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = format!(
        "# keep me\nmanifestVersion: {}\napp: installer # keep me too\npackage: {{ name: installer, version: 1.2.3 }}\nenvironments:\n  local: {{ server: local }}\n",
        versions::sdk::MANIFEST
    );
    fs::write(root.join("golem.yaml"), &manifest).unwrap();
    fs::create_dir(root.join("packages")).unwrap();
    let invocation_dir = root.join("invocation");
    fs::create_dir(&invocation_dir).unwrap();
    for (name, instruction) in [("traps", "unreachable"), ("loops", "(loop br 0)")] {
        let wasm = wat::parse_str(format!(
            "(component (core module $m (func $start {instruction}) (start $start)) (core instance (instantiate $m)))"
        )).unwrap();
        let tar = format!("packages/{name}.tar");
        let digest = write_install_fixture(&root.join(&tar), name, wasm);
        let source = format!("../{tar}");
        let args = if name == "traps" {
            vec!["--app-manifest-path", "../golem.yaml", "install", &source]
        } else {
            vec!["install", &source]
        };
        if name == "traps" {
            let without_environment = format!(
                "manifestVersion: {}\napp: installer\n",
                versions::sdk::MANIFEST
            );
            fs::write(root.join("golem.yaml"), &without_environment).unwrap();
            assert_cli_error(
                &invocation_dir,
                &args,
                "At least one environment has to be defined!",
            )
            .await;
            assert_eq!(
                fs::read_to_string(root.join("golem.yaml")).unwrap(),
                without_environment
            );
            assert!(!root.join("golem.lock").exists());
            fs::write(root.join("golem.yaml"), &manifest).unwrap();
        }
        let result = run_cli(&invocation_dir, &args).await;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!invocation_dir.join("golem.lock").exists());
        let installed: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(
            installed,
            serde_json::json!({"$type": "package.install", "name": name, "version": "1.2.3", "digest": digest})
        );
        let quiet = run_cli(root, &["--quiet", "install", &format!("./{tar}")]).await;
        assert!(quiet.status.success());
        assert!(
            quiet.stderr.is_empty(),
            "Quiet install diagnostics: {}",
            String::from_utf8_lossy(&quiet.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&quiet.stdout).unwrap(),
            installed
        );
        let edited = fs::read_to_string(root.join("golem.yaml")).unwrap();
        assert!(edited.contains("# keep me\n") && edited.contains("# keep me too\n"));
        assert!(edited.contains("packages:") && edited.contains(&digest));
        let pins: serde_yaml::Value = serde_yaml::from_str(&edited).unwrap();
        assert_eq!(pins["packages"][name]["source"].as_str().unwrap(), tar);
        if name == "traps" {
            let lock = fs::read(root.join("golem.lock")).unwrap();
            fs::write(root.join("golem.yaml"), &manifest).unwrap();
            assert_cli_error(
                root,
                &["--yes", "build", "--step", "check"],
                "no manifest entry",
            )
            .await;
            assert_eq!(
                fs::read_to_string(root.join("golem.yaml")).unwrap(),
                manifest
            );
            assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
            assert_eq!(
                cli(root, &["--environment", "local", "install", &tar]).await,
                installed
            );
        }
    }
    let lock = fs::read(root.join("golem.lock")).unwrap();
    let pinned_manifest = fs::read(root.join("golem.yaml")).unwrap();
    let unpack = root.join("golem-temp/package-unpack");
    assert!(
        !unpack.exists(),
        "Loading pins must not allocate package roots"
    );
    for args in [
        vec!["build", "--step", "check"],
        vec!["--yes", "build", "--step", "check"],
    ] {
        let checked = run_cli(root, &args).await;
        assert!(
            checked.status.success(),
            "{}",
            String::from_utf8_lossy(&checked.stderr)
        );
        assert!(!unpack.exists(), "Check must not materialize packages");
        assert_eq!(fs::read(root.join("golem.yaml")).unwrap(), pinned_manifest);
        assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
        let dump = format!(
            "{}{}",
            String::from_utf8_lossy(&checked.stderr),
            String::from_utf8_lossy(&checked.stdout)
        );
        assert!(!dump.contains("package inputs:"));
        assert!(dump.contains("no executable build plan was constructed"));
        assert!(!dump.contains("operation: PackageAssets"));
    }
    let dry_run = cli(root, &["publish", "--dry-run"]).await;
    assert!(!root.join("golem-package.tar").exists());
    assert_eq!(cli(root, &["package", "pack"]).await, dry_run);
    let repacked = package::read(Cursor::new(
        fs::read(root.join("golem-package.tar")).unwrap(),
    ))
    .unwrap();
    assert_eq!(repacked.config().components.len(), 2);
    assert_eq!(dry_run["digest"], repacked.digest());
    assert_eq!(fs::read(root.join("golem.yaml")).unwrap(), pinned_manifest);
    assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
    let prepared = fs::read_dir(&unpack)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .as_encoded_bytes()
                .starts_with(b"root-")
        })
        .unwrap();
    let wasm = fs::read_dir(prepared.join("traps/wasm"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original_wasm = fs::read(&wasm).unwrap();
    let modified = fs::metadata(&wasm).unwrap().modified().unwrap();
    for _ in 0..2 {
        let built = run_cli(root, &["build"]).await;
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&built.stdout).unwrap()["built"],
            true
        );
        assert!(String::from_utf8_lossy(&built.stderr).contains("Up-to-date"));
        assert_eq!(fs::metadata(&wasm).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::read(&wasm).unwrap(), original_wasm);
    }
    assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
    let installed_pins: serde_yaml::Value = serde_yaml::from_slice(&lock).unwrap();
    let digest = installed_pins["packages"]["traps"]["digest"]
        .as_str()
        .unwrap();
    let archive = root
        .join("isolated-config/package-cache")
        .join(digest.strip_prefix("sha256:").unwrap());
    let archive_bytes = fs::read(&archive).unwrap();
    let markers = || {
        fs::read_dir(root.join("golem-temp/task-results"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = fs::read(&path).unwrap();
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                (path, (bytes, modified))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let original_markers = markers();
    // Cache-only recovery must leave the valid extraction untouched.
    for corrupt in [false, true] {
        if corrupt {
            fs::write(&archive, b"partial archive").unwrap();
        } else {
            fs::remove_file(&archive).unwrap();
        }
        assert_eq!(cli(root, &["build"]).await["built"], true);
        assert_eq!(fs::read(&archive).unwrap(), archive_bytes);
        assert_eq!(fs::metadata(&wasm).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::read(&wasm).unwrap(), original_wasm);
        assert_eq!(markers(), original_markers);
    }
    assert!(
        prepared.exists(),
        "Prepared outputs persist beyond the command"
    );
    let mut changed_wasm = original_wasm.clone();
    changed_wasm[0] ^= 1;
    fs::write(&wasm, changed_wasm).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&wasm)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(cli(root, &["build"]).await["built"], true);
    assert_eq!(fs::read(&wasm).unwrap(), original_wasm);
    fs::write(&wasm, b"corrupt").unwrap();
    let check = run_cli(root, &["--yes", "build", "--step", "check"]).await;
    assert!(check.status.success());
    assert!(
        String::from_utf8_lossy(&check.stderr).contains("no executable build plan was constructed")
    );
    assert_eq!(fs::read(&wasm).unwrap(), b"corrupt");
    assert_eq!(cli(root, &["build"]).await["built"], true);
    assert_eq!(fs::read(&wasm).unwrap(), original_wasm);
    for output in [wasm.clone(), prepared.join("package-manifest.json")] {
        fs::remove_file(&output).unwrap();
        let check = run_cli(root, &["--yes", "build", "--step", "check"]).await;
        assert!(check.status.success());
        assert!(
            String::from_utf8_lossy(&check.stderr)
                .contains("no executable build plan was constructed")
        );
        assert!(!output.exists(), "Check must not repair package outputs");
        assert_eq!(cli(root, &["build"]).await["built"], true);
        assert!(output.exists());
        assert_eq!(fs::read(&wasm).unwrap(), original_wasm);
    }
    let unexpected = prepared.join("unexpected.txt");
    fs::write(&unexpected, b"not part of the verified package").unwrap();
    let check = run_cli(root, &["--yes", "build", "--step", "check"]).await;
    assert!(check.status.success());
    assert!(
        String::from_utf8_lossy(&check.stderr).contains("no executable build plan was constructed")
    );
    assert!(unexpected.exists(), "Check must not repair package outputs");
    assert_eq!(cli(root, &["build"]).await["built"], true);
    assert!(!unexpected.exists());

    let other = tempfile::tempdir().unwrap();
    let manifest_with_packages = fs::read_to_string(root.join("golem.yaml")).unwrap();
    fs::create_dir(other.path().join("packages")).unwrap();
    for file in [
        "golem.yaml",
        "golem.lock",
        "packages/loops.tar",
        "packages/traps.tar",
    ] {
        fs::copy(root.join(file), other.path().join(file)).unwrap();
    }
    assert_eq!(cli(other.path(), &["build"]).await["built"], true);
    assert_eq!(cli(other.path(), &["clean"]).await["cleaned"], true);
    fs::remove_dir_all(other.path().join("isolated-config/package-cache")).unwrap();
    write_install_fixture(
        &other.path().join("packages/traps.tar"),
        "traps",
        b"different bytes".to_vec(),
    );
    assert_cli_error(other.path(), &["build"], "digest").await;
    assert_eq!(cli(other.path(), &["clean"]).await["cleaned"], true);
    assert!(!other.path().join("golem-temp/package-unpack").exists());
    assert!(other.path().join("golem-temp/operation.lock").is_file());

    let mut changed: serde_yaml::Value = serde_yaml::from_str(&manifest_with_packages).unwrap();
    changed["packages"]["traps"]["version"] = serde_yaml::Value::String("2.0.0".into());
    fs::write(
        root.join("golem.yaml"),
        serde_yaml::to_string(&changed).unwrap(),
    )
    .unwrap();
    for command in ["build", "deploy"] {
        assert_cli_error(root, &[command], "golem install").await;
        assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
    }
}

#[test]
#[timeout("45s")]
async fn package_stages_reuse_the_prepared_snapshot() {
    for change in ["archives", "formatting"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let wasm = wat::parse_str("(component)").unwrap();
        fs::write(root.join("seed.wasm"), &wasm).unwrap();
        write_install_fixture(&root.join("sample.tar"), "sample", wasm);
        let manifest = serde_json::json!({
            "manifestVersion": versions::sdk::MANIFEST,
            "app": "package-stages",
            "environments": {"local": {"server": "local"}},
            "components": {
                "app:a": {"componentWasm": "a.wasm", "build": [{"command": format!("node mutate.cjs {change}")}]},
                "app:z": {"componentWasm": "z.wasm", "build": [{"command": "node -e \"require('node:fs').copyFileSync('seed.wasm', 'z.wasm'); require('node:fs').writeFileSync('reached', 'z')\""}]}
            }
        });
        fs::write(
            root.join("golem.yaml"),
            serde_yaml::to_string(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("mutate.cjs"),
            r#"
const fs = require('node:fs');
switch (process.argv[2]) {
    case 'archives':
        fs.unlinkSync('sample.tar');
        fs.rmSync('isolated-config/package-cache', {recursive: true});
        break;
    case 'formatting': fs.appendFileSync('golem.yaml', '\n# changed\n'); break;
}
fs.copyFileSync('seed.wasm', 'a.wasm');
"#,
        )
        .unwrap();
        cli(root, &["install", "sample.tar"]).await;
        let output = if change == "formatting" {
            let manifest = root.join("golem.yaml");
            fs::write(
                &manifest,
                format!(
                    "# $schema: https://schema.golem.cloud/app/golem/1.5.0/golem.schema.json\n{}",
                    fs::read_to_string(&manifest).unwrap()
                ),
            )
            .unwrap();
            let output = run_cli(root, &["--yes", "build"]).await;
            assert!(
                !fs::read_to_string(manifest)
                    .unwrap()
                    .contains("/1.5.0/golem.schema.json")
            );
            output
        } else {
            run_cli(root, &["build", "--step", "build"]).await
        };
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{change}: {text}");
        assert_eq!(
            fs::read(root.join("a.wasm")).unwrap(),
            fs::read(root.join("seed.wasm")).unwrap()
        );
        assert!(root.join("reached").exists(), "{change}: {text}");
        assert_eq!(
            fs::read(root.join("z.wasm")).unwrap(),
            fs::read(root.join("seed.wasm")).unwrap()
        );
        if change == "archives" {
            assert_cli_error(root, &["build", "--step", "check"], "Cannot fetch").await;
        }
    }
}

#[test]
#[timeout("45s")]
async fn bridge_only_build_accepts_prebuilt_dependency_cycles() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let fixtures = crate::workspace_path().join("test-components");
    fs::write(
        root.join("golem.yaml"),
        format!(
            "manifestVersion: 2.0.0\napp: prebuilt-cycle\nenvironments:\n  local: {{server: local}}\ncomponents:\n  app:first:\n    componentWasm: '{}'\n    dependencies: {{tools: ['app:second/chain-probe']}}\n  app:second:\n    componentWasm: '{}'\n    dependencies: {{agents: ['app:first/Counter']}}\nbridge:\n  rust:\n    internal:\n      agents: [Counter]\n      outputDir: clients\n",
            fixtures.join("it_agent_counters_release.wasm").display(),
            fixtures.join("golem_it_tool_runtime_bypass_provider_release.wasm").display(),
        ),
    )
    .unwrap();
    for step in ["check", "build"] {
        assert_cli_error(
            root,
            &["--yes", "build", "--step", step, "--step", "gen-bridge"],
            "cycle",
        )
        .await;
        assert!(!root.join("clients").exists());
    }
    assert_eq!(
        cli(root, &["--yes", "build", "--step", "gen-bridge"]).await["built"],
        true
    );
    assert!(
        root.join("clients/counter-guest-client/Cargo.toml")
            .is_file()
    );
}

async fn assert_cli_error(dir: &Path, args: &[&str], expected: &str) {
    let result = run_cli(dir, args).await;
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stderr),
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(
        !result.status.success() && output.contains(expected),
        "{args:?}: {output}"
    );
}

#[test]
#[timeout("45s")]
async fn application_operations_reject_contention_and_clean_preserves_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("golem.yaml"), format!(
        "manifestVersion: {}\napp: application-lock\nenvironments:\n  local: {{ server: local }}\ncomponents:\n  local:hold:\n    componentWasm: local.wasm\n    build:\n      - command: node hold.cjs\n", versions::sdk::MANIFEST)).unwrap();
    let wasm = wat::parse_str("(component)").unwrap();
    fs::write(root.join("local.wasm"), &wasm).unwrap();
    write_install_fixture(&root.join("installed.tar"), "installed", wasm);
    cli(root, &["install", "./installed.tar"]).await;
    fs::write(
        root.join("hold.cjs"),
        r#"
const fs = require('node:fs');
const path = require('node:path');
const slot = process.env.PACKAGE_TEST_SLOT;
const parent = 'golem-temp/package-unpack';
const roots = fs.readdirSync(parent).filter(name => name.startsWith('root-'));
if (roots.length !== 1) throw new Error('Expected exactly one shared package root');
const root = path.join(parent, roots[0]);
const wasmDir = path.join(root, 'installed/wasm');
const wasm = fs.readFileSync(path.join(wasmDir, fs.readdirSync(wasmDir)[0]));
if (wasm[0] !== 0 || wasm[1] !== 97) throw new Error('Missing package Wasm');
fs.writeFileSync(slot + '.ready', root);
const timer = setInterval(() => {
  if (fs.existsSync(slot + '.release')) {
    clearInterval(timer);
    clearTimeout(deadline);
  }
}, 10);
const deadline = setTimeout(() => { throw new Error('Timed out waiting for release'); }, 20000);
"#,
    )
    .unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("golem-temp/operation.lock"))
        .unwrap();
    lock.lock().unwrap();
    let help = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        run_cli(root, &["--help"]),
    )
    .await
    .expect("Reading manifests for help must not acquire the operation lock");
    assert!(
        help.status.success(),
        "{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let trace = cli(root, &["component", "manifest-trace", "local:hold"]).await;
    assert_eq!(trace["manifestOnly"], true);
    assert_cli_error(
        root,
        &["component", "manifest-trace", "--build"],
        "operation lock",
    )
    .await;
    drop(lock);
    let mut children = Vec::new();
    for slot in ["first", "second"] {
        let child = Command::new(env!("CARGO_BIN_EXE_golem-cli"))
            .kill_on_drop(true)
            .current_dir(root)
            .env("PACKAGE_TEST_SLOT", slot)
            .arg("--config-dir")
            .arg(root.join("isolated-config"))
            .args(["--yes", "build", "--step", "build"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        children.push((slot, child));
        if slot == "second" {
            break;
        }
        let child = &mut children.last_mut().unwrap().1;
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !root.join(format!("{slot}.ready")).exists() {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("The build must read package assets before waiting");
        if !root.join(format!("{slot}.ready")).exists() {
            let (_, child) = children.pop().unwrap();
            let output = child.wait_with_output().await.unwrap();
            panic!(
                "Build exited before reading package assets: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_cli_error(root, &["clean"], "operation lock").await;
    }
    let shared = fs::read_to_string(root.join("first.ready")).unwrap();
    let (_, rejected) = children.pop().unwrap();
    let rejected = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        rejected.wait_with_output(),
    )
    .await
    .expect("The overlapping build must fail immediately")
    .unwrap();
    assert!(!rejected.status.success());
    let rejection = format!(
        "{}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(rejection.contains("operation lock"), "{rejection}");
    let help = run_cli(root, &["build", "--help"]).await;
    assert!(
        help.status.success(),
        "Help must not wait on the application lock"
    );
    assert!(!root.join("second.ready").exists());
    assert!(root.join(&shared).exists());
    for (slot, child) in children {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !root.join(format!("{slot}.ready")).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("The first build must retain its prepared package root");
        assert_eq!(
            fs::read_to_string(root.join(format!("{slot}.ready"))).unwrap(),
            shared
        );
        fs::write(root.join(format!("{slot}.release")), b"release").unwrap();
        let result = child.wait_with_output().await.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(root.join(&shared).exists());
    }
    fs::remove_file(root.join("installed.tar")).unwrap();
    fs::remove_dir_all(root.join("isolated-config/package-cache")).unwrap();
    fs::write(root.join("golem-temp/keep.txt"), b"common output").unwrap();
    assert_eq!(cli(root, &["clean", "local:hold"]).await["cleaned"], true);
    assert!(root.join(&shared).exists());
    assert!(root.join("golem-temp/keep.txt").exists());
    assert_eq!(cli(root, &["clean"]).await["cleaned"], true);
    assert!(!root.join(&shared).exists());
}

#[test]
#[timeout("45s")]
async fn development_package_build_reads_its_current_component_without_a_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let dev = root.join("dev");
    fs::create_dir(&dev).unwrap();
    let version = versions::sdk::MANIFEST;
    fs::write(
        root.join("golem.yaml"),
        format!("manifestVersion: {version}\napp: consumer\nenvironments:\n  local: {{server: local}}\npackages:\n  editable: {{path: ./dev}}\n"),
    ).unwrap();
    let copy = if cfg!(windows) {
        "cmd /C copy /Y source.wasm guest.wasm"
    } else {
        "cp source.wasm guest.wasm"
    };
    fs::write(
        dev.join("golem.yaml"),
        format!("manifestVersion: {version}\napp: producer\npackage: {{name: editable, version: 1.0.0}}\ncomponents:\n  editable:guest:\n    componentWasm: guest.wasm\n    build:\n      - command: {copy}\n        sources: [source.wasm]\n        targets: [guest.wasm]\n"),
    ).unwrap();
    for source in ["(component)", "(component (core module))"] {
        let wasm = wat::parse_str(source).unwrap();
        fs::write(dev.join("source.wasm"), &wasm).unwrap();
        assert_eq!(cli(root, &["build"]).await["built"], true);
        assert_eq!(fs::read(dev.join("guest.wasm")).unwrap(), wasm);
        assert!(!root.join("golem.lock").exists());
    }
    for command in [&["package", "pack"][..], &["publish", "--dry-run"][..]] {
        assert_cli_error(
            root,
            command,
            "Cannot pack an application with development path packages",
        )
        .await;
    }
    fs::write(
        root.join("golem.lock"),
        format!("packages:\n  editable:\n    source: old.tar\n    version: 1.0.0\n    digest: sha256:{}\n", "a".repeat(64)),
    ).unwrap();
    assert_cli_error(root, &["build"], "remove packages.editable from golem.lock").await;

    fs::remove_file(root.join("golem.lock")).unwrap();
    let wasm = wat::parse_str("(component)").unwrap();
    write_install_fixture(&root.join("editable.tar"), "editable", wasm.clone());
    let consumer_manifest = root.join("golem.yaml");
    let original = fs::read(&consumer_manifest).unwrap();
    assert_cli_error(
        root,
        &["install", "./editable.tar"],
        "Remove the development path",
    )
    .await;
    assert_eq!(fs::read(&consumer_manifest).unwrap(), original);
    assert!(!root.join("golem.lock").exists());
    write_install_fixture(&root.join("other.tar"), "other", wasm);
    let result = run_cli(root, &["install", "./other.tar"]).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let consumer = fs::read_to_string(&consumer_manifest).unwrap();
    for (selector, error) in [
        (
            "{package: editable, tool: echo}",
            "cannot select a tool from development package",
        ),
        (
            "{package: other, tool: echo, component: 'pkg:other'}",
            "must use only package and tool selectors",
        ),
    ] {
        fs::write(
            &consumer_manifest,
            format!("{consumer}\ntools:\n  chosen: {selector}\n"),
        )
        .unwrap();
        assert_cli_error(root, &["build"], error).await;
    }
    fs::write(&consumer_manifest, consumer).unwrap();
    let manifest = dev.join("golem.yaml");
    let base = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, base.replacen("name: editable", "name: wrong", 1)).unwrap();
    assert_cli_error(
        root,
        &["build"],
        "Package declares name \"wrong\", not \"editable\"",
    )
    .await;
    for (selector, error) in [
        (
            "packages:\n  dependency: {path: ./missing}\n",
            "Development package dependencies are not supported",
        ),
        (
            "tools:\n  borrowed: {package: other, tool: echo}\n",
            "Development package tool borrowed cannot select a file package",
        ),
        (
            "agents:\n  Borrowed: {package: other}\n",
            "Development package agent Borrowed cannot select a file package",
        ),
    ] {
        fs::write(&manifest, format!("{base}\n{selector}")).unwrap();
        assert_cli_error(root, &["build"], error).await;
    }
}

#[test]
#[timeout("5 minutes")]
async fn development_package_build_uses_its_typescript_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let producer = root.join("producer");
    let consumer = root.join("consumer");
    let sdk = crate::workspace_path().join("sdks/ts/packages");
    let env = [("GOLEM_TS_PACKAGES_PATH", sdk.to_str().unwrap())];
    let result = run_cli_with_env(
        root,
        &[
            "new",
            "producer",
            "--template",
            "ts",
            "--component-name",
            "editable:guest",
            "--yes",
        ],
        &env,
    )
    .await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );

    let manifest = producer.join("golem.yaml");
    fs::write(
        &manifest,
        format!(
            "{}\npackage: {{name: editable, version: 1.0.0}}\n",
            fs::read_to_string(&manifest).unwrap()
        ),
    )
    .unwrap();
    fs::create_dir(&consumer).unwrap();
    fs::write(consumer.join("golem.yaml"), format!("manifestVersion: {}\napp: consumer\nenvironments:\n  local: {{server: local, componentPresets: quick}}\npackages:\n  editable: {{path: ../producer}}\n", versions::sdk::MANIFEST)).unwrap();

    let result = run_cli_with_env(&consumer, &["build", "--yes"], &env).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        producer
            .join("node_modules/@golemcloud/golem-ts-sdk")
            .is_dir()
    );
    assert!(!consumer.join("package.json").exists());
    assert!(!consumer.join("node_modules").exists());
    assert!(
        consumer
            .join("golem-temp/agents/editable_guest.dynamic.wasm")
            .is_file()
    );
    let installed_lock = producer.join("node_modules/.package-lock.json");
    let modified = fs::metadata(&installed_lock).unwrap().modified().unwrap();
    let result = run_cli_with_env(&consumer, &["build", "--yes"], &env).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::metadata(&installed_lock).unwrap().modified().unwrap(),
        modified
    );

    write_install_fixture(
        &consumer.join("installed.tar"),
        "installed",
        wat::parse_str("(component)").unwrap(),
    );
    cli(&consumer, &["install", "./installed.tar"]).await;
    let producer_manifest = fs::read(&manifest).unwrap();
    let result = run_cli_with_env(
        &consumer,
        &[
            "new",
            ".",
            "--template",
            "ts",
            "--component-name",
            "consumer:main",
            "--yes",
        ],
        &env,
    )
    .await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let consumer_manifest = fs::read(consumer.join("golem.yaml")).unwrap();
    for (component, directory) in [
        ("editable:guest", "editable-guest"),
        ("pkg:installed", "pkg-installed"),
    ] {
        fs::create_dir(consumer.join(directory)).unwrap();
        let result = run_cli_with_env(
            &consumer,
            &[
                "new",
                ".",
                "--template",
                "ts",
                "--component-name",
                component,
                "--yes",
            ],
            &env,
        )
        .await;
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("not editable in the selected application")
        );
        assert!(String::from_utf8_lossy(&result.stderr).contains("package's source application"));
    }
    assert_eq!(fs::read(&manifest).unwrap(), producer_manifest);
    assert_eq!(
        fs::read(consumer.join("golem.yaml")).unwrap(),
        consumer_manifest
    );

    let result = run_cli_with_env(
        &producer,
        &[
            "new",
            ".",
            "--template",
            "ts/json",
            "--component-name",
            "editable:guest",
            "--yes",
        ],
        &env,
    )
    .await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(producer.join("src/task-agent.ts").is_file());
    let updated: serde_yaml::Value = serde_yaml::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(updated["package"]["name"], "editable");
    assert_eq!(updated["package"]["version"], "1.0.0");
    assert!(
        updated["httpApi"]["deployments"]["local"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|deployment| deployment["agents"]["TaskAgent"].is_mapping())
    );
    assert_eq!(
        fs::read(consumer.join("golem.yaml")).unwrap(),
        consumer_manifest
    );
}

#[test]
#[timeout("15 minutes")]
async fn development_package_build_rebuilds_a_sibling_scala_producer() {
    assert_sibling_producer_rebuild(
        "scala",
        "quick",
        "src/main/scala/editable_guest/CounterAgentImpl.scala",
        "count += 1",
        "count += 7",
        "golem-temp/agents/editable_guest.dynamic.wasm",
    )
    .await;
}

#[test]
#[timeout("10 minutes")]
async fn development_package_build_rebuilds_a_sibling_moonbit_producer() {
    assert_sibling_producer_rebuild(
        "moonbit",
        "debug",
        "counter.mbt",
        "self.value += 1",
        "self.value += 7",
        "_build/wasm/debug/editable_guest.agent.wasm",
    )
    .await;
}

async fn assert_sibling_producer_rebuild(
    language: &str,
    preset: &str,
    source: &str,
    before: &str,
    after: &str,
    artifact: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let producer = root.join("producer");
    let consumer = root.join("consumer");
    // Published MoonBit SDK releases can lack the prebuilt code generator that `moonx` needs.
    let sdk = crate::workspace_path().join("sdks/moonbit/golem_sdk");
    let env = [("GOLEM_MOONBIT_SDK_PATH", sdk.to_str().unwrap())];
    cli_with_env(
        root,
        &[
            "new",
            "producer",
            "--template",
            language,
            "--component-name",
            "editable:guest",
            "--yes",
        ],
        &env,
    )
    .await;
    let manifest = producer.join("golem.yaml");
    let base = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{base}\npackage: {{name: editable, version: 1.0.0}}\n"),
    )
    .unwrap();
    fs::create_dir(&consumer).unwrap();
    fs::write(consumer.join("golem.yaml"), format!("manifestVersion: {}\napp: consumer\nenvironments:\n  local: {{server: local, componentPresets: {preset}}}\npackages:\n  editable: {{path: ../producer}}\n", versions::sdk::MANIFEST)).unwrap();

    let build_file = producer.join(if language == "scala" {
        "build.sbt"
    } else {
        "moon.mod"
    });
    let build_file_before = fs::read(&build_file).unwrap();
    assert_eq!(
        cli_with_env(&consumer, &["build", "--yes"], &env).await["built"],
        true
    );
    let artifact = if language == "scala" {
        &consumer
    } else {
        &producer
    }
    .join(artifact);
    let original = fs::read(&artifact).unwrap();
    let source = walkdir::WalkDir::new(&producer)
        .into_iter()
        .filter_map(Result::ok)
        .find(|entry| entry.path().ends_with(source))
        .unwrap()
        .into_path();
    let text = fs::read_to_string(&source).unwrap();
    assert!(text.contains(before));
    fs::write(source, text.replacen(before, after, 1)).unwrap();
    assert_eq!(
        cli_with_env(&consumer, &["build", "--yes"], &env).await["built"],
        true
    );
    assert_ne!(fs::read(artifact).unwrap(), original);
    assert_eq!(fs::read(build_file).unwrap(), build_file_before);
    assert!(!consumer.join("golem.lock").exists());
}

#[test]
#[timeout("120s")]
async fn development_package_build_uses_its_rust_workspace_target() {
    let dir = tempfile::tempdir().unwrap();
    let consumer = dir.path().join("consumer");
    let producer = dir.path().join("producer");
    let guest = producer.join("guest");
    // This fixture needs the Rust template, not the guest SDK implementation.
    let sdk = dir.path().join("sdk");
    fs::create_dir_all(sdk.join("src")).unwrap();
    fs::write(
        sdk.join("Cargo.toml"),
        "[package]\nname = 'golem-rust'\nversion = '0.0.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(sdk.join("src/lib.rs"), "").unwrap();
    fs::create_dir(&consumer).unwrap();
    fs::create_dir_all(guest.join("src")).unwrap();
    fs::write(consumer.join("Cargo.toml"), "[workspace]\nresolver = '2'\n").unwrap();
    fs::write(
        producer.join("Cargo.toml"),
        "[workspace]\nresolver = '2'\nmembers = ['guest']\n",
    )
    .unwrap();
    let guest_manifest = "[package]\nname = 'editable_guest'\nversion = '0.1.0'\nedition = '2021'\n[lib]\ncrate-type = ['cdylib']\n[dependencies]\ngolem-rust = { path = '../../sdk' }\n";
    fs::write(guest.join("Cargo.toml"), guest_manifest).unwrap();
    for workspace in [&consumer, &producer] {
        fs::create_dir(workspace.join(".cargo")).unwrap();
        fs::write(
            workspace.join(".cargo/config.toml"),
            "[build]\ntarget-dir = 'target'\n",
        )
        .unwrap();
    }
    let version = versions::sdk::MANIFEST;
    fs::write(
        consumer.join("golem.yaml"),
        format!("manifestVersion: {version}\napp: consumer\nenvironments:\n  local: {{server: local}}\npackages:\n  editable: {{path: ../producer}}\n"),
    ).unwrap();
    fs::write(
        producer.join("golem.yaml"),
        format!("manifestVersion: {version}\napp: producer\npackage: {{name: editable, version: 1.0.0}}\ncomponents:\n  editable:guest:\n    dir: guest\n    templates: rust\n"),
    ).unwrap();
    let wasm = producer.join("target/wasm32-wasip2/debug/editable_guest.wasm");
    let mut previous = Vec::new();
    for value in [17, 42] {
        fs::write(
            guest.join("src/lib.rs"),
            format!("#[no_mangle]\npub extern \"C\" fn version() -> u32 {{ {value} }}\n"),
        )
        .unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_golem-cli"))
            .kill_on_drop(true)
            .current_dir(&consumer)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env("CARGO_NET_OFFLINE", "true")
            .env("GOLEM_RUST_PATH", &sdk)
            .arg("--config-dir")
            .arg(consumer.join("isolated-config"))
            .arg("build")
            .arg("--yes")
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        let bytes = fs::read(&wasm).unwrap();
        assert_ne!(bytes, previous);
        previous = bytes;
        assert_eq!(
            fs::read_to_string(guest.join("Cargo.toml")).unwrap(),
            guest_manifest
        );
    }
}

// Assemble a package without a publisher-side build, which cannot extract these components.
fn write_install_fixture(path: &Path, name: &str, wasm: Vec<u8>) -> String {
    use sha2::{Digest, Sha256};
    let mut blobs = std::collections::BTreeMap::new();
    let mut add = |media_type: &str, bytes: Vec<u8>| {
        let hex = format!("{:x}", Sha256::digest(&bytes));
        let descriptor = serde_json::json!({"mediaType": media_type, "digest": format!("sha256:{hex}"), "size": bytes.len()});
        blobs.insert(format!("blobs/sha256/{hex}"), bytes);
        descriptor
    };
    let wasm = add("application/wasm", wasm);
    let config = add("application/vnd.golem.package.config.v1+json", serde_json::to_vec(&serde_json::json!({
        "application": name, "package": {"name": name, "version": "1.2.3"},
        "components": {format!("pkg:{name}"): {
            "wasm": wasm["digest"], "metadata": {"agentTypes": [], "tools": [], "toolMiddlewares": []},
            "provision": {"config": null, "fileDefaults": [], "env": {}, "initialCard": null, "plugins": [], "files": null},
            "agents": {}, "tools": {}, "toolMiddlewares": {}
        }}
    })).unwrap());
    let media = "application/vnd.oci.image.manifest.v1+json";
    let manifest = add(media, serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2, "mediaType": media, "artifactType": "application/vnd.golem.package.v1",
        "config": config, "layers": [wasm]
    })).unwrap());
    let digest = manifest["digest"].as_str().unwrap().to_owned();
    blobs.insert(
        "oci-layout".into(),
        br#"{"imageLayoutVersion":"1.0.0"}"#.to_vec(),
    );
    blobs.insert("index.json".into(), serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [manifest]
    })).unwrap());
    let mut archive = tar::Builder::new(fs::File::create(path).unwrap());
    for (path, content) in blobs {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        header.set_cksum();
        archive
            .append_data(&mut header, path, content.as_slice())
            .unwrap();
    }
    archive.finish().unwrap();
    digest
}

#[test]
#[timeout("45s")]
async fn installed_component_config_keeps_package_origins_without_agent_provisions() {
    use golem_common::model::agent::{AgentConfigSource, ExtractedComponentMetadata};
    use golem_common::schema::agent::AgentConfigDeclarationSchema;
    use golem_common::schema::{AgentTypeSchema, NamedFieldType, SchemaType};
    use serde_json::json;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = format!(
        "manifestVersion: {}\napp: installer\nenvironments:\n  local: {{ server: local }}\n",
        versions::sdk::MANIFEST
    );
    fs::write(root.join("golem.yaml"), &manifest).unwrap();
    let mut agents: Vec<AgentTypeSchema> = serde_json::from_slice(
        &fs::read(
            crate::crate_path()
                .join("test-data/goldenfiles/extracted-agent-types/code_first_snippets_ts.json"),
        )
        .unwrap(),
    )
    .unwrap();
    agents.retain(|agent| agent.type_name.0 == "BarAgent");
    agents[0].config = vec![AgentConfigDeclarationSchema {
        source: AgentConfigSource::Local,
        path: vec!["settings".into()],
        value_type: SchemaType::record(
            ["packageValue", "overridden"]
                .into_iter()
                .map(|name| NamedFieldType {
                    name: name.into(),
                    body: SchemaType::string(),
                    metadata: Default::default(),
                })
                .collect(),
        ),
        default_value: None,
    }];
    let mut blobs = BTreeMap::new();
    let wasm = package::add_blob(
        &mut blobs,
        package::WASM,
        wat::parse_str("(component)").unwrap(),
    );
    let config = package::PackageConfig {
        application: "remote".into(),
        package: package::PackageIdentity {
            name: "remote".into(),
            version: "1.2.3".into(),
            calls: Default::default(),
        },
        components: BTreeMap::from([(
            "pkg:remote".parse().unwrap(),
            package::PackageComponent {
                wasm: wasm.digest,
                metadata: ExtractedComponentMetadata {
                    oplog_processor_config: None,
                    agent_types: agents,
                    tools: vec![],
                    tool_middlewares: vec![],
                },
                provision: package::PackageProvision {
                    config: json!({"settings": {
                        "packageValue": "package-value", "overridden": "package-default"
                    }}),
                    ..Default::default()
                },
                agents: Default::default(),
                tools: Default::default(),
                tool_middlewares: Default::default(),
            },
        )]),
    };
    let (digest, archive) = package::pack(&config, &blobs).unwrap();
    fs::write(root.join("remote.tar"), archive).unwrap();
    let installed = run_cli(root, &["install", "./remote.tar"]).await;
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let field = cli(
        root,
        &["config", "get", "BarAgent.settings", "--show-secrets"],
    )
    .await;
    assert_eq!(
        field["field"]["fill"],
        json!({"packageValue": "package-value", "overridden": "package-default"})
    );
    for source in field["field"]["sources"].as_array().unwrap() {
        assert_eq!(
            source["origin"]["package"],
            json!({
                "source": "remote.tar", "packageDigest": digest
            })
        );
    }

    let manifest = fs::read_to_string(root.join("golem.yaml")).unwrap();
    fs::write(root.join("golem.yaml"), format!(
        "{manifest}\nagents:\n  BarAgent:\n    package: remote\n    config:\n      settings:\n        overridden: local-value\n"
    )).unwrap();
    let field = cli(
        root,
        &["config", "get", "BarAgent.settings", "--show-secrets"],
    )
    .await;
    assert_eq!(
        field["field"]["fill"],
        json!({
            "packageValue": "package-value", "overridden": "local-value"
        })
    );
    let sources = field["field"]["sources"].as_array().unwrap();
    let inherited = sources
        .iter()
        .find(|source| source["path"] == json!(["settings", "packageValue"]))
        .unwrap();
    assert_eq!(
        inherited["origin"]["package"],
        json!({
            "source": "remote.tar", "packageDigest": digest
        })
    );
    let local = sources
        .iter()
        .find(|source| source["path"] == json!(["settings", "overridden"]))
        .unwrap();
    assert!(local["origin"]["package"].is_null());
    assert_eq!(
        local["origin"]["path"],
        json!(["agents", "BarAgent", "config", "settings", "overridden"])
    );
    fs::remove_file(root.join("remote.tar")).unwrap();
    fs::remove_dir_all(root.join("isolated-config/package-cache")).unwrap();
    let clean = run_cli(root, &["clean"]).await;
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
}

#[test]
#[timeout("2m")]
async fn package_pack_refuses_a_tool_plugin_installation_without_a_source() {
    let source = crate::workspace_path()
        .join("test-components/golem_it_tool_runtime_bypass_provider_release.wasm");
    let pack = |plugin: &str| {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("golem.yaml"),
            format!(
                r#"manifestVersion: {}
app: packaged-tool-plugin
package: {{ name: packaged-tool-plugin, version: 1.0.0 }}
environments:
  local:
    server: local
components:
  app:tool:
    componentWasm: tool.wasm
tools:
  bash:
    release:
      account: {bash_account}
      name: bash
      version: "{bash_version}"
    filesystemAccess: allowed
  permission-probe: {{}}
  validation-probe: {{}}
  chain-probe:
    component: app:tool
    plugins:
    - {plugin}
"#,
                versions::sdk::MANIFEST,
                bash_account = golem_common::model::tool::BUILTIN_TOOL_OWNER_ACCOUNT_EMAIL,
                bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION,
            ),
        )
        .unwrap();
        fs::copy(&source, dir.path().join("tool.wasm")).unwrap_or_else(|e| {
            panic!(
                "Build the tool-runtime-bypass provider fixture first ({}): {e}",
                source.display()
            )
        });
        dir
    };

    let valid = pack("{installationName: audit, name: audit-plugin, version: 1.0.0}");
    cli(valid.path(), &["package", "pack"]).await;

    let invalid = pack("{installationName: audit}");
    assert_cli_error(invalid.path(), &["package", "pack"], "must set either").await;
    assert!(!invalid.path().join("golem-package.tar").exists());
}

#[test]
#[timeout("2m")]
async fn package_cli_is_reproducible_and_publish_dry_run_is_offline() {
    let endpoint = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    endpoint.set_nonblocking(true).unwrap();
    let manifest = format!(
        r#"
manifestVersion: {}
app: packaged-tool
package: {{ name: packaged-tool, version: 1.2.3 }}
includes:
- settings/golem.yaml
environments:
  local:
    componentPresets: debug
    server:
      url: http://{}
      auth:
        staticToken: "00000000-0000-0000-0000-000000000000"
      allowInsecure: true
components:
  app:agent:
    componentWasm: agent.wasm
    files:
    - sourcePath: ./component.txt
      targetPath: /component.txt
  app:tool:
    componentWasm: tool.wasm
tools:
  bash:
    release:
      account: {bash_account}
      name: bash
      version: "{bash_version}"
    filesystemAccess: allowed
  permission-probe: {{}}
  chain-probe:
    component: app:tool
    files:
    - sourcePath: ./hello world.txt
      targetPath: /hello.txt
    config:
      example: ./not-an-input.txt
"#,
        versions::sdk::MANIFEST,
        endpoint.local_addr().unwrap(),
        bash_account = golem_common::model::tool::BUILTIN_TOOL_OWNER_ACCOUNT_EMAIL,
        bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION,
    );
    let source = crate::workspace_path()
        .join("test-components/golem_it_tool_runtime_bypass_provider_release.wasm");
    let mut results = Vec::new();
    for iteration in 0..2 {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("golem.yaml"), &manifest).unwrap();
        let settings = dir.path().join("settings");
        fs::create_dir(&settings).unwrap();
        let agent_manifest = format!(
            "manifestVersion: {}\nagents:\n  PackageFileAgent:\n    config:\n      file: ./sample.txt\n      text: ./sample.txt\n    files:\n    - sourcePath: ./agent.txt\n      targetPath: /agent.txt\n    presets:\n      app-env:local:\n        files:\n        - sourcePath: ./environment.txt\n          targetPath: /environment.txt\n      debug:\n        files:\n        - sourcePath: ./debug.txt\n          targetPath: /debug.txt\n",
            versions::sdk::MANIFEST
        );
        fs::write(settings.join("golem.yaml"), &agent_manifest).unwrap();
        fs::write(settings.join("sample.txt"), "from the declaring manifest\n").unwrap();
        fs::write(dir.path().join("sample.txt"), "from the app root\n").unwrap();
        fs::write(
            dir.path().join("component.txt"),
            "component initial bytes\n",
        )
        .unwrap();
        for (file, bytes) in [
            ("agent.txt", "agent initial bytes\n"),
            ("environment.txt", "environment initial bytes\n"),
            ("debug.txt", "preset initial bytes\n"),
        ] {
            fs::write(settings.join(file), bytes).unwrap();
            if iteration == 0 {
                fs::write(dir.path().join(file), "wrong component-directory bytes\n").unwrap();
            }
        }
        fs::write(dir.path().join("hello world.txt"), "portable file\n").unwrap();
        fs::copy(
            crate::workspace_path().join("test-components/it_agent_counters_release.wasm"),
            dir.path().join("agent.wasm"),
        )
        .expect("Build the agent-counters fixture first");
        fs::copy(&source, dir.path().join("tool.wasm")).unwrap_or_else(|e| {
            panic!(
                "Build the tool-runtime-bypass provider fixture first ({}): {e}",
                source.display()
            )
        });
        let dry_run = cli(dir.path(), &["publish", "--dry-run"]).await;
        assert!(!dir.path().join("golem-package.tar").exists());
        let packed = cli(dir.path(), &["package", "pack"]).await;
        assert_eq!(packed, dry_run);
        let bytes = fs::read(dir.path().join("golem-package.tar")).unwrap();
        let package = package::read(Cursor::new(&bytes)).unwrap();
        assert_eq!(packed["digest"], package.digest());
        let components = &package.config().components;
        assert_eq!(components.len(), 2);
        let find = |name| {
            components
                .iter()
                .find(|(key, _)| key.as_str() == name)
                .unwrap()
                .1
        };
        assert!(
            find("app:agent")
                .metadata
                .agent_types
                .iter()
                .any(|agent| agent.type_name.0 == "Counter")
        );
        let component = find("app:tool");
        let file_agent = find("app:agent");
        let declaration = file_agent
            .metadata
            .agent_types
            .iter()
            .find(|agent| agent.type_name.0 == "PackageFileAgent")
            .unwrap();
        for (field, expected) in [("file", true), ("text", false)] {
            let field = declaration
                .config
                .iter()
                .find(|item| item.path == [field])
                .unwrap();
            let ty = declaration.schema.resolve_ref(&field.value_type).unwrap();
            assert_eq!(golem_schema::schema::File::is_declared_type(ty), expected);
        }
        let defaults = &file_agent.agents[&declaration.type_name];
        assert_eq!(defaults.config["text"], "./sample.txt");
        let [file] = defaults.file_defaults.as_slice() else {
            panic!("Only the declared File should be captured")
        };
        assert_eq!(file.path, ["file"]);
        assert_eq!(
            package.blob(&file.digest),
            Some(&b"from the declaring manifest\n"[..])
        );
        let files = defaults.files.as_ref().unwrap();
        let expected = std::collections::BTreeMap::from([
            ("/component.txt", "component initial bytes\n"),
            ("/agent.txt", "agent initial bytes\n"),
            ("/environment.txt", "environment initial bytes\n"),
            ("/debug.txt", "preset initial bytes\n"),
        ]);
        assert_eq!(files.entries.len(), expected.len());
        let mut archive = tar::Archive::new(package.blob(&files.layer).unwrap());
        let contents = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().to_string_lossy().into_owned();
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
                (path, bytes)
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        for (path, file) in &files.entries {
            assert_eq!(
                contents[path],
                expected[file.target.as_abs_str()].as_bytes()
            );
        }
        let default = package.blob(&file.digest).unwrap();
        assert_eq!(default, b"from the declaring manifest\n");
        if results.is_empty() {
            let consumer = tempfile::tempdir().unwrap();
            let root = consumer.path();
            fs::write(root.join("golem.yaml"), format!("manifestVersion: {}\napp: consumer\nenvironments:\n  local: {{server: local}}\n", versions::sdk::MANIFEST)).unwrap();
            let archive_path = root.join("package.tar");
            fs::write(&archive_path, &bytes).unwrap();
            let installed = run_cli(root, &["install", "./package.tar"]).await;
            assert!(
                installed.status.success(),
                "{}",
                String::from_utf8_lossy(&installed.stderr)
            );
            let lock = fs::read(root.join("golem.lock")).unwrap();
            let local = root.join("editable-default.txt");
            let archive = package::read(Cursor::new(fs::read(&archive_path).unwrap())).unwrap();
            fs::write(&local, archive.blob(&file.digest).unwrap()).unwrap();
            fs::write(&local, b"edited in the application\n").unwrap();
            assert_eq!(cli(root, &["build"]).await["built"], true);
            assert_eq!(fs::read(local).unwrap(), b"edited in the application\n");
            assert_eq!(fs::read(root.join("golem.lock")).unwrap(), lock);
            let on_disk = fs::read(archive_path).unwrap();
            assert_eq!(on_disk, bytes);
            let archive = package::read(Cursor::new(&on_disk)).unwrap();
            assert_eq!(archive.digest(), package.digest());
            assert_eq!(
                archive.blob(&file.digest).unwrap(),
                b"from the declaring manifest\n"
            );
        }
        assert!(
            component
                .metadata
                .tools
                .iter()
                .any(|tool| tool.name() == Some("chain-probe"))
        );
        assert!(
            component
                .tools
                .keys()
                .any(|tool| tool.as_str() == "validation-probe"),
            "an export without a top-level declaration is packed as an implicit declaration"
        );
        let provision = component.tools.values().next().unwrap();
        assert_eq!(
            provision
                .files
                .as_ref()
                .unwrap()
                .entries
                .values()
                .next()
                .unwrap()
                .target
                .as_abs_str(),
            "/hello.txt"
        );
        assert_eq!(provision.config["example"], "./not-an-input.txt");
        let file_digest = &provision.files.as_ref().unwrap().layer;
        let mut layer = tar::Archive::new(package.blob(file_digest).unwrap());
        let mut entries = layer.entries().unwrap();
        let mut content = String::new();
        std::io::Read::read_to_string(&mut entries.next().unwrap().unwrap(), &mut content).unwrap();
        assert_eq!(content, "portable file\n");
        if results.is_empty() {
            fs::write(
                settings.join("golem.yaml"),
                agent_manifest.replacen("./sample.txt", "..", 1),
            )
            .unwrap();
            let refused = run_cli(dir.path(), &["publish", "--dry-run"]).await;
            assert!(!refused.status.success());
            assert!(
                String::from_utf8_lossy(&refused.stderr)
                    .contains("cannot capture the application root")
                    || String::from_utf8_lossy(&refused.stdout)
                        .contains("cannot capture the application root")
            );

            let outside = tempfile::NamedTempFile::new_in(dir.path().parent().unwrap()).unwrap();
            let outside_name = outside.path().file_name().unwrap().to_str().unwrap();
            fs::write(
                settings.join("golem.yaml"),
                agent_manifest.replacen("./sample.txt", &format!("../../{outside_name}"), 1),
            )
            .unwrap();
            let refused = run_cli(dir.path(), &["publish", "--dry-run"]).await;
            assert!(!refused.status.success());
            assert!(
                String::from_utf8_lossy(&refused.stderr).contains("leaves the application root")
                    || String::from_utf8_lossy(&refused.stdout)
                        .contains("leaves the application root")
            );
        }
        results.push((packed, bytes));
    }
    assert!(matches!(endpoint.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    assert!(
        results[0] == results[1],
        "different directories produced different package bytes"
    );
}
