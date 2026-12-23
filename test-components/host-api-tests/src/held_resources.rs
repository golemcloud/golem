//! A durable agent that keeps WASI host resources in its state across invocations, for the
//! runtime image recipe tests. Each `hold_*` method makes resources as an agent does and keeps
//! them; the test records and recreates them on the host.

use crate::golem_host_api::gated_host_bindings::golem::permissions::{derive, types, wallet};
use golem_rust::bindings::golem::agent::durable_streams;
use golem_rust::bindings::golem::agent::host::WasmRpc;
use golem_rust::bindings::golem::api::context::{
    InvocationContext, Span, current_context, start_span,
};
use golem_rust::bindings::golem::api::oplog::{GetOplog, SearchOplog};
use golem_rust::bindings::golem::rdbms::postgres::{
    DbColumnType as PgColumnType, DbConnection as PgConnection, DbResultStream as PgResultStream,
    DbTransaction as PgTransaction, DbValue as PgValue, LazyDbColumnType as PgLazyColumnType,
    LazyDbValue as PgLazyValue,
};
use golem_rust::bindings::golem::tool::host::ToolRpc;
use golem_rust::bindings::wasi::blobstore::blobstore;
use golem_rust::bindings::wasi::blobstore::container::Container;
use golem_rust::bindings::wasi::blobstore::types::{
    IncomingValue as BlobIncoming, OutgoingValue as BlobOutgoing,
};
use golem_rust::bindings::wasi::keyvalue::cache;
use golem_rust::bindings::wasi::keyvalue::eventual::{
    Bucket, IncomingValue as KvIncoming, OutgoingValue as KvOutgoing,
};
use golem_rust::quota::{QuotaToken, Reservation};
use golem_rust::retry::{
    CountBoxConfig, NamedRetryPolicy, PolicyNode, PredicateNode, RetryPolicy, RetryPolicyGuard,
    RetryPredicate, use_retry_policy,
};
use golem_rust::schema::wit::wire::PermissionCard;
use golem_rust::wasip3::filesystem::preopens as p3_preopens;
use golem_rust::wasip3::filesystem::types as p3_types;
use golem_rust::wasip3::http::{client as http_client, types as http_types};
use golem_rust::wasip3::wit_future;
use golem_rust::websocket::{WebSocketMessage, WebSocketReconstructionPolicy, WebsocketConnection};
use golem_rust::{SchemaValue, agent_definition, agent_implementation};
use std::cell::{Cell, RefCell};
use wasi::filesystem::types::{
    Descriptor, DescriptorFlags, DirectoryEntryStream, OpenFlags, PathFlags,
};
use wasi::io::poll::Pollable;
use wasi::io::streams::{Error as StreamFailure, InputStream, OutputStream, StreamError};
use wasi::sockets::ip_name_lookup::ResolveAddressStream;
use wasi::sockets::network::{IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, Network};
use wasi::sockets::tcp::TcpSocket;
use wasi::sockets::udp::{IncomingDatagramStream, OutgoingDatagramStream, UdpSocket};

