use super::SelectorRoute;
use super::http_test_context::HttpTestContext;
use flate2::{Compression, write::GzEncoder};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetFileContentsResponse, get_file_contents_response,
};
use golem_common::agent_key;
use golem_common::data_value;
use golem_common::model::AgentId;
use golem_common::model::agent::{
    AgentTypeName, OwnedAgentId, RevertLastInvocations, RevertWorkerTarget,
};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath};
use golem_common::model::filesystem::FILE_READ_CHUNK_SIZE;
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentOptions, HttpApiDeploymentAgentSecurity, TestSessionHeaderAgentSecurity,
};
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_test_framework::model::IFSEntry;
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::{agent_type_id, create_agent, derive_keyed_agent_id};
use prost::Message;
use reqwest::{Method, StatusCode};
use std::io::Write;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(EnvBasedTestDependencies);

/// The size of `large.bin` and of [`large_file_contents`].
const LARGE_FILE_SIZE: usize = 32 * 1024 * 1024;
/// The request timeout of the HTTP/2 client that reads `large.bin`.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the mutation may take to reach the oplog as a pending invocation.
const ADMISSION_DEADLINE: Duration = Duration::from_secs(10);
/// How long the held response must keep the mutation from completing.
const HELD_WINDOW: Duration = Duration::from_millis(200);
/// How long the mutation may take after the response is released.
const MUTATION_DEADLINE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

fn large_file_contents() -> Vec<u8> {
    let mut contents = vec![0; LARGE_FILE_SIZE];
    blake3::Hasher::new()
        .update(b"live-file-backpressure")
        .finalize_xof()
        .fill(&mut contents);
    contents
}

#[test]
#[timeout("120s")]
async fn authenticated_live_files_preserve_no_store(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = HttpTestContext::builder(
        "it_initial_file_system_release",
        "golem-it:initial-file-system",
    )
    .agent_with(
        "AuthenticatedLiveFiles",
        HttpApiDeploymentAgentOptions {
            security: Some(HttpApiDeploymentAgentSecurity::TestSessionHeader(
                TestSessionHeaderAgentSecurity {
                    header_name: "x-session".into(),
                },
            )),
        },
    )
    .build(deps)
    .await?;
    context
        .user
        .start_agent(
            &context.component_id,
            agent_key!("AuthenticatedLiveFiles", "cache-user"),
        )
        .await?;
    for (path, status, body) in [
        ("created.txt", StatusCode::OK, "cache-user"),
        ("missing.txt", StatusCode::NOT_FOUND, ""),
    ] {
        let response = context
            .get(&format!("/private-files/cache-user/{path}"))
            .header("x-session", "{}")
            .send()
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        assert_eq!(response.text().await?, body);
    }
    Ok(())
}

#[test]
fn large_file_exceeds_compressed_grpc_window() {
    let wire_size = |contents: &[u8]| -> usize {
        contents
            .chunks(FILE_READ_CHUNK_SIZE)
            .map(|chunk| {
                let message = GetFileContentsResponse {
                    result: Some(get_file_contents_response::Result::Success(chunk.to_vec())),
                };
                let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
                gzip.write_all(&message.encode_to_vec()).unwrap();
                5 + gzip.finish().unwrap().len()
            })
            .sum()
    };
    // The old periodic payload fits inside the inner 2 MiB HTTP/2 receive window,
    // allowing the executor to reach EOF despite a backpressured HTTP response.
    let periodic: Vec<u8> = (0..LARGE_FILE_SIZE).map(|i| (i % 251) as u8).collect();
    assert!(wire_size(&periodic) < 2 * 1024 * 1024);
    assert!(wire_size(&large_file_contents()) > 30 * 1024 * 1024);
}

async fn context(deps: &EnvBasedTestDependencies) -> anyhow::Result<HttpTestContext> {
    HttpTestContext::builder(
        "it_initial_file_system_release",
        "golem-it:initial-file-system",
    )
    .agents(["LiveFiles", "LiveFilesByPath", "LiveFilesByQuery"])
    .files(
        "LiveFiles",
        vec![
            IFSEntry {
                source_path: "initial-file-system/files/foo.txt".into(),
                target_path: CanonicalFilePath::from_abs_str("/public/ro.txt").unwrap(),
                permissions: AgentFilePermissions::ReadOnly,
            },
            IFSEntry {
                source_path: "initial-file-system/files/baz.txt".into(),
                target_path: CanonicalFilePath::from_abs_str("/public/rw.txt").unwrap(),
                permissions: AgentFilePermissions::ReadWrite,
            },
        ],
    )
    .build(deps)
    .await
}

