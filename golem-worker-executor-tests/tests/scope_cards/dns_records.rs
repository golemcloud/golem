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

//! `golem:network/dns` record lookups against an in-test DNS server that counts the queries it
//! answers, so a replayed lookup is checked at the server.

use super::socket_policy::{CountingPeer, NetworkingAgent, assert_denied, networking_component};
use super::*;
use golem_common::model::RetryConfig;
use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{IdempotencyKey, PromiseId};
use golem_test_framework::dsl::{GATE_TIMEOUT, WorkerLogEventStream, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::TestExecutorOverrides;
use hickory_resolver::proto::op::{Message, MessageType, ResponseCode};
use hickory_resolver::proto::rr::rdata::{A, AAAA, CAA, CNAME, MX, NAPTR, SOA, SRV, TXT};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use std::net::SocketAddr;
use std::sync::Mutex;
use test_r::{test, timeout};
use tokio_util::task::AbortOnDropHandle;

/// A UDP DNS server for the `test.` zone. Every answer has a TTL of 300 seconds.
///
/// - `db.test` has an A record for `127.0.0.1`, an MX and a TXT record.
/// - `v6.test` has only an AAAA record for `::1`.
/// - `alias.test` is a CNAME for `db.test`, so its A answer also holds that CNAME record.
/// - `records.test` has an SRV, a CAA, an SOA and a NAPTR record.
/// - `flaky.test` fails with SERVFAIL until [`DnsPeer::heal`], then has an A record for
///   `127.0.0.1`.
///
/// Every other name does not exist.
struct DnsPeer {
    address: SocketAddr,
    queries: Arc<Mutex<HashMap<(String, RecordType), usize>>>,
    healed: Arc<AtomicBool>,
    _task: AbortOnDropHandle<()>,
}

fn test_name(name: &str) -> Name {
    Name::from_ascii(name).unwrap()
}

/// The answer records of `name` for `record_type`, or the response code of a failure.
fn answer(name: &str, record_type: RecordType, healed: bool) -> Result<Vec<Record>, ResponseCode> {
    let record = |owner: &str, data: RData| Record::from_rdata(test_name(owner), 300, data);
    let data = match (name, record_type) {
        ("db.test", RecordType::A) => RData::A(A::new(127, 0, 0, 1)),
        ("db.test", RecordType::MX) => RData::MX(MX::new(10, test_name("mail.db.test."))),
        ("db.test", RecordType::TXT) => {
            RData::TXT(TXT::try_new([b"v=spf1 ".as_slice(), b"-all"].into_iter()).unwrap())
        }
        ("v6.test", RecordType::AAAA) => RData::AAAA(AAAA::new(0, 0, 0, 0, 0, 0, 0, 1)),
        ("alias.test", RecordType::CNAME) => RData::CNAME(CNAME(test_name("db.test."))),
        ("alias.test", RecordType::A) => {
            return Ok(vec![
                record("alias.test.", RData::CNAME(CNAME(test_name("db.test.")))),
                record("db.test.", RData::A(A::new(127, 0, 0, 1))),
            ]);
        }
        ("records.test", RecordType::SRV) => {
            RData::SRV(SRV::new(10, 5, 8080, test_name("db.test.")))
        }
        ("records.test", RecordType::CAA) => {
            RData::CAA(CAA::new_issue(true, Some(test_name("ca.test")), vec![]))
        }
        ("records.test", RecordType::SOA) => RData::SOA(SOA::new(
            test_name("ns.test."),
            test_name("admin.test."),
            2026111801,
            3600,
            600,
            86400,
            60,
        )),
        ("records.test", RecordType::NAPTR) => RData::NAPTR(NAPTR::new(
            100,
            10,
            b"S".to_vec().into_boxed_slice(),
            b"SIP+D2U".to_vec().into_boxed_slice(),
            b"".to_vec().into_boxed_slice(),
            test_name("_sip._udp.records.test."),
        )),
        ("flaky.test", _) if !healed => return Err(ResponseCode::ServFail),
        ("flaky.test", RecordType::A) => RData::A(A::new(127, 0, 0, 1)),
        ("db.test" | "v6.test" | "alias.test" | "records.test" | "flaky.test", _) => {
            return Ok(vec![]);
        }
        _ => return Err(ResponseCode::NXDomain),
    };
    Ok(vec![record(&format!("{name}."), data)])
}

impl DnsPeer {
    async fn start() -> anyhow::Result<Self> {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let address = socket.local_addr()?;
        let queries = Arc::new(Mutex::new(HashMap::new()));
        let counter = queries.clone();
        let healed = Arc::new(AtomicBool::new(false));
        let is_healed = healed.clone();
        let task = tokio::spawn(async move {
            let mut buffer = vec![0u8; 4096];
            while let Ok((length, from)) = socket.recv_from(&mut buffer).await {
                let Ok(request) = Message::from_vec(&buffer[..length]) else {
                    continue;
                };
                let Some(query) = request.queries.first().cloned() else {
                    continue;
                };
                let name = query.name().to_ascii().trim_end_matches('.').to_string();
                *counter
                    .lock()
                    .unwrap()
                    .entry((name.clone(), query.query_type()))
                    .or_insert(0) += 1;
                let mut response = Message::new(
                    request.metadata.id,
                    MessageType::Response,
                    request.metadata.op_code,
                );
                response.metadata.recursion_desired = request.metadata.recursion_desired;
                response.metadata.recursion_available = true;
                response.add_query(query.clone());
                match answer(&name, query.query_type(), is_healed.load(Ordering::SeqCst)) {
                    Ok(records) => {
                        for record in records {
                            response.add_answer(record);
                        }
                    }
                    Err(code) => response.metadata.response_code = code,
                }
                if let Ok(bytes) = response.to_vec() {
                    let _ = socket.send_to(&bytes, from).await;
                }
            }
        });
        Ok(Self {
            address,
            queries,
            healed,
            _task: AbortOnDropHandle::new(task),
        })
    }

    /// Makes `flaky.test` answer from now on.
    fn heal(&self) {
        self.healed.store(true, Ordering::SeqCst);
    }

    fn queries(&self) -> HashMap<(String, RecordType), usize> {
        self.queries.lock().unwrap().clone()
    }
}

/// The interval at which the crash test polls the oplog for the `CompletionDelivered` of the
/// lookup.
const DELIVERY_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long the retry test waits for the failed queries that show the lookup was retried.
const RETRY_QUERIES_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the retry test reads the query count of the DNS server.
const QUERY_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// An executor with the scope-card service that resolves `golem:network/dns` lookups with `dns`,
/// with `retry` as its retry configuration when given, and with agent sockets when
/// `agent_sockets` is set.
async fn start_dns_executor(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    dns: &DnsPeer,
    retry: Option<RetryConfig>,
    agent_sockets: bool,
) -> anyhow::Result<ScopeCardTest> {
    let dns_address = dns.address;
    ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), move |overrides| {
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.agent_sockets.dns_servers = vec![dns_address];
                if let Some(retry) = &retry {
                    config.retry = retry.clone();
                }
            })),
            ..overrides
        };
        if agent_sockets {
            overrides.with_agent_sockets()
        } else {
            overrides
        }
    })
    .await
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn dns_record_lookups_replay_without_queries_and_link_a_answers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let dns = DnsPeer::start().await?;
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = start_dns_executor(deps, last_unique_id, &dns, None, true).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let peer_address = peer.address.to_string();
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &["db.test".to_string(), "missing.test".to_string()],
    )
    .await?;
    let agent = agent_key!("Networking", "dns-records");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    // Without a lookup, the hostname grant does not reach the address.
    let before = networking
        .socket_operation("p3", "tcp-connect", &peer_address)
        .await?;
    assert_denied(&before, "connect before the A lookup");

    // An MX answer links nothing.
    let mx = networking.dns_resolve("db.test", "mx").await?;
    assert_eq!(mx, Ok(vec!["300 10 mail.db.test".to_string()]));
    let after_mx = networking
        .socket_operation("p3", "tcp-connect", &peer_address)
        .await?;
    assert_denied(&after_mx, "connect after the MX lookup");

    let a = networking.dns_resolve("db.test", "a").await?;
    assert_eq!(a, Ok(vec!["300 127.0.0.1".to_string()]));
    let txt = networking.dns_resolve("db.test", "txt").await?;
    assert_eq!(txt, Ok(vec!["300 v=spf1 -all".to_string()]));
    let missing = networking.dns_resolve("missing.test", "a").await?;
    assert_guest_error(
        &missing,
        |error| normalized_error_contains(error, "namenotfound"),
        "NXDOMAIN must fail with name-not-found",
    );
    let ungranted = networking.dns_resolve("other.test", "a").await?;
    assert_guest_error(
        &ungranted,
        |error| normalized_error_contains(error, "accessdenied"),
        "a lookup without a grant must fail with access-denied",
    );
    for api in ["p2", "p3"] {
        let linked = networking
            .socket_operation(api, "tcp-connect", &peer_address)
            .await?;
        assert_eq!(
            linked,
            Ok("connected".to_string()),
            "{api} connect after the A lookup"
        );
    }

    let expected_queries = HashMap::from([
        (("db.test".to_string(), RecordType::MX), 1),
        (("db.test".to_string(), RecordType::A), 1),
        (("db.test".to_string(), RecordType::TXT), 1),
        (("missing.test".to_string(), RecordType::A), 1),
    ]);
    assert_eq!(dns.queries(), expected_queries);

    // Replay returns every recorded answer, the negative ones too, without a query, and the A
    // answer links again.
    executor.simulated_crash(&worker).await?;
    let after_crash = networking
        .socket_operation("p3", "tcp-connect", &peer_address)
        .await?;
    assert_eq!(
        after_crash,
        Ok("connected".to_string()),
        "connect after the crash"
    );
    assert_eq!(dns.queries(), expected_queries);
    assert_eq!(peer.accepted(), 3);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