fn error(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

fn stream_error(failure: StreamError) -> String {
    match failure {
        StreamError::LastOperationFailed(failure) => failure.to_debug_string(),
        StreamError::Closed => "closed".to_string(),
    }
}

fn loopback(port: u16) -> IpSocketAddress {
    IpSocketAddress::Ipv4(Ipv4SocketAddress {
        address: (127, 0, 0, 1),
        port,
    })
}

fn p3_loopback(port: u16) -> golem_rust::wasip3::sockets::types::IpSocketAddress {
    golem_rust::wasip3::sockets::types::IpSocketAddress::Ipv4(
        golem_rust::wasip3::sockets::types::Ipv4SocketAddress {
            address: (127, 0, 0, 1),
            port,
        },
    )
}

/// A resource the agent keeps. Streams and pollables come before what they belong to, so they
/// are dropped first.
#[allow(dead_code)]
enum Held {
    Pollable(Pollable),
    Input(InputStream),
    Output(OutputStream),
    Failure(StreamFailure),
    Entries(DirectoryEntryStream),
    Descriptor(Descriptor),
    Lookup(ResolveAddressStream),
    Incoming(IncomingDatagramStream),
    Outgoing(OutgoingDatagramStream),
    Tcp(TcpSocket),
    Udp(UdpSocket),
    Network(Network),
    TerminalInput(wasi::cli::terminal_input::TerminalInput),
    TerminalOutput(wasi::cli::terminal_output::TerminalOutput),
    P3Descriptor(p3_types::Descriptor),
    P3Tcp(golem_rust::wasip3::sockets::types::TcpSocket),
    P3Udp(golem_rust::wasip3::sockets::types::UdpSocket),
    OplogRead(GetOplog),
    OplogSearch(SearchOplog),
    AgentListing(golem_rust::GetAgents),
    PromiseResult(golem_rust::PromiseResult),
    Span(Span),
    Context(InvocationContext),
    RetryScope(RetryPolicyGuard),
    Reservation(Reservation),
    Quota(QuotaToken),
    Rpc(WasmRpc),
    ScopeCard(PermissionCard),
    PgStream(PgResultStream),
    PgTransaction(PgTransaction),
    PgLazy(PgLazyValue),
    /// A child of the kept lazy value, as its `get` gave it.
    PgLazyChild(PgLazyValue),
    /// A lazy array of one lazy array, and that child as its `get` gave it. No handle holds the
    /// child's own children.
    PgLazyNested(PgLazyValue),
    PgLazyNestedChild(PgLazyValue),
    /// A lazy value whose `get` the agent never called, so no handle holds its children.
    PgLazyInline(PgLazyValue),
    PgLazyType(PgLazyColumnType),
    /// The child of the kept lazy column type, as its `get` gave it.
    PgLazyTypeChild(PgLazyColumnType),
    /// One of two lazy values that name the same child, which no handle holds.
    PgShared(PgLazyValue),
    PgConnection(PgConnection),
    KvIncoming(KvIncoming),
    KvOutgoing(KvOutgoing),
    Bucket(Bucket),
    BlobIncoming(BlobIncoming),
    BlobOutgoing(BlobOutgoing),
    Container(Container),
    /// A cache vacancy and its key.
    Vacancy(String, cache::Vacancy),
    HttpFields(http_types::Fields),
    /// The headers of the kept response, which the guest cannot change.
    HttpHeaders(http_types::Fields),
    HttpOptions(http_types::RequestOptions),
    HttpResponse(http_types::Response),
    /// A websocket that reports a lost connection after a restart.
    WebsocketReport(WebsocketConnection),
    /// A websocket that reconnects after a restart.
    WebsocketReconnect(WebsocketConnection),
    StreamReader(durable_streams::DurableStreamReader),
    StreamWriter(durable_streams::DurableStreamWriter),
    ToolRpc(ToolRpc),
}

/// What `hold_golem` saw of the open span and the invocation context it keeps.
struct GolemMarks {
    span_started_at: (i64, u32),
    trace_id: String,
    span_id: String,
}

#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait HeldResources {
    fn new(name: String) -> Self;

    /// Keeps the root preopen, the directory `dir` and the file `dir/data.txt` with `content`,
    /// an input stream of the file from `skip`, an append stream of it, a pollable of the input
    /// stream, and a directory entry stream of `dir` that already gave one of its two entries.
    fn hold_files(&self, dir: String, content: String, skip: u64) -> Result<(), String>;
    /// Keeps a P2 TCP socket connected to `127.0.0.1:port` with its streams and their pollables.
    /// The socket has keep-alive and a receive buffer size set before the connect.
    fn hold_tcp(&self, port: u16) -> Result<(), String>;
    /// Writes one byte to a connection to `127.0.0.1:port`, whose peer resets it after it reads
    /// one byte, and reads from it until the read fails. Keeps the error and gives `true` when
    /// the read fails with one, and gives `false` when the stream ends instead, as it can off
    /// Linux.
    fn hold_reset_error(&self, port: u16) -> Result<bool, String>;
    /// Keeps a P2 UDP socket bound on `127.0.0.1` with a hop limit, streamed to
    /// `127.0.0.1:port`, with its datagram streams and their pollables. The outgoing stream
    /// keeps the permit of a `check-send`.
    fn hold_udp(&self, port: u16) -> Result<(), String>;
    /// Keeps a P2 lookup of `name` that already gave its first address, and its pollable.
    fn hold_lookup(&self, name: String) -> Result<(), String>;
    /// Keeps a pollable of a monotonic clock that is due in `ms` milliseconds.
    fn hold_timer(&self, ms: u64) -> Result<(), String>;
    /// Keeps stdin, stdout and stderr, the terminals when there are any, and the network.
    fn hold_stdio(&self) -> Result<(), String>;
    /// Keeps the P3 root preopen and a P3 descriptor of `path`, a P3 TCP socket bound on
    /// `127.0.0.1` with a hop limit, and a P3 UDP socket bound on `127.0.0.1`.
    async fn hold_p3(&self, path: String) -> Result<(), String>;
    /// How many resources the agent keeps.
    /// Keeps a read and a search of the agent's own oplog that each gave their first batch, a
    /// listing of the `HeldResources` agents that gave its first batch, the result handle of a
    /// new promise, an open span with an attribute, a finished span, the current invocation
    /// context, a retry policy scope, a quota token of `resource` with a reservation of 3, and
    /// an RPC client of the `HeldResources` agent `peer`.
    async fn hold_golem(&self, resource: String, peer: String) -> Result<(), String>;
    /// Uses what `hold_golem` keeps: calls `bump` on the peer through the kept RPC client, sets
    /// an attribute on the open span, and reserves 1 on the quota token. Gives whether the open
    /// span still starts when it started, whether the invocation context still has the trace
    /// and the span that it had, and the `kept` and `used` attributes that the invocation context
    /// gives before this call sets `used`.
    async fn use_held_golem(&self) -> Result<(bool, bool, Option<String>, Option<String>), String>;
    /// Counts the calls of `bump`, and gives the count.
    fn bump(&self) -> u32;
    /// The count of `bump` calls.
    fn bumps(&self) -> u32;
    /// Keeps the scope card that the caller lends to this invocation, and gives whether a scope
    /// card derived from it is permitted during this invocation.
    async fn hold_lent_scope_card(&self) -> Result<bool, String>;
    /// Whether a scope card derived from the kept lent scope card is permitted.
    async fn derive_from_held_scope_card(&self) -> Result<bool, String>;
    /// Keeps a key-value bucket, an incoming value of a key set to `value`, an outgoing value
    /// with `value` as its body, a blob container, an incoming value of an object with `value`,
    /// an outgoing blob value with `value`, a Postgres connection to `postgres`, a result stream
    /// of a three-row query that gave its first batch, a committed transaction, a lazy value
    /// of an array of two text values, and the handles of its two children that its `get` gives.
    /// It also keeps a lazy array of an array of two texts with the handle of its child that its
    /// `get` gives, a lazy array whose `get` it never calls, and a lazy column type of an array of
    /// arrays of text with the handle of its child that its `get` gives.
    async fn hold_storage(&self, postgres: String, value: Vec<u8>) -> Result<(), String>;
    /// Uses what `hold_storage` keeps. Gives the outcome of the next read of the result stream
    /// (its error, or `rows` or `end`), the texts of the kept children of the lazy arrays, the
    /// texts of the array whose `get` was never called, the shape of the kept child column type,
    /// and the bodies of the key-value and the blob incoming values. Each `get` gives the guest
    /// handles of the entries that the parent names, so a read deletes the children it reads
    /// through; the read touches no child of the first lazy array.
    async fn use_held_storage(&self) -> Result<(String, Vec<String>, Vec<u8>, Vec<u8>), String>;
    /// Drops the kept handle of the first child of the lazy array, then reads the first child
    /// through the array's `get`, without retries. The array and the dropped handle shared the
    /// child's entry, so the read traps.
    fn drop_lazy_child_and_get(&self) -> Result<String, String>;
    /// Keeps the cache vacancies of the keys `available` and `filled`, which have no cached
    /// value, after it fills the vacancy of `filled` with `value`.
    async fn hold_vacancies(
        &self,
        available: String,
        filled: String,
        value: Vec<u8>,
    ) -> Result<(), String>;
    /// Fills the kept vacancy of `key` with `value`, without retries. The fill of a vacancy
    /// that was filled before traps.
    async fn fill_held_vacancy(&self, key: String, value: Vec<u8>) -> Result<(), String>;
    /// The cached value of `key`.
    async fn cached(&self, key: String) -> Result<Option<Vec<u8>>, String>;
    /// Rolls back the kept transaction, which `hold_storage` committed, and gives the error.
    async fn rollback_held_transaction(&self) -> Result<(), String>;
    /// Keeps two lazy arrays that name the same child: the second is made of the handle that the
    /// first one's `get` gives, so no handle holds the child.
    fn share_lazy_child(&self) -> Result<(), String>;
    /// Drops the second of the two lazy arrays that `share_lazy_child` keeps.
    fn release_shared_lazy_child(&self) -> Result<(), String>;
    /// Keeps mutable fields, request options, and the response of a POST with a body to
    /// `authority` with its headers, without reading the response body.
    async fn hold_http(&self, authority: String) -> Result<(), String>;
    /// Uses what `hold_http` keeps. Gives the entries of the mutable fields after an append,
    /// whether the response headers refuse an append, the connect timeout of the options, and the
    /// status and body of the response.
    async fn use_held_http(&self) -> Result<(Vec<String>, bool, Option<u64>, u16, String), String>;
    /// Keeps two websockets to `url`: one that reports a lost connection and one that reconnects.
    async fn hold_websockets(&self, url: String) -> Result<(), String>;
    /// Sends `text` on each kept websocket and gives each outcome.
    async fn use_held_websockets(&self, text: String) -> (String, String);
    /// Keeps a durable stream reader and writer of `url`, and a tool RPC of `tool`.
    async fn hold_streams_and_tools(&self, url: String, tool: String) -> Result<(), String>;
    fn held(&self) -> u32;
    /// Reads up to `len` bytes from the input stream at `index` of the ones the agent keeps. A
    /// failed read gives the debug string of its error, or `closed`.
    fn read_held_input(&self, index: u32, len: u64) -> Result<String, String>;
    /// Reads the entries that the first directory entry stream that the agent keeps did not give
    /// yet, and gives their names.
    fn read_held_entries(&self) -> Result<Vec<String>, String>;
    /// Writes `data` to the output stream at `index` of the ones the agent keeps and flushes it.
    /// A failed write gives the debug string of its error, or `closed`.
    fn write_held_output(&self, index: u32, data: String) -> Result<(), String>;
    /// Whether each pollable that the agent keeps is ready.
    fn held_pollables_ready(&self) -> Vec<bool>;
}