async fn agent(context: &HttpTestContext, name: &str) -> anyhow::Result<OwnedAgentId> {
    derive_keyed_agent_id(
        &context.user,
        &context.component_id,
        &agent_key!("LiveFiles", name),
    )
    .await
}

/// The agent invocations that the oplog of a `LiveFiles` agent starts.
#[derive(Debug, PartialEq, Eq)]
struct InvocationCounts {
    initializations: usize,
    method_calls: usize,
}

async fn invocation_counts(
    context: &HttpTestContext,
    name: &str,
) -> anyhow::Result<InvocationCounts> {
    let oplog = context
        .user
        .get_oplog(&agent(context, name).await?, OplogIndex::INITIAL)
        .await?;
    Ok(InvocationCounts {
        initializations: oplog.count_of(|entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(start.invocation, PublicAgentInvocation::AgentInitialization(_)))
        }),
        method_calls: oplog.count_of(|entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(start.invocation, PublicAgentInvocation::AgentMethodInvocation(_)))
        }),
    })
}

/// Calls `replace` on the `LiveFiles` agent `name` to write `contents` to `path`, and returns
/// whether the agent wrote the file.
async fn replace_file(
    context: &HttpTestContext,
    name: &str,
    path: &str,
    contents: &[u8],
) -> anyhow::Result<bool> {
    let component = context
        .user
        .get_latest_component_revision(&context.component_id)
        .await?;
    context
        .user
        .invoke_and_await_agent(
            &component,
            &agent_key!("LiveFiles", name),
            "replace",
            data_value!(path, contents.to_vec()),
        )
        .await?
        .into_typed::<bool>()
}

/// GETs `path` and checks the status and the body bytes of the response.
async fn assert_served(
    context: &HttpTestContext,
    path: &str,
    status: StatusCode,
    body: &[u8],
) -> anyhow::Result<()> {
    let response = context.get(path).send().await?;
    assert_eq!(response.status(), status, "{path}");
    assert_eq!(response.bytes().await?, body, "{path}");
    Ok(())
}

#[test]
#[timeout("240s")]
async fn id_mounted_files_resolve_existing_targets_and_do_not_create_on_misses(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let foreign = context(deps).await?;
    let context = context(deps).await?;
    let component = context
        .user
        .get_latest_component_revision(&context.component_id)
        .await?;
    let wrong_type = create_agent(
        &context.user,
        &component,
        &agent_key!("LiveFiles", "wrong-type"),
    )
    .await?;
    let foreign_component = foreign
        .user
        .get_latest_component_revision(&foreign.component_id)
        .await?;
    for (agent_type, route) in [
        ("LiveFilesByPath", SelectorRoute::path("files-by-path")),
        ("LiveFilesByQuery", SelectorRoute::query("files-by-query")),
    ] {
        let foreign_id = create_agent(
            &foreign.user,
            &foreign_component,
            &agent_key!(agent_type, "foreign"),
        )
        .await?;
        let existing = create_agent(
            &context.user,
            &component,
            &agent_key!(agent_type, "existing bytes"),
        )
        .await?;
        context
            .user
            .start_agent(&context.component_id, agent_key!(agent_type, "keyed bytes"))
            .await?;
        let keyed = derive_keyed_agent_id(
            &context.user,
            &context.component_id,
            &agent_key!(agent_type, "keyed bytes"),
        )
        .await?;
        assert_served(
            &context,
            &route.url(keyed.agent_id, "created.txt"),
            StatusCode::OK,
            b"keyed bytes",
        )
        .await?;
        for (file, bytes) in [("created.txt", "existing bytes"), ("only.txt", "fallback")] {
            assert_served(
                &context,
                &route.url(existing.agent_id, file),
                StatusCode::OK,
                bytes.as_bytes(),
            )
            .await?;
        }
        let type_id =
            agent_type_id(&context.user, &component, &AgentTypeName(agent_type.into())).await?;
        let missing = AgentId::random(type_id);
        let deleted = create_agent(
            &context.user,
            &component,
            &agent_key!(agent_type, "deleted"),
        )
        .await?;
        context.user.delete_worker(&deleted).await?;
        for target in [
            missing,
            deleted.agent_id,
            wrong_type.agent_id,
            foreign_id.agent_id,
        ] {
            for method in [Method::GET, Method::HEAD] {
                let response = context
                    .request(method.clone(), &route.url(target, "only.txt"))
                    .send()
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::NOT_FOUND,
                    "{agent_type} {target} {method}"
                );
            }
            if target != wrong_type.agent_id {
                assert!(
                    !context.agent_exists(&target).await?,
                    "{agent_type}: a live file read created agent {target}"
                );
            }
        }
        assert!(
            context.agent_exists(&wrong_type.agent_id).await?,
            "the wrong-type agent {} must still exist",
            wrong_type.agent_id
        );
        assert!(
            foreign.agent_exists(&foreign_id.agent_id).await?,
            "the foreign agent {} must still exist",
            foreign_id.agent_id
        );
        // A real file miss can use the second binding; a directory is a denial, not a miss.
        for (file, expected) in [
            ("absent.txt", StatusCode::NOT_FOUND),
            ("directory", StatusCode::FORBIDDEN),
        ] {
            assert_eq!(
                context
                    .get(&route.url(existing.agent_id, file))
                    .send()
                    .await?
                    .status(),
                expected
            );
        }
    }
    Ok(())
}

