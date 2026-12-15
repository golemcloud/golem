# Main validation

Merging this cutover activates scheduled main validation and the exact-source
release gate without repository activation variables. Main PRs run no tests.
Ordinary main pushes no longer run full platform CI or heavy built-in Bash CI.
Existing maintenance branches (`N.N.x`) retain their own full CI workflows.
Main no longer contains the legacy platform and built-in Bash workflows or their
manual/reusable entry points. New branches from main do not inherit those workflows.
Docs, CLA and Vouch checks remain. Billing tests and Bash oracle checks retain
their main-push paths but no longer run on main PRs. Skill-harness checks run in
Main validation and maintenance CI, not main PRs. This does not add optional PR
tests or paid LLM scenarios.

The merge requires coordinated protection changes, not performed by this code.
See [OPERATIONS.md](OPERATIONS.md) before merging: main and maintenance currently
share a ruleset with legacy full-CI requirements.

## Responsibilities

- Actions selects an exact labelled request first, otherwise the latest main.
  One cycle runs at a time; merging newer commits never cancels that cycle.
- One large Blacksmith Linux job invokes `cargo make --profile ci main-validation`.
  cargo-make owns prerequisites, local outputs, ordering and static overlap.
- A macOS job runs APFS coverage on the same exact source.
- The result job publishes the `Main validation` commit status and test reports.
  No certificate, rules digest, admission artifact or attempt check is required.
- test-r owns failed-test retries; the test framework owns dependency isolation.
  The later analysis agent reports failures without holding up validation.

There are four jobs: `select`, `linux`, `apfs`, `result`. Selection and publication
use `gh` directly in the workflow. The independent reporting observer's prompt,
helpers and setup instructions live in [observer/](observer/README.md); they do
not control or execute validation.

## Production and acceptance

The ten-minute schedule samples main as soon as this workflow is on the default
branch. Manual dispatch defaults to acceptance mode,
can run from a feature branch, and uses `Main validation (acceptance)`. It does not
consume request issues or publish production status. Its optional `source` must
be a full commit SHA; otherwise it validates the workflow commit. Production
manual wake-ups require the main ref and accept no source override.

Release preparation always requires production validation of its exact source.
There is no activation flag or fallback to full reusable CI. An acceptance result
cannot satisfy the production release gate.

The Linux target is `blacksmith-32vcpu-ubuntu-2404`. Toolchains use existing setup
actions. Sticky disks retain the root Cargo target, designated dependency caches
and completed fixture WASMs. Each job checks out clean source. Fixture compilation
uses `target/main-validation-fixture-target` on the same sticky disk, rather than
fresh per-application Cargo targets. A cache miss still invalidates each independent
Rust root package before building; compiled dependencies remain reusable.

Sticky disks save only when their owning job succeeds, even with `commit: true`.
The Linux workload therefore reports its actual exit code as a job output. An
ordinary test failure does not fail the cache-owning step. The result job still
requires that exit code to be exactly zero, successful Linux/APFS jobs and all
report deliveries before publishing success. Missing exit codes fail closed.
Setup, upload, cancellation and runner timeout failures can still prevent saving.
A green Linux job alone is not a green validation result.

`cache-begin.json` and `cache-complete.json` retain each disk's key, visible cycle
marker, device and capacity. The completion marker records the workload exit
before the provider's post-job commit request; it is not a durable-save receipt.
Compare the next run's visible marker with the previous completion evidence to
detect missing or older snapshots. Provider generation/commit evidence is still
needed to explain a discontinuity. Diagnostics are best effort and do not change
the workload result or cache-saving policy.

Completed WASMs are cached per application for every language, including benchmark
builds. There is no separate application or output allowlist. Each successful build
records the WASMs it exports. The key hashes the application's checked-in directory,
SDK and WIT sources, the CLI and its local dependencies, shared build recipes and
the build preset. It also hashes each component directory that the application's
`golem.yaml` files declare outside the application, such as a tool provider that
generates a client in it. Unrelated component and
executor changes do not invalidate that application's entry. CLI binary Git-version
strings are not input identities.