pub struct HeldResourcesImpl {
    held: RefCell<Vec<Held>>,
    marks: RefCell<Option<GolemMarks>>,
    bumps: Cell<u32>,
}

impl HeldResourcesImpl {
    fn keep(&self, held: Held) {
        self.held.borrow_mut().push(held);
    }
}

/// A retry scope in which a failed operation is not retried.
fn no_retries() -> RetryPolicyGuard {
    use_retry_policy(NamedRetryPolicy {
        name: "no-retries".to_string(),
        priority: 10,
        predicate: RetryPredicate {
            nodes: vec![PredicateNode::PredTrue],
        },
        policy: RetryPolicy {
            nodes: vec![
                PolicyNode::CountBox(CountBoxConfig {
                    max_retries: 0,
                    inner: 1,
                }),
                PolicyNode::Periodic(1_000_000_000),
            ],
        },
    })
}

async fn vacancy(key: String) -> Result<cache::Vacancy, String> {
    match cache::get_or_set(key)
        .await
        .get()
        .await
        .map_err(|error| error.trace())?
    {
        cache::GetOrSetEntry::Vacant(vacancy) => Ok(vacancy),
        cache::GetOrSetEntry::Occupied(_) => Err("the cache entry is occupied".to_string()),
    }
}

async fn fill(vacancy: &cache::Vacancy, value: &[u8]) -> Result<(), String> {
    vacancy
        .vacancy_fill(None)
        .await
        .outgoing_value_write_body_sync(value)
        .map_err(|error| error.trace())
}

fn root() -> Result<Descriptor, String> {
    wasi::filesystem::preopens::get_directories()
        .into_iter()
        .map(|(descriptor, _)| descriptor)
        .next()
        .ok_or_else(|| "no preopened directory".to_string())
}

#[agent_implementation]
impl HeldResources for HeldResourcesImpl {
    fn new(_name: String) -> Self {
        Self {
            held: RefCell::new(Vec::new()),
            marks: RefCell::new(None),
            bumps: Cell::new(0),
        }
    }

    fn hold_files(&self, dir: String, content: String, skip: u64) -> Result<(), String> {
        let root = root()?;
        root.create_directory_at(&dir).map_err(error)?;
        let directory = root
            .open_at(
                PathFlags::empty(),
                &dir,
                OpenFlags::DIRECTORY,
                DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY,
            )
            .map_err(error)?;
        let file = directory
            .open_at(
                PathFlags::empty(),
                "data.txt",
                OpenFlags::CREATE,
                DescriptorFlags::READ | DescriptorFlags::WRITE,
            )
            .map_err(error)?;
        file.write(content.as_bytes(), 0).map_err(error)?;
        directory
            .open_at(
                PathFlags::empty(),
                "other.txt",
                OpenFlags::CREATE,
                DescriptorFlags::WRITE,
            )
            .map_err(error)?;
        let input = file.read_via_stream(skip).map_err(error)?;
        let output = file.append_via_stream().map_err(error)?;
        let pollable = input.subscribe();
        let entries = directory.read_directory().map_err(error)?;
        entries.read_directory_entry().map_err(error)?;
        self.keep(Held::Pollable(pollable));
        self.keep(Held::Input(input));
        self.keep(Held::Output(output));
        self.keep(Held::Entries(entries));
        self.keep(Held::Descriptor(file));
        self.keep(Held::Descriptor(directory));
        self.keep(Held::Descriptor(root));
        Ok(())
    }