#[test]
#[timeout("180s")]
async fn mounted_live_files_initialize_once_on_concurrent_reads(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps).await?;
    assert!(
        !context
            .agent_exists(&agent(&context, "first").await?.agent_id)
            .await?,
        "the agent first must not exist before it starts"
    );
    for name in ["first", "second"] {
        context
            .user
            .start_agent(&context.component_id, agent_key!("LiveFiles", name))
            .await?;
    }
    let path = "/files/first/created.txt";
    let (first, concurrent) = tokio::join!(context.get(path).send(), context.get(path).send());
    for response in [first?, concurrent?] {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await?, b"first".as_slice());
    }
    assert_eq!(
        invocation_counts(&context, "first").await?,
        InvocationCounts {
            initializations: 1,
            method_calls: 0
        }
    );
    Ok(())
}

/// A live file request and the response it must get.
struct FileRequest {
    method: Method,
    suffix: &'static str,
    headers: &'static [(&'static str, &'static str)],
    status: StatusCode,
    body: &'static [u8],
}

#[test]
#[timeout("180s")]
async fn mounted_live_file_responses_apply_ranges_conditions_and_denials(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps).await?;
    for name in ["first", "second"] {
        context
            .user
            .start_agent(&context.component_id, agent_key!("LiveFiles", name))
            .await?;
    }
    let requests = [
        FileRequest {
            method: Method::GET,
            suffix: "first/ro.txt",
            headers: &[],
            status: StatusCode::OK,
            body: b"foo\n",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/rw.txt",
            headers: &[],
            status: StatusCode::OK,
            body: b"baz\n",
        },
        FileRequest {
            method: Method::GET,
            suffix: "second/alias",
            headers: &[],
            status: StatusCode::OK,
            body: b"second",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/only.txt",
            headers: &[],
            status: StatusCode::OK,
            body: b"fallback",
        },
        FileRequest {
            method: Method::HEAD,
            suffix: "first/created.txt",
            headers: &[("range", "bytes=1-2")],
            status: StatusCode::OK,
            body: b"",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/created.txt",
            headers: &[("range", "bytes=1-3")],
            status: StatusCode::PARTIAL_CONTENT,
            body: b"irs",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/created.txt",
            headers: &[("if-none-match", "*")],
            status: StatusCode::NOT_MODIFIED,
            body: b"",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/created.txt",
            headers: &[("range", "bytes=9-")],
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            body: b"",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/directory",
            headers: &[],
            status: StatusCode::FORBIDDEN,
            body: b"",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/created.txt/",
            headers: &[],
            status: StatusCode::FORBIDDEN,
            body: b"",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/link.txt",
            headers: &[],
            status: StatusCode::FORBIDDEN,
            body: b"",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/parent-link/secret.txt",
            headers: &[],
            status: StatusCode::FORBIDDEN,
            body: b"",
        },
        FileRequest {
            method: Method::GET,
            suffix: "first/private/secret.txt",
            headers: &[],
            status: StatusCode::NOT_FOUND,
            body: b"",
        },
    ];
    for FileRequest {
        method,
        suffix,
        headers,
        status,
        body,
    } in requests
    {
        let mut request = context
            .request(method, &format!("/files/{suffix}"))
            .header("origin", "https://allowed.test");
        for (key, value) in headers {
            request = request.header(*key, *value);
        }
        let response = request.send().await?;
        assert_eq!(response.status(), status, "{suffix}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let vary = response.headers()["vary"].to_str()?;
        for name in ["Authorization", "Cookie", "Golem-Token"] {
            assert!(
                vary.split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case(name))
            );
        }
        assert_eq!(
            response.headers()["access-control-allow-origin"],
            "https://allowed.test"
        );
        assert!(!response.headers().contains_key("etag"));
        assert!(!response.headers().contains_key("last-modified"));
        assert_eq!(response.bytes().await?, body, "{suffix}");
    }
    assert_eq!(
        invocation_counts(&context, "second").await?,
        InvocationCounts {
            initializations: 1,
            method_calls: 0
        }
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn mounted_live_files_follow_writes_crash_recovery_and_revert(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps).await?;
    context
        .user
        .start_agent(&context.component_id, agent_key!("LiveFiles", "first"))
        .await?;
    write_files(&context).await?;
    recover_after_crash(&context).await?;
    revert_last_write(&context).await?;
    Ok(())
}