/// An A answer that the guest drops unread links nothing, live and after a restart; the same
/// answer, once read, links.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_discarded_a_answer_links_nothing_live_or_on_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let dns = DnsPeer::start().await?;
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = start_dns_executor(deps, last_unique_id, &dns, None, true).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let peer_address = peer.address.to_string();
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &["db.test".to_string()],
    )
    .await?;
    let agent = agent_key!("Networking", "dns-discarded");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };
    let cancel = executor
        .invoke_and_await_typed::<PromiseId>(&component, &agent, "create_promise", data_value!())
        .await?;

    // The lookup's End is recorded, but its completion stays unpublished until the guest has
    // dropped the lookup, so the guest discards an answer that the host call returned.
    let mut end = executor.gate_next_call_end(&worker.agent_id, true).await;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let params = || data_value!("db.test", cancel);
    executor
        .invoke_agent_with_key(&component, &agent, &key, "dns_discard_a", params())
        .await?;
    within(GATE_TIMEOUT, "the End gate of the lookup", end.entered()).await?;
    let lookup_start = end.start_index();
    executor
        .complete_promise(&context.default_environment_id, &cancel, vec![1])
        .await?;
    output
        .wait_for_stdout("dns lookup discarded\n", GATE_TIMEOUT)
        .await?;
    drop(end);
    let pending = executor
        .invoke_and_await_typed_with_key::<bool>(
            &component,
            &agent,
            &key,
            "dns_discard_a",
            params(),
        )
        .await?;
    assert!(pending, "the guest must not have read the answer");

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let lookup = oplog.call(lookup_start);
    assert_eq!(lookup.ends.len(), 1);
    assert_eq!(lookup.discards.len(), 1);
    assert_eq!(lookup.deliveries.len(), 0);
    assert_eq!(
        dns.queries(),
        HashMap::from([(("db.test".to_string(), RecordType::A), 1)])
    );

    for api in ["p2", "p3"] {
        let connect = networking
            .socket_operation(api, "tcp-connect", &peer_address)
            .await?;
        assert_denied(
            &connect,
            &format!("{api} connect after the discarded lookup"),
        );
    }
    executor.simulated_crash(&worker).await?;
    let replayed = networking
        .socket_operation("p3", "tcp-connect", &peer_address)
        .await?;
    assert_denied(&replayed, "connect after replaying the discarded lookup");

    // The same answer, once the guest reads it, links the address.
    let a = networking.dns_resolve("db.test", "a").await?;
    assert_eq!(a, Ok(vec!["300 127.0.0.1".to_string()]));
    let linked = networking
        .socket_operation("p3", "tcp-connect", &peer_address)
        .await?;
    assert_eq!(linked, Ok("connected".to_string()));
    assert_eq!(peer.accepted(), 1);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