    fn hold_tcp(&self, port: u16) -> Result<(), String> {
        let network = wasi::sockets::instance_network::instance_network();
        let socket = wasi::sockets::tcp_create_socket::create_tcp_socket(IpAddressFamily::Ipv4)
            .map_err(error)?;
        socket.set_keep_alive_enabled(true).map_err(error)?;
        socket.set_receive_buffer_size(16384).map_err(error)?;
        socket
            .start_connect(&network, loopback(port))
            .map_err(error)?;
        socket.subscribe().block();
        let (input, output) = socket.finish_connect().map_err(error)?;
        self.keep(Held::Pollable(input.subscribe()));
        self.keep(Held::Pollable(output.subscribe()));
        self.keep(Held::Pollable(socket.subscribe()));
        self.keep(Held::Input(input));
        self.keep(Held::Output(output));
        self.keep(Held::Tcp(socket));
        Ok(())
    }

    fn hold_reset_error(&self, port: u16) -> Result<bool, String> {
        let network = wasi::sockets::instance_network::instance_network();
        let socket = wasi::sockets::tcp_create_socket::create_tcp_socket(IpAddressFamily::Ipv4)
            .map_err(error)?;
        socket
            .start_connect(&network, loopback(port))
            .map_err(error)?;
        socket.subscribe().block();
        let (input, output) = socket.finish_connect().map_err(error)?;
        output.blocking_write_and_flush(b"x").map_err(error)?;
        loop {
            match input.blocking_read(1) {
                Err(StreamError::LastOperationFailed(failure)) => {
                    self.keep(Held::Failure(failure));
                    return Ok(true);
                }
                Err(StreamError::Closed) => return Ok(false),
                Ok(bytes) if bytes.is_empty() => continue,
                other => return Err(format!("a read of a reset connection gave {other:?}")),
            }
        }
    }

    fn hold_udp(&self, port: u16) -> Result<(), String> {
        let network = wasi::sockets::instance_network::instance_network();
        let socket = wasi::sockets::udp_create_socket::create_udp_socket(IpAddressFamily::Ipv4)
            .map_err(error)?;
        socket.set_unicast_hop_limit(9).map_err(error)?;
        socket.start_bind(&network, loopback(0)).map_err(error)?;
        socket.subscribe().block();
        socket.finish_bind().map_err(error)?;
        let (incoming, outgoing) = socket.stream(Some(loopback(port))).map_err(error)?;
        outgoing.subscribe().block();
        if outgoing.check_send().map_err(error)? == 0 {
            return Err("check-send permits no datagram".to_string());
        }
        self.keep(Held::Pollable(incoming.subscribe()));
        self.keep(Held::Pollable(outgoing.subscribe()));
        self.keep(Held::Incoming(incoming));
        self.keep(Held::Outgoing(outgoing));
        self.keep(Held::Udp(socket));
        Ok(())
    }

    fn hold_lookup(&self, name: String) -> Result<(), String> {
        let network = wasi::sockets::instance_network::instance_network();
        let lookup =
            wasi::sockets::ip_name_lookup::resolve_addresses(&network, &name).map_err(error)?;
        lookup.subscribe().block();
        lookup.resolve_next_address().map_err(error)?;
        self.keep(Held::Pollable(lookup.subscribe()));
        self.keep(Held::Lookup(lookup));
        Ok(())
    }

    fn hold_timer(&self, ms: u64) -> Result<(), String> {
        self.keep(Held::Pollable(
            wasi::clocks::monotonic_clock::subscribe_duration(ms * 1_000_000),
        ));
        Ok(())
    }

    fn hold_stdio(&self) -> Result<(), String> {
        self.keep(Held::Input(wasi::cli::stdin::get_stdin()));
        self.keep(Held::Output(wasi::cli::stdout::get_stdout()));
        self.keep(Held::Output(wasi::cli::stderr::get_stderr()));
        if let Some(terminal) = wasi::cli::terminal_stdin::get_terminal_stdin() {
            self.keep(Held::TerminalInput(terminal));
        }
        if let Some(terminal) = wasi::cli::terminal_stdout::get_terminal_stdout() {
            self.keep(Held::TerminalOutput(terminal));
        }
        self.keep(Held::Network(
            wasi::sockets::instance_network::instance_network(),
        ));
        Ok(())
    }

    async fn hold_p3(&self, path: String) -> Result<(), String> {
        use golem_rust::wasip3::sockets::types::{
            IpAddressFamily as P3Family, TcpSocket as P3Tcp, UdpSocket as P3Udp,
        };

        let (root, _) = p3_preopens::get_directories()
            .into_iter()
            .next()
            .ok_or("no P3 preopened directory")?;
        let file = root
            .open_at(
                p3_types::PathFlags::empty(),
                path.trim_start_matches('/').to_string(),
                p3_types::OpenFlags::CREATE,
                p3_types::DescriptorFlags::READ | p3_types::DescriptorFlags::WRITE,
            )
            .await
            .map_err(error)?;
        let tcp = P3Tcp::create(P3Family::Ipv4).map_err(error)?;
        tcp.set_hop_limit(42).map_err(error)?;
        tcp.bind(p3_loopback(0)).map_err(error)?;
        let udp = P3Udp::create(P3Family::Ipv4).map_err(error)?;
        udp.bind(p3_loopback(0)).map_err(error)?;
        self.keep(Held::P3Descriptor(file));
        self.keep(Held::P3Descriptor(root));
        self.keep(Held::P3Tcp(tcp));
        self.keep(Held::P3Udp(udp));
        Ok(())
    }