Fixture applications keep their implementation sources inside their own directory,
except for component directories that their manifests declare. Copied providers,
middleware and transport helpers evolve independently; changing the originals does
not invalidate their copies. The Git and bounded-stream probes
exercise fixture implementations, not the latest built-in tool sources. Copies use
distinct component identities and exported Wasm names so cache restores cannot
overwrite another application's output. SDKs, WIT and common recipes remain shared.

This is a source-based reuse policy: external dependency or compiler updates alone
do not refresh unchanged WASMs. Only exported WASMs are restored, not compiler
targets, installed dependencies, generated bridge sources or task-result markers.
Cache hits skip clean/build/copy but still run both fixture-check passes, all SDK
validation and fixture assertions, including the distinct update-v3/v4 guard.
Missing or corrupt bundles rebuild. Entries are staged under
`.validation-cache/fixtures-v1/pending` and published atomically to `completed`
only after fixture validation succeeds. A new cycle discards unvalidated staging.
After publication, remove completed bundles not used or built by that cycle.
Eviction starts only after validation and bundle publication succeed. Retention uses
ordinary directory operations and does not depend on Blacksmith or sticky disks.

Staging refuses a bundle if tracked inputs changed during its build and lists the
changed paths. Keep generated sources and linked SDK lock metadata current rather
than weakening that check. This also exposes CLI-applied migrations that would
otherwise prevent a fixture from ever entering the cache.

The outer Lima workload VM is parked on the local
`gol-1971-own-machine-vm` branch; only the existing managed-XFS tests use Lima.
The own-machine phase must accept its VM and mount controls separately.
On Linux, managed-XFS downloads use Lima's native cache below
`.validation-cache/lima-images-v1/<effective-image-list-sha256>` through
`XDG_CACHE_HOME`. Resolving the inherited template makes URL/digest changes select
a different directory. Lima verifies downloads under its normal image policy;
this assumes a trusted local cache. Old image directories remain until local
cache cleanup. `LIMA_HOME`, VM creation/deletion and fresh test volumes are unchanged.

The cold serial estimate is 4.5 hours. The workload step has a 300-minute timeout;
the Linux job has 330 minutes for setup and report upload. These are provisional
limits, not measurements of this new flow. Acceptance must measure cold and warm
cycles, resource high-water marks and cancellation before finalizing them.

## Cargo-make workload

`Makefile.main-validation.toml` prepares built-ins, native binaries, SDKs and
fixtures before their consumers. A failed producer blocks dependent consumers;
old cache contents never release them. Every producer records a current-cycle
status. Preparation continues with independent producers after failure. SDK
preparation builds templates and publishes local packages; SDK formatting, lint,
drift and ordinary test verdicts run later and do not prevent that production.
Unit and JS guest test failures also leave independent preparation admitted.
Native producers share the Cargo target but keep their exact package and feature
selections. The executor producer uses `cargo-test-r list`, `snapshot` and `verify`
to freeze all its test executables and pin the native selection digest. Worker
consumers pass that selection and digest directly to `run`, with their existing
package and target filters. Service compilation can then overlap workers without
replacing live worker executables. Other consumers use local nextest binaries
metadata, not cross-job archives.

Preparation runs `main-validation-js-guests` after TypeScript and Effect SDK
production. It uses their fresh local guest templates and the general native
producer's metadata to run the in-process `golem-js-guest-tests` crate, which
does not depend on the CLI.
The task first runs `prepare-js-guest-tests` to bundle current SDK fixture sources
into the Cargo target directory. Bundles and maps are build outputs, not committed
snapshots or byte-exact drift gates. Missing guests, failed bundling or failed smoke
tests fail preparation; see `golem-js-guest-tests/README.md`.

Executor snapshots use cargo-test-r's ordinary copies, not links. Dependency checks reject
unresolved libraries and libraries from the mutable Cargo target, and require
library resolution to remain unchanged after copying. The snapshot remains below
the repository's target directory so managed-XFS Lima can access it through the
repository mount. Verify its recorded hashes before XFS reuse and remove it after
the final join. Retain the native manifest and digest in the report directory
after removing the executable copies. Every invocation verifies the complete
snapshot before applying its package and target filters; excluded binaries cannot
hide corruption. No rewritten metadata or TypeScript snapshot bridge remains.