/// The agent `first` cannot replace its read-only file, and the route serves its two writes.
async fn write_files(context: &HttpTestContext) -> anyhow::Result<()> {
    assert!(
        !replace_file(context, "first", "/public/ro.txt", b"forbidden").await?,
        "the agent replaced a read-only file"
    );
    assert_served(context, "/files/first/ro.txt", StatusCode::OK, b"foo\n").await?;
    for (path, contents) in [
        ("rw.txt", b"changed".as_slice()),
        ("dynamic.txt", b"new file".as_slice()),
    ] {
        assert!(
            replace_file(context, "first", &format!("/public/{path}"), contents).await?,
            "the agent did not write {path}"
        );
        assert_served(
            context,
            &format!("/files/first/{path}"),
            StatusCode::OK,
            contents,
        )
        .await?;
    }
    assert_eq!(
        invocation_counts(context, "first").await?,
        InvocationCounts {
            initializations: 1,
            method_calls: 3
        }
    );
    Ok(())
}

/// After a crash, the route serves the restored file without a new invocation.
async fn recover_after_crash(context: &HttpTestContext) -> anyhow::Result<()> {
    context
        .user
        .simulated_crash(&agent(context, "first").await?)
        .await?;
    assert_served(
        context,
        "/files/first/dynamic.txt",
        StatusCode::OK,
        b"new file",
    )
    .await?;
    assert_eq!(
        invocation_counts(context, "first").await?,
        InvocationCounts {
            initializations: 1,
            method_calls: 3
        }
    );
    Ok(())
}

/// Reverting the last write removes the file it created and keeps the earlier write.
async fn revert_last_write(context: &HttpTestContext) -> anyhow::Result<()> {
    context
        .user
        .revert(
            &agent(context, "first").await?,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 1,
            }),
        )
        .await?;
    let reverted = context.get("/files/first/dynamic.txt").send().await?;
    assert_eq!(reverted.status(), StatusCode::NOT_FOUND);
    let retained = context.get("/files/first/rw.txt").send().await?;
    assert_eq!(retained.bytes().await?, b"changed".as_slice());
    Ok(())
}

#[test]
#[timeout("180s")]
async fn mounted_live_file_of_a_failed_constructor_hides_the_error(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps).await?;
    // The constructor of `fail` traps, so creating it may report the failure.
    let _ = context
        .user
        .try_start_agent(&context.component_id, agent_key!("LiveFiles", "fail"))
        .await?;
    let response = context.get("/files/fail/created.txt").send().await?;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.text().await?.contains("private"));
    Ok(())
}

