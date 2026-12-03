# Benchmark suite results

The Rust harness runs each suite configuration for the number of `iterations` in its YAML
entry. Each iteration has its own setup, warmup, measurement and cleanup. The CI suite uses
three iterations. JSON retains every iteration, including failures and skipped positions,
inside one schema-2 run record. Raw duration/count samples are serialized only in
`iteration_results`; aggregate duration/count summaries remain available. Lifecycle
failure details are retained even when they occur outside a numbered iteration.

Each entry declares a manual `version`. The harness declares `HARNESS_VERSION`. The series
key combines those versions with the runner ID, hardware fingerprint, storage profile and
socket setting. Source commits and fixture hashes describe the run but do not split series.
Remote runs must supply their effective measurement environment explicitly.

## Parallel CI execution

`benchmark.yaml` builds one bundle, then runs four partitions on separate runners:
`startup`, `durability-echo`, `bulk` and `streaming`. Each entry has exactly one owner.
All partitions use the same source, harness, suite fingerprint, logical run ID and timestamp.

The Rust `benchmarks suite --merge-partial ...` command requires every partition and every
expanded configuration exactly once. It rejects mixed source/harness/artifact identities,
duplicate entries and missing iteration evidence. It retains each entry's hardware identity
and raw measurements without pooling across runners. The result collection contains one run.
Recorded benchmark failures remain visible, are preserved as artifacts, and fail the job.

The workflow retains its daily 02:00 UTC schedule and publishes scheduled results. Manual
runs default to `publish=false`. The workflow remains disabled in GitHub pending post-merge
validation and rollout approval. Deploy the schema-2 reader before enabling publication.
Every merged result also passes the reader-owned `append-results.mjs --validate-only`
command, including non-publishing runs. Land that reader CLI mode before its workflow
caller. This validation neither modifies results history nor needs the publisher token.
Regression/history/waiver/Slack policy belongs to the results reader, not the measurement
harness. See
[CI analysis](ci-benchmark-analysis.md) and [paired comparisons](paired-benchmarks.md).

## Opt-in lifecycle and Postgres suites

`recovery.yaml` defines workload version 1 on one spawned executor with cached compilation
and Postgres primary oplog storage. Per SDK it contains five restart points for each of
full replay, application snapshot, and application plus filesystem snapshot; one unload
at the center point for each source; a warm start; and a cached API deploy. The SDK suffix
uses the existing selection mechanism. The recovery setup raises the primary oplog archive
threshold above the largest point and inspects committed records without reading snapshot
payloads. Unload uses real measured memory admission with an isolated process RSS probe,
a logical 2 GiB shared module reservation, and a ceiling pinned between the observed
one- and two-agent reservations. The case will not start its timer unless the sibling
displaces exactly one idle resident and releases its own reservation before target demand.

Only run measurements in a separately approved GitHub Actions job, without publication.
Use the usual benchmark bundle and spawned-suite arguments, replacing `ci.yaml` with the
opt-in suite. Invoke the whole recovery suite through `bash
integration-tests/benchmark_suites/with-recovery-xfs.sh` followed by the benchmark binary
and its arguments. The Linux runner needs `xfsprogs`, `sudo`, and loop mounts. The wrapper
requires a real reflink clone before starting the harness and unmounts on exit; it does not
substitute another filesystem if preflight fails. The durable snapshot repository uses
the spawned benchmark's blob root outside the mount. For an authorized single replay,
application, warm, or deploy entry, the XFS mount is not required.

`postgres-uuidv8.yaml` is separate. It creates an isolated Postgres 17 instance and loads
ten million entries through the production `IndexedStorage` adapter before recording
samples. Leave it out of any periodic suite until an authorized run establishes its runtime
and disk budget. Use `--run-deadline-secs` to set a job-appropriate bound for the first
iteration, which includes the untimed preload. A failed or cancelled preload invalidates
that context. Neither opt-in suite changes daily scheduling or publication.

## Acceptance sequence

Complete offline verification and merge the schema-2 reader, converted history and writer
before starting the R3 noise study. Coordinate the cutover so no schema-1 writer publishes
to the schema-2-only reader. First validate the merged split workflow with publication
disabled: check configuration and iteration coverage, retained failures and wall-clock time.
Then use repeated full-suite CI runs to measure per-metric variation and agreement across
the runner class, and justify the iteration count. Three iterations are provisional until
that study is complete. Keep the evidence for the R3 note; do not introduce a separate
campaign framework. Nightly publication and analysis activation require a separate rollout
approval.

## Combining density iterations offline

The Rust tool replaces the density Python merger:

```shell
benchmark-results merge-iterations --output cell.json iteration-1.json iteration-2.json iteration-3.json
```

