# Exact-path filesystem inspection

Read this when changing external file reads, how they reach the resident filesystem, activation, filesystem isolation,
or worker lifecycle interactions. This is an executor observation protocol, not an HTTP handler
or a durable stream. Initialization/reconstruction can execute guest code; inspection itself
does not invoke an exported method or append an invocation to the oplog.

The CLI's existing file-contents command already reaches this executor operation through REST.
The metadata-first stream replaces that operation's full-buffer implementation; it is not a
second filesystem API. HTTP filesystem bindings reuse it, while static initial-file serving
reads blob storage without activating an agent. Directory listing remains a separate operation,
with the same modes and the same snapshot selection.

## Ownership and wire boundary

- `golem-common/src/model/filesystem/mod.rs` owns raw read-path validation, `FileByteSelection`, metadata,
  status and typed errors, including protobuf conversions. The Rust executor API receives the
  existing `CanonicalFilePath` from `base_model/path.rs`; gRPC carries it as the string `file_path`. Root/suffix composition,
  decoded-segment checks and trailing-directory intent belong to the HTTP layer. At the executor
  boundary the raw path is revalidated as a canonical absolute file path without URI decoding.
- `golem-api-grpc/proto/golem/worker/filesystem.proto` and
  `workerexecutor/v1/worker_executor.proto` carry this contract. A stream begins with one metadata
  head or a failure, then bounded byte chunks or a terminal failure. Metadata distinguishes
  regular file, absent and forbidden. Length, offset and selected length are u64; unsatisfiable
  is explicit. Metadata-only ignores byte ranges and emits no body. An optional timestamp is
  descriptive metadata, not a live-file HTTP validator.
- `golem-service-base::model::FileReadResponse` pairs the head with a typed byte stream.
  `golem-worker-service/src/service/worker/client.rs` validates the first frame inside the routing retry
  loop, then owns the tonic stream directly. It checks framing, chunk size and selected byte
  count. It neither retries after the head nor drains a stream into an intermediate pump.
  The existing REST inspection consumer retains its Read authorization and requests Full for the
  exact canonical path it derived.

## Scheduling through production

1. Reads and listings never create an agent. `grpc/invocation.rs::get_existing_running`
   first reads `Worker::get_latest_metadata`, which decides absence and rejects a failed
   agent without loading it. A key-bound read carries its key through the file RPC, compares
   it with the stored canonical key before exposing failure status, and checks it again under
   the resident instance lock before inspection may start. A collision returns
   `AgentKeyCollision`, not the other agent's failure or file contents. It then resolves the target through
   `Worker::get_exact_existing_suspended`, which cannot create an agent and so closes the
   race with a concurrent delete, and starts it. A missing or deleted agent gives
   `WorkerExecutorError::AgentNotFound` as the first-frame failure for reads and
   `GetFileSystemNodeResult::NotFound` for listings. `FileReadHead::Absent` means only a missing
   file on an existing agent; a missing agent must not permit mounted-file fallthrough.
   An agent answers the same way while a delete
   runs on its cached generation or once the delete removed its durable state
   (`Worker::answers_as_deleted`): `ensure_not_being_deleted` refuses it before the lookup, and
   the gRPC filesystem handler turns a lifecycle failure that the delete overtook into
   `AgentNotFound`, so a racing read fails and never recreates the agent. A delete that
   failed before removing durable state leaves the agent in place, so its reads keep the
   deletion error, and a generation retired for a lost shard keeps its error unchanged. The wallet, cancel and connect paths use the same existing-only lookup and answer
   `AgentNotFound` for a missing or deleting agent; cancel and connect still reject reserved
   owners. Shared `ActiveAgents` activation survives an individual waiter's
   cancellation. Existing initialization, replay, failure, update and ephemeral lifecycle rules
   apply. A read of the live files has no
   filesystem-read-specific admission limit, semaphore, timeout or error. A read from a
   filesystem snapshot, of an unloaded or failed agent (`without_start` in
   `grpc/filesystem.rs`), does not start the agent: it takes one of its own
   `max_concurrent_restores` read slots (`StoreRestore::try_read_slot`), holds it until its body
   ends or until its client stops reading for `snapshot_read_idle_timeout` (the task of the body,
   `lifecycle/snapshot_read.rs::serve`, owns the file and the scratch directory, reads each chunk
   on request, and after the timeout closes the file, removes the directory and gives the slot
   back; the next poll of the body gives `Busy`, which is a `ReadFailure` frame on gRPC and a
   truncated body on REST, never a 429), and gives `FileReadError::Busy` (`AGENT_FILE_READS_BUSY`, HTTP 429) at once when every
   slot is taken. A listing of such an agent selects the snapshot the same way and lists one
   saved directory with `FilesystemSnapshotStore::list_directory`
   (`lifecycle/snapshot_read.rs::list_snapshot_directory`). It adds the read-only files that the
   capture record leaves out and the other names of a link group, and leaves out symbolic links,
   so each listed file reads from the same snapshot. A task of its own holds the slot and the
   scratch directory until the store call ends.
