use golem_rust::agentic::{AgentStream, Cancelled, InvocationContext, Principal, spawn_local};
use golem_rust::bindings::golem::api::context::{
    AttributeValue, Span, current_context, start_span,
};
use golem_rust::durability::{Durability, DurableFunctionType};
use golem_rust::golem_agentic::golem::agent::host::{Datetime, WasmRpc};
use golem_rust::golem_agentic::golem::agent::invocation_context;
use golem_rust::quota::QuotaToken;
use golem_rust::retry::{
    CountBoxConfig, NamedRetryPolicy, PolicyNode, PredicateNode, RetryPolicy, RetryPredicate,
    get_retry_policies, remove_retry_policy, set_retry_policy,
};
use golem_rust::schema::wit::wire::InvocationOwner;
use golem_rust::{
    PromiseId, agent_client, agent_definition, agent_implementation, await_promise,
    complete_promise, create_promise, read_only,
};

use crate::invocation_context_probe::InvocationContextProbeClient;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// A concurrent agent by default. Its methods take `&self` and share one agent value, which
/// keeps its state in a `Cell` and a `RefCell`. Background work spawned with `spawn_local`
/// updates the same value.
/// A method-only client of `SharedTally`, whose awaited calls return RPC
/// errors instead of trapping.
#[agent_client]
pub trait SharedTallyReader {
    fn read_total(&self) -> u64;
}

#[agent_definition]
pub trait SharedTally {
    fn new(name: String) -> Self;

    /// Creates a promise that the other methods can wait for.
    async fn create_release(&self) -> PromiseId;

    async fn create_promise_with_progress(&self, cancel: Option<PromiseId>) -> Option<PromiseId>;

    async fn discover_agent_types_with_progress(
        &self,
        cancel: Option<PromiseId>,
        lookup: String,
        agent_id: golem_rust::AgentId,
    ) -> Option<Vec<String>>;

    async fn create_webhook_with_progress(
        &self,
        promise: PromiseId,
        cancel: Option<PromiseId>,
    ) -> Option<String>;

    /// Commits the oplog to one replica beside a sibling task that prints a line. Returns
    /// `false` when `cancel` completes first and the commit future is dropped.
    async fn commit_oplog_with_progress(&self, cancel: Option<PromiseId>) -> bool;

    /// Opens a reader of the oplog of `agent_id` from its first entry. Later calls of
    /// `read_oplog_batch` share it.
    async fn open_oplog_reader(&self, agent_id: golem_rust::AgentId);

    /// Reads the next batch of the reader that `open_oplog_reader` opened. Returns whether the
    /// batch starts with the agent's `create` entry, or `None` when `cancel` completes first and
    /// the read's future is dropped.
    async fn read_oplog_batch(&self, cancel: Option<PromiseId>) -> Option<bool>;

    /// Runs the permission import named by `import` beside a sibling task that prints a line.
    /// `card-id`, `inspect`, `derive` and `derive-scope` first read the wallet and use its
    /// template card. `revoke` and `install` first derive a concrete card from the wallet and
    /// then revoke it or install it on this agent. Returns `None` when `cancel` completes first
    /// and the import's future is dropped.
    async fn permission_import_with_progress(
        &self,
        cancel: Option<PromiseId>,
        import: String,
    ) -> Option<String>;

    async fn complete_promise_payload(&self, promise: PromiseId, data: Vec<u8>) -> bool;

    async fn promise_payload(&self, promise: PromiseId) -> Vec<u8>;

    async fn drop_pending_promise_completion(
        &self,
        promise: PromiseId,
        data: Vec<u8>,
        cancel: PromiseId,
    ) -> bool;

    async fn kv_prepare(&self, bucket: String, key: String, value: Vec<u8>);

    async fn kv_set(&self, bucket: String, key: String, value: Vec<u8>) -> Result<(), String>;

    async fn kv_set_many(
        &self,
        bucket: String,
        values: Vec<(String, Vec<u8>)>,
    ) -> Result<(), String>;

    async fn kv_delete(&self, bucket: String, key: String) -> Result<(), String>;

    async fn kv_delete_many(&self, bucket: String, keys: Vec<String>) -> Result<(), String>;

    async fn drop_pending_kv_delete(&self, during_start: bool, cancel: PromiseId) -> bool;

    async fn drop_pending_kv_delete_many(&self, during_start: bool, cancel: PromiseId) -> bool;

    async fn drop_pending_kv_set(&self, during_start: bool, cancel: PromiseId) -> bool;

    async fn drop_pending_kv_set_many(&self, during_start: bool, cancel: PromiseId) -> bool;

    async fn kv_exists(&self, bucket: String, key: String) -> Result<bool, String>;

    async fn drop_pending_kv_exists(&self, bucket: String, key: String, cancel: PromiseId) -> bool;

    async fn kv_get(&self, bucket: String, key: String) -> Result<Option<Vec<u8>>, String>;

    async fn cache_get(&self, key: String) -> Result<Option<Vec<u8>>, String>;

    async fn cache_exists(&self, key: String) -> Result<bool, String>;

    async fn cache_delete(&self, key: String) -> Result<(), String>;