Lima does not assume its libraries match the host. The host verifies its snapshot
and exports ordinary GNU `sha256sum` executable checksums. The guest checks the
pinned source manifest and executable bytes before and after creating its own
native snapshot. That snapshot records and verifies the guest loader and library
hashes without skipping library checks or rebuilding the executables. Its manifest
and digest remain in the shared report directory after guest cleanup. This is
trusted CI artifact transfer, not an adversarial filesystem security boundary.
Failure to resolve a compatible guest loader or library fails XFS preparation.
When reusing binaries, the Lima launcher also mounts the checksum file's report
directory writable at its original absolute path and exposes external symlink
targets. Directories already covered by the checkout need no separate mount.
Native snapshot provenance must read the original nextest
metadata there, including when CI places reports under `RUNNER_TEMP`. Mount
changes apply when a VM starts; stop an already-running VM before changing the
report directory.

Parallel execution is the default. Worker tests overlap service compilation,
then service and CLI tests. All final-check lanes wait for every stateful lane,
including recovery. This keeps compiler and filesystem traffic out of the
database-backed test window. Ordinary lane failures still admit independent
checks. Root-target writers run serially in one final lane; source checks, Rust
SDK checks, Bash and language/tool checks have separate lanes. Rust SDK tool/UI
tests remain serial because they share a target. Dev-tools compilation precedes
Go binding generation in the language lane. Docs generators share the root lane
because their format step writes the docs tree. Each lane collects failures.
XFS and Docker run serially only after all these lanes join.

Final-check lanes limit Cargo and native test harnesses to four workers in both
parallel and serial modes; Bash conformance also uses four workers and its
compatibility container has a four-CPU quota. These are separate concurrency
controls, not a claim that each lane consumes only four CPUs. Bash keeps a
separate persistent Cargo target, including its conformance examples. WIT and
SDK producers are not rerun under consumers. Formatting/lint failures fail the
final verdict without preventing independent checks or tests inside the mixed
SDK, Bash and schema tasks when `CI=true`. Local invocations of these validators
fail at the first failed check. The `ci` cargo-make profile selects build and test
settings but does not set `CI`; GitHub Actions supplies it in CI.

Groups within each stateful subflow remain serial. The ceiling is three stateful
subflows, not another executor or a dynamic scheduler. Once workers finish,
their slot runs service group 4 with its own
listener block and temporary root. That group retains its SQLite API, streaming
recovery and fault-matrix invocations, their single-thread settings and their
service-producer binaries. It runs once and keeps its existing progress identity.
Other service groups no longer wait for group 4. Each fork collects ordinary
failures before joining; the final task
rejects failed or missing branch completion records. Conflicting privileged
checks follow the join. Set `MAIN_VALIDATION_PARALLEL=false` locally or the manual
acceptance `parallel` input to false for a serial diagnostic run. Production
sampling always uses parallel execution. Real overlap acceptance remains required;
local contract tests alone do not establish isolation or resource headroom.

Each worker, service and CLI test task has a 60-minute deadline that includes
dependency startup and teardown. Expiry sends SIGTERM to the task's process
group, then SIGKILL after at most 15 seconds. Remaining descendants in that group
are also killed if the parent exits first. The task retains its log, records
failure with exit code 124, and lets the lane run its next group. The deadline
does not extend the workflow's 300-minute budget. Compilation and exclusive
checks retain the workflow deadline rather than the shorter test-task limit.