    async fn hold_golem(&self, resource: String, peer: String) -> Result<(), String> {
        let agent_id = golem_rust::get_self_metadata()
            .await
            .map_err(error)?
            .agent_id;
        let read = GetOplog::new((&agent_id).into(), 1);
        read.get_next().await.map_err(error)?;
        let search = SearchOplog::new((&agent_id).into(), "hold");
        search.get_next().await.map_err(error)?;
        let listing = golem_rust::GetAgents::new("HeldResources", None, false);
        listing.get_next().await.map_err(error)?;
        let promise = golem_rust::get_promise(&golem_rust::create_promise().await);
        let span = start_span("held");
        span.set_attribute(
            "kept",
            &golem_rust::bindings::golem::api::context::AttributeValue::String("yes".to_string()),
        );
        let finished = start_span("finished");
        finished.finish();
        let context = current_context();
        let scope = use_retry_policy(NamedRetryPolicy {
            name: "held".to_string(),
            priority: 3,
            predicate: RetryPredicate {
                nodes: vec![PredicateNode::PredTrue],
            },
            policy: RetryPolicy {
                nodes: vec![
                    PolicyNode::CountBox(CountBoxConfig {
                        max_retries: 2,
                        inner: 1,
                    }),
                    PolicyNode::Periodic(1_000_000_000),
                ],
            },
        });
        let mut token = QuotaToken::new(&resource, 10);
        let reservation = token.reserve(3).await.map_err(error)?;
        let rpc = WasmRpc::upsert(
            "HeldResources".to_string(),
            golem_rust::encode_schema_value(&SchemaValue::Record {
                fields: vec![SchemaValue::String(peer)],
            })
            .map_err(error)?,
        )
        .await
        .map_err(error)?;
        rpc.invoke_and_await(
            "bump".to_string(),
            golem_rust::encode_schema_value(&SchemaValue::Record { fields: vec![] })
                .map_err(error)?,
            None,
        )
        .await
        .map_err(error)?;
        // After the call, the live lease has earned credit that replay does not see.
        let child = token.split(3);
        token.merge(QuotaToken::new(&resource, 4));
        let started_at = span.started_at();
        *self.marks.borrow_mut() = Some(GolemMarks {
            span_started_at: (started_at.seconds, started_at.nanoseconds),
            trace_id: context.trace_id(),
            span_id: context.span_id(),
        });
        self.keep(Held::Rpc(rpc));
        self.keep(Held::Reservation(reservation));
        self.keep(Held::Quota(child));
        self.keep(Held::Quota(token));
        self.keep(Held::RetryScope(scope));
        self.keep(Held::Context(context));
        self.keep(Held::Span(finished));
        self.keep(Held::Span(span));
        self.keep(Held::PromiseResult(promise));
        self.keep(Held::AgentListing(listing));
        self.keep(Held::OplogSearch(search));
        self.keep(Held::OplogRead(read));
        Ok(())
    }

    async fn use_held_golem(&self) -> Result<(bool, bool, Option<String>, Option<String>), String> {
        let index = self
            .held
            .borrow()
            .iter()
            .position(|held| matches!(held, Held::Rpc(_)))
            .ok_or("the agent keeps no RPC client")?;
        // The client leaves the list during the call, so no borrow lasts across the await.
        let Held::Rpc(rpc) = self.held.borrow_mut().remove(index) else {
            unreachable!("the position is of an RPC client")
        };
        let called = rpc
            .invoke_and_await(
                "bump".to_string(),
                golem_rust::encode_schema_value(&SchemaValue::Record { fields: vec![] })
                    .map_err(error)?,
                None,
            )
            .await
            .map_err(error);
        self.held.borrow_mut().insert(index, Held::Rpc(rpc));
        called?;
        let held = self.held.borrow();
        let marks = self.marks.borrow();
        let marks = marks.as_ref().ok_or("hold_golem did not run")?;
        // `hold_golem` keeps the finished span first and the open span last.
        let span = held
            .iter()
            .rev()
            .find_map(|held| match held {
                Held::Span(span) => Some(span),
                _ => None,
            })
            .ok_or("the agent keeps no span")?;
        let started_at = span.started_at();
        let context = held
            .iter()
            .find_map(|held| match held {
                Held::Context(context) => Some(context),
                _ => None,
            })
            .ok_or("the agent keeps no invocation context")?;
        let attribute = |key: &str| {
            context.get_attribute(key, true).map(|value| match value {
                golem_rust::bindings::golem::api::context::AttributeValue::String(value) => value,
            })
        };
        let kept = attribute("kept");
        let used = attribute("used");
        span.set_attribute(
            "used",
            &golem_rust::bindings::golem::api::context::AttributeValue::String("yes".to_string()),
        );
        let token = held
            .iter()
            .rev()
            .find_map(|held| match held {
                Held::Quota(token) => Some(token),
                _ => None,
            })
            .ok_or("the agent keeps no quota token")?;
        let _ = token.reserve(1).await.map_err(error)?;
        Ok((
            (started_at.seconds, started_at.nanoseconds) == marks.span_started_at,
            context.trace_id() == marks.trace_id && context.span_id() == marks.span_id,
            kept,
            used,
        ))
    }

    fn bump(&self) -> u32 {
        self.bumps.set(self.bumps.get() + 1);
        self.bumps.get()
    }

    fn bumps(&self) -> u32 {
        self.bumps.get()
    }

    async fn hold_lent_scope_card(&self) -> Result<bool, String> {
        let card = wallet::self_wallet()
            .await
            .into_iter()
            .find_map(|card| match card {
                types::WalletCard::Scope(card) => Some(card),
                _ => None,
            })
            .ok_or("the caller lends no scope card")?;
        let derivable =
            derive::derive_scope(vec![&card], Vec::new(), Vec::new(), Vec::new(), Vec::new())
                .await
                .is_ok();
        self.keep(Held::ScopeCard(card));
        Ok(derivable)
    }

    async fn derive_from_held_scope_card(&self) -> Result<bool, String> {
        let held = self.held.borrow();
        let card = held
            .iter()
            .find_map(|held| match held {
                Held::ScopeCard(card) => Some(card),
                _ => None,
            })
            .ok_or("the agent keeps no scope card")?;
        Ok(
            derive::derive_scope(vec![card], Vec::new(), Vec::new(), Vec::new(), Vec::new())
                .await
                .is_ok(),
        )
    }