    async fn drop_cache_delete(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool;

    async fn cache_get_or_set(&self, key: String) -> Result<Option<Vec<u8>>, String>;

    async fn cache_fill_after_release(
        &self,
        key: String,
        bytes: Vec<u8>,
        release: PromiseId,
    ) -> Result<(), String>;

    async fn cache_fill_held(
        &self,
        key: String,
        bytes: Vec<u8>,
        release: PromiseId,
    ) -> Result<(), String>;

    async fn drop_cache_vacancy_fill(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
        repeat: Option<PromiseId>,
    ) -> bool;

    async fn drop_cache_get_or_set(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool;

    async fn cache_set(
        &self,
        key: String,
        bytes: Vec<u8>,
        ttl_ms: Option<u32>,
    ) -> Result<(), String>;

    async fn cache_set_snapshot(
        &self,
        key: String,
        mutate: PromiseId,
        start: PromiseId,
    ) -> Result<(), String>;

    async fn drop_cache_set(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool;

    async fn cache_sibling(&self, release: PromiseId) -> u64;

    async fn websocket_connect_after_release(
        &self,
        url: String,
        release: PromiseId,
    ) -> Result<(), String>;

    async fn drop_pending_websocket_connect(
        &self,
        url: String,
        during_start: bool,
        cancel: PromiseId,
    ) -> bool;

    async fn reveal_secret_after_release(
        &self,
        secret: golem_rust::secrets::GuestSecretHandle,
        release: PromiseId,
    ) -> Result<String, String>;

    async fn drop_pending_secret_reveal(
        &self,
        secret: golem_rust::secrets::GuestSecretHandle,
        during_start: bool,
        cancel: PromiseId,
    ) -> bool;

    async fn reveal_nested_secret(
        &self,
        secret: golem_rust::secrets::GuestSecretHandle,
    ) -> Result<bool, String>;

    async fn drop_cache_get(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool;

    async fn drop_cache_exists(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool;

    async fn kv_get_keys(&self, bucket: String) -> Result<Vec<String>, String>;

    async fn drop_pending_kv_get_keys(&self, bucket: String, cancel: PromiseId) -> bool;

    async fn kv_get_many(
        &self,
        bucket: String,
        keys: Vec<String>,
    ) -> Result<Vec<Option<Vec<u8>>>, String>;

    async fn drop_pending_kv_get(&self, bucket: String, key: String, cancel: PromiseId) -> bool;

    async fn drop_pending_kv_get_many(
        &self,
        bucket: String,
        keys: Vec<String>,
        cancel: PromiseId,
    ) -> bool;

    async fn blob_container_exists(&self, name: String) -> bool;

    async fn blob_create_container(&self, name: String) -> bool;

    async fn blob_delete_container(&self, name: String) -> bool;

    async fn blob_copy_object(&self, name: String) -> bool;

    async fn blob_move_object(&self, name: String) -> bool;

    async fn blob_prepare_container(&self, name: String);

    async fn blob_get_container(&self, name: String) -> bool;

    async fn blob_has_object(&self, name: String, object: String) -> bool;

    async fn blob_object_info(&self, name: String, object: String) -> bool;

    async fn blob_get_data(&self, name: String, object: String) -> bool;

    async fn blob_check_object(&self, name: String, object: String) -> bool;

    async fn blob_clear(&self, name: String) -> bool;

    async fn blob_delete_object(&self, name: String) -> bool;

    async fn blob_delete_objects(&self, name: String) -> bool;

    async fn blob_write_data(&self, name: String) -> bool;

    async fn blob_is_empty(&self, name: String) -> bool;

    async fn blob_list_objects(&self, name: String) -> bool;

    async fn blob_list_snapshot_checks(&self, name: String) -> bool;

    async fn drop_pending_blob_call(
        &self,
        operation: String,
        name: String,
        cancel: PromiseId,
    ) -> bool;

    /// Holds one quota unit until a sibling invocation completes the promise.
    async fn hold_quota(&self, resource: String, release: PromiseId, share_token: bool);

    /// Reserves and consumes one unit, using the holder's token when no resource is supplied.
    async fn take_quota(&self, resource: Option<String>);

    /// Drops a pending reserve when the promise completes; returns whether reserve won.
    async fn drop_pending_quota(&self, resource: String, cancel: PromiseId) -> bool;

    /// Reserves two units and drops a pending commit of one when the promise completes.
    async fn drop_pending_quota_commit(&self, resource: String, cancel: PromiseId) -> bool;

    async fn commit_quota(&self, resource: String, reserved: u64, used: u64);

    /// Reserves, drops the token that funded the reservation, then commits the reservation.
    async fn commit_quota_after_dropping_its_token(
        &self,
        resource: String,
        reserved: u64,
        used: u64,
    );

    async fn commit_shared_quota(&self, resource: String);

    fn split_shared_quota(&self) -> bool;

    async fn release_quota_holder(&self, release: PromiseId) -> bool;

    fn split_and_merge_quota(&self) -> (QuotaToken, QuotaToken, QuotaToken);

    /// Moves equal-valued tokens through local host streams, optionally observing one RPC twice.
    async fn local_quota_transfers(&self, source: Option<String>) -> Vec<QuotaToken>;

    /// Waits for `release` when it is given, then adds `amount` and returns the new total.
    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64;

    /// Spawns background work and returns at once. The background work waits for `release`,
    /// then adds `amount`.
    async fn add_in_background(&self, release: PromiseId, amount: u64) -> String;

    /// Waits for `release` when it is given, then adds `amount`. Returns what the host
    /// attributes to this call after the wait: `<invocation id> <original caller>`, where the
    /// invocation id is `<agent uuid>.<id>`.
    async fn observe_when_released(&self, release: Option<PromiseId>, amount: u64) -> String;

    /// Returns what the host attributes to this call, in the form of `observe_when_released`,
    /// and whether the wallet lists a scope card lent to the call:
    /// `<invocation id> <original caller> scope=<yes|no>`.
    async fn observe_scope(&self) -> String;

    /// Waits `secs` seconds on a durable timer, then adds `amount` and returns the new total.
    async fn add_after_sleep(&self, secs: u64, amount: u64) -> u64;

    /// Waits for `release` when it is given, then panics, which traps the agent.
    async fn trap_when_released(&self, release: Option<PromiseId>) -> u64;

    /// Writes `lines` numbered lines to stderr and returns `lines`.
    fn write_stderr(&self, lines: u32) -> u32;

    /// Starts a span named `held`, keeps it in the agent value, then waits for `release` and
    /// returns the span's ID.
    async fn hold_span_until_released(&self, release: PromiseId) -> String;

    /// Sets the attribute `value` on the span that `hold_span_until_released` keeps, and
    /// finishes it. Returns whether a span was kept.
    fn finish_held_span(&self, value: String) -> bool;

    /// Sends a `POST` to `url` and reads the response, then adds `amount` and returns the new
    /// total.
    async fn add_after_http(&self, url: String, amount: u64) -> u64;

    /// Sends `n` `POST`s to `url` one after another, reads each response, and returns their
    /// status codes in order. Each request carries the same `idempotency-key` header, so two
    /// runs send the same requests.
    async fn post_each(&self, url: String, n: u64) -> Vec<u16>;

    /// Reads `input` to its end, then adds the sum of its items and returns the new total.
    async fn add_stream(&self, input: AgentStream<u64>) -> u64;

    /// Returns a stream at once. Its producer waits for `release` when it is given, writes
    /// `1..=n` and closes the stream, then adds `n`.
    fn count_to(&self, release: Option<PromiseId>, n: u64) -> AgentStream<u64>;

    /// Runs `count_to(None, n)` beside a task that waits for the cancel request of this
    /// invocation and for nothing else.
    fn count_beside_cancel_watcher(&self, n: u64) -> AgentStream<u64>;

    fn total(&self) -> u64;

    /// The total, as a read-only method whose result the executor may cache.
    #[read_only]
    fn read_total(&self) -> u64;

    /// The amounts added, in the order they were added.
    fn additions(&self) -> Vec<u64>;

    /// Yields to the host `n` times, counting each yield, then waits for `release` and returns
    /// the count. It does not block while it yields.
    async fn spin_then_wait(&self, n: u64, release: PromiseId) -> u64;

    /// Adds the yields counted so far and returns their count.
    fn add_spins(&self) -> u64;

    /// Waits on a short timer, then spawns background work and returns. The background work
    /// waits on a local channel that only `wake_waiters` completes, so until then it waits on
    /// in-guest state alone. Once woken, it waits `millis` milliseconds on a timer, adds
    /// `amount` and commits the oplog, so its entries are visible without another invocation.
    async fn leave_waiter(&self, millis: u64, amount: u64) -> String;

    /// Spawns background work and returns at once. The background work waits on a local
    /// channel that only `wake_waiters` completes. Once woken, it does `action`: `set-policy`
    /// sets the named retry policy `woken`, `custom` runs a root custom durable invocation,
    /// `http` sends a `POST` with a guest-written body to `url`, `print` writes the line
    /// `woken line` to stdout, `print-later` waits one second on a timer and then writes the
    /// line `late woken line` to stdout, and `read-cancel` keeps in the probe reports whether
    /// the host says that its invocation is asked to cancel, and whether the cancel future
    /// completes within 200 milliseconds. `identify` keeps in the probe reports what the host
    /// attributes to it, and `http-untraced` turns the trace context headers off and then does
    /// `http`. `schedule-kept` schedules a call for 2100 through the RPC client that
    /// `keep_client_and_wake` keeps, and keeps in the probe reports whether the target accepted it.
    /// Then it completes the channels of the methods that wait for woken work, adds 1 and
    /// commits the oplog.
    async fn leave_worker(&self, action: String, url: String) -> String;

    /// `leave_worker` as a read-only method.
    #[read_only]
    async fn read_and_leave_worker(&self, action: String, url: String) -> String;

    /// Completes the channels of the background work that `leave_waiter` left, and returns how
    /// many it completed.
    fn wake_waiters(&self) -> u64;

    /// Creates an RPC client of `SharedTally(target)`, keeps it in the agent and wakes the waiters
    /// as `wake_waiters` does. Returns how many it woke only after a woken work of `leave_worker`
    /// did its action.
    async fn keep_client_and_wake(&self, target: String) -> u64;

    /// Writes the line `waking line` to stdout, wakes the waiters as `wake_waiters` does, and
    /// returns how many it woke only after a woken `print` work of `leave_worker` wrote its line,
    /// so that line is written while this invocation runs.
    async fn wake_until_woken_line(&self) -> u64;

    /// Wakes the waiters as `wake_waiters` does, waits until a woken work of `leave_worker` did
    /// its action, and then sends a `POST` to `url`. Returns how many it woke.
    async fn wake_then_post(&self, url: String) -> u64;

    /// Wakes the waiters as `wake_waiters` does, as a read-only method, and returns how many it
    /// woke only after a woken work of `leave_worker` did its action.
    #[read_only]
    async fn read_until_woken_work(&self) -> u64;

    /// Waits for the cancel request of this invocation, wakes the waiters as `wake_waiters`
    /// does, and returns how many it woke only after a woken work of `leave_worker` did its
    /// action.
    async fn wake_after_cancel(&self, ctx: InvocationContext) -> u64;

    /// Waits on a local channel that only `wake_waiters` completes, so until then the invocation
    /// waits on in-guest state alone, then adds `amount` and returns the new total.
    async fn wait_local(&self, amount: u64) -> u64;

    /// Waits for `release` when it is given, then calls `caller_summary` on
    /// `InvocationContextProbe(probe)` and returns what the probe saw. Keeps it in the probe
    /// reports too.
    async fn probe_when_released(&self, release: Option<PromiseId>, probe: String) -> String;

    /// Spawns background work and returns at once. The background work waits for `release`,
    /// then on a short timer, then calls `caller_summary` on `InvocationContextProbe(probe)` and
    /// keeps what the probe saw in the probe reports.
    async fn probe_in_background(&self, release: PromiseId, probe: String) -> String;

    /// Spawns background work and returns at once. The background work waits on a local
    /// channel that only `wake_waiters` or `wake_waiters_and_wait` completes, so until then it
    /// waits on in-guest state alone. Once woken, it waits `millis` milliseconds on a timer when
    /// `millis` is not zero. Then it keeps the caller that `invocation-context` gives it, calls
    /// `caller_summary` on `InvocationContextProbe(probe)` and keeps what the probe saw.
    async fn leave_probe_waiter(&self, millis: u64, probe: String) -> String;

    /// Like `leave_probe_waiter`, but once woken, the background work waits for `release` in
    /// place of a timer, so it reads its caller and calls the probe only when `release` completes.
    async fn leave_probe_waiter_until_released(&self, release: PromiseId, probe: String) -> String;

    /// Counts inspectable scope cards, then leaves a parked task that records the count again
    /// when `wake_until_woken_line` wakes it and waits for that observation.
    async fn leave_scope_waiter(&self) -> u64;

    /// Completes the channels of the waiting background work, then waits for `release`.
    /// Returns how many channels it completed.
    async fn wake_waiters_and_wait(&self, release: PromiseId) -> u64;

    /// What the probes saw (`probe <summary>`) and the callers that the background work read
    /// (`read <summary>`), in the order they were kept. A probe's summary is
    /// `original=<text> immediate=<text> tokens=<count>`; a read is
    /// `original=<text> immediate=<text>`.
    fn probe_reports(&self) -> Vec<String>;

    /// Waits for `release`, then sets a named retry policy called `name`.
    async fn set_policy_when_released(&self, release: PromiseId, name: String);

    /// Waits for `release`, then removes the named retry policy called `name`.
    async fn remove_policy_when_released(&self, release: PromiseId, name: String);

    /// The sorted names of the named retry policies.
    fn policy_names(&self) -> Vec<String>;

    /// Waits for `release`, then creates the directories `<prefix>0` .. `<prefix><n - 1>` in
    /// the root of the agent's filesystem with Preview 3 calls, yielding to the host after each.
    async fn make_directories(&self, release: PromiseId, prefix: String, n: u64) -> u64;

    /// Waits for `release`, then `rounds` times counts which of the directories `<prefix>0` ..
    /// `<prefix><rounds - 1>` exist, opening each in turn with a Preview 3 call and yielding to
    /// the host after each round. Keeps the counts in the agent value and returns them.
    async fn count_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64>;

    /// Waits for `release`, then `rounds` times lists the root of the agent's filesystem with the
    /// synchronous Preview 3 `read-directory` and counts the entries whose names start with
    /// `prefix`, yielding to the host after each round. Keeps the counts in the agent value and
    /// returns them.
    async fn list_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64>;

    /// The counts that `count_directories` and `list_directories` kept, in the order they kept
    /// them.
    fn directory_counts(&self) -> Vec<u64>;

    /// Creates the file `name`, then, after the release, grows it to 1, 2, …, `n` bytes with
    /// asynchronous Preview 3 calls.
    async fn grow_file(&self, release: PromiseId, name: String, n: u64) -> u64;

    /// After the release, reads the whole file `name` in each of `rounds` rounds through a
    /// Preview 2 input stream, whose calls hold the instance, and returns the lengths it read.
    /// Each read first polls a long Preview 2 timer and the stream, and only the stream may be
    /// ready. Each round ends with a short timer wait, where the other invocation runs.
    async fn measure_file(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64>;

    /// Creates the file `name`, then, after the release, appends `n` bytes one by one through
    /// one Preview 3 write stream, yielding to the host after each, and waits for the stream's
    /// result.
    async fn append_bytes(&self, release: PromiseId, name: String, n: u64) -> u64;

    /// After the release, reads the whole file `name` in each of `rounds` rounds through a
    /// Preview 3 read stream, yielding to the host after each, and returns the lengths it read.
    async fn read_lengths(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64>;

    /// The lengths that `measure_file` and `read_lengths` kept, in the order they kept them.
    fn file_lengths(&self) -> Vec<u64>;

    /// Writes `n` bytes one by one to `name.p2` through a Preview 2 output stream and to
    /// `name.p3` through a Preview 3 write stream, opens a Preview 2 input stream on `name.p2`
    /// and a Preview 3 read stream on `name.p3` and reads `n` bytes from each, and waits for the
    /// release with all four streams open. Then it writes and reads `n` more bytes through the
    /// same streams, closes them, and returns the two file sizes and the bytes read from each.
    async fn write_across_release(&self, release: PromiseId, name: String, n: u64) -> Vec<u64>;

    /// Waits for `release` or for the cancel request of this invocation. On the request it adds
    /// nothing and ends as cancelled; on the release it adds `amount` and returns the new total.
    async fn add_unless_cancelled(
        &self,
        ctx: InvocationContext,
        release: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled>;
}

/// Lends `scope` to the callee of one awaited call of a `SharedTally` agent: `lent` when the
/// call ran, `denied` when the lend was refused.
async fn lend_scope_card(scope: &golem_rust::permissions::ScopeCard) -> String {
    let target = SharedTallyClient::upsert("permission-lend-target".to_string())
        .await
        .agent_id()
        .await
        .expect("the lending target has an agent ID");
    match SharedTallyReaderClient::get_by_id(&target)
        .await
        .expect("bind the lending target")
        .with_scope_card(scope)
        .read_total()
        .await
    {
        Ok(_) => "lent".to_string(),
        Err(golem_rust::GolemReflectError::Denied(_)) => "denied".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

/// Sends a `POST` of `body` to `url` and reads the response.
async fn post_and_read(url: String, body: &[u8]) {
    let request = golem_rust::http::Request::post(url)
        .body(body.to_vec())
        .expect("the request is valid");
    let response = golem_rust::http::send(request)
        .await
        .expect("the request succeeds");
    golem_rust::http::response_bytes(response)
        .await
        .expect("the response body is read");
}

fn filesystem_root() -> golem_rust::wasip3::filesystem::types::Descriptor {
    golem_rust::wasip3::filesystem::preopens::get_directories()
        .into_iter()
        .next()
        .expect("a preopened directory")
        .0
}

struct SharedTallyImpl {
    name: String,
    total: Rc<Cell<u64>>,
    additions: Rc<RefCell<Vec<u64>>>,
    spins: Rc<Cell<u64>>,
    waiters: RefCell<Vec<futures::channel::oneshot::Sender<()>>>,
    woken_work_waiters: Rc<RefCell<Vec<futures::channel::oneshot::Sender<()>>>>,
    directory_counts: RefCell<Vec<u64>>,
    file_lengths: RefCell<Vec<u64>>,
    probe_reports: Rc<RefCell<Vec<String>>>,
    kept_client: Rc<RefCell<Option<Rc<WasmRpc>>>>,
    shared_quota_token: RefCell<Option<Rc<QuotaToken>>>,
    oplog_reader: RefCell<Option<Rc<golem_rust::bindings::golem::api::oplog::GetOplog>>>,
    held_span: RefCell<Option<Span>>,
}

impl SharedTallyImpl {
    fn add(total: &Cell<u64>, additions: &RefCell<Vec<u64>>, amount: u64) -> u64 {
        total.set(total.get() + amount);
        additions.borrow_mut().push(amount);
        total.get()
    }

    /// `original=<text> immediate=<text>` of the caller that `invocation-context` gives now.
    fn read_caller() -> String {
        let caller = invocation_context::caller();
        format!(
            "original={} immediate={}",
            Principal::from(caller.original),
            Principal::from(caller.immediate)
        )
    }

    /// Completes the channels of the waiting background work and waits until a woken work of
    /// `leave_worker` did its action. Returns how many channels it completed.
    async fn wake_and_await_woken_work(&self) -> u64 {
        let (done, woken_work) = futures::channel::oneshot::channel::<()>();
        self.woken_work_waiters.borrow_mut().push(done);
        let waiters = std::mem::take(&mut *self.waiters.borrow_mut());
        let count = waiters.len() as u64;
        for waiter in waiters {
            let _ = waiter.send(());
        }
        let _ = woken_work.await;
        count
    }

    /// Calls `caller_summary` on `InvocationContextProbe(probe)` and keeps what it saw.
    async fn call_probe(reports: &RefCell<Vec<String>>, probe: String) -> String {
        let summary = InvocationContextProbeClient::upsert(probe)
            .await
            .caller_summary()
            .await;
        reports.borrow_mut().push(format!("probe {summary}"));
        summary
    }
}

/// What the host attributes to the running call: `<invocation id> <original caller>`, where the
/// invocation id is `<agent uuid>.<id>`, or `none`.
fn observed_attribution() -> String {
    let invocation_id = invocation_context::invocation_id().map(|id| {
        let owner = match id.owner {
            InvocationOwner::Agent(agent_id) => golem_rust::Uuid::from(agent_id.uuid).to_string(),
            InvocationOwner::Tool(name) => format!("tool:{name}"),
        };
        format!("{owner}.{}", golem_rust::Uuid::from(id.id))
    });
    let caller = Principal::from(invocation_context::caller().original);
    format!(
        "{} {caller}",
        invocation_id.unwrap_or_else(|| "none".to_string())
    )
}

#[agent_implementation]
impl SharedTally for SharedTallyImpl {
    fn new(name: String) -> Self {
        Self {
            name,
            total: Rc::default(),
            additions: Rc::default(),
            spins: Rc::default(),
            waiters: RefCell::default(),
            woken_work_waiters: Rc::default(),
            directory_counts: RefCell::default(),
            file_lengths: RefCell::default(),
            probe_reports: Rc::default(),
            kept_client: Rc::default(),
            shared_quota_token: RefCell::default(),
            oplog_reader: RefCell::default(),
            held_span: RefCell::default(),
        }
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn create_promise_with_progress(&self, cancel: Option<PromiseId>) -> Option<PromiseId> {
        let creation = async {
            let (promise, ()) = futures::join!(create_promise(), async {
                println!("promise creation sibling task progressed");
            });
            promise
        };
        let cancellation = async {
            match cancel {
                Some(cancel) => {
                    await_promise(&cancel).await;
                }
                None => futures::future::pending::<()>().await,
            }
        };
        match futures::future::select(Box::pin(creation), Box::pin(cancellation)).await {
            futures::future::Either::Left((promise, _)) => Some(promise),
            futures::future::Either::Right(((), creation)) => {
                drop(creation);
                println!("promise creation future dropped");
                None
            }
        }
    }

    async fn discover_agent_types_with_progress(
        &self,
        cancel: Option<PromiseId>,
        lookup: String,
        agent_id: golem_rust::AgentId,
    ) -> Option<Vec<String>> {
        let discovery = async {
            let lookup = async {
                match lookup.as_str() {
                    "all" => golem_rust::get_all_agent_types()
                        .await
                        .map(|types| types.into_iter().map(|t| t.name().to_string()).collect()),
                    "named" => golem_rust::get_agent_type("SharedTally")
                        .await
                        .map(|t| vec![t.name().to_string()]),
                    "by-id" => golem_rust::get_agent_type_for(&agent_id)
                        .await
                        .map(|t| vec![t.name().to_string()]),
                    "keyed" => {
                        let input =
                            golem_rust::encode_schema_value(&golem_rust::SchemaValue::Record {
                                fields: vec![golem_rust::SchemaValue::String(self.name.clone())],
                            })
                            .expect("constructor input");
                        let id = golem_rust::golem_agentic::golem::agent::host::lookup_agent_id(
                            "SharedTally".to_string(),
                            input,
                        )
                        .await
                        .expect("keyed agent lookup");
                        Ok(id
                            .into_iter()
                            .map(|id| golem_rust::Uuid::from(id.uuid).to_string())
                            .collect())
                    }
                    "rpc-upsert" | "rpc-upsert-new" | "rpc-get-by-id" | "rpc-bind-self" => {
                        let rpc = match lookup.as_str() {
                            "rpc-upsert" | "rpc-upsert-new" => {
                                let name = if lookup == "rpc-upsert-new" {
                                    format!("{}-new", self.name)
                                } else {
                                    self.name.clone()
                                };
                                let input = golem_rust::encode_schema_value(
                                    &golem_rust::SchemaValue::Record {
                                        fields: vec![golem_rust::SchemaValue::String(name)],
                                    },
                                )
                                .expect("constructor input");
                                WasmRpc::upsert("SharedTally".into(), input)
                                    .await
                                    .expect("upsert binding")
                            }
                            "rpc-get-by-id" => {
                                WasmRpc::get_by_id("SharedTally".into(), (&agent_id).into())
                                    .await
                                    .expect("existing agent binding")
                            }
                            "rpc-bind-self" => WasmRpc::bind_self().await.expect("self binding").1,
                            _ => unreachable!(),
                        };
                        let id = rpc.agent_id().await.expect("bound agent identity");
                        Ok(vec![golem_rust::Uuid::from(id.uuid).to_string()])
                    }
                    "api-self-metadata" => Ok(vec![
                        golem_rust::get_self_metadata()
                            .await
                            .expect("self metadata")
                            .agent_id
                            .uuid
                            .to_string(),
                    ]),
                    "api-agent-metadata" => Ok(golem_rust::get_agent_metadata(&agent_id)
                        .await
                        .into_iter()
                        .map(|metadata| metadata.agent_id.uuid.to_string())
                        .collect()),
                    "api-get-next" => Ok(golem_rust::GetAgents::new("SharedTally", None, false)
                        .get_next()
                        .await
                        .expect("agent page")
                        .unwrap_or_default()
                        .into_iter()
                        .map(|metadata| metadata.agent_id.uuid.to_string())
                        .collect()),
                    "api-get-oplog-next" => {
                        Ok(golem_rust::bindings::golem::api::oplog::GetOplog::new(
                            (&agent_id).into(),
                            1,
                        )
                        .get_next()
                        .await
                        .expect("oplog batch")
                        .filter(|entries| !entries.is_empty())
                        .map(|_| agent_id.uuid.to_string())
                        .into_iter()
                        .collect())
                    }
                    "api-search-oplog-next" => {
                        Ok(golem_rust::bindings::golem::api::oplog::SearchOplog::new(
                            (&agent_id).into(),
                            "SharedTally",
                        )
                        .get_next()
                        .await
                        .expect("oplog search batch")
                        .map(|_| agent_id.uuid.to_string())
                        .into_iter()
                        .collect())
                    }
                    "api-enrich-oplog" => {
                        use golem_rust::bindings::golem::api::oplog;
                        let metadata = golem_rust::get_self_metadata()
                            .await
                            .expect("self metadata");
                        let (high_bits, low_bits) = metadata.environment_id.uuid.as_u64_pair();
                        let environment_id = oplog::EnvironmentId {
                            uuid: golem_rust::schema::wit::wire::Uuid {
                                high_bits,
                                low_bits,
                            },
                        };
                        let entry = oplog::OplogEntry::Suspend(oplog::Timestamp {
                            timestamp: golem_rust::wasip3::clocks::system_clock::now(),
                        });
                        Ok(oplog::enrich_oplog_entries(
                            environment_id,
                            (&agent_id).into(),
                            vec![(1, entry)],
                            metadata.component_revision,
                        )
                        .await
                        .expect("enriched oplog entries")
                        .into_iter()
                        .map(|_| agent_id.uuid.to_string())
                        .collect())
                    }
                    "stream-reader-open" => {
                        use golem_rust::bindings::golem::agent::durable_streams as wire;
                        drop(
                            wire::DurableStreamReader::open(
                                wire::DurableStreamReaderOptions {
                                    url: "https://streams.example/discovery".into(),
                                    mode: wire::DurableStreamMode::Json,
                                    timeout_ms: 30_000,
                                },
                                None,
                            )
                            .await,
                        );
                        Ok(vec![agent_id.uuid.to_string()])
                    }
                    "stream-writer-open" => {
                        use golem_rust::bindings::golem::agent::durable_streams as wire;
                        drop(
                            wire::DurableStreamWriter::open(
                                wire::DurableStreamWriterOptions {
                                    url: "https://streams.example/discovery".into(),
                                    content_type: "application/json".into(),
                                    producer_id: "discovery".into(),
                                    producer_epoch: 0,
                                    timeout_ms: 30_000,
                                },
                                None,
                            )
                            .await,
                        );
                        Ok(vec![agent_id.uuid.to_string()])
                    }
                    "tool-all" | "tool-get" | "tool-create-stdin" | "tool-create-output" => {
                        use golem_rust::golem_agentic::golem::tool::host;
                        match lookup.as_str() {
                            "tool-all" => drop(host::get_all_tools().await),
                            "tool-get" => drop(host::get_tool("discovery-missing".into()).await),
                            "tool-create-stdin" => drop(host::create_stdin().await),
                            "tool-create-output" => drop(host::create_output().await),
                            _ => unreachable!(),
                        }
                        Ok(vec![agent_id.uuid.to_string()])
                    }
                    lookup if lookup.starts_with("api-resolve-component:") => {
                        let name = &lookup["api-resolve-component:".len()..];
                        Ok(golem_rust::resolve_component_id(name)
                            .await
                            .into_iter()
                            .map(|id| golem_rust::Uuid::from(id.uuid).to_string())
                            .collect())
                    }
                    _ => panic!("unknown discovery lookup"),
                }
            };
            let (types, ()) = futures::join!(lookup, async {
                println!("agent-type discovery sibling task progressed");
            });
            types.expect("agent-type discovery")
        };
        let cancellation = async {
            match cancel {
                Some(cancel) => {
                    await_promise(&cancel).await;
                }
                None => futures::future::pending::<()>().await,
            }
        };
        match futures::future::select(Box::pin(discovery), Box::pin(cancellation)).await {
            futures::future::Either::Left((types, _)) => Some(types),
            futures::future::Either::Right(((), discovery)) => {
                drop(discovery);
                println!("agent-type discovery future dropped");
                None
            }
        }
    }

    async fn commit_oplog_with_progress(&self, cancel: Option<PromiseId>) -> bool {
        let commit = async {
            futures::join!(golem_rust::oplog_commit(1), async {
                println!("oplog commit sibling task progressed");
            });
        };
        let cancellation = async {
            match cancel {
                Some(cancel) => {
                    await_promise(&cancel).await;
                }
                None => futures::future::pending::<()>().await,
            }
        };
        match futures::future::select(Box::pin(commit), Box::pin(cancellation)).await {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right(((), commit)) => {
                drop(commit);
                println!("oplog commit future dropped");
                false
            }
        }
    }

    async fn open_oplog_reader(&self, agent_id: golem_rust::AgentId) {
        let reader = golem_rust::bindings::golem::api::oplog::GetOplog::new((&agent_id).into(), 1);
        *self.oplog_reader.borrow_mut() = Some(Rc::new(reader));
    }

    async fn read_oplog_batch(&self, cancel: Option<PromiseId>) -> Option<bool> {
        use golem_rust::bindings::golem::api::oplog::PublicOplogEntry;
        let reader = self
            .oplog_reader
            .borrow()
            .clone()
            .expect("an open oplog reader");
        let read = async {
            let batch = reader.get_next().await.expect("oplog batch");
            batch
                .and_then(|entries| entries.into_iter().next())
                .is_some_and(|first| matches!(first.entry, PublicOplogEntry::Create(_)))
        };
        let cancellation = async {
            match cancel {
                Some(cancel) => {
                    await_promise(&cancel).await;
                }
                None => futures::future::pending::<()>().await,
            }
        };
        match futures::future::select(Box::pin(read), Box::pin(cancellation)).await {
            futures::future::Either::Left((starts_with_create, _)) => Some(starts_with_create),
            futures::future::Either::Right(((), read)) => {
                drop(read);
                println!("oplog batch read future dropped");
                None
            }
        }
    }

    async fn permission_import_with_progress(
        &self,
        cancel: Option<PromiseId>,
        import: String,
    ) -> Option<String> {
        use golem_rust::permissions::{
            self, Bounds, Holder, PatternGrant, PermissionError, PersistentCard, WalletCard,
        };
        let template = match import.as_str() {
            "card-id" | "inspect" | "derive" | "derive-scope" | "lend" => Some(
                permissions::wallet()
                    .await
                    .into_iter()
                    .find_map(|card| match card {
                        WalletCard::Template(card) => Some(card),
                        _ => None,
                    })
                    .expect("the wallet has a template card"),
            ),
            _ => None,
        };
        // An installed card must name a recipient that matches the target agent.
        let derived_bounds = match import.as_str() {
            "install" => Bounds {
                lower_positive: vec![PatternGrant::new("card", "*", "*", "derive", "*")],
                ..Bounds::default()
            },
            _ => Bounds::default(),
        };
        let wallet_card = match import.as_str() {
            "install-wallet" | "derive-scope-revoked" | "lend-denied" => Some(
                permissions::wallet()
                    .await
                    .into_iter()
                    .find_map(|card| match card {
                        WalletCard::Concrete(card) => Some(card),
                        _ => None,
                    })
                    .expect("the wallet has a concrete card"),
            ),
            _ => None,
        };
        let derived = match import.as_str() {
            "revoke" | "install" => {
                match permissions::derive_from_wallet(&derived_bounds, None).await {
                    Ok(PersistentCard::Concrete(card)) => Some(card),
                    Ok(PersistentCard::Template(_)) => panic!("expected a concrete card"),
                    Err(error) => panic!("derive-from-wallet failed: {error:?}"),
                }
            }
            _ => None,
        };
        let derived_kind = |card: Result<PersistentCard, PermissionError>| match card {
            Ok(PersistentCard::Concrete(_)) => "derived concrete".to_string(),
            Ok(PersistentCard::Template(_)) => "derived template".to_string(),
            Err(error) => format!("{error:?}"),
        };
        let call = async {
            let result = async {
                match import.as_str() {
                    "card-id" => {
                        template.as_ref().expect("template card").id().await;
                        "id".to_string()
                    }
                    "inspect" => match template.as_ref().expect("template card").inspect().await {
                        Ok(view) => format!("granted {}", view.lower_positive.len()),
                        Err(PermissionError::NotPermitted(_)) => "not-permitted".to_string(),
                        Err(error) => format!("{error:?}"),
                    },
                    "self-wallet" => permissions::wallet()
                        .await
                        .iter()
                        .map(|card| match card {
                            WalletCard::Concrete(_) => "concrete",
                            WalletCard::Template(_) => "template",
                            WalletCard::Scope(_) => "scope",
                        })
                        .collect::<Vec<_>>()
                        .join(","),
                    "self-version" => {
                        let version = permissions::wallet_version().await;
                        format!("{} {}", version.wallet_id_hash.len(), version.generation)
                    }
                    "derive" => derived_kind(
                        template
                            .as_ref()
                            .expect("template card")
                            .derive(&Bounds::default(), None)
                            .await,
                    ),
                    "derive-from-wallet" => derived_kind(
                        permissions::derive_from_wallet(&Bounds::default(), None).await,
                    ),
                    "derive-scope" => match permissions::derive_scope(
                        &[template.as_ref().expect("template card").into()],
                        &Bounds::default(),
                    )
                    .await
                    {
                        Ok(_) => "scope".to_string(),
                        Err(error) => format!("{error:?}"),
                    },
                    "revoke" => match derived.expect("derived card").revoke().await {
                        Ok(revoked) => format!("revoked {revoked}"),
                        Err(error) => format!("{error:?}"),
                    },
                    "install" => match derived
                        .expect("derived card")
                        .install(&Holder::Agent(golem_rust::agentic::get_agent_id()))
                        .await
                    {
                        Ok(()) => "installed".to_string(),
                        Err(error) => format!("{error:?}"),
                    },
                    "derive-scope-revoked" => {
                        let parent = wallet_card.as_ref().expect("wallet card");
                        match permissions::derive_scope(&[parent.into()], &Bounds::default()).await
                        {
                            Ok(scope) => {
                                // The lend comes first, so its outcome depends on no later
                                // boundary of this call.
                                let lent = lend_scope_card(&scope).await;
                                let as_parent = match permissions::derive_scope(
                                    &[(&scope).into()],
                                    &Bounds::default(),
                                )
                                .await
                                {
                                    Ok(_) => "derived".to_string(),
                                    Err(PermissionError::NotPermitted(_)) => {
                                        "not-permitted".to_string()
                                    }
                                    Err(error) => format!("{error:?}"),
                                };
                                format!("{as_parent} {lent}")
                            }
                            Err(error) => format!("{error:?}"),
                        }
                    }
                    "lend" => match permissions::derive_scope(
                        &[template.as_ref().expect("template card").into()],
                        &Bounds::default(),
                    )
                    .await
                    {
                        Ok(scope) => lend_scope_card(&scope).await,
                        Err(error) => format!("{error:?}"),
                    },
                    "lend-denied" => {
                        let root = wallet_card.expect("wallet card");
                        match permissions::derive_scope(&[(&root).into()], &Bounds::default()).await
                        {
                            Ok(scope) => match root.revoke().await {
                                Ok(_) => lend_scope_card(&scope).await,
                                Err(error) => format!("{error:?}"),
                            },
                            Err(error) => format!("{error:?}"),
                        }
                    }
                    "install-wallet" => match wallet_card
                        .expect("wallet card")
                        .install(&Holder::Agent(golem_rust::agentic::get_agent_id()))
                        .await
                    {
                        Ok(()) => "installed".to_string(),
                        Err(error) => format!("{error:?}"),
                    },
                    _ => panic!("unknown permission import"),
                }
            };
            let (result, ()) = futures::join!(result, async {
                println!("permission import sibling task progressed");
            });
            result
        };
        let cancellation = async {
            match cancel {
                Some(cancel) => {
                    await_promise(&cancel).await;
                }
                None => futures::future::pending::<()>().await,
            }
        };
        match futures::future::select(Box::pin(call), Box::pin(cancellation)).await {
            futures::future::Either::Left((result, _)) => Some(result),
            futures::future::Either::Right(((), call)) => {
                drop(call);
                println!("permission import future dropped");
                None
            }
        }
    }

    async fn create_webhook_with_progress(
        &self,
        promise: PromiseId,
        cancel: Option<PromiseId>,
    ) -> Option<String> {
        let creation = async {
            let (url, ()) = futures::join!(
                golem_rust::golem_agentic::golem::agent::host::create_webhook(
                    golem_rust::schema::wit::wire::PromiseId::from(&promise)
                ),
                async {
                    println!("webhook creation sibling task progressed");
                }
            );
            url.expect("webhook registration")
        };
        let cancellation = async {
            match cancel {
                Some(cancel) => {
                    await_promise(&cancel).await;
                }
                None => futures::future::pending::<()>().await,
            }
        };
        match futures::future::select(Box::pin(creation), Box::pin(cancellation)).await {
            futures::future::Either::Left((url, _)) => Some(url),
            futures::future::Either::Right(((), creation)) => {
                drop(creation);
                println!("webhook creation future dropped");
                None
            }
        }
    }

    async fn complete_promise_payload(&self, promise: PromiseId, data: Vec<u8>) -> bool {
        let (completed, ()) = futures::join!(complete_promise(&promise, &data), async {
            println!("promise completion sibling task progressed");
        });
        completed
    }

    async fn promise_payload(&self, promise: PromiseId) -> Vec<u8> {
        await_promise(&promise).await
    }

    async fn drop_pending_promise_completion(
        &self,
        promise: PromiseId,
        data: Vec<u8>,
        cancel: PromiseId,
    ) -> bool {
        match futures::future::select(
            Box::pin(complete_promise(&promise, &data)),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left((completed, _)) => completed,
            futures::future::Either::Right((_, completion)) => {
                drop(completion);
                println!("promise completion future dropped");
                false
            }
        }
    }

    async fn kv_prepare(&self, bucket: String, key: String, bytes: Vec<u8>) {
        use golem_rust::bindings::wasi::keyvalue::{eventual, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        let value = types::OutgoingValue::new_outgoing_value();
        value.outgoing_value_write_body_sync(&bytes).unwrap();
        eventual::set(&bucket, key, &value).await.unwrap();
    }

    async fn kv_set(&self, bucket: String, key: String, bytes: Vec<u8>) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        let value = types::OutgoingValue::new_outgoing_value();
        value.outgoing_value_write_body_sync(&bytes).unwrap();
        eventual::set(&bucket, key, &value)
            .await
            .map_err(|error| error.trace())
    }

    async fn kv_set_many(
        &self,
        bucket: String,
        values: Vec<(String, Vec<u8>)>,
    ) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual_batch, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        let values = values
            .into_iter()
            .map(|(key, bytes)| {
                let value = types::OutgoingValue::new_outgoing_value();
                value.outgoing_value_write_body_sync(&bytes).unwrap();
                (key, value)
            })
            .collect::<Vec<_>>();
        let references = values
            .iter()
            .map(|(key, value)| (key.clone(), value))
            .collect::<Vec<_>>();
        eventual_batch::set_many(&bucket, references)
            .await
            .map_err(|error| error.trace())
    }

    async fn kv_delete(&self, bucket: String, key: String) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        eventual::delete(&bucket, key)
            .await
            .map_err(|error| error.trace())
    }

    async fn kv_delete_many(&self, bucket: String, keys: Vec<String>) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual_batch, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        eventual_batch::delete_many(&bucket, keys)
            .await
            .map_err(|error| error.trace())
    }

    async fn drop_pending_kv_delete(&self, during_start: bool, cancel: PromiseId) -> bool {
        use golem_rust::bindings::wasi::keyvalue::{eventual, types};
        let bucket = types::Bucket::open_bucket("retained-delete-store").unwrap();
        let delete = eventual::delete(&bucket, "target".to_string());
        if during_start {
            assert!(futures::FutureExt::now_or_never(delete).is_none());
            println!("keyvalue delete future dropped");
            return false;
        }
        let completed =
            match futures::future::select(Box::pin(delete), Box::pin(await_promise(&cancel))).await
            {
                futures::future::Either::Left(_) => true,
                futures::future::Either::Right((_, delete)) => {
                    drop(delete);
                    println!("keyvalue delete future dropped");
                    false
                }
            };
        completed
    }

    async fn drop_pending_kv_delete_many(&self, during_start: bool, cancel: PromiseId) -> bool {
        use golem_rust::bindings::wasi::keyvalue::{eventual_batch, types};
        let bucket = types::Bucket::open_bucket("retained-delete-store").unwrap();
        let delete = eventual_batch::delete_many(
            &bucket,
            vec![
                "missing".to_string(),
                "target".to_string(),
                "target".to_string(),
            ],
        );
        if during_start {
            assert!(futures::FutureExt::now_or_never(delete).is_none());
            println!("keyvalue delete future dropped");
            return false;
        }
        let completed =
            match futures::future::select(Box::pin(delete), Box::pin(await_promise(&cancel))).await
            {
                futures::future::Either::Left(_) => true,
                futures::future::Either::Right((_, delete)) => {
                    drop(delete);
                    println!("keyvalue delete future dropped");
                    false
                }
            };
        completed
    }

    async fn drop_pending_kv_set(&self, during_start: bool, cancel: PromiseId) -> bool {
        use golem_rust::bindings::wasi::keyvalue::{eventual, types};
        let bucket = types::Bucket::open_bucket("retained-store").unwrap();
        let value = types::OutgoingValue::new_outgoing_value();
        let (mut writer, reader) = golem_rust::wit_stream::new::<u8>();
        value.outgoing_value_write_body_async(reader).unwrap();
        assert!(writer.write_all(vec![0, 255, 17, 3, 128]).await.is_empty());
        let write = eventual::set(&bucket, "original".to_string(), &value);
        if during_start {
            assert!(futures::FutureExt::now_or_never(write).is_none());
            assert!(writer.write_all(vec![7, 19]).await.is_empty());
            drop(writer);
            println!("keyvalue future dropped");
            eventual::set(&bucket, "extended".to_string(), &value)
                .await
                .unwrap();
            drop(value);
            return false;
        }
        let completed = match futures::future::select(
            Box::pin(write),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right((_, write)) => {
                drop(write);
                drop(writer);
                println!("keyvalue future dropped");
                false
            }
        };
        drop(value);
        completed
    }

    async fn drop_pending_kv_set_many(&self, during_start: bool, cancel: PromiseId) -> bool {
        use golem_rust::bindings::wasi::keyvalue::{eventual_batch, types};
        let bucket = types::Bucket::open_bucket("retained-store").unwrap();
        let first = types::OutgoingValue::new_outgoing_value();
        let second = types::OutgoingValue::new_outgoing_value();
        let (mut first_writer, first_reader) = golem_rust::wit_stream::new::<u8>();
        let (mut second_writer, second_reader) = golem_rust::wit_stream::new::<u8>();
        first.outgoing_value_write_body_async(first_reader).unwrap();
        second
            .outgoing_value_write_body_async(second_reader)
            .unwrap();
        assert!(
            first_writer
                .write_all(vec![0, 255, 17, 3, 128])
                .await
                .is_empty()
        );
        assert!(second_writer.write_all(vec![41, 9]).await.is_empty());
        let write = eventual_batch::set_many(
            &bucket,
            vec![
                ("original".to_string(), &first),
                ("second".to_string(), &second),
            ],
        );
        let completed = if during_start {
            assert!(futures::FutureExt::now_or_never(write).is_none());
            false
        } else {
            match futures::future::select(Box::pin(write), Box::pin(await_promise(&cancel))).await {
                futures::future::Either::Left(_) => true,
                futures::future::Either::Right((_, write)) => {
                    drop(write);
                    false
                }
            }
        };
        assert!(first_writer.write_all(vec![7, 19]).await.is_empty());
        assert!(second_writer.write_all(vec![8, 0, 211]).await.is_empty());
        drop(first_writer);
        drop(second_writer);
        println!("keyvalue future dropped");
        eventual_batch::set_many(
            &bucket,
            vec![
                ("extended".to_string(), &first),
                ("second-extended".to_string(), &second),
            ],
        )
        .await
        .unwrap();
        completed
    }

    async fn kv_exists(&self, bucket: String, key: String) -> Result<bool, String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        eventual::exists(&bucket, key)
            .await
            .map_err(|error| error.trace())
    }

    async fn drop_pending_kv_exists(&self, bucket: String, key: String, cancel: PromiseId) -> bool {
        match futures::future::select(
            Box::pin(self.kv_exists(bucket, key)),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right((_, read)) => {
                drop(read);
                false
            }
        }
    }

    async fn kv_get(&self, bucket: String, key: String) -> Result<Option<Vec<u8>>, String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        eventual::get(&bucket, key)
            .await
            .and_then(|value| {
                value
                    .map(|value| value.incoming_value_consume_sync())
                    .transpose()
            })
            .map_err(|error| error.trace())
    }

    async fn cache_get(&self, key: String) -> Result<Option<Vec<u8>>, String> {
        use golem_rust::bindings::wasi::keyvalue::cache;
        cache::get(key)
            .await
            .get()
            .await
            .and_then(|value| {
                value
                    .map(|value| value.incoming_value_consume_sync())
                    .transpose()
            })
            .map_err(|error| error.trace())
    }

    async fn cache_exists(&self, key: String) -> Result<bool, String> {
        use golem_rust::bindings::wasi::keyvalue::cache;
        cache::exists(key)
            .await
            .get()
            .await
            .map_err(|error| error.trace())
    }

    async fn cache_delete(&self, key: String) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::cache;
        cache::delete(key)
            .await
            .get()
            .await
            .map_err(|error| error.trace())
    }

    async fn drop_cache_delete(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool {
        use golem_rust::bindings::wasi::keyvalue::cache;
        if matches!(phase.as_str(), "admission" | "publication") {
            return match futures::future::select(
                Box::pin(await_promise(&cancel)),
                Box::pin(async {
                    await_promise(&start.expect("admission start promise")).await;
                    cache::delete(key).await
                }),
            )
            .await
            {
                futures::future::Either::Left((_, acquisition)) => {
                    drop(acquisition);
                    println!("cache acquisition dropped");
                    false
                }
                futures::future::Either::Right(_) => true,
            };
        }
        let resource = cache::delete(key).await;
        if phase == "unused" {
            println!("cache delete resource acquired without getter");
            await_promise(&cancel).await;
            drop(resource);
            return false;
        }
        let completed = match futures::future::select(
            Box::pin(resource.get()),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right(_) => false,
        };
        drop(resource);
        completed
    }

    async fn cache_get_or_set(&self, key: String) -> Result<Option<Vec<u8>>, String> {
        use golem_rust::bindings::wasi::keyvalue::cache;
        match cache::get_or_set(key)
            .await
            .get()
            .await
            .map_err(|error| error.trace())?
        {
            cache::GetOrSetEntry::Occupied(value) => value
                .incoming_value_consume_sync()
                .map(Some)
                .map_err(|error| error.trace()),
            cache::GetOrSetEntry::Vacant(vacancy) => {
                drop(vacancy);
                Ok(None)
            }
        }
    }

    async fn cache_fill_after_release(
        &self,
        key: String,
        bytes: Vec<u8>,
        release: PromiseId,
    ) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::cache;
        let vacancy = match cache::get_or_set(key)
            .await
            .get()
            .await
            .map_err(|error| error.trace())?
        {
            cache::GetOrSetEntry::Vacant(vacancy) => vacancy,
            cache::GetOrSetEntry::Occupied(_) => return Err("cache entry is occupied".to_string()),
        };
        println!("cache vacancy acquired before fill");
        await_promise(&release).await;
        let outgoing = vacancy.vacancy_fill(Some(73001)).await;
        outgoing
            .outgoing_value_write_body_sync(&bytes)
            .map_err(|error| error.trace())?;
        drop(outgoing);
        Ok(())
    }

    async fn cache_fill_held(
        &self,
        key: String,
        bytes: Vec<u8>,
        release: PromiseId,
    ) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::cache;
        let cache::GetOrSetEntry::Vacant(vacancy) = cache::get_or_set(key)
            .await
            .get()
            .await
            .map_err(|error| error.trace())?
        else {
            return Err("cache entry is occupied".to_string());
        };
        let outgoing = vacancy.vacancy_fill(Some(73001)).await;
        if !bytes.is_empty() {
            outgoing
                .outgoing_value_write_body_sync(&bytes)
                .map_err(|error| error.trace())?;
        }
        println!("cache fill outgoing held");
        await_promise(&release).await;
        drop(outgoing);
        Ok(())
    }

    async fn drop_cache_vacancy_fill(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
        repeat: Option<PromiseId>,
    ) -> bool {
        use golem_rust::bindings::wasi::keyvalue::{cache, types};
        let cache::GetOrSetEntry::Vacant(vacancy) =
            cache::get_or_set(key).await.get().await.unwrap()
        else {
            panic!("fill requires a vacant key")
        };
        let completed = match futures::future::select(
            Box::pin(await_promise(&cancel)),
            Box::pin(async {
                await_promise(&start.expect("admission start promise")).await;
                vacancy.vacancy_fill(Some(73001)).await
            }),
        )
        .await
        {
            futures::future::Either::Left((_, acquisition)) => {
                if phase == "repeat-pending" {
                    println!("cache vacancy fill repeated");
                    drop(vacancy.vacancy_fill(Some(73001)).await);
                }
                drop(acquisition);
                if phase == "repeat-cancelled" {
                    println!("cache acquisition dropped before repeat");
                    await_promise(&repeat.expect("repeat release promise")).await;
                    println!("cache vacancy fill repeated");
                    drop(vacancy.vacancy_fill(Some(73001)).await);
                }
                false
            }
            futures::future::Either::Right(_) => true,
        };
        drop(vacancy);
        let replacement = types::OutgoingValue::new_outgoing_value();
        drop(replacement);
        println!("cache acquisition dropped");
        completed
    }

    async fn drop_cache_get_or_set(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool {
        use golem_rust::bindings::wasi::keyvalue::cache;
        if matches!(phase.as_str(), "admission" | "publication") {
            return match futures::future::select(
                Box::pin(await_promise(&cancel)),
                Box::pin(async {
                    await_promise(&start.expect("admission start promise")).await;
                    cache::get_or_set(key).await
                }),
            )
            .await
            {
                futures::future::Either::Left((_, acquisition)) => {
                    drop(acquisition);
                    println!("cache acquisition dropped");
                    false
                }
                futures::future::Either::Right(_) => true,
            };
        }
        let resource = cache::get_or_set(key).await;
        if phase == "unused" {
            println!("cache get-or-set resource acquired without getter");
            await_promise(&cancel).await;
            drop(resource);
            return false;
        }
        let completed = match futures::future::select(
            Box::pin(resource.get()),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right(_) => false,
        };
        drop(resource);
        completed
    }

    async fn cache_set(
        &self,
        key: String,
        bytes: Vec<u8>,
        ttl_ms: Option<u32>,
    ) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::{cache, types};
        let value = types::OutgoingValue::new_outgoing_value();
        value.outgoing_value_write_body_sync(&bytes).unwrap();
        let resource = cache::set(key, &value, ttl_ms).await;
        drop(value);
        resource.get().await.map_err(|error| error.trace())
    }

    async fn cache_set_snapshot(
        &self,
        key: String,
        mutate: PromiseId,
        start: PromiseId,
    ) -> Result<(), String> {
        use golem_rust::bindings::wasi::keyvalue::{cache, types};
        let value = types::OutgoingValue::new_outgoing_value();
        value
            .outgoing_value_write_body_sync(&[0, 255, 17, 128, 3])
            .unwrap();
        let (_, resource) = futures::join!(
            async {
                await_promise(&mutate).await;
                value.outgoing_value_write_body_sync(&[91, 8, 73]).unwrap();
                println!("cache set body extended");
            },
            async {
                await_promise(&start).await;
                cache::set(key, &value, Some(73001)).await
            }
        );
        drop(value);
        resource.get().await.map_err(|error| error.trace())
    }

    async fn drop_cache_set(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool {
        use golem_rust::bindings::wasi::keyvalue::{cache, types};
        let value = types::OutgoingValue::new_outgoing_value();
        value
            .outgoing_value_write_body_sync(&[0, 255, 17, 128, 3])
            .unwrap();
        if matches!(phase.as_str(), "admission" | "publication") {
            return match futures::future::select(
                Box::pin(await_promise(&cancel)),
                Box::pin(async {
                    await_promise(&start.expect("admission start promise")).await;
                    cache::set(key, &value, Some(73001)).await
                }),
            )
            .await
            {
                futures::future::Either::Left((_, acquisition)) => {
                    drop(acquisition);
                    println!("cache acquisition dropped");
                    false
                }
                futures::future::Either::Right(_) => true,
            };
        }
        let resource = cache::set(key, &value, Some(73001)).await;
        drop(value);
        if phase == "unused" {
            println!("cache set resource acquired without getter");
            await_promise(&cancel).await;
            drop(resource);
            return false;
        }
        let completed = match futures::future::select(
            Box::pin(resource.get()),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right(_) => false,
        };
        drop(resource);
        completed
    }

    async fn cache_sibling(&self, release: PromiseId) -> u64 {
        await_promise(&release).await;
        let total = Self::add(&self.total, &self.additions, 7);
        println!("cache sibling added seven");
        total
    }

    async fn websocket_connect_after_release(
        &self,
        url: String,
        release: PromiseId,
    ) -> Result<(), String> {
        println!("websocket ready before connect");
        await_promise(&release).await;
        let connection = golem_rust::WebsocketConnection::connect(&url, None, None)
            .await
            .map_err(|error| format!("{error:?}"))?;
        drop(connection);
        Ok(())
    }

    async fn drop_pending_websocket_connect(
        &self,
        url: String,
        during_start: bool,
        cancel: PromiseId,
    ) -> bool {
        let connect = golem_rust::WebsocketConnection::connect(&url, None, None);
        if during_start {
            assert!(futures::FutureExt::now_or_never(connect).is_none());
            println!("websocket connect future dropped");
            return false;
        }
        match futures::future::select(Box::pin(connect), Box::pin(await_promise(&cancel))).await {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right((_, connect)) => {
                drop(connect);
                println!("websocket connect future dropped");
                false
            }
        }
    }

    async fn reveal_secret_after_release(
        &self,
        secret: golem_rust::secrets::GuestSecretHandle,
        release: PromiseId,
    ) -> Result<String, String> {
        use golem_rust::{FromSchema, decode_schema_value, encode_schema_graph};
        let graph = golem_rust::schema::try_into_schema_graph::<String>()
            .map_err(|error| error.to_string())?;
        let expected = encode_schema_graph(&graph).map_err(|error| error.to_string())?;
        println!("secret handle ready before reveal");
        await_promise(&release).await;
        let borrowed = secret
            .borrow_handle()
            .ok_or_else(|| "secret handle has already been transferred".to_string())?;
        let value = golem_rust::bindings::golem::secrets::reveal::reveal(&borrowed, expected)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let value = decode_schema_value(value).map_err(|error| error.to_string())?;
        let value = String::from_value(&value).map_err(|error| error.to_string())?;
        Ok(blake3::hash(value.as_bytes()).to_hex().to_string())
    }

    async fn drop_pending_secret_reveal(
        &self,
        secret: golem_rust::secrets::GuestSecretHandle,
        during_start: bool,
        cancel: PromiseId,
    ) -> bool {
        let graph = golem_rust::schema::try_into_schema_graph::<String>().unwrap();
        let expected = golem_rust::encode_schema_graph(&graph).unwrap();
        let borrowed = secret.borrow_handle().expect("received secret handle");
        let reveal = golem_rust::bindings::golem::secrets::reveal::reveal(&borrowed, expected);
        if during_start {
            assert!(futures::FutureExt::now_or_never(reveal).is_none());
            println!("secret reveal future dropped");
            return false;
        }
        match futures::future::select(Box::pin(reveal), Box::pin(await_promise(&cancel))).await {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right((_, reveal)) => {
                drop(reveal);
                println!("secret reveal future dropped");
                false
            }
        }
    }

    async fn reveal_nested_secret(
        &self,
        secret: golem_rust::secrets::GuestSecretHandle,
    ) -> Result<bool, String> {
        use golem_rust::secrets::GuestSecretHandle;
        use golem_rust::{FromSchema, decode_schema_value, encode_schema_graph};
        let graph = golem_rust::schema::try_into_schema_graph::<Option<GuestSecretHandle>>()
            .map_err(|error| error.to_string())?;
        let expected = encode_schema_graph(&graph).map_err(|error| error.to_string())?;
        let borrowed = secret
            .borrow_handle()
            .expect("received outer secret handle");
        let value = golem_rust::bindings::golem::secrets::reveal::reveal(&borrowed, expected)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let value = decode_schema_value(value).map_err(|error| error.to_string())?;
        let nested =
            Option::<GuestSecretHandle>::from_value(&value).map_err(|error| error.to_string())?;
        Ok(nested.is_some_and(|secret| {
            secret
                .with_handle(golem_rust::bindings::golem::secrets::types::id)
                .is_some()
        }))
    }

    async fn drop_cache_get(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool {
        use golem_rust::bindings::wasi::keyvalue::cache;
        if matches!(phase.as_str(), "admission" | "publication") {
            return match futures::future::select(
                Box::pin(await_promise(&cancel)),
                Box::pin(async {
                    await_promise(&start.expect("admission start promise")).await;
                    cache::get(key).await
                }),
            )
            .await
            {
                futures::future::Either::Left((_, acquisition)) => {
                    drop(acquisition);
                    println!("cache acquisition dropped");
                    false
                }
                futures::future::Either::Right(_) => true,
            };
        }
        let resource = cache::get(key).await;
        if phase == "unused" {
            println!("cache get resource acquired without getter");
            await_promise(&cancel).await;
            drop(resource);
            return false;
        }
        let completed = match futures::future::select(
            Box::pin(resource.get()),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right(_) => false,
        };
        drop(resource);
        completed
    }

    async fn drop_cache_exists(
        &self,
        key: String,
        phase: String,
        cancel: PromiseId,
        start: Option<PromiseId>,
    ) -> bool {
        use golem_rust::bindings::wasi::keyvalue::cache;
        if matches!(phase.as_str(), "admission" | "publication") {
            return match futures::future::select(
                Box::pin(await_promise(&cancel)),
                Box::pin(async {
                    await_promise(&start.expect("admission start promise")).await;
                    cache::exists(key).await
                }),
            )
            .await
            {
                futures::future::Either::Left((_, acquisition)) => {
                    drop(acquisition);
                    println!("cache acquisition dropped");
                    false
                }
                futures::future::Either::Right(_) => true,
            };
        }
        let resource = cache::exists(key).await;
        if phase == "unused" {
            println!("cache exists resource acquired without getter");
            await_promise(&cancel).await;
            drop(resource);
            return false;
        }
        let completed = match futures::future::select(
            Box::pin(resource.get()),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right(_) => false,
        };
        drop(resource);
        completed
    }

    async fn kv_get_keys(&self, bucket: String) -> Result<Vec<String>, String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual_batch, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        eventual_batch::keys(&bucket)
            .await
            .map_err(|error| error.trace())
    }

    async fn drop_pending_kv_get_keys(&self, bucket: String, cancel: PromiseId) -> bool {
        match futures::future::select(
            Box::pin(self.kv_get_keys(bucket)),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right((_, read)) => {
                drop(read);
                false
            }
        }
    }

    async fn kv_get_many(
        &self,
        bucket: String,
        keys: Vec<String>,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        use golem_rust::bindings::wasi::keyvalue::{eventual_batch, types};
        let bucket = types::Bucket::open_bucket(&bucket).unwrap();
        eventual_batch::get_many(&bucket, keys)
            .await
            .and_then(|values| {
                values
                    .into_iter()
                    .map(|value| {
                        value
                            .map(|value| value.incoming_value_consume_sync())
                            .transpose()
                    })
                    .collect()
            })
            .map_err(|error| error.trace())
    }

    async fn drop_pending_kv_get(&self, bucket: String, key: String, cancel: PromiseId) -> bool {
        match futures::future::select(
            Box::pin(self.kv_get(bucket, key)),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right((_, read)) => {
                drop(read);
                false
            }
        }
    }

    async fn drop_pending_kv_get_many(
        &self,
        bucket: String,
        keys: Vec<String>,
        cancel: PromiseId,
    ) -> bool {
        match futures::future::select(
            Box::pin(self.kv_get_many(bucket, keys)),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(_) => true,
            futures::future::Either::Right((_, read)) => {
                drop(read);
                false
            }
        }
    }

    async fn blob_container_exists(&self, name: String) -> bool {
        golem_rust::bindings::wasi::blobstore::blobstore::container_exists(name)
            .await
            .unwrap()
    }

    async fn blob_create_container(&self, name: String) -> bool {
        let container =
            golem_rust::bindings::wasi::blobstore::blobstore::create_container(name.clone())
                .await
                .unwrap();
        assert_eq!(container.name().unwrap(), name);
        assert_eq!(container.info().unwrap().name, name);
        true
    }

    async fn blob_prepare_container(&self, name: String) {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::create_container(name)
            .await
            .unwrap();
        for object in ["present-object", "second-object"] {
            let value =
                golem_rust::bindings::wasi::blobstore::types::OutgoingValue::new_outgoing_value();
            let (mut writer, reader) = golem_rust::wit_stream::new::<u8>();
            value.outgoing_value_write_body(reader).unwrap();
            assert!(
                writer
                    .write_all(if object == "present-object" {
                        vec![1, 3, 5, 7, 9, 11, 13]
                    } else {
                        vec![2, 4]
                    })
                    .await
                    .is_empty()
            );
            drop(writer);
            container
                .write_data(object.to_string(), &value)
                .await
                .unwrap();
        }
    }

    async fn blob_delete_container(&self, name: String) -> bool {
        golem_rust::bindings::wasi::blobstore::blobstore::delete_container(name)
            .await
            .unwrap();
        true
    }

    async fn blob_copy_object(&self, name: String) -> bool {
        use golem_rust::bindings::wasi::blobstore::{blobstore, types::ObjectId};
        blobstore::copy_object(
            ObjectId {
                container: name.clone(),
                object: "present-object".to_string(),
            },
            ObjectId {
                container: format!("{name}-target"),
                object: "second-object".to_string(),
            },
        )
        .await
        .is_ok()
    }

    async fn blob_move_object(&self, name: String) -> bool {
        use golem_rust::bindings::wasi::blobstore::{blobstore, types::ObjectId};
        let result = blobstore::move_object(
            ObjectId {
                container: name.clone(),
                object: "present-object".to_string(),
            },
            ObjectId {
                container: format!("{name}-target"),
                object: "second-object".to_string(),
            },
        )
        .await;
        match result {
            Ok(()) => true,
            Err(error) => {
                assert_eq!(
                    error,
                    format!(
                        "Not found: the blob storage has no blob at the path {:?}",
                        format!("{name}/present-object")
                    )
                );
                false
            }
        }
    }

    async fn blob_get_container(&self, name: String) -> bool {
        let container =
            golem_rust::bindings::wasi::blobstore::blobstore::get_container(name.clone())
                .await
                .unwrap();
        assert_eq!(container.name().unwrap(), name);
        assert_eq!(container.info().unwrap().name, name);
        true
    }

    async fn blob_has_object(&self, name: String, object: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        container.has_object(object).await.unwrap()
    }

    async fn blob_object_info(&self, name: String, object: String) -> bool {
        let container =
            golem_rust::bindings::wasi::blobstore::blobstore::get_container(name.clone())
                .await
                .unwrap();
        let metadata = match container.object_info(object.clone()).await {
            Ok(metadata) => metadata,
            Err(error) => {
                assert_eq!(object, "missing-object");
                assert!(error.contains("Object does not exist"));
                return false;
            }
        };
        assert_eq!(metadata.container, name);
        assert_eq!(metadata.name, object);
        assert_eq!(metadata.size, 7);
        assert!(metadata.created_at > 0);
        true
    }

    async fn blob_get_data(&self, name: String, object: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        let data = match container.get_data(object.clone(), 1, 3).await {
            Ok(data) => data,
            Err(error) => {
                assert_eq!(object, "missing-object");
                assert!(error.contains("Object does not exist"));
                return false;
            }
        };
        assert_eq!(data.incoming_value_consume_sync().unwrap(), vec![3, 5, 7]);
        true
    }

    async fn blob_write_data(&self, name: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        let value =
            golem_rust::bindings::wasi::blobstore::types::OutgoingValue::new_outgoing_value();
        let (mut writer, reader) = golem_rust::wit_stream::new::<u8>();
        value.outgoing_value_write_body(reader).unwrap();
        assert!(
            writer
                .write_all(vec![1, 3, 5, 7, 9, 11, 13])
                .await
                .is_empty()
        );
        drop(writer);
        container
            .write_data("written-object".to_string(), &value)
            .await
            .unwrap();
        true
    }

    async fn blob_clear(&self, name: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        container.clear().await.unwrap();
        true
    }

    async fn blob_delete_object(&self, name: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        container
            .delete_object("present-object".to_string())
            .await
            .is_ok()
    }

    async fn blob_delete_objects(&self, name: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        container
            .delete_objects(
                [
                    "second-object",
                    "present-object",
                    "second-object",
                    "missing-object",
                ]
                .map(String::from)
                .to_vec(),
            )
            .await
            .unwrap();
        true
    }

    async fn blob_is_empty(&self, name: String) -> bool {
        let container =
            golem_rust::bindings::wasi::blobstore::blobstore::get_container(name.clone())
                .await
                .unwrap();
        assert_eq!(container.name().unwrap(), name);
        assert_eq!(container.info().unwrap().name, name);
        container
            .list_objects()
            .await
            .unwrap()
            .collect()
            .await
            .is_empty()
    }

    async fn blob_list_objects(&self, name: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        let mut objects = container.list_objects().await.unwrap().collect().await;
        objects.sort();
        assert_eq!(
            objects,
            vec!["present-object".to_string(), "second-object".to_string()]
        );
        true
    }

    async fn blob_check_object(&self, name: String, object: String) -> bool {
        let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
            .await
            .unwrap();
        assert_eq!(container.object_info(object.clone()).await.unwrap().size, 7);
        let data = container.get_data(object, 0, 6).await.unwrap();
        assert_eq!(
            data.incoming_value_consume_sync().unwrap(),
            vec![1, 3, 5, 7, 9, 11, 13]
        );
        true
    }

    async fn blob_list_snapshot_checks(&self, name: String) -> bool {
        let container =
            golem_rust::bindings::wasi::blobstore::blobstore::get_container(name.clone())
                .await
                .unwrap();
        let mut partial = container.list_objects().await.unwrap();
        let first = partial.next().await.unwrap();
        assert!(first == "present-object" || first == "second-object");
        drop(partial);
        assert!(self.blob_list_objects(name.clone()).await);
        let empty = golem_rust::bindings::wasi::blobstore::blobstore::create_container(format!(
            "{name}-empty"
        ))
        .await
        .unwrap();
        assert!(
            empty
                .list_objects()
                .await
                .unwrap()
                .collect()
                .await
                .is_empty()
        );
        true
    }

    async fn drop_pending_blob_call(
        &self,
        operation: String,
        name: String,
        cancel: PromiseId,
    ) -> bool {
        if operation == "drop_initiating_create" {
            assert!(futures::FutureExt::now_or_never(self.blob_create_container(name)).is_none());
            println!("blobstore future dropped");
            return false;
        }
        if operation == "drop_initiating_delete" {
            assert!(futures::FutureExt::now_or_never(self.blob_delete_container(name)).is_none());
            println!("blobstore future dropped");
            return false;
        }
        if operation == "drop_initiating_copy" {
            assert!(futures::FutureExt::now_or_never(self.blob_copy_object(name)).is_none());
            println!("blobstore future dropped");
            return false;
        }
        if operation == "drop_initiating_move" {
            assert!(futures::FutureExt::now_or_never(self.blob_move_object(name)).is_none());
            println!("blobstore future dropped");
            return false;
        }
        if operation == "drop_initiating_write_data" {
            let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
                .await
                .unwrap();
            let value =
                golem_rust::bindings::wasi::blobstore::types::OutgoingValue::new_outgoing_value();
            let (mut writer, reader) = golem_rust::wit_stream::new::<u8>();
            value.outgoing_value_write_body(reader).unwrap();
            assert!(
                writer
                    .write_all(vec![1, 3, 5, 7, 9, 11, 13])
                    .await
                    .is_empty()
            );
            assert!(
                futures::FutureExt::now_or_never(
                    container.write_data("written-object".to_string(), &value)
                )
                .is_none()
            );
            // The retained write owns its initial bytes, not this still-writable stream.
            assert!(writer.write_all(vec![17, 19]).await.is_empty());
            drop(writer);
            println!("blobstore future dropped");
            container
                .write_data("suffix-object".to_string(), &value)
                .await
                .unwrap();
            drop(value);
            assert_eq!(
                container
                    .object_info("suffix-object".to_string())
                    .await
                    .unwrap()
                    .size,
                9
            );
            assert_eq!(
                container
                    .get_data("suffix-object".to_string(), 0, 8)
                    .await
                    .unwrap()
                    .incoming_value_consume_sync()
                    .unwrap(),
                vec![1, 3, 5, 7, 9, 11, 13, 17, 19]
            );
            return false;
        }
        if operation == "drop_initiating_clear" {
            let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
                .await
                .unwrap();
            assert!(futures::FutureExt::now_or_never(container.clear()).is_none());
            println!("blobstore future dropped");
            return false;
        }
        if operation == "drop_initiating_delete_object" {
            let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
                .await
                .unwrap();
            assert!(
                futures::FutureExt::now_or_never(
                    container.delete_object("present-object".to_string())
                )
                .is_none()
            );
            println!("blobstore future dropped");
            return false;
        }
        if operation == "drop_initiating_delete_objects" {
            let container = golem_rust::bindings::wasi::blobstore::blobstore::get_container(name)
                .await
                .unwrap();
            assert!(
                futures::FutureExt::now_or_never(
                    container.delete_objects(
                        [
                            "second-object",
                            "present-object",
                            "second-object",
                            "missing-object"
                        ]
                        .map(String::from)
                        .to_vec()
                    )
                )
                .is_none()
            );
            println!("blobstore future dropped");
            return false;
        }
        match futures::future::select(
            Box::pin(async {
                match operation.as_str() {
                    "create_container" => self.blob_create_container(name).await,
                    "delete_container" => self.blob_delete_container(name).await,
                    "copy_object" => self.blob_copy_object(name).await,
                    "move_object" => self.blob_move_object(name).await,
                    "clear" => self.blob_clear(name).await,
                    "delete_object" => self.blob_delete_object(name).await,
                    "delete_objects" => self.blob_delete_objects(name).await,
                    "write_data" => self.blob_write_data(name).await,
                    "container_exists" => self.blob_container_exists(name).await,
                    "get_data" => self.blob_get_data(name, "present-object".to_string()).await,
                    "list_objects" => self.blob_list_objects(name).await,
                    _ => panic!("unknown blobstore operation"),
                }
            }),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left((result, _)) => result,
            futures::future::Either::Right((_, read)) => {
                drop(read);
                println!("blobstore future dropped");
                false
            }
        }
    }

    async fn hold_quota(&self, resource: String, release: PromiseId, share_token: bool) {
        let token = Rc::new(QuotaToken::new(&resource, 1));
        let reservation = token
            .reserve(1)
            .await
            .expect("holder failed to reserve one unit");
        if share_token {
            self.shared_quota_token.replace(Some(token.clone()));
        }
        println!("quota holder reserved its unit");
        await_promise(&release).await;
        reservation.commit(0).await;
    }

    async fn take_quota(&self, resource: Option<String>) {
        let token = match resource {
            Some(resource) => Rc::new(QuotaToken::new(&resource, 1)),
            None => self
                .shared_quota_token
                .borrow()
                .clone()
                .expect("holder has not shared its token"),
        };
        let reservation = token
            .reserve(1)
            .await
            .expect("waiter failed to reserve one unit");
        reservation.commit(1).await;
    }

    async fn release_quota_holder(&self, release: PromiseId) -> bool {
        complete_promise(&release, &[]).await
    }

    async fn drop_pending_quota(&self, resource: String, cancel: PromiseId) -> bool {
        let token = QuotaToken::new(&resource, 1);
        match futures::future::select(Box::pin(token.reserve(1)), Box::pin(await_promise(&cancel)))
            .await
        {
            futures::future::Either::Left((reservation, _)) => {
                reservation.unwrap().commit(0).await;
                true
            }
            futures::future::Either::Right((_, reserve)) => {
                drop(reserve);
                println!("quota reserve future dropped");
                false
            }
        }
    }

    async fn commit_quota(&self, resource: String, reserved: u64, used: u64) {
        let token = QuotaToken::new(&resource, reserved);
        token.reserve(reserved).await.unwrap().commit(used).await;
    }

    async fn commit_quota_after_dropping_its_token(
        &self,
        resource: String,
        reserved: u64,
        used: u64,
    ) {
        let token = QuotaToken::new(&resource, reserved);
        let reservation = token.reserve(reserved).await.unwrap();
        drop(token);
        reservation.commit(used).await;
    }

    async fn commit_shared_quota(&self, resource: String) {
        let token = QuotaToken::new(&resource, 2);
        let reservation = token.reserve(2).await.unwrap();
        self.shared_quota_token.replace(Some(Rc::new(token)));
        reservation.commit(1).await;
    }

    fn split_shared_quota(&self) -> bool {
        let mut shared = self.shared_quota_token.borrow_mut();
        let token = Rc::get_mut(shared.as_mut().expect("a shared quota token"))
            .expect("the reservation does not borrow its token");
        drop(token.split(1));
        true
    }

    async fn drop_pending_quota_commit(&self, resource: String, cancel: PromiseId) -> bool {
        let token = QuotaToken::new(&resource, 2);
        let reservation = token.reserve(2).await.expect("reserve two units");
        match futures::future::select(
            Box::pin(reservation.commit(1)),
            Box::pin(await_promise(&cancel)),
        )
        .await
        {
            futures::future::Either::Left(((), _)) => true,
            futures::future::Either::Right((_, commit)) => {
                drop(commit);
                drop(token);
                println!("quota commit future and token dropped");
                false
            }
        }
    }

    fn split_and_merge_quota(&self) -> (QuotaToken, QuotaToken, QuotaToken) {
        let mut parent = QuotaToken::new("replayed-quota", 71);
        let child = parent.split(19);
        parent.merge(QuotaToken::new("replayed-quota", 11));
        (parent, child, QuotaToken::new("replayed-quota", 7))
    }

    async fn local_quota_transfers(&self, source: Option<String>) -> Vec<QuotaToken> {
        use golem_rust::{FromSchema, IntoSchema, decode_schema_value, encode_schema_value_async};

        let mut tokens = match source {
            Some(source) => {
                let mut client = SharedTallyClient::upsert(source).await;
                let invocation = client.trigger_split_and_merge_quota().await.unwrap();
                let (first, _, _) = invocation.await_result().await.unwrap();
                let (second, _, _) = invocation.await_result().await.unwrap();
                vec![first, second]
            }
            None => vec![
                QuotaToken::new("local-quota", 13),
                QuotaToken::new("local-quota", 13),
            ],
        };
        for _ in 0..3 {
            let (mut writer, stream) = AgentStream::<QuotaToken>::new();
            let wire = encode_schema_value_async(&stream.to_value()).await.unwrap();
            let value = decode_schema_value(wire).unwrap();
            let mut stream = AgentStream::<QuotaToken>::from_value(&value).unwrap();
            spawn_local(async move {
                for token in tokens {
                    writer.write_one(token).await.unwrap();
                }
                writer.close().await.unwrap();
            });
            tokens = Vec::new();
            while let Some(token) = stream.next().await {
                let token = token.unwrap();
                token.reserve(0).await.unwrap().commit(0).await;
                tokens.push(token);
            }
        }
        tokens
    }

    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        Self::add(&self.total, &self.additions, amount)
    }

    async fn add_in_background(&self, release: PromiseId, amount: u64) -> String {
        let total = self.total.clone();
        let additions = self.additions.clone();
        spawn_local(async move {
            await_promise(&release).await;
            Self::add(&total, &additions, amount);
        });
        "returned".to_string()
    }

    async fn observe_when_released(&self, release: Option<PromiseId>, amount: u64) -> String {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        Self::add(&self.total, &self.additions, amount);
        observed_attribution()
    }

    async fn observe_scope(&self) -> String {
        let scope = golem_rust::permissions::wallet()
            .await
            .iter()
            .any(|card| matches!(card, golem_rust::permissions::WalletCard::Scope(_)));
        format!(
            "{} scope={}",
            observed_attribution(),
            if scope { "yes" } else { "no" }
        )
    }

    async fn add_after_sleep(&self, secs: u64, amount: u64) -> u64 {
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(secs.saturating_mul(1_000_000_000))
            .await;
        Self::add(&self.total, &self.additions, amount)
    }

    async fn trap_when_released(&self, release: Option<PromiseId>) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        panic!("trap_when_released traps")
    }

    fn write_stderr(&self, lines: u32) -> u32 {
        for line in 0..lines {
            eprintln!("write_stderr line {line}");
        }
        lines
    }

    async fn hold_span_until_released(&self, release: PromiseId) -> String {
        let span = start_span("held");
        let span_id = current_context().span_id();
        *self.held_span.borrow_mut() = Some(span);
        await_promise(&release).await;
        span_id
    }

    fn finish_held_span(&self, value: String) -> bool {
        let Some(span) = self.held_span.borrow_mut().take() else {
            return false;
        };
        span.set_attribute("value", &AttributeValue::String(value));
        span.finish();
        true
    }

    async fn add_after_http(&self, url: String, amount: u64) -> u64 {
        let request = golem_rust::http::Request::post(url)
            .body(Vec::new())
            .expect("the request is valid");
        let response = golem_rust::http::send(request)
            .await
            .expect("the request succeeds");
        golem_rust::http::response_bytes(response)
            .await
            .expect("the response body is read");
        Self::add(&self.total, &self.additions, amount)
    }

    async fn post_each(&self, url: String, n: u64) -> Vec<u16> {
        let mut statuses = Vec::new();
        for _ in 0..n {
            let request = golem_rust::http::Request::post(url.clone())
                .header("idempotency-key", "post-each")
                .body(Vec::new())
                .expect("the request is valid");
            let response = golem_rust::http::send(request)
                .await
                .expect("the request succeeds");
            statuses.push(response.status().as_u16());
            golem_rust::http::response_bytes(response)
                .await
                .expect("the response body is read");
        }
        statuses
    }

    async fn add_stream(&self, mut input: AgentStream<u64>) -> u64 {
        let mut sum = 0;
        while let Some(item) = input.next().await {
            sum += item.expect("the input stream fails");
        }
        Self::add(&self.total, &self.additions, sum)
    }

    fn count_to(&self, release: Option<PromiseId>, n: u64) -> AgentStream<u64> {
        let (mut writer, output) = AgentStream::new();
        let total = self.total.clone();
        let additions = self.additions.clone();
        spawn_local(async move {
            if let Some(release) = release {
                await_promise(&release).await;
            }
            writer
                .write_all(1..=n)
                .await
                .expect("the output stream accepts the items");
            writer.close().await.expect("the output stream closes");
            Self::add(&total, &additions, n);
        });
        output
    }

    fn count_beside_cancel_watcher(&self, n: u64) -> AgentStream<u64> {
        spawn_local(async {
            invocation_context::cancel_requested().await;
        });
        self.count_to(None, n)
    }

    fn total(&self) -> u64 {
        self.total.get()
    }

    fn read_total(&self) -> u64 {
        self.total.get()
    }

    fn additions(&self) -> Vec<u64> {
        self.additions.borrow().clone()
    }

    async fn spin_then_wait(&self, n: u64, release: PromiseId) -> u64 {
        for _ in 0..n {
            self.spins.set(self.spins.get() + 1);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        await_promise(&release).await;
        self.spins.get()
    }

    fn add_spins(&self) -> u64 {
        let spins = self.spins.get();
        Self::add(&self.total, &self.additions, spins);
        spins
    }

    async fn leave_waiter(&self, millis: u64, amount: u64) -> String {
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(1_000).await;
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let total = self.total.clone();
        let additions = self.additions.clone();
        spawn_local(async move {
            let _ = woken.await;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(millis.saturating_mul(1_000_000))
                .await;
            Self::add(&total, &additions, amount);
            golem_rust::oplog_commit(1).await;
        });
        "returned".to_string()
    }

    async fn leave_worker(&self, action: String, url: String) -> String {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let total = self.total.clone();
        let additions = self.additions.clone();
        let woken_work_waiters = self.woken_work_waiters.clone();
        let probe_reports = self.probe_reports.clone();
        let kept_client = self.kept_client.clone();
        spawn_local(async move {
            let _ = woken.await;
            match action.as_str() {
                "set-policy" => set_retry_policy(&NamedRetryPolicy {
                    name: "woken".to_string(),
                    priority: 1,
                    predicate: RetryPredicate {
                        nodes: vec![PredicateNode::PredTrue],
                    },
                    policy: RetryPolicy {
                        nodes: vec![PolicyNode::Periodic(1_000_000_000u64)],
                    },
                }),
                "custom" => {
                    let result = Durability::<String, String>::new(
                        "golem-it",
                        "woken",
                        DurableFunctionType::WriteRemote,
                        &(),
                    )
                    .run_infallible_async(|| async { "woken".to_string() })
                    .await;
                    assert_eq!(result, "woken");
                }
                "http" => post_and_read(url, b"woken").await,
                "http-untraced" => {
                    golem_rust::bindings::golem::api::context::allow_forwarding_trace_context_headers(
                        false,
                    );
                    post_and_read(url, b"woken").await
                }
                "identify" => probe_reports.borrow_mut().push(observed_attribution()),
                "schedule-kept" => {
                    let client = kept_client.borrow().clone().expect("a kept client");
                    let accepted = client
                        .schedule(
                            Datetime {
                                seconds: 4_102_444_800,
                                nanoseconds: 0,
                            },
                            "total".to_string(),
                            golem_rust::encode_schema_value(&golem_rust::SchemaValue::Record {
                                fields: Vec::new(),
                            })
                            .expect("method input"),
                        )
                        .await
                        .is_ok();
                    probe_reports
                        .borrow_mut()
                        .push(format!("scheduled={accepted}"));
                }
                "print" => println!("woken line"),
                "print-later" => {
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(1_000_000_000).await;
                    println!("late woken line");
                }
                "read-cancel" => {
                    let requested = invocation_context::is_cancel_requested();
                    let cancel =
                        std::pin::pin!(invocation_context::cancel_requested().into_future());
                    let timeout = std::pin::pin!(
                        golem_rust::wasip3::clocks::monotonic_clock::wait_for(200_000_000)
                    );
                    let delivered = matches!(
                        futures::future::select(cancel, timeout).await,
                        futures::future::Either::Left(_)
                    );
                    probe_reports
                        .borrow_mut()
                        .push(format!("requested={requested} delivered={delivered}"));
                }
                other => panic!("unknown action {other}"),
            }
            for waiter in std::mem::take(&mut *woken_work_waiters.borrow_mut()) {
                let _ = waiter.send(());
            }
            Self::add(&total, &additions, 1);
            golem_rust::oplog_commit(1).await;
        });
        "returned".to_string()
    }

    fn wake_waiters(&self) -> u64 {
        let waiters = std::mem::take(&mut *self.waiters.borrow_mut());
        let count = waiters.len() as u64;
        for waiter in waiters {
            let _ = waiter.send(());
        }
        count
    }

    async fn keep_client_and_wake(&self, target: String) -> u64 {
        let input = golem_rust::encode_schema_value(&golem_rust::SchemaValue::Record {
            fields: vec![golem_rust::SchemaValue::String(target)],
        })
        .expect("constructor input");
        let client = WasmRpc::upsert("SharedTally".into(), input)
            .await
            .expect("upsert binding");
        *self.kept_client.borrow_mut() = Some(Rc::new(client));
        self.wake_and_await_woken_work().await
    }

    async fn wake_until_woken_line(&self) -> u64 {
        println!("waking line");
        self.wake_and_await_woken_work().await
    }

    async fn wake_then_post(&self, url: String) -> u64 {
        let woken = self.wake_and_await_woken_work().await;
        post_and_read(url, b"waker").await;
        woken
    }

    async fn read_and_leave_worker(&self, action: String, url: String) -> String {
        self.leave_worker(action, url).await
    }

    async fn read_until_woken_work(&self) -> u64 {
        self.wake_and_await_woken_work().await
    }

    async fn wake_after_cancel(&self, ctx: InvocationContext) -> u64 {
        ctx.signal().cancelled().await;
        self.wake_and_await_woken_work().await
    }

    async fn wait_local(&self, amount: u64) -> u64 {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let _ = woken.await;
        Self::add(&self.total, &self.additions, amount)
    }

    async fn probe_when_released(&self, release: Option<PromiseId>, probe: String) -> String {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        self.probe_reports
            .borrow_mut()
            .push(format!("read {}", Self::read_caller()));
        Self::call_probe(&self.probe_reports, probe).await
    }

    async fn probe_in_background(&self, release: PromiseId, probe: String) -> String {
        let reports = self.probe_reports.clone();
        spawn_local(async move {
            await_promise(&release).await;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(10_000_000).await;
            reports
                .borrow_mut()
                .push(format!("read {}", Self::read_caller()));
            Self::call_probe(&reports, probe).await;
        });
        "returned".to_string()
    }

    async fn leave_probe_waiter(&self, millis: u64, probe: String) -> String {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let reports = self.probe_reports.clone();
        spawn_local(async move {
            let _ = woken.await;
            if millis > 0 {
                golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                    millis.saturating_mul(1_000_000),
                )
                .await;
            }
            reports
                .borrow_mut()
                .push(format!("read {}", Self::read_caller()));
            Self::call_probe(&reports, probe).await;
        });
        "returned".to_string()
    }

    async fn leave_probe_waiter_until_released(&self, release: PromiseId, probe: String) -> String {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let reports = self.probe_reports.clone();
        spawn_local(async move {
            let _ = woken.await;
            await_promise(&release).await;
            reports
                .borrow_mut()
                .push(format!("read {}", Self::read_caller()));
            Self::call_probe(&reports, probe).await;
        });
        "returned".to_string()
    }

    async fn leave_scope_waiter(&self) -> u64 {
        async fn inspectable_scope_cards() -> Vec<golem_rust::permissions::CardId> {
            let mut ids = Vec::new();
            for card in golem_rust::permissions::wallet().await {
                if let golem_rust::permissions::WalletCard::Scope(scope) = card
                    && scope.inspect().await.is_ok()
                {
                    ids.push(scope.id().await);
                }
            }
            ids
        }

        let before = inspectable_scope_cards().await;
        let count = before.len() as u64;
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let reports = self.probe_reports.clone();
        let observed = self.woken_work_waiters.clone();
        spawn_local(async move {
            let _ = woken.await;
            let after = inspectable_scope_cards().await;
            let original = after.iter().filter(|id| before.contains(id)).count();
            reports
                .borrow_mut()
                .push(format!("scope={} original={original}", after.len()));
            for waiter in std::mem::take(&mut *observed.borrow_mut()) {
                let _ = waiter.send(());
            }
        });
        count
    }

    async fn wake_waiters_and_wait(&self, release: PromiseId) -> u64 {
        let waiters = std::mem::take(&mut *self.waiters.borrow_mut());
        let count = waiters.len() as u64;
        for waiter in waiters {
            let _ = waiter.send(());
        }
        await_promise(&release).await;
        count
    }

    fn probe_reports(&self) -> Vec<String> {
        self.probe_reports.borrow().clone()
    }

    async fn set_policy_when_released(&self, release: PromiseId, name: String) {
        await_promise(&release).await;
        set_retry_policy(&NamedRetryPolicy {
            name,
            priority: 1,
            predicate: RetryPredicate {
                nodes: vec![PredicateNode::PredTrue],
            },
            policy: RetryPolicy {
                nodes: vec![
                    PolicyNode::CountBox(CountBoxConfig {
                        max_retries: 3,
                        inner: 1,
                    }),
                    PolicyNode::Periodic(1_000_000_000u64),
                ],
            },
        });
    }

    async fn remove_policy_when_released(&self, release: PromiseId, name: String) {
        await_promise(&release).await;
        remove_retry_policy(&name);
    }

    fn policy_names(&self) -> Vec<String> {
        let mut names: Vec<String> = get_retry_policies()
            .into_iter()
            .map(|policy| policy.name)
            .collect();
        names.sort();
        names
    }

    async fn make_directories(&self, release: PromiseId, prefix: String, n: u64) -> u64 {
        await_promise(&release).await;
        let root = filesystem_root();
        for index in 0..n {
            root.create_directory_at(format!("{prefix}{index}"))
                .await
                .expect("create a directory");
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        n
    }

    async fn count_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64> {
        await_promise(&release).await;
        let root = filesystem_root();
        let mut counts = Vec::new();
        for _ in 0..rounds {
            let mut count = 0;
            for index in 0..rounds {
                let opened = root
                    .open_at(
                        golem_rust::wasip3::filesystem::types::PathFlags::empty(),
                        format!("{prefix}{index}"),
                        golem_rust::wasip3::filesystem::types::OpenFlags::DIRECTORY,
                        golem_rust::wasip3::filesystem::types::DescriptorFlags::READ,
                    )
                    .await;
                if opened.is_ok() {
                    count += 1;
                }
            }
            self.directory_counts.borrow_mut().push(count);
            counts.push(count);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        counts
    }

    async fn list_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64> {
        await_promise(&release).await;
        let root = filesystem_root();
        let mut counts = Vec::new();
        for _ in 0..rounds {
            let (entries, result) = root.read_directory();
            let entries = entries.collect().await;
            result.await.expect("list the root directory");
            let count = entries
                .iter()
                .filter(|entry| entry.name.starts_with(&prefix))
                .count() as u64;
            self.directory_counts.borrow_mut().push(count);
            counts.push(count);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        counts
    }

    fn directory_counts(&self) -> Vec<u64> {
        self.directory_counts.borrow().clone()
    }

    async fn grow_file(&self, release: PromiseId, name: String, n: u64) -> u64 {
        use golem_rust::wasip3::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        let file = filesystem_root()
            .open_at(
                PathFlags::empty(),
                name,
                OpenFlags::CREATE,
                DescriptorFlags::WRITE,
            )
            .await
            .expect("create the file");
        await_promise(&release).await;
        for size in 1..=n {
            file.set_size(size).await.expect("grow the file");
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        n
    }

    async fn measure_file(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64> {
        use wasip2::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        await_promise(&release).await;
        let (root, _) = wasip2::filesystem::preopens::get_directories()
            .into_iter()
            .next()
            .expect("a preopened directory");
        let mut lengths = Vec::new();
        for _ in 0..rounds {
            let file = root
                .open_at(
                    PathFlags::empty(),
                    &name,
                    OpenFlags::empty(),
                    DescriptorFlags::READ,
                )
                .expect("open the file");
            let stream = file.read_via_stream(0).expect("read the file");
            let mut length = 0;
            loop {
                let timer = wasip2::clocks::monotonic_clock::subscribe_duration(3_600_000_000_000);
                let readable = stream.subscribe();
                let ready = wasip2::io::poll::poll(&[&timer, &readable]);
                assert_eq!(ready, vec![1], "only the file stream is ready");
                match stream.read(64 * 1024) {
                    Ok(bytes) => length += bytes.len() as u64,
                    Err(wasip2::io::streams::StreamError::Closed) => break,
                    Err(error) => panic!("reading the file failed: {error:?}"),
                }
            }
            self.file_lengths.borrow_mut().push(length);
            lengths.push(length);
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(1_000_000).await;
        }
        lengths
    }

    async fn append_bytes(&self, release: PromiseId, name: String, n: u64) -> u64 {
        use golem_rust::wasip3::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        let file = filesystem_root()
            .open_at(
                PathFlags::empty(),
                name,
                OpenFlags::CREATE,
                DescriptorFlags::WRITE,
            )
            .await
            .expect("create the file");
        await_promise(&release).await;
        let (mut writer, data) = golem_rust::wasip3::wit_stream::new();
        let completion = file.write_via_stream(data, 0);
        for _ in 0..n {
            let unwritten = writer.write_all(vec![b'x']).await;
            assert!(unwritten.is_empty(), "the stream accepts the byte");
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        drop(writer);
        completion.await.expect("append the bytes");
        n
    }

    async fn read_lengths(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64> {
        use golem_rust::wasip3::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        await_promise(&release).await;
        let mut lengths = Vec::new();
        for _ in 0..rounds {
            let file = filesystem_root()
                .open_at(
                    PathFlags::empty(),
                    name.clone(),
                    OpenFlags::empty(),
                    DescriptorFlags::READ,
                )
                .await
                .expect("open the file");
            let (bytes, result) = file.read_via_stream(0);
            let length = bytes.collect().await.len() as u64;
            result.await.expect("read the file");
            self.file_lengths.borrow_mut().push(length);
            lengths.push(length);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        lengths
    }

    fn file_lengths(&self) -> Vec<u64> {
        self.file_lengths.borrow().clone()
    }

    async fn write_across_release(&self, release: PromiseId, name: String, n: u64) -> Vec<u64> {
        use golem_rust::wasip3::filesystem::types as p3;
        use wasip2::filesystem::types as p2;
        let (root, _) = wasip2::filesystem::preopens::get_directories()
            .into_iter()
            .next()
            .expect("a preopened directory");
        let p2_file = root
            .open_at(
                p2::PathFlags::empty(),
                &format!("{name}.p2"),
                p2::OpenFlags::CREATE,
                p2::DescriptorFlags::WRITE,
            )
            .expect("create the Preview 2 file");
        let p2_stream = p2_file
            .write_via_stream(0)
            .expect("open the Preview 2 stream");
        let p3_file = filesystem_root()
            .open_at(
                p3::PathFlags::empty(),
                format!("{name}.p3"),
                p3::OpenFlags::CREATE,
                p3::DescriptorFlags::WRITE,
            )
            .await
            .expect("create the Preview 3 file");
        let (mut p3_writer, data) = golem_rust::wasip3::wit_stream::new();
        let p3_completion = p3_file.write_via_stream(data, 0);
        let mut readers = None;
        let (mut p2_read, mut p3_read) = (0, 0);
        for round in 0..2 {
            if round == 1 {
                await_promise(&release).await;
            }
            for _ in 0..n {
                p2_stream
                    .blocking_write_and_flush(b"x")
                    .expect("write to the Preview 2 stream");
                let unwritten = p3_writer.write_all(vec![b'x']).await;
                assert!(
                    unwritten.is_empty(),
                    "the Preview 3 stream accepts the byte"
                );
            }
            if readers.is_none() {
                let p2_input = root
                    .open_at(
                        p2::PathFlags::empty(),
                        &format!("{name}.p2"),
                        p2::OpenFlags::empty(),
                        p2::DescriptorFlags::READ,
                    )
                    .expect("open the Preview 2 file for reading")
                    .read_via_stream(0)
                    .expect("open the Preview 2 input stream");
                let p3_input = filesystem_root()
                    .open_at(
                        p3::PathFlags::empty(),
                        format!("{name}.p3"),
                        p3::OpenFlags::empty(),
                        p3::DescriptorFlags::READ,
                    )
                    .await
                    .expect("open the Preview 3 file for reading")
                    .read_via_stream(0);
                readers = Some((p2_input, p3_input));
            }
            let (p2_input, (p3_bytes, _)) = readers.as_mut().expect("the readers are open");
            for _ in 0..n {
                p2_read += p2_input
                    .blocking_read(1)
                    .expect("read the Preview 2 input stream")
                    .len() as u64;
                p3_read += u64::from(p3_bytes.next().await.is_some());
            }
        }
        drop(p2_stream);
        drop(p3_writer);
        p3_completion.await.expect("finish the Preview 3 stream");
        drop(readers);
        vec![
            p2_file.stat().expect("stat the Preview 2 file").size,
            p3_file.stat().await.expect("stat the Preview 3 file").size,
            p2_read,
            p3_read,
        ]
    }

    async fn add_unless_cancelled(
        &self,
        ctx: InvocationContext,
        release: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled> {
        let signal = ctx.signal();
        let mut cancelled = std::pin::pin!(signal.cancelled());
        let mut released = std::pin::pin!(await_promise(&release));
        std::future::poll_fn(|cx| {
            if let std::task::Poll::Ready(cancelled) = cancelled.as_mut().poll(cx) {
                return std::task::Poll::Ready(Err(cancelled));
            }
            released.as_mut().poll(cx).map(|_| Ok(()))
        })
        .await?;
        Ok(Self::add(&self.total, &self.additions, amount))
    }
}

/// A serial agent that calls the `SharedTally` methods that take or return streams.
#[agent_definition(serial = true)]
pub trait SharedTallyStreamCaller {
    fn new(name: String) -> Self;

    /// Creates a promise that `add_stream` can wait for.
    async fn create_release(&self) -> PromiseId;

    /// Calls `add_stream` on `SharedTally(tally)` with an input stream that sends `first`, waits
    /// for `release`, then sends `rest` and closes. Returns the tally's result.
    async fn add_stream(
        &self,
        tally: String,
        first: u64,
        release: PromiseId,
        rest: Vec<u64>,
    ) -> u64;

    /// Calls `count_to` on `SharedTally(tally)` and collects the stream it returns.
    async fn collect_count(&self, tally: String, release: Option<PromiseId>, n: u64) -> Vec<u64>;

    /// Calls `count_beside_cancel_watcher` on `SharedTally(tally)` and collects the stream it
    /// returns.
    async fn collect_count_beside_cancel_watcher(&self, tally: String, n: u64) -> Vec<u64>;

    /// Returns a stream at once. Its producer, which runs after this method returned, calls
    /// `caller_summary` on `InvocationContextProbe(probe)`, writes what the probe saw and closes
    /// the stream.
    fn probe_stream(&self, probe: String) -> AgentStream<String>;

    /// Calls `probe_stream` on `SharedTallyStreamCaller(target)` and collects the stream it
    /// returns.
    async fn collect_probe_stream(&self, target: String, probe: String) -> Vec<String>;
}

struct SharedTallyStreamCallerImpl;

#[agent_implementation]
impl SharedTallyStreamCaller for SharedTallyStreamCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn add_stream(
        &self,
        tally: String,
        first: u64,
        release: PromiseId,
        rest: Vec<u64>,
    ) -> u64 {
        let (mut writer, input) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(first)
                .await
                .expect("the input stream accepts the first item");
            await_promise(&release).await;
            writer
                .write_all(rest)
                .await
                .expect("the input stream accepts the other items");
            writer.close().await.expect("the input stream closes");
        });
        SharedTallyClient::upsert(tally)
            .await
            .add_stream(input)
            .await
    }

    async fn collect_count(&self, tally: String, release: Option<PromiseId>, n: u64) -> Vec<u64> {
        SharedTallyClient::upsert(tally)
            .await
            .count_to(release, n)
            .await
            .collect()
            .await
            .expect("the output stream is read to its end")
    }

    async fn collect_count_beside_cancel_watcher(&self, tally: String, n: u64) -> Vec<u64> {
        SharedTallyClient::upsert(tally)
            .await
            .count_beside_cancel_watcher(n)
            .await
            .collect()
            .await
            .expect("the output stream is read to its end")
    }

    fn probe_stream(&self, probe: String) -> AgentStream<String> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            let summary = InvocationContextProbeClient::upsert(probe)
                .await
                .caller_summary()
                .await;
            writer
                .write_one(summary)
                .await
                .expect("the output stream accepts the probe's summary");
            writer.close().await.expect("the output stream closes");
        });
        output
    }

    async fn collect_probe_stream(&self, target: String, probe: String) -> Vec<String> {
        SharedTallyStreamCallerClient::upsert(target)
            .await
            .probe_stream(probe)
            .await
            .collect()
            .await
            .expect("the output stream is read to its end")
    }
}

/// A serial agent that calls `SharedTally` methods that wait.
#[agent_definition(serial = true)]
pub trait SharedTallyCaller {
    fn new(name: String) -> Self;

    /// Calls `add_when_released` on `SharedTally(tally)` and returns the tally's result.
    async fn add_when_released(&self, tally: String, release: PromiseId, amount: u64) -> u64;
}

struct SharedTallyCallerImpl;

#[agent_implementation]
impl SharedTallyCaller for SharedTallyCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn add_when_released(&self, tally: String, release: PromiseId, amount: u64) -> u64 {
        SharedTallyClient::upsert(tally)
            .await
            .add_when_released(Some(release), amount)
            .await
    }
}

/// An agent with `serial = false` whose constructor creates a promise and waits for it before it
/// returns.
#[agent_definition(serial = false)]
pub trait GatedSharedTally {
    async fn new(name: String) -> Self;

    /// Whether the constructor returned before this method ran.
    fn constructed(&self) -> bool;
}

struct GatedSharedTallyImpl {
    constructed: bool,
}

#[agent_implementation]
impl GatedSharedTally for GatedSharedTallyImpl {
    async fn new(_name: String) -> Self {
        await_promise(&create_promise().await).await;
        Self { constructed: true }
    }

    fn constructed(&self) -> bool {
        self.constructed
    }
}