General workers retain test-r's hardware-derived concurrency. Keep the dedicated
storage-quota single-thread and tool-streaming eight-thread limits. The four
`latency` tests run one at a time after the parallel workloads and checks join,
before XFS and Docker validation. Their wall-clock assertions must not measure
unrelated compilation, service tests or memory stress. Their internal fan-out,
timer races and timing budgets are unchanged. Service
invocations share fixed dependency ports and include cluster restarts, so their
single-thread limits are not an invitation to remove them globally. PostgreSQL
API group 2 uses two threads after repeated full-selection qualification with
fresh dependencies; the SQLite API and recovery invocations stay single-threaded.
CLI's four concurrent tests each start servers and can run parallel compilers.
Evaluate any increase using CPU and memory samples, not the number of test threads alone.
Preparation producers can use 32 Cargo jobs through `MAIN_VALIDATION_BUILD_JOBS`.
Acceptance exposes a `build-jobs` choice of 20 or 32 for same-source comparisons.
The service producer retains 20 while it overlaps runtime worker tests. Neither
limit is a CPU quota, and the larger solo-producer limit is not a measured
speedup: general and executor compilation used fewer than 20 host CPUs in over
90% of samples in acceptance 44267744093. Keep heavy native producers ordered and
preserve their different feature selections. Metadata listing uses `--tests`, not `--bins`, so
nextest does not force additional test-mode builds of `test = false` binaries.

Offsets are 0 for worker tests, 10000 for the main service branch, 20000 for CLI
tests and 23000 for the isolated group 4 branch. Group 4's default listener range
is 29379–32195, above the CLI defaults and below Linux's default ephemeral range
starting at 32768. Main validation rejects absolute
`REDIS_PORT` and `REGISTRY_HTTP_PORT` overrides because they bypass these blocks.
Preparation creates a unique root in the runner's system temporary directory.
Each subflow receives its own absolute `TMPDIR` below that root. Keep the system
temporary directory outside the checkout: generated Rust applications must not
inherit Golem's Cargo workspace. The final task removes the root after all lanes
join, including ordinary failures. An interrupted or failed preparation can leave
temporary files for the runner to reclaim. The framework applies offsets to its
default service ports and derives spawned-service blob roots from the process
temporary directory. Explicit endpoint overrides remain absolute.
CLI integration tests start their own server on dynamic ports rather than using
the framework defaults, so the CLI offset is not a claim of extra isolation.
Real overlap must still establish independent Redis, files, containers and ports.

Embedded-artifact validation retains its registry-only embedded feature selection.
It records Cargo fingerprint diagnostics in its task log and publishes
`embedded-cargo-timing.html` with the other Linux evidence, including when tests
fail after compilation. These distinguish alternate dependency-feature builds
from build-script and linking costs. They do not establish warm reuse by themselves.

`Makefile.sdk-validation.toml` contains the existing Scala, TypeScript, Effect,
MoonBit, Rust, Go, inexpensive skill-harness and PR dashboard commands. The PR
dashboard (`pr-dashboard/`) runs its format, lint, typecheck, unit tests and build
in the language lane. The source-level mapping
covers the current CI groups, schema checks, built-ins, managed XFS, APFS, Docker,
and heavy Bash checks. Fixtures explicitly include Rust benchmarks and the
distinct update-v3/update-v4 check. `builtin-bash-oracle-drift.yaml` remains a
separate path-filtered/weekly oracle check. Command mapping is not acceptance of
the real test identities or resource envelope.

## Retries and results

General unit and grouped worker/service/CLI tests use `--retry-failed 2` and
disable suite-wide `--flaky-run` in this flow. Other direct test commands and
standalone SDK/APFS/XFS runners keep their own retry/report behavior. Ordinary
CI keeps its default arguments. test-r 3.0.16 and cargo-test-r 2.2.14 supply the
prebuilt selection, snapshots, lifecycle events and report indexing. Main
validation explicitly uses `--no-fail-fast`; local tasks keep the runner's
fail-fast default. Each prebuilt invocation has a 60-minute deadline and a
10-second kill grace. This does not replace the separate 60-minute budget for
each worker/service/CLI cargo-make group. Cleanup and evidence upload require
headroom beyond either deadline.

Collect all UUID-suffixed CTRF files, not just the requested logfile name. Linux
and APFS artifacts upload even after failure. A green commit status requires both
jobs, both report downloads and publication of the original CTRF reports to
succeed. The existing `publish-test-report` action shows original failures and
recovered tests. Artifacts retain reports for 90 days; the commit status, not a
retained artifact certificate, is the release precondition. Checks without CTRF
remain visible in the job logs.