/// A crash after the guest received an A answer, and before its connect started, recovers with
/// the link: the recovery replays the delivered lookup and continues live at the open promise
/// wait, and the connect that follows matches the hostname grant through the link.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_crash_between_a_delivered_answer_and_the_connect_keeps_the_link(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let dns = DnsPeer::start().await?;
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = start_dns_executor(deps, last_unique_id, &dns, None, true).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let peer_address = peer.address.to_string();
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &["db.test".to_string()],
    )
    .await?;
    let agent = agent_key!("Networking", "dns-crash-before-connect");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let proceed = executor
        .invoke_and_await_typed::<PromiseId>(&component, &agent, "create_promise", data_value!())
        .await?;

    let delivered = async || -> anyhow::Result<usize> {
        Ok(executor
            .get_oplog(&worker, OplogIndex::INITIAL)
            .await?
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::CompletionDelivered(_)))
            .count())
    };
    let delivered_before = delivered().await?;

    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    let key = IdempotencyKey::fresh();
    let params = || data_value!("db.test", proceed, peer_address);
    executor
        .invoke_agent_with_key(&component, &agent, &key, "dns_then_connect_p3", params())
        .await?;
    output
        .wait_for_stdout("dns answer received: 1\n", GATE_TIMEOUT)
        .await?;
    within(GATE_TIMEOUT, "the delivery of the DNS answer", async {
        loop {
            if delivered().await? > delivered_before {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(DELIVERY_POLL_INTERVAL).await;
        }
    })
    .await??;

    executor.simulated_crash(&worker).await?;
    executor
        .complete_promise(&component.environment_id, &proceed, vec![1])
        .await?;
    let connected = executor
        .invoke_and_await_typed_with_key::<Result<String, String>>(
            &component,
            &agent,
            &key,
            "dns_then_connect_p3",
            params(),
        )
        .await?;
    assert_eq!(connected, Ok("connected".to_string()));
    assert_eq!(peer.accepted(), 1);
    assert_eq!(
        dns.queries(),
        HashMap::from([(("db.test".to_string(), RecordType::A), 1)])
    );
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

/// A revert folds the retained history from storage, where every lookup payload is external
/// here: it loads the A answer, which links, and keeps the link for the connect after it.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_revert_keeps_the_link_of_an_external_a_answer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let dns = DnsPeer::start().await?;
    let dns_address = dns.address;
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = ScopeCardTest::start_with(deps, TestContext::new(last_unique_id), |overrides| {
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.agent_sockets.dns_servers = vec![dns_address];
                config.oplog.max_payload_size = 1;
            })),
            ..overrides
        }
        .with_agent_sockets()
    })
    .await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let peer_address = peer.address.to_string();
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &["db.test".to_string()],
    )
    .await?;
    let agent = agent_key!("Networking", "dns-revert-external");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    let a = networking.dns_resolve("db.test", "a").await?;
    assert_eq!(a, Ok(vec!["300 127.0.0.1".to_string()]));
    let kept = executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?
        .last_index_of(|_| true)
        .expect("the agent has an oplog");
    // A TXT answer after the cut links nothing, and the revert drops it.
    let txt = networking.dns_resolve("db.test", "txt").await?;
    assert!(txt.is_ok(), "the TXT lookup, got {txt:?}");

    executor
        .revert(
            &worker,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: kept,
            }),
        )
        .await?;
    let connected = networking
        .socket_operation("p3", "tcp-connect", &peer_address)
        .await?;
    assert_eq!(connected, Ok("connected".to_string()));
    assert_eq!(peer.accepted(), 1);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