Inputs must contain one matching entry/configuration and raw `iteration_results`.
The merger checks schema, harness, source, artifacts and entry identities. It keeps each
iteration and failure, assigns consecutive iteration indexes, and recomputes aggregates.
It rejects repeated execution identities, different density cells and different source
commits. Equal numeric samples from distinct executions are valid. Execution identity
does not prove statistical independence.

For remote workflows, `benchmark-results validate-environment` validates the explicit
`GOLEM_BENCH_MEASUREMENT_ENVIRONMENT` JSON offline, before cluster preparation. It
checks completeness, not whether the values match the actual deployment. The cloud
workflow operator must verify those values against the measured deployment inventory.

Throughput RPC targets keep the same route class across iterations. With multiple
executors, size ≥ 2 measures local and remote paths in every iteration; size 1 measures
local only. A single executor cannot measure remote RPC. If the routing table is
unavailable, results remain unlabeled rather than claiming measured route coverage.

## SDK coverage and rotation

`golem-test-framework/src/benchmark/languages.rs` owns fixture, agent, HTTP and metric
names. The original Rust/TypeScript entries and metric keys are unchanged. New SDK
entries start at version 1. Changing an existing workload, timer or cache setup requires
an entry-version bump in every suite that uses it; adding rotation metadata does not.

The CI suite covers ordinary calls, HTTP, RPC, latency, cold start, sleep, durability
and streaming for Rust, TypeScript, Effect, Scala, MoonBit and Go. The streaming tool
cases vary the caller SDK against the same Rust provider. The RPC streaming cases use
each SDK's producer and consumer, including history, reconnect and recovery cases.
The original TS and Effect components keep their original agent definitions. Added
sleep, durability, ordinary Effect and streaming workloads use the separate
`benchmark_agent_ts_workloads` and `benchmark_agent_effect_workloads` components.
Existing entries keep their fixture, series name and version.

New benchmark-agent fixtures validate Unicode echo, zero/large byte lists and odd/even
matrix inputs before measurement. For the new SDK cold-start and latency entries,
validation runs once on a disposable spawned stack. The harness stops that stack before
it creates the measured stack, which starts with fresh executor and compilation caches.
These entries report `invalid` in provided/cloud mode because the harness cannot isolate
those shared caches. The original Rust/TS entries retain their existing cache setup.

`suite --sdk-date YYYY-MM-DD` selects Rust and TypeScript plus one SDK from
`[Effect, Scala, MoonBit, Go]`, indexed by whole UTC days since 1970-01-01 modulo four.
`--full-matrix` with the same date selects all six. Without `--sdk-date`, a suite uses
all its declared entries. CI freezes the date from the original workflow run's creation
timestamp, so reruns crossing midnight keep their selection. Each build attempt gets
its own result timestamp, shared by its four partitions, so a rerun does not conflict
with a previously published attempt. The result records the
date, selected SDKs, rotation order and full-matrix flag, outside series identity.
An off-rotation SDK is not an unsupported capability and does not produce `n/a`.

Selection precedes artifact checks, provenance and partition expansion. Every partition
and the merge use the same selection. Merge rejects disagreement or missing selected
configurations. The four partitions and three iteration positions remain unchanged.
Build the fixture bundle with `cargo make build-benchmark-components`; this prepares
the in-tree SDKs and uses the pinned Scala, MoonBit and Golem Go toolchains.

An iteration's `non_measurements` map can record `n/a` for an unsupported capability or
`invalid` for failed fixture validation, always with a nonempty reason. These keys have
no numeric samples. Invalid results also retain failure evidence and fail the job.
The companion results reader validates and displays these states separately from
numeric samples. Deploy that reader before publishing records with these fields.

## Generated cold-start fixture handoff

`benchmarks::cold_start_fixture::measure_checked_fixture` consumes the existing
`golem-size-analysis::fixtures` descriptors and stable `sdk/fixture` identities. Its
caller supplies a fresh deployed application, the matching executor/cache configuration
and an invocation adapter returning canonical results plus complete HTTP/tool channel
evidence. It times only the first call, checks the remaining calls after that timer,
and records the duration only after all checks pass. A missing descriptor or failed
call records `invalid`. Each call has a bounded timeout.

The generated bundle and its deployment adapter are not present yet. GOL-1321 owns
generation, reproducibility and handoff wiring; GOL-1378 owns AI fixtures. Until those
fixtures land, the registered cold-start cases use only `benchmark-agent-*`. New
descriptor-backed entries start at version 1 and must share the benchmark-agent
executor settings and cache state. Do not substitute handwritten fixtures or time
descriptor generation, deployment or the whole checked-call list as cold start.
