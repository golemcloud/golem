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

//! The address policy of agent sockets, on P2 and P3: no listening, limited binds, D28 for
//! network grants, and the destinations that no grant reaches. The peers count accepted
//! connections, so a refusal is checked at the peer as well as in the guest's error.

use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{AgentError, OplogIndex};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::assert_snapshot_recovery_loaded;
use golem_worker_executor_test_utils::{Teardown, TestExecutorOverrides, assert_worker_error};
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use test_r::{test, timeout};
use tokio_util::task::AbortOnDropHandle;

const API: [&str; 2] = ["p2", "p3"];

/// A TCP peer that counts the connections it accepts.
pub(super) struct CountingPeer {
    pub(super) address: SocketAddr,
    accepted: Arc<AtomicUsize>,
    _task: AbortOnDropHandle<()>,
}

impl CountingPeer {
    pub(super) async fn start(address: &str) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(address).await?;
        let address = listener.local_addr()?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = stream.shutdown().await;
            }
        });
        Ok(Self {
            address,
            accepted,
            _task: AbortOnDropHandle::new(task),
        })
    }

    pub(super) fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// A started `Networking` agent of a component, with the calls the socket and DNS tests make on
/// it.
pub(super) struct NetworkingAgent<'a> {
    pub(super) executor: &'a TestWorkerExecutor,
    pub(super) component: &'a ComponentDto,
    pub(super) agent: &'a ParsedAgentKey,
}

impl NetworkingAgent<'_> {
    /// Runs the socket `operation` against `address` on `api`.
    pub(super) async fn socket_operation(
        &self,
        api: &str,
        operation: &str,
        address: &str,
    ) -> anyhow::Result<Result<String, String>> {
        self.executor
            .invoke_and_await_typed(
                self.component,
                self.agent,
                &format!("socket_policy_{api}"),
                data_value!(operation, address),
            )
            .await
    }

    /// Looks `name` up on `api` and returns whether the lookup found addresses.
    pub(super) async fn resolve(
        &self,
        api: &str,
        name: &str,
    ) -> anyhow::Result<Result<bool, String>> {
        Ok(if api == "p2" {
            self.executor
                .invoke_and_await_typed::<Result<String, String>>(
                    self.component,
                    self.agent,
                    "probe_p2",
                    data_value!("resolve-addresses", name, 0u16, Vec::<u8>::new()),
                )
                .await?
                .map(|_| true)
        } else {
            self.executor
                .invoke_and_await_typed::<Result<Vec<String>, String>>(
                    self.component,
                    self.agent,
                    "resolve_p3",
                    data_value!(name),
                )
                .await?
                .map(|addresses| !addresses.is_empty())
        })
    }

    /// Resolves the `record_type` records of `name` with `golem:network/dns`.
    pub(super) async fn dns_resolve(
        &self,
        name: &str,
        record_type: &str,
    ) -> anyhow::Result<Result<Vec<String>, String>> {
        self.executor
            .invoke_and_await_typed(
                self.component,
                self.agent,
                "dns_resolve",
                data_value!(name, record_type),
            )
            .await
    }
}

fn free_loopback_port() -> anyhow::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

fn network_permission(resource: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("network() @ * : connect : {resource}"))
        .expect("valid test network permission")
}

pub(super) async fn networking_component(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    grants: &[String],
) -> anyhow::Result<ComponentDto> {
    let grants = grants
        .iter()
        .map(|grant| network_permission(grant))
        .collect::<Vec<_>>();
    executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .without_default_host_permissions("Networking")
        .grant("Networking", grants)
        .store()
        .await
}

fn is_access_denied(error: &str) -> bool {
    normalized_error_contains(error, "accessdenied")
}

#[track_caller]
pub(super) fn assert_denied(result: &Result<String, String>, what: &str) {
    assert_guest_error(
        result,
        is_access_denied,
        &format!("{what} must fail with access-denied"),
    );
}