2. Reads and listings run beside invocations, never in the invocation queue. While the agent is
   resident and initialized, the invocation loop publishes its filesystem generation in
   `worker/external_reads.rs::ExternalReads` (`InnerInvocationLoop::publish_residency_once_initialized`),
   and `Worker::read_file` and `Worker::get_file_system_node` run on the caller's task against it,
   without the Store, the invocation queue or the `OwnerLane`. They never wait behind an
   invocation or behind each other and never block one, and they see the files as they are,
   including the partial writes of a running invocation. They are not recorded and do not touch
   replay. The constructor must complete first: the loop publishes only when no constructor is
   pending and no constructor run is without a result, so concurrent first reads of a created but
   uninitialized agent share its startup. Without a published residency a request queues a
   residency wait in the worker's `worker/resident_queue.rs::ResidentQueue`, which starts an
   unloaded agent like any other request, and the loop answers every such wait when it
   publishes, under the queue lock, so no request queues a wait after the publication. The queue
   keeps residency waits apart from resident work, so the loop can never select a wait as work;
   both share the queue's lifecycle. The residency ends when the resident loop run ends (`EndResidencyOnDrop`); a read or
   listing whose residency ended before its head is retried as a new request. Cancelled waits
   are pruned at enqueue, selection, idle/eviction, restart and cleanup boundaries; durable
   invocations are never pruned on caller disconnect.
3. `Worker::read_file` hands the read to a worker task (`WorkerTasks::spawn`), which calls
   `services/agent_filesystem/lifecycle/inspection/mod.rs::open_file_for_inspection`. It walks
   descriptor-relative components with no-follow semantics through the final target. Any symlink
   is forbidden. Only a regular file can be opened; directories, special files and permission
   failures are forbidden.
   Missing targets are absent. There is no implicit index or directory listing in this protocol.
   Listings run `durable_host/filesystem.rs::get_file_system_node` on the caller's task.
4. Metadata comes from that open descriptor, and Full/Bounded/OpenEnded/Suffix selection is
   resolved against its length. `inspection_stream/mod.rs::produce_file_read` sends the head, and
   the task keeps the generation and descriptor while it copies the selected bytes into the
   bounded body. A capacity-one channel carries at most 64 KiB per chunk;
   only the bounded chunk length is converted to usize, never whole-file length.
5. Production is complete once all selected bytes have been copied into the bounded response; the
   task does not wait for consumer-observed EOF. Writes of running invocations may overlap
   producer reads. Failures are published before channel close, so a terminal error never appears
   as EOF. Premature EOF aborts instead of silently truncating a head.

## Policy, lifecycle and generation are different

The exact path is immutable for the request. A caller may derive it from a selected deployment's
exposure policy, but inspection does not force the agent back to that deployment's revision.
Normal activation selects the current lifecycle revision and reconstructs its filesystem. An
already admitted read finishes from its pinned generation; later reads see the new generation
at the same exact path. A removed file is a miss, never a reason to select another path.

Invocation writes, renames and deletes, and entity-body filesystem operations, do not wait for
an active read, and the read may see them. A generation change, such as an update that changes
the initial files, waits for the descriptors of the generation to close, so a read whose consumer
stalls delays it until the consumer reads on or drops the response. Unload cannot cause a response
to switch descriptors or generations: the response either finishes coherently or aborts. Later
reads on a retained Worker reconstruct after unload rather than assuming that finding a cached
Worker means a live instance exists.

Residency waits are disposable observations, not durable invocations. Ordinary Suspend
preserves a queued wait within this process. It waits for normal resume; do not add an
inspection-specific restart loop that defeats timed waits, fuel admission or quota suspension.
Terminal lifecycle stops fail pending waits. Executor loss aborts the external stream; there is no
durable read reattachment contract.

## Tests that distinguish the contracts

- `tests/filesystem_inspection.rs` loads real shared corpus vectors from
  `golem-service-base/tests/fixtures/http-handlers/corpus.json`, with IDs in assertion failures.
  It exercises actual guest initialization, concurrent first reads, replay after unload,
  initializer failure, prior writes, EOF/drop/update ordering and the same exact path across update.
- `file_reads_and_listings_of_a_missing_or_deleted_agent_are_not_found_and_create_nothing`
  proves that reads return a first-frame `AgentNotFound` failure with no body, while listings
  return not found, and neither creates a missing or deleted agent. Its missing-file control
  returns `FileReadHead::Absent` on an existing agent.
  `tests/api/mod.rs::reads_and_management_racing_each_deletion_stage_find_no_agent` gates the
  delete before runtime stop, before durable-state removal and before cache removal, and fails
  cache removal once: at each point every read and management path answers as for a missing
  agent. `a_wallet_read_waiting_behind_guest_work_when_a_delete_starts_finds_no_agent` shows a
  read and a listing returning during guest work, waits until a wallet read is queued behind it,
  then deletes the agent: all three answer the same way. `reads_after_a_delete_failed_before_removing_state_keep_the_deletion_error` proves
  that an agent left in place by a failed delete is not reported missing.
  `tests/api/mod.rs::wallet_cancel_and_connect_of_a_missing_or_deleted_agent_create_nothing` is
  a smoke test of absence for the management paths.
- `services/agent_filesystem/lifecycle/{inspection,inspection_stream}/tests.rs` tests descriptor
  safety, range boundaries, bounded chunks, early EOF, backpressure without expiry and consumer cleanup.
- `worker/mod.rs` tests transient cancellation pruning and lifecycle failure delivery.
- `external_reads_run_beside_an_invocation_that_holds_a_write_open` shows a gRPC read and a
  listing returning while an invocation holds a write open, with its partial write; a read whose
  consumer stalls delays neither that invocation nor the next one, and a second read overlaps it.
  `live_file_reads_run_beside_writes_and_wait_across_suspend` shows a read beside an active write
  and a queued one, and a read that waits for residency surviving actual unload and permit waits
  until normal resume.

Use the testing skill for fixture builds and test-r filters. Bun corpus checks only verify fixture
integrity; they are not executor conformance tests. HTTP Range syntax, status codes, validators,
route matching and deployment descriptors remain outside this protocol.