/// A live file route never creates its agent: for a key with no agent, or a deleted one, every
/// mapping misses, the route answers 404 like an unknown file, and no agent exists afterwards.
#[test]
#[timeout("180s")]
async fn mounted_live_files_of_a_missing_or_deleted_agent_are_not_found_and_create_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps).await?;
    let deleted = agent(&context, "deleted").await?;
    context
        .user
        .start_agent(&context.component_id, agent_key!("LiveFiles", "deleted"))
        .await?;
    assert_served(
        &context,
        "/files/deleted/created.txt",
        StatusCode::OK,
        b"deleted",
    )
    .await?;
    context.user.delete_worker(&deleted).await?;

    for name in ["missing", "deleted"] {
        assert!(
            !context
                .agent_exists(&agent(&context, name).await?.agent_id)
                .await?,
            "{name}"
        );
        // An exact mapping, a mapping with a fallback, and a file the constructor would create.
        for (method, suffix) in [
            (Method::GET, "created.txt"),
            (Method::HEAD, "created.txt"),
            (Method::GET, "alias"),
            (Method::GET, "only.txt"),
            (Method::GET, "ro.txt"),
        ] {
            let response = context
                .request(method.clone(), &format!("/files/{name}/{suffix}"))
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{name}: {method} {suffix}"
            );
        }
        assert!(
            !context
                .agent_exists(&agent(&context, name).await?.agent_id)
                .await?,
            "{name}: a live file read created the agent"
        );
    }
    Ok(())
}

#[test]
#[timeout("180s")]
async fn mounted_live_stream_completion_and_disconnect_release_mutation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let context = context(deps).await?;
    let component = context
        .user
        .get_latest_component_revision(&context.component_id)
        .await?;
    let expected = large_file_contents();
    for disconnect in [false, true] {
        let name = format!("large-{disconnect}");
        context
            .user
            .start_agent(
                &context.component_id,
                agent_key!("LiveFiles", name.as_str()),
            )
            .await?;
        let domain = context.host_header.to_str()?;
        let address = ([127, 0, 0, 1], context.base_url.port().unwrap()).into();
        // Bound outer transport read-ahead as well as the gzip-compressed inner gRPC
        // stream. The fixture must remain larger than both windows after compression.
        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve(domain, address)
            .timeout(CLIENT_TIMEOUT)
            .http2_prior_knowledge()
            .http2_initial_stream_window_size(64 * 1024)
            .build()?;
        let url = reqwest::Url::parse(&format!("http://{domain}/files/{name}/large.bin"))?;
        let mut response = client.get(url.clone()).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-length"],
            LARGE_FILE_SIZE.to_string()
        );
        let first = response.chunk().await?.unwrap();
        assert_eq!(first.as_ref(), &expected[..first.len()]);
        let parsed = agent_key!("LiveFiles", name.as_str());
        let mut mutation = Box::pin(context.user.invoke_and_await_agent(
            &component,
            &parsed,
            "replace",
            data_value!("/public/large.bin", b"after".to_vec()),
        ));
        let (context_ref, name_ref) = (&context, name.as_str());
        tokio::select! {
            result = &mut mutation => panic!("mutation passed an active file read: {result:?}"),
            admitted = within(
                ADMISSION_DEADLINE,
                "the mutation to wait as a pending invocation",
                poll_until(
                    ADMISSION_DEADLINE,
                    POLL_INTERVAL,
                    "the mutation to wait as a pending invocation",
                    || async move {
                        let oplog = context_ref
                            .user
                            .get_oplog(&agent(context_ref, name_ref).await?, OplogIndex::INITIAL)
                            .await?;
                        let pending = oplog.iter().any(|entry| matches!(&entry.entry,
                            PublicOplogEntry::PendingAgentInvocation(pending)
                                if matches!(pending.invocation, PublicAgentInvocation::AgentMethodInvocation(_))));
                        Ok(if pending {
                            Ok(())
                        } else {
                            Err(format!("{} oplog entries, none pending", oplog.len()))
                        })
                    },
                ),
            ) => admitted??,
        }
        let early_mutation = tokio::time::timeout(HELD_WINDOW, &mut mutation).await;
        assert!(
            early_mutation.is_err(),
            "mutation completed while the response was held (disconnect={disconnect}): {early_mutation:?}"
        );
        if disconnect {
            drop(response);
        } else {
            let mut offset = first.len();
            while let Some(chunk) = response.chunk().await? {
                assert_eq!(chunk.as_ref(), &expected[offset..offset + chunk.len()]);
                offset += chunk.len();
            }
            assert_eq!(offset, LARGE_FILE_SIZE);
        }
        assert!(
            tokio::time::timeout(MUTATION_DEADLINE, mutation)
                .await??
                .into_typed::<bool>()?
        );
        let response = client.get(url).send().await?;
        assert_eq!(response.bytes().await?, b"after".as_slice());
        assert_eq!(
            invocation_counts(&context, &name).await?,
            InvocationCounts {
                initializations: 1,
                method_calls: 1
            }
        );
    }
    Ok(())
}