## Linux task progress and diagnostic logs

The validation helpers and observer use the explicitly typechecked Effect
TypeScript package in this directory. Install with `npm ci --ignore-scripts
--prefix .github/main-validation`; run `npm run check --prefix
.github/main-validation` and `bun test ./.github/main-validation --timeout 180000`.
`check` runs strict typechecking, oxlint and dprint. `npm run format --prefix
.github/main-validation` applies the formatter. The formatter follows Effect's
two-space, 120-column, double-quoted, semicolon-free style. The lint rules use
Effect's native oxlint conventions plus a ban on explicit `any`; the unpublished
Effect-specific plugin is not a dependency. The pre-existing Amp event plugin
keeps its separate host-provided API and is outside this package's checks.
CI installs dependencies separately for selected-source task helpers and the
control-checkout observer wrapper. Never load helper imports from the other
checkout. The standalone release-tooling tests run the contract fixtures; these
execute local stubs, processes, temporary Git histories and real ELF fixtures,
not the Golem workload or external reporting services.

Python remains a prerequisite for shared tooling reached by validation, including
Bash conformance and Docker archive inspection. Removing these flow-owned
helpers does not authorize removal of the shared toolchain. Generic executable
selection, snapshot verification, binary lifecycle, invocation deadlines and
descendant cleanup now belong to cargo-test-r. APFS and standalone XFS builds
provide `cargo metadata` authority to native Cargo-message selection, with exact
binary IDs, exact-one count assertions and executable-path output. Native checks
bind every selected raw artifact to its package, manifest, source and target
before deduplication; stale executable timestamps never select a test binary.
The adapter chooses whole-group deadlines and passes non-Rust commands to native
`cargo-test-r exec`. It retains raw logs, task progress, resource sampling and
dashboard transport. cargo-make still owns
producer gating, lane joins and failure aggregation.

Runner events are retained under `runner-events/`, joined to task IDs with a
unique invocation suffix. The observer calls `cargo-test-r inspect-events` to
validate lifecycle records and retain partial evidence. It uses indexed actual
CTRF paths rather than guessing UUID report names from console output. Artifact
confinement and actual CTRF file validation remain in the observer. A binary attempt is not a
test retry: retry evidence remains in CTRF `extra.testR.attempts`. Null report
identity, empty/missing/unreadable reports, skipped binaries and unfinished or
truncated streams remain explicit evidence limits; they never change the
workload exit status. Non-runner commands still use their existing log evidence.

Upstream snapshot creation requires nextest metadata on Linux/glibc. Each preparation
command has a ten-minute scoped budget for the complete pool's copying, hashing
and loader inspection. This is a conservative preparation bound, not a measured
production throughput guarantee or a per-loader timeout. Passing `--deadline 10m
--kill-grace 10s` opts preparation commands into native supervision, including
blocked metadata reads, hashing and loader inspection. Snapshots pin linked
library hashes but do not copy libraries or freeze working-directory data; keep
the loader environment stable. Verification is not a security boundary against
concurrent writes. Unlike supervised `verify`, `run` loads and verifies its input
synchronously before binary execution; its invocation deadline alone cannot
interrupt a blocked verification operation. Linux cleanup covers adopted
descendants, not processes launched by Docker or a service manager. macOS only
has process-group containment. These limits do not remove the outer supervisor.

On Linux, each supervised task runs under two nested native `exec` subreapers.
The published PID identifies the inner supervisor. If it dies abruptly, the outer
supervisor adopts and drains its descendants, including processes that changed
sessions. If the outer supervisor dies, the adapter signals and joins the inner
group before task completion and log compression. A short private PID handoff
identifies that group before the command gate opens; the workload does not inherit
the handoff descriptor. Generic supervision stays native, with no Bun FFI helper.