/// An AAAA answer links its addresses to the queried name, as an A answer does, and the A answer
/// of an alias links to the alias, not to the name the alias points to. Each record type reaches
/// the guest with its fields, and an existing name without records of the type is `no-data`.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn aaaa_and_alias_answers_link_the_queried_name_and_record_types_convert(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let dns = DnsPeer::start().await?;
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = start_dns_executor(deps, last_unique_id, &dns, None, true).await?;
    let ipv4_peer = CountingPeer::start("127.0.0.1:0").await?;
    let ipv6_peer = CountingPeer::start("[::1]:0").await?;
    let ipv4_address = ipv4_peer.address.to_string();
    let ipv6_address = ipv6_peer.address.to_string();
    // `db.test` is not granted, so only a link to `alias.test` reaches `127.0.0.1`.
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &[
            "v6.test".to_string(),
            "alias.test".to_string(),
            "records.test".to_string(),
        ],
    )
    .await?;
    let agent = agent_key!("Networking", "dns-record-types");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };
    let connect = async |address: &str| {
        networking
            .socket_operation("p3", "tcp-connect", address)
            .await
    };

    assert_denied(
        &connect(&ipv6_address).await?,
        "connect before the AAAA lookup",
    );
    assert_denied(
        &connect(&ipv4_address).await?,
        "connect before the alias lookup",
    );

    let no_data = networking.dns_resolve("v6.test", "a").await?;
    assert_guest_error(
        &no_data,
        |error| normalized_error_contains(error, "nodata"),
        "an existing name without A records must fail with no-data",
    );
    let aaaa = networking.dns_resolve("v6.test", "aaaa").await?;
    assert_eq!(aaaa, Ok(vec!["300 ::1".to_string()]));
    assert_eq!(connect(&ipv6_address).await?, Ok("connected".to_string()));
    assert_denied(
        &connect(&ipv4_address).await?,
        "connect to 127.0.0.1 after the AAAA lookup of v6.test",
    );

    // The CNAME record that leads from the alias to `db.test` is not part of the A answer.
    let alias = networking.dns_resolve("alias.test", "a").await?;
    assert_eq!(alias, Ok(vec!["300 127.0.0.1".to_string()]));
    assert_eq!(connect(&ipv4_address).await?, Ok("connected".to_string()));
    let cname = networking.dns_resolve("alias.test", "cname").await?;
    assert_eq!(cname, Ok(vec!["300 db.test".to_string()]));

    let mut converted = Vec::new();
    for record_type in ["srv", "caa", "soa", "naptr"] {
        converted.push(networking.dns_resolve("records.test", record_type).await?);
    }
    assert_eq!(
        converted,
        vec![
            Ok(vec!["300 10 5 8080 db.test".to_string()]),
            Ok(vec!["300 true issue ca.test".to_string()]),
            Ok(vec![
                "300 ns.test admin.test 2026111801 3600 600 86400 60".to_string()
            ]),
            Ok(vec![
                "300 100 10 S SIP+D2U  _sip._udp.records.test".to_string()
            ]),
        ]
    );

    let expected_queries = HashMap::from([
        (("v6.test".to_string(), RecordType::A), 1),
        (("v6.test".to_string(), RecordType::AAAA), 1),
        (("alias.test".to_string(), RecordType::A), 1),
        (("alias.test".to_string(), RecordType::CNAME), 1),
        (("records.test".to_string(), RecordType::SRV), 1),
        (("records.test".to_string(), RecordType::CAA), 1),
        (("records.test".to_string(), RecordType::SOA), 1),
        (("records.test".to_string(), RecordType::NAPTR), 1),
    ]);
    assert_eq!(dns.queries(), expected_queries);

    // Replay links both answers again without a query.
    executor.simulated_crash(&worker).await?;
    assert_eq!(connect(&ipv6_address).await?, Ok("connected".to_string()));
    assert_eq!(connect(&ipv4_address).await?, Ok("connected".to_string()));
    assert_eq!(dns.queries(), expected_queries);
    assert_eq!((ipv4_peer.accepted(), ipv6_peer.accepted()), (2, 2));
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