fn assert_not_denied(result: &Result<String, String>, what: &str) {
    assert!(
        !result.as_ref().is_err_and(|error| is_access_denied(error)),
        "{what} must not fail with access-denied, got {result:?}"
    );
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn agent_sockets_never_listen_and_bind_only_port_zero_or_loopback(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let component = networking_component(&executor, &context, host_api_tests, &[]).await?;
    let agent = agent_key!("Networking", "socket-policy-binds");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    for api in API {
        let loopback = format!("127.0.0.1:{}", free_loopback_port()?);
        let listen = networking
            .socket_operation(api, "tcp-listen", &loopback)
            .await?;
        assert_denied(&listen, &format!("{api} TCP listen"));
        for operation in ["tcp-bind", "udp-bind"] {
            for address in ["0.0.0.0:8080", "[::]:8080"] {
                let bound = networking.socket_operation(api, operation, address).await?;
                assert_denied(&bound, &format!("{api} {operation} {address}"));
            }
            let loopback = format!("127.0.0.1:{}", free_loopback_port()?);
            for address in ["0.0.0.0:0", loopback.as_str()] {
                let bound = networking.socket_operation(api, operation, address).await?;
                assert_eq!(
                    bound,
                    Ok("bound".to_string()),
                    "{api} {operation} {address} must bind"
                );
            }
        }
    }
    let unbound = networking
        .socket_operation("p3", "tcp-listen-unbound", "0.0.0.0:0")
        .await?;
    assert_denied(&unbound, "P3 TCP listen with an implicit bind");

    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn wildcard_network_grants_do_not_reach_internal_socket_destinations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let component =
        networking_component(&executor, &context, host_api_tests, &["*".to_string()]).await?;
    let agent = agent_key!("Networking", "socket-policy-wildcard");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    let peer_address = peer.address.to_string();
    let destinations = [
        peer_address.as_str(),
        "10.0.0.1:443",
        "169.254.169.254:80",
        "[::1]:443",
    ];
    for api in API {
        for operation in ["tcp-connect", "udp-send"] {
            for destination in destinations {
                let result = networking
                    .socket_operation(api, operation, destination)
                    .await?;
                assert_denied(
                    &result,
                    &format!("{api} {operation} {destination} under a wildcard grant"),
                );
            }
        }
    }
    assert_eq!(peer.accepted(), 0);

    // Replay returns the recorded denials: the agent recovers and runs again, and the peer
    // still has seen no connection.
    executor.simulated_crash(&worker).await?;
    let after_crash = networking
        .socket_operation("p3", "tcp-connect", &peer_address)
        .await?;
    assert_denied(&after_crash, "P3 connect after the crash");
    assert_eq!(peer.accepted(), 0);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn named_network_grants_reach_internal_socket_destinations_except_refused_ones(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let ipv6_peer = CountingPeer::start("[::1]:0").await?;
    let grpc_port = executor.grpc_port();
    let grants = vec![
        "*".to_string(),
        peer.address.to_string(),
        ipv6_peer.address.to_string(),
        "10.0.0.1:443".to_string(),
        "169.254.169.254:80".to_string(),
        "169.254.1.1:5432".to_string(),
        "[fe80::1]:5432".to_string(),
        format!("127.0.0.1:{grpc_port}"),
        format!("[::1]:{grpc_port}"),
    ];
    let component = networking_component(&executor, &context, host_api_tests, &grants).await?;
    let agent = agent_key!("Networking", "socket-policy-named");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    let peer_address = peer.address.to_string();
    let ipv6_peer_address = ipv6_peer.address.to_string();
    for api in API {
        for destination in [&peer_address, &ipv6_peer_address] {
            let connected = networking
                .socket_operation(api, "tcp-connect", destination)
                .await?;
            assert_eq!(
                connected,
                Ok("connected".to_string()),
                "{api} connect to the granted {destination}"
            );
        }
        // An IPv4 grant does not reach the IPv6 loopback, nor another loopback port.
        for destination in [
            format!("[::1]:{}", peer.address.port()),
            format!("127.0.0.1:{}", ipv6_peer.address.port()),
        ] {
            let denied = networking
                .socket_operation(api, "tcp-connect", &destination)
                .await?;
            assert_denied(
                &denied,
                &format!("{api} connect to the ungranted {destination}"),
            );
        }
        for operation in ["tcp-connect", "udp-send"] {
            for destination in [
                "169.254.169.254:80".to_string(),
                "169.254.1.1:5432".to_string(),
                "[fe80::1]:5432".to_string(),
                format!("127.0.0.1:{grpc_port}"),
                format!("[::1]:{grpc_port}"),
            ] {
                let refused = networking
                    .socket_operation(api, operation, &destination)
                    .await?;
                assert_denied(
                    &refused,
                    &format!("{api} {operation} {destination} against a grant that names it"),
                );
            }
        }
        // UDP sends without a peer, so the named private address shows the grant check passing
        // without depending on a route to it.
        let private = networking
            .socket_operation(api, "udp-send", "10.0.0.1:443")
            .await?;
        assert_not_denied(
            &private,
            &format!("{api} UDP send to the granted 10.0.0.1:443"),
        );
    }
    assert_eq!(peer.accepted(), 2);
    assert_eq!(ipv6_peer.accepted(), 2);

    // A read-only method cannot use sockets, even with a grant.
    let read_only = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "read_only_tcp_connect_p3",
            data_value!(peer_address.clone()),
        )
        .await;
    let error = read_only.expect_err("a socket connect from a read-only method must be refused");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::ReadOnlyViolation { .. },
            ..
        },
        "expected a read-only violation"
    );
    assert_eq!(peer.accepted(), 2);

    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn exact_hostname_grants_reach_the_addresses_of_recorded_lookups(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let peer_address = peer.address.to_string();
    let mut connected = 0;

    for lookup_api in API {
        let component = networking_component(
            &executor,
            &context,
            host_api_tests,
            &["localhost".to_string()],
        )
        .await?;
        let agent = agent_key!("Networking", format!("socket-policy-links-{lookup_api}"));
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        let networking = NetworkingAgent {
            executor: &executor,
            component: &component,
            agent: &agent,
        };

        // An address that no lookup returned has no hostname, so the hostname grant does not
        // reach it.
        for api in API {
            let denied = networking
                .socket_operation(api, "tcp-connect", &peer_address)
                .await?;
            assert_denied(
                &denied,
                &format!("{api} connect before the {lookup_api} lookup"),
            );
        }
        let resolved = networking.resolve(lookup_api, "localhost").await?;
        assert_eq!(resolved, Ok(true), "the {lookup_api} lookup of localhost");
        for api in API {
            let result = networking
                .socket_operation(api, "tcp-connect", &peer_address)
                .await?;
            assert_eq!(
                result,
                Ok("connected".to_string()),
                "{api} connect after the {lookup_api} lookup"
            );
            connected += 1;
        }

        // Replay returns the lookup again, so the link survives the crash.
        executor.simulated_crash(&worker).await?;
        let after_crash = networking
            .socket_operation("p3", "tcp-connect", &peer_address)
            .await?;
        assert_eq!(
            after_crash,
            Ok("connected".to_string()),
            "P3 connect after the crash, linked by the {lookup_api} lookup"
        );
        connected += 1;
        executor.check_oplog_is_queryable(&worker).await?;
    }
    assert_eq!(peer.accepted(), connected);
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_hostname_grant_with_a_port_allows_the_lookup_and_only_that_port(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let granted = CountingPeer::start("127.0.0.1:0").await?;
    let other = CountingPeer::start("127.0.0.1:0").await?;
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &[format!("localhost:{}", granted.address.port())],
    )
    .await?;
    let agent = agent_key!("Networking", "socket-policy-port-grant-lookup");
    start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    for lookup_api in API {
        let resolved = networking.resolve(lookup_api, "localhost").await?;
        assert_eq!(resolved, Ok(true), "the {lookup_api} lookup of localhost");
    }
    let mut connected = 0;
    for api in API {
        let result = networking
            .socket_operation(api, "tcp-connect", &granted.address.to_string())
            .await?;
        assert_eq!(
            result,
            Ok("connected".to_string()),
            "{api} connect to the granted port"
        );
        connected += 1;
        let denied = networking
            .socket_operation(api, "tcp-connect", &other.address.to_string())
            .await?;
        assert_denied(&denied, &format!("{api} connect to another port"));
    }
    assert_eq!(granted.accepted(), connected);
    assert_eq!(other.accepted(), 0);
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn wildcard_grants_do_not_reach_internal_addresses_through_links(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start(deps, last_unique_id).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let component =
        networking_component(&executor, &context, host_api_tests, &["*".to_string()]).await?;
    let agent = agent_key!("Networking", "socket-policy-wildcard-links");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    let peer_address = peer.address.to_string();
    for lookup_api in API {
        let resolved = networking.resolve(lookup_api, "localhost").await?;
        assert_eq!(resolved, Ok(true), "the {lookup_api} lookup of localhost");
    }
    for api in API {
        for operation in ["tcp-connect", "udp-send"] {
            let result = networking
                .socket_operation(api, operation, &peer_address)
                .await?;
            assert_denied(
                &result,
                &format!("{api} {operation} to a linked loopback address under a wildcard grant"),
            );
        }
    }
    assert_eq!(peer.accepted(), 0);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn hostname_links_are_rebuilt_after_snapshot_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), |overrides| {
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            ..overrides
        }
        .with_agent_sockets()
    })
    .await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let port = peer.address.port();
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .unique()
        .without_default_host_permissions("SocketSession")
        .grant("SocketSession", [network_permission("localhost")])
        .store()
        .await?;
    let agent = agent_key!("SocketSession", "socket-policy-snapshot-links");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;

    let resolved = executor
        .invoke_and_await_typed::<Result<u32, String>>(
            &component,
            &agent,
            "p3_resolve",
            data_value!("localhost"),
        )
        .await?;
    assert!(
        resolved.as_ref().is_ok_and(|count| *count > 0),
        "the lookup of localhost, got {resolved:?}"
    );
    let connected = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "p3_tcp_connect",
            data_value!("a", port),
        )
        .await?;
    assert_eq!(connected, Ok(()), "connect through the link");

    // The open receive stream blocks snapshots, so the snapshot follows the close.
    let before_close = executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?
        .last_index_of(|_| true)
        .expect("the agent has an oplog");
    executor
        .invoke_and_await_agent(&component, &agent, "close", data_value!("a"))
        .await?;
    executor
        .wait_for_snapshot_after(&worker, before_close, SETTLE_TIMEOUT)
        .await?;

    // The recovery loads the snapshot, so it does not replay the lookup: only the links that
    // the status record folded from the oplog give the connect its link.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker).await?;
    let reconnected = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &agent,
            "p3_tcp_connect",
            data_value!("b", port),
        )
        .await?;
    assert_eq!(reconnected, Ok(()), "connect after the snapshot recovery");
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(peer.accepted(), 2);
    Ok(())
}