    async fn hold_storage(&self, postgres: String, value: Vec<u8>) -> Result<(), String> {
        let bucket = Bucket::open_bucket("held").map_err(|error| error.trace())?;
        let outgoing = KvOutgoing::new_outgoing_value();
        outgoing
            .outgoing_value_write_body_sync(&value)
            .map_err(|error| error.trace())?;
        golem_rust::bindings::wasi::keyvalue::eventual::set(&bucket, "key".to_string(), &outgoing)
            .await
            .map_err(|error| error.trace())?;
        let incoming =
            golem_rust::bindings::wasi::keyvalue::eventual::get(&bucket, "key".to_string())
                .await
                .map_err(|error| error.trace())?
                .ok_or("the key has no value")?;

        let container = blobstore::create_container("held".to_string())
            .await
            .map_err(error)?;
        let blob_outgoing = BlobOutgoing::new_outgoing_value();
        let (mut writer, reader) = golem_rust::wit_stream::new::<u8>();
        blob_outgoing
            .outgoing_value_write_body(reader)
            .map_err(error)?;
        let remaining = writer.write_all(value.clone()).await;
        if !remaining.is_empty() {
            return Err("the host did not take the whole body".to_string());
        }
        drop(writer);
        container
            .write_data("object".to_string(), &blob_outgoing)
            .await
            .map_err(error)?;
        let last = (value.len() as u64)
            .checked_sub(1)
            .ok_or("the value is empty")?;
        let blob_incoming = container
            .get_data("object".to_string(), 0, last)
            .await
            .map_err(error)?;

        let connection = PgConnection::open(postgres).await.map_err(error)?;
        let stream = connection
            .query_stream(
                "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3".to_string(),
                vec![],
            )
            .await
            .map_err(error)?;
        stream.get_next().await.map_err(error)?;
        let transaction = connection.begin_transaction().await.map_err(error)?;
        transaction
            .query("SELECT 1".to_string(), vec![])
            .await
            .map_err(error)?;
        transaction.commit().await.map_err(error)?;
        let lazy = PgLazyValue::new(PgValue::Array(vec![
            PgLazyValue::new(PgValue::Text("first".to_string())),
            PgLazyValue::new(PgValue::Text("second".to_string())),
        ]));
        let nested = PgLazyValue::new(PgValue::Array(vec![PgLazyValue::new(PgValue::Array(
            vec![
                PgLazyValue::new(PgValue::Text("inner-a".to_string())),
                PgLazyValue::new(PgValue::Text("inner-b".to_string())),
            ],
        ))]));
        let PgValue::Array(nested_children) = nested.get() else {
            return Err("the nested lazy value is not an array".to_string());
        };
        self.keep(Held::PgLazyNested(nested));
        for child in nested_children {
            self.keep(Held::PgLazyNestedChild(child));
        }
        let inline = PgLazyValue::new(PgValue::Array(vec![PgLazyValue::new(PgValue::Text(
            "own".to_string(),
        ))]));
        let column_type = PgLazyColumnType::new(PgColumnType::Array(PgLazyColumnType::new(
            PgColumnType::Array(PgLazyColumnType::new(PgColumnType::Text)),
        )));
        let PgColumnType::Array(column_type_child) = column_type.get() else {
            return Err("the lazy column type is not an array".to_string());
        };
        self.keep(Held::PgLazyInline(inline));
        self.keep(Held::PgLazyType(column_type));
        self.keep(Held::PgLazyTypeChild(column_type_child));

        let PgValue::Array(children) = lazy.get() else {
            return Err("the lazy value is not an array".to_string());
        };
        self.keep(Held::PgLazy(lazy));
        for child in children {
            self.keep(Held::PgLazyChild(child));
        }
        self.keep(Held::PgTransaction(transaction));
        self.keep(Held::PgStream(stream));
        self.keep(Held::PgConnection(connection));
        self.keep(Held::BlobIncoming(blob_incoming));
        self.keep(Held::BlobOutgoing(blob_outgoing));
        self.keep(Held::Container(container));
        self.keep(Held::KvIncoming(incoming));
        self.keep(Held::KvOutgoing(outgoing));
        self.keep(Held::Bucket(bucket));
        Ok(())
    }

    async fn use_held_storage(&self) -> Result<(String, Vec<String>, Vec<u8>, Vec<u8>), String> {
        let index = self
            .held
            .borrow()
            .iter()
            .position(|held| matches!(held, Held::PgStream(_)))
            .ok_or("the agent keeps no result stream")?;
        // The stream leaves the list during the read, so no borrow lasts across the await.
        let Held::PgStream(stream) = self.held.borrow_mut().remove(index) else {
            unreachable!("the position is of a result stream")
        };
        let read = match stream.get_next().await {
            Ok(Some(_)) => "rows".to_string(),
            Ok(None) => "end".to_string(),
            Err(failure) => error(failure),
        };
        self.held.borrow_mut().insert(index, Held::PgStream(stream));
        let held = self.held.borrow();
        let texts = held
            .iter()
            .filter_map(|held| match held {
                Held::PgLazyChild(child) => Some(child),
                _ => None,
            })
            .chain(held.iter().filter_map(|held| match held {
                Held::PgLazyNestedChild(child) | Held::PgLazyInline(child) => Some(child),
                _ => None,
            }))
            .map(|child| render_value(child.get()))
            .chain(held.iter().filter_map(|held| match held {
                Held::PgLazyTypeChild(column_type) => {
                    Some(Ok(render_column_type(column_type.get())))
                }
                _ => None,
            }))
            .collect::<Result<Vec<_>, _>>()?;
        let kv = held
            .iter()
            .find_map(|held| match held {
                Held::KvIncoming(incoming) => Some(incoming),
                _ => None,
            })
            .ok_or("the agent keeps no key-value incoming value")?
            .incoming_value_consume_sync()
            .map_err(|error| error.trace())?;
        let blob = held
            .iter()
            .find_map(|held| match held {
                Held::BlobIncoming(incoming) => Some(incoming),
                _ => None,
            })
            .ok_or("the agent keeps no blob incoming value")?
            .incoming_value_consume_sync()
            .map_err(error)?;
        Ok((read, texts, kv, blob))
    }