The adapter bounds PID acquisition from entry to `supervise`, using the configured
task budget or a 30-second fallback when the wrapper has no task deadline. Startup
expiry closes the command gate, requests TERM and escalates to KILL after the
adapter grace. It returns 124 and retains failed terminal evidence without running
the workload. A handoff that arrives after expiry is retained only for cleanup;
it is never published or released. The acquisition clock stops at a valid on-time
handoff, not at command completion, so it cannot overwrite completed workload
exits during native cleanup. External cancellation retains its signal status.

The adapter keeps acquisition expiry, final settlement and cancellation escalation
in a scoped fiber while the PID handoff or progress publication is pending. If the
launcher does not respond to TERM or INT within the adapter grace, the fiber kills
it, attempts a bounded exit join, and closes the command gate and handoff reader.
Finalization also closes the reader before joining identity acquisition. This
prevents a stopped startup owner or retained writer from blocking cancellation.
After acquisition, the fiber bounds only final owner settlement, not the ordinary
workload deadline or descendant discovery; native supervisors still own those
operations. Progress publication remains joined before terminal task evidence is
written.

The inner supervisor enforces the 60-minute worker/service/CLI budget even if the
outer supervisor dies. The outer supervisor drains immediately if the inner one
dies, and has a later native safety ceiling if the inner one stops responding.
That ceiling is the task budget plus the native TERM grace, two seconds for the
inner KILL drain, and two seconds for nested startup and observation. With the
default 15-second adapter grace, the native TERM grace is 13 seconds and the
outer ceiling is 60 minutes plus 17 seconds. Outer cleanup can then take its own
TERM grace and two-second KILL drain. These bounded allowances do not extend the
ordinary task deadline. Giving both scopes the same deadline would incorrectly
replace an established command exit status with a timeout while the inner scope
drains descendants. Completed exits survive normal bounded cleanup; an inner
scope that has not returned before the safety ceiling is forcibly timed out.
The adapter reserves two seconds of the cleanup grace for draining children after
escalation; ordinary runner cleanup retains its own ten-second grace. Neither
scope selects or schedules binaries.

Timed tasks also have an independent adapter settlement cutoff, measured once
from entry to `supervise`. It is the outer native ceiling plus the native TERM
grace, two seconds for outer KILL drain and two seconds for launch/observation.
With task budget T and native TERM grace G, that is T + 2G + 8 seconds from entry;
the default cutoff is 60 minutes plus 34 seconds. Handoff, gate release and owner
failure do not restart it. Untimed commands get no final settlement cutoff.
This fallback bounds waiting for a native owner that cannot respond, including
a stopped outer owner after handoff. It does not replace the ordinary native
deadline or infer a command result hidden inside a stopped supervisor.

An outer result already observed wins over late cutoff observation, including
0, 7 and unexpected-owner-death 137. Otherwise settlement expiry selects 124,
records a supervision-settlement diagnostic in the task log, closes the gate
and initiates bounded TERM/KILL teardown. The internal KILL cannot replace that
124 with 137; external TERM/INT retains precedence. The existing finalizer drains
the known owners and closes the handoff reader. Counting escalation and both
owner finalizers conservatively adds at most three adapter grace periods plus
six seconds after the cutoff, plus polling/scheduling latency. With the default
15-second grace, this process-phase allowance ends at 61 minutes 25 seconds from
entry. Joined filesystem publication/log I/O and uninterruptible kernel waits
remain outside that process-phase bound.

Simultaneously killing both native owners can still prevent cleanup. This is not
kernel-enforced containment of the observer or processes launched by Docker or a
service manager; macOS has process-group containment, not Linux orphan adoption.

### Native command and event inspection tooling

The Linux setup, APFS, release preparation and Lima tooling pin cargo-test-r
2.2.14. This release supplies `exec` and `inspect-events`. Provision the same
version on the observer host before updating its checkout. No test-r library
bump is required by these CLI features. Main validation checks native
capabilities and does not fall back to the removed TypeScript implementations.

Local validation can put the published cargo-test-r executable first on `PATH`
when running the tooling tests. The inspector is a read-only executable on the
observer host; it does not require a Golem or Rust build toolchain there. An
unavailable inspector records incomplete evidence instead of guessing from logs.