/// A server failure retries under the retry policy until the server answers, and the guest gets
/// the answer; replay returns it without a query.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn a_server_failure_retries_until_the_server_answers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let dns = DnsPeer::start().await?;
    let retry = RetryConfig {
        max_attempts: 1000,
        min_delay: Duration::from_millis(20),
        max_delay: Duration::from_millis(20),
        multiplier: 1.0,
        max_jitter_factor: None,
    };
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = start_dns_executor(deps, last_unique_id, &dns, Some(retry), true).await?;
    let peer = CountingPeer::start("127.0.0.1:0").await?;
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &["flaky.test".to_string()],
    )
    .await?;
    let agent = agent_key!("Networking", "dns-retry");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };
    let retries = || async {
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        Ok::<_, anyhow::Error>(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
        )
    };

    // One resolver lookup sends a few queries at most, so ten failed queries mean the lookup was
    // retried.
    let flaky_queries = || {
        dns.queries()
            .get(&("flaky.test".to_string(), RecordType::A))
            .copied()
            .unwrap_or(0)
    };
    let lookup = networking.dns_resolve("flaky.test", "a");
    let heal = async {
        within(
            RETRY_QUERIES_TIMEOUT,
            "ten failed queries of flaky.test",
            async {
                while flaky_queries() < 10 {
                    tokio::time::sleep(QUERY_POLL_INTERVAL).await;
                }
            },
        )
        .await?;
        dns.heal();
        Ok::<_, anyhow::Error>(())
    };
    let (answer, healed) = tokio::join!(lookup, heal);
    healed?;
    assert_eq!(answer?, Ok(vec!["300 127.0.0.1".to_string()]));
    let queries = flaky_queries();
    let recorded_retries = retries().await?;
    assert!(recorded_retries > 0, "the oplog must record the retries");

    executor.simulated_crash(&worker).await?;
    let connect = networking
        .socket_operation("p3", "tcp-connect", &peer.address.to_string())
        .await?;
    assert_eq!(
        connect,
        Ok("connected".to_string()),
        "connect after the crash"
    );
    assert_eq!(
        dns.queries(),
        HashMap::from([(("flaky.test".to_string(), RecordType::A), queries)])
    );
    assert_eq!(retries().await?, recorded_retries);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

/// With agent sockets disabled, a lookup fails with `permanent-resolver-failure` and queries
/// nothing.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn lookups_fail_without_a_query_when_agent_sockets_are_disabled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let dns = DnsPeer::start().await?;
    let ScopeCardTest {
        context,
        authority,
        executor,
    } = start_dns_executor(deps, last_unique_id, &dns, None, false).await?;
    let component = networking_component(
        &executor,
        &context,
        host_api_tests,
        &["db.test".to_string()],
    )
    .await?;
    let agent = agent_key!("Networking", "dns-disabled");
    let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
    let networking = NetworkingAgent {
        executor: &executor,
        component: &component,
        agent: &agent,
    };

    let lookup = networking.dns_resolve("db.test", "a").await?;
    assert_guest_error(
        &lookup,
        |error| normalized_error_contains(error, "permanentresolverfailure"),
        "a lookup with agent sockets disabled must fail with permanent-resolver-failure",
    );
    assert_eq!(dns.queries(), HashMap::new());
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}