    fn drop_lazy_child_and_get(&self) -> Result<String, String> {
        let _no_retries = no_retries();
        let index = self
            .held
            .borrow()
            .iter()
            .position(|held| matches!(held, Held::PgLazyChild(_)))
            .ok_or("the agent keeps no child of the lazy value")?;
        drop(self.held.borrow_mut().remove(index));
        let held = self.held.borrow();
        let lazy = held
            .iter()
            .find_map(|held| match held {
                Held::PgLazy(lazy) => Some(lazy),
                _ => None,
            })
            .ok_or("the agent keeps no lazy value")?;
        let PgValue::Array(children) = lazy.get() else {
            return Err("the lazy value is not an array".to_string());
        };
        let first = children.first().ok_or("the lazy array has no child")?;
        match first.get() {
            PgValue::Text(text) => Ok(text),
            other => Err(error(other)),
        }
    }

    async fn hold_vacancies(
        &self,
        available: String,
        filled: String,
        value: Vec<u8>,
    ) -> Result<(), String> {
        let available_vacancy = vacancy(available.clone()).await?;
        let filled_vacancy = vacancy(filled.clone()).await?;
        fill(&filled_vacancy, &value).await?;
        self.keep(Held::Vacancy(available, available_vacancy));
        self.keep(Held::Vacancy(filled, filled_vacancy));
        Ok(())
    }

    async fn fill_held_vacancy(&self, key: String, value: Vec<u8>) -> Result<(), String> {
        let _no_retries = no_retries();
        let index = self
            .held
            .borrow()
            .iter()
            .position(|held| matches!(held, Held::Vacancy(held_key, _) if *held_key == key))
            .ok_or("the agent keeps no vacancy of the key")?;
        // The vacancy leaves the list during the fill, so no borrow lasts across the await.
        let Held::Vacancy(key, vacancy) = self.held.borrow_mut().remove(index) else {
            unreachable!("the position is of a vacancy")
        };
        let filled = fill(&vacancy, &value).await;
        self.held
            .borrow_mut()
            .insert(index, Held::Vacancy(key, vacancy));
        filled
    }

    async fn cached(&self, key: String) -> Result<Option<Vec<u8>>, String> {
        cache::get(key)
            .await
            .get()
            .await
            .map_err(|error| error.trace())?
            .map(|incoming| {
                incoming
                    .incoming_value_consume_sync()
                    .map_err(|error| error.trace())
            })
            .transpose()
    }

    async fn rollback_held_transaction(&self) -> Result<(), String> {
        let index = self
            .held
            .borrow()
            .iter()
            .position(|held| matches!(held, Held::PgTransaction(_)))
            .ok_or("the agent keeps no transaction")?;
        // The transaction leaves the list during the rollback, so no borrow lasts across the await.
        let Held::PgTransaction(transaction) = self.held.borrow_mut().remove(index) else {
            unreachable!("the position is of a transaction")
        };
        let rolled_back = transaction.rollback().await.map_err(error);
        self.held
            .borrow_mut()
            .insert(index, Held::PgTransaction(transaction));
        rolled_back
    }

    fn share_lazy_child(&self) -> Result<(), String> {
        let first = PgLazyValue::new(PgValue::Array(vec![PgLazyValue::new(PgValue::Text(
            "shared".to_string(),
        ))]));
        let PgValue::Array(children) = first.get() else {
            return Err("the lazy value is not an array".to_string());
        };
        let second = PgLazyValue::new(PgValue::Array(children));
        self.keep(Held::PgShared(first));
        self.keep(Held::PgShared(second));
        Ok(())
    }

    fn release_shared_lazy_child(&self) -> Result<(), String> {
        let index = self
            .held
            .borrow()
            .iter()
            .rposition(|held| matches!(held, Held::PgShared(_)))
            .ok_or("the agent keeps no shared lazy value")?;
        drop(self.held.borrow_mut().remove(index));
        Ok(())
    }

    async fn hold_http(&self, authority: String) -> Result<(), String> {
        let fields = http_types::Fields::from_list(&[("x-kept".to_string(), b"first".to_vec())])
            .map_err(error)?;
        let options = http_types::RequestOptions::new();
        options
            .set_connect_timeout(Some(7_000_000_000))
            .map_err(error)?;
        let headers = http_types::Fields::from_list(&[]).map_err(error)?;
        let (mut body_writer, body_reader) = golem_rust::wasip3::wit_stream::new::<u8>();
        let (trailers_writer, trailers_reader) = wit_future::new::<
            Result<Option<http_types::Fields>, http_types::ErrorCode>,
        >(|| Ok(None));
        let (request, transmitted) =
            http_types::Request::new(headers, Some(body_reader), trailers_reader, None);
        request
            .set_method(&http_types::Method::Post)
            .map_err(error)?;
        request.set_path_with_query(Some("/held")).map_err(error)?;
        request
            .set_scheme(Some(&http_types::Scheme::Http))
            .map_err(error)?;
        request.set_authority(Some(&authority)).map_err(error)?;
        // The body ends and the trailers resolve during the send, so the host records the whole
        // request body before the invocation returns.
        let write_body = async move {
            let leftover = body_writer.write_all(b"held request".to_vec()).await;
            drop(body_writer);
            let _ = trailers_writer.write(Ok(None)).await;
            leftover.is_empty()
        };
        let (response, transmitted, written) = futures_concurrency::future::Join::join((
            http_client::send(request),
            transmitted,
            write_body,
        ))
        .await;
        if !written {
            return Err("the host did not take the whole request body".to_string());
        }
        let response = response.map_err(error)?;
        transmitted.map_err(error)?;
        self.keep(Held::HttpHeaders(response.get_headers()));
        self.keep(Held::HttpResponse(response));
        self.keep(Held::HttpOptions(options));
        self.keep(Held::HttpFields(fields));
        Ok(())
    }