Actions wraps the same cargo-make command with `bun progress.ts observe`. The helper
does not select, schedule or retry tasks. The task lists in the Makefile drive
both execution and the initial progress plan. Each existing task invocation runs
through `bun progress.ts run`, which records its PID, start, completion and exit code.
The console shows task transitions, counts, active elapsed times and a heartbeat
every 30 seconds. Failure excerpts are bounded; the original output is not.
Counts describe cargo-make tasks, not individual tests or an estimated time left.

`MAIN_VALIDATION_REPORT_DIR/logs/` contains complete combined stdout and stderr
for each task and the controller. Completed logs use gzip. Partial logs remain
readable if a process is interrupted or compression fails. `progress/*.json`
contains individual task records; `progress.json` is the periodic snapshot. The
job summary includes the task results and log filenames. The existing Linux
artifact retains all these files and unchanged CTRF reports for 90 days, even
after failure. A hard runner loss can still prevent artifact upload.

The test commands retain `--nocapture`, test-r retries and existing execution
semantics. Redirecting their output at the process boundary does not change
test-r's capture mode or serialize the cargo-make forks. Recorded intervals show
actual process lifetime overlap, not CPU utilization or isolation. APFS retains
its separate job-level reporting.

The Linux progress helper also retains `resources.jsonl` in the report artifact. It
samples host CPU counters, available memory and swap, load averages, worktree
and target filesystem capacity, raw `/proc/diskstats` device counters, and
available Linux pressure metrics every five seconds and at completion.
UTC timestamps join samples to task intervals;
monotonic timestamps support elapsed-time calculations. CPU counters exclude
guest counters, which are already included in user and nice time. These are
host-wide observations, not per-task attribution or cgroup quotas. Samples can
miss short peaks and pause during dashboard requests; missing samples are not
zero utilization. A collection or storage error disables sampling with a warning
without changing the workload result or log retention. Resource data stays in
the evidence artifact and is not sent to the public dashboard.

Optional live dashboard publication uses the repository variable
`CI_DASHBOARD_URL` and the separate secret `CI_DASHBOARD_PROGRESS_TOKEN`, also
configured on the dashboard host. The workflow does not receive the observer's
write token. The workload child does not inherit the progress token, but same-user
processes are not a credential isolation boundary. Progress is untrusted telemetry;
only observer evidence establishes the source for commit comparisons. Publication
uses a bounded HTTPS request every 30 seconds and once at completion; a failed
publication does not change the command result. Without these settings, local
progress, the job summary and retained artifacts still work. The observer's
completion webhook never executes this helper. Enabling the
credential and deploying the endpoint require operator authorization.

## Exact requests and releases

An open issue labelled `main-validation-request` holds a JSON body:

```json
{"source":"<full commit SHA>","release_tag":"v1.6.0"}
```

For a main-history request, omit `release_tag`. For a frozen release head, its
public tag must resolve to `source`; annotated and lightweight tags work. The
oldest valid request takes priority. Invalid requests are closed with an
explanation, then selection continues. API/server errors fail the run rather
than discarding requests. A request remains open until its result is published,
so replacement of pending Actions wake-ups cannot lose it. Requests deliberately
rerun even a previously completed source. Without a request, an unchanged main
with a completed bot status is skipped. An interrupted pending source can retry.

Release preparation still validates the public tag, clean source and exact
squash-merged preparation-PR head using `validate-golem-release-source`. Request
selection does not duplicate that policy. Do not retag the squash commit, require
the frozen head to be a main ancestor, or import newer development. There is no
current-main rules digest to invalidate an older source's result.

Preparation requires the latest `Main validation`
status from `github-actions[bot]` on the exact tag commit to be `success`. A
missing, pending or failed result stops it without dispatch or automatic fallback.
Release-only shared-crate, built-in and six published-SDK checks run on a separate
Blacksmith runner outside the main-validation concurrency group. Both source
validation and these prerequisites must succeed before protected publication. Signing,
notarization and human draft review are unchanged.

See [OPERATIONS.md](OPERATIONS.md) for remaining acceptance, reporting and cutover.