    async fn use_held_http(&self) -> Result<(Vec<String>, bool, Option<u64>, u16, String), String> {
        let index = self
            .held
            .borrow()
            .iter()
            .position(|held| matches!(held, Held::HttpResponse(_)))
            .ok_or("the agent keeps no response")?;
        let Held::HttpResponse(response) = self.held.borrow_mut().remove(index) else {
            unreachable!("the position is of a response")
        };
        let status = response.get_status_code();
        let body = crate::raw_wasi_http::read_body(response).await;
        let held = self.held.borrow();
        let fields = held
            .iter()
            .find_map(|held| match held {
                Held::HttpFields(fields) => Some(fields),
                _ => None,
            })
            .ok_or("the agent keeps no fields")?;
        fields.append("x-kept", b"second").map_err(error)?;
        let entries = fields
            .copy_all()
            .into_iter()
            .map(|(name, value)| format!("{name}={}", String::from_utf8_lossy(&value)))
            .collect();
        let headers_refuse = held
            .iter()
            .find_map(|held| match held {
                Held::HttpHeaders(headers) => Some(headers),
                _ => None,
            })
            .ok_or("the agent keeps no response headers")?
            .append("x-added", b"no")
            .is_err();
        let connect_timeout = held
            .iter()
            .find_map(|held| match held {
                Held::HttpOptions(options) => Some(options),
                _ => None,
            })
            .ok_or("the agent keeps no request options")?
            .get_connect_timeout();
        Ok((
            entries,
            headers_refuse,
            connect_timeout,
            status,
            String::from_utf8(body).map_err(error)?,
        ))
    }

    async fn hold_websockets(&self, url: String) -> Result<(), String> {
        let report = WebsocketConnection::connect(
            &url,
            None,
            Some(WebSocketReconstructionPolicy::ReportConnectionLoss),
        )
        .await
        .map_err(error)?;
        let reconnect = WebsocketConnection::connect(
            &url,
            None,
            Some(WebSocketReconstructionPolicy::ReconnectAutomatically),
        )
        .await
        .map_err(error)?;
        self.keep(Held::WebsocketReport(report));
        self.keep(Held::WebsocketReconnect(reconnect));
        Ok(())
    }

    async fn use_held_websockets(&self, text: String) -> (String, String) {
        let held = self.held.borrow();
        let report = held.iter().find_map(|held| match held {
            Held::WebsocketReport(connection) => Some(connection),
            _ => None,
        });
        let reconnect = held.iter().find_map(|held| match held {
            Held::WebsocketReconnect(connection) => Some(connection),
            _ => None,
        });
        (
            send_text(report, &text).await,
            send_text(reconnect, &text).await,
        )
    }

    async fn hold_streams_and_tools(&self, url: String, tool: String) -> Result<(), String> {
        let reader = durable_streams::DurableStreamReader::open(
            durable_streams::DurableStreamReaderOptions {
                url: url.clone(),
                mode: durable_streams::DurableStreamMode::Json,
                timeout_ms: 30_000,
            },
            None,
        )
        .await;
        let writer = durable_streams::DurableStreamWriter::open(
            durable_streams::DurableStreamWriterOptions {
                url,
                content_type: "application/json".to_string(),
                producer_id: "held".to_string(),
                producer_epoch: 3,
                timeout_ms: 30_000,
            },
            None,
        )
        .await;
        self.keep(Held::StreamReader(reader));
        self.keep(Held::StreamWriter(writer));
        self.keep(Held::ToolRpc(ToolRpc::new(&tool)));
        Ok(())
    }

    fn held(&self) -> u32 {
        self.held.borrow().len() as u32
    }

    fn read_held_input(&self, index: u32, len: u64) -> Result<String, String> {
        let held = self.held.borrow();
        let input = held
            .iter()
            .filter_map(|held| match held {
                Held::Input(input) => Some(input),
                _ => None,
            })
            .nth(index as usize)
            .ok_or("the agent keeps no input stream at that index")?;
        let bytes = input.blocking_read(len).map_err(stream_error)?;
        String::from_utf8(bytes).map_err(error)
    }

    fn read_held_entries(&self) -> Result<Vec<String>, String> {
        let held = self.held.borrow();
        let entries = held
            .iter()
            .find_map(|held| match held {
                Held::Entries(entries) => Some(entries),
                _ => None,
            })
            .ok_or("the agent keeps no directory entry stream")?;
        let mut names = Vec::new();
        while let Some(entry) = entries.read_directory_entry().map_err(error)? {
            names.push(entry.name);
        }
        Ok(names)
    }

    fn write_held_output(&self, index: u32, data: String) -> Result<(), String> {
        let held = self.held.borrow();
        let output = held
            .iter()
            .filter_map(|held| match held {
                Held::Output(output) => Some(output),
                _ => None,
            })
            .nth(index as usize)
            .ok_or("the agent keeps no output stream at that index")?;
        output
            .blocking_write_and_flush(data.as_bytes())
            .map_err(stream_error)
    }

    fn held_pollables_ready(&self) -> Vec<bool> {
        self.held
            .borrow()
            .iter()
            .filter_map(|held| match held {
                Held::Pollable(pollable) => Some(pollable.ready()),
                _ => None,
            })
            .collect()
    }

    /// The agent keeps host resources, and only a runtime image holds them.
    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Err("HeldResources has no application snapshot".to_string())
    }

    async fn load_snapshot(
        _bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Err("HeldResources has no application snapshot".to_string())
    }
}

/// The texts of a lazy value: a text, or the texts of an array's children joined by `+`.
fn render_value(value: PgValue) -> Result<String, String> {
    match value {
        PgValue::Text(text) => Ok(text),
        PgValue::Array(children) => Ok(children
            .iter()
            .map(|child| render_value(child.get()))
            .collect::<Result<Vec<_>, _>>()?
            .join("+")),
        other => Err(error(other)),
    }
}

/// The shape of a lazy column type, such as `array(text)`.
fn render_column_type(column_type: PgColumnType) -> String {
    match column_type {
        PgColumnType::Text => "text".to_string(),
        PgColumnType::Array(child) => format!("array({})", render_column_type(child.get())),
        other => format!("{other:?}"),
    }
}

/// Sends `text` on `connection`, and gives the outcome.
async fn send_text(connection: Option<&WebsocketConnection>, text: &str) -> String {
    match connection {
        None => "not kept".to_string(),
        Some(connection) => match connection
            .send(&WebSocketMessage::Text(text.to_string()))
            .await
        {
            Ok(()) => "sent".to_string(),
            Err(failure) => error(failure),
        },
    }
}
