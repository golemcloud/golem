# Host build planning fixtures

`host-action.json` is an early action fixture for the Standard tools resolver.
It describes a host observation, not Tool admission or a supplier declaration.
The Node action can execute arbitrary application code, access host files and
fetch dependencies. Resolving `node` does not prove that its script will succeed.
GC-06 must replace host resolution with the shared resolver and validated
declarations before Tool execution. Do not infer a Tool alias, installed version
or permission from the executable name in this fixture.

## Standalone inspection and execution

Standalone builds retain the existing manifest migration flow, including
`build --step check`: show the conversion diff, ask for confirmation, apply the
conversion, then load the project and run checks. `--yes` confirms the migration.
Without confirmation, an old manifest is left unchanged and checks do not run.
The CLI checks the original manifest bytes again after confirmation, before its
first conversion write. An authorized migration remains persisted if a later
check or build fails.

Startup prepares common files on disk before loading their declarations, under
the application operation lock. Warm task markers avoid rewriting unchanged files.
After preparation, `build --step check` inspects dependency repairs without
applying them. It checks the CLI's known toolchain and preparation requirements,
but does not resolve ordinary external command programs, install dependencies
or create the Claude skills symlink, even with `--yes`. If repairs
remain, check reports that it did not construct an executable plan. Otherwise it
checks the known requirements, including declared dependency candidates. Adding
Check does not add recipes to the requested build steps. A real build can discover
more dependencies in component metadata and validates them before the next stage.
Internal inventory details are available in debug logs only. Check does not run
recipes or extract future component metadata.

A build checks its known requirements before it applies dependency repairs
or enters grant preparation. This inspection follows any confirmed startup
migration; a failed requirement does not roll back that migration. This is not a
transaction and it does not roll back later build failures.

After confirmation, a build applies project repairs and executes the plan inspected
from the loaded application. Dependency preparation reads the repaired
project files directly. No unapplied conversion or dependency patch is an input
to execution. An authorized repair remains persisted if a later recipe fails.

The inventory contains the selected recipes in their original order, conditional
shared dependency preparations, metadata extraction, bridge collections and known
candidate scopes. Typed inputs refer to future metadata and guest bridges, not
to additional work discovered during execution. Progress and results are separate
from the plan. The serial runner chooses ready components in stable name order.
It retains completed component stages, bridge results and preparation results.
Each stage runs its entire command list before another handler handoff. Stage
selection uses current metadata; cycle validation runs on the active scope at
initial inspection and after metadata discovery. Inactive candidate cycles do
not prevent unrelated builds. Concrete bridge targets are checked when resolved.

Remote tool releases, remote middleware releases and the environment tool
resolver are fixed preparation entries. The inventory shows release references,
component dependency inputs, bridge matchers, owner metadata selectors and the
environment resolver's bounded name/wildcard and MCP import scope. Remote reads
and MCP resolution are distinct from conditional persistent grant upserts.
Import identities include their index and prefix, not authentication values.

Before a stage runs, its selected preparation inputs must have results. New
component metadata can select another inventoried release or activate the fixed
environment resolver; it cannot add a release reference or resolver operation.
Selected identities and result bounds are checked before grant writes or the
next stage. A missing selected environment tool fails before its consumers run.
Grant reconciliation still needs explicit authorization and keeps its changes
if a later build fails. A metadata lookup error is a failure, not authority to
plan another operation. Checks inspect the inventory without resolving remote
metadata or changing grants.

Middleware lookup may wait for a pending candidate, use one known matching
provider, or reject a known ambiguity or incompatible version. Final validation
checks the complete scope for late duplicates and presentation differences. An
unseeded dependency chain is blocked, not a completed search with no match. A
bridge with a middleware chain waits for every required middleware input.

A missing required toolchain or preparation program, or an unclassifiable command,
fails requirement inspection before the remaining project repairs or recipe
execution. Required tooling is deduplicated and checked once for the command,
including known conditional candidates. Ordinary external programs remain in the action inventory and resolve
only when their command runs. An earlier command can create a later program,
without declaring that program as a target. A missing ordinary program fails
when execution reaches its command, not during check or earlier commands.
A bridge-only build checks its supplied artifact without requiring an unused
compiler pipeline. Conditional middleware candidates reserve requirements without
requiring unrelated artifacts. When a metadata result activates a candidate,
execution checks its artifact before the next stage.

Installed packages use the same verified declaration projection during check and
build. Inspection reads the pins, lock and package bytes and saves verified
downloads in the shared cache. It does not allocate an unpack root or write a
generated manifest in the application. Package origins
are declaration sources, not editable user manifests. Relative asset defaults
remain anchored to their package declaration source.

Template updates edit the selected application's root and included manifests.
Existing declarations stay in their source manifests, including singleton settings
whose new children were not previously declared. New application entries and
components go in the root; new agents go beside their assigned component.
Installed and development-package manifests are not consumer template destinations.
Select a development package as its own application to add templates to it.

The app handler prepares packages automatically before executing the checked
build plan. Package cache, root and unpack operations are separate from
`BuildPlan` and `BuildExecution`. The preparation inventory describes package
assets before they exist. Its concrete namespace derives from the verified
package identity, not a random temporary path. Preparation revalidates package
declarations, package-tool selectors and locked package identities under the
application operation lock. Comments and schema references do not change these inputs.
The command releases the lock but retains the prepared outputs for subsequent invocations.
Task markers bind the inputs and CLI version; every reuse also verifies output
paths, regular file types, sizes, modification times and file digests against
the verified package projection. This check compares each output with its recorded
metadata and verified contents, not with the age of the input archive. Missing or
changed outputs trigger extraction from the verified archive again, including
edits that preserve both file size and modification time.

Loading each command or reloading the application verifies package archives.
Materialization verifies archives again before consuming them. A valid extraction
is reused even when its missing or corrupt cache archive needs repair. Archive
repair uses the cache misses observed during inspection; healthy warm archives
need no second read. Repair leaves the extraction and its completion marker
unchanged. The scheduler uses the prepared snapshot without rescanning packages
between stages. Recipes must not change package declarations or prepared assets during execution;
the next invocation validates reuse and repairs incomplete extraction.

Bridge generation retains the ordinary directory freshness rule: compare the
source with the newest output file and replace the whole directory when stale.
Added consumer files do not invalidate a bridge output inventory, because bridges
do not use one. This does not promise repair of every individually deleted bridge
file or preservation of consumer files during regeneration.

Recipe steps must declare distinct outputs. A transform should read an intermediate
output and write a different final output. Steps that overwrite each other's
declared outputs are unsupported; overlapping globs and undeclared writes are not
exhaustively detected. The shared-output marker identity still invalidates outputs
when switching between alternative build configurations.

Task execution takes a closure. It invalidates the previous completion before
the closure starts and atomically publishes the new result afterwards. A killed
or cancelled rerun cannot leave its previous successful completion usable.
Dependency tasks that intentionally rewrite their inputs, such as `go mod tidy`
and npm lockfile creation, explicitly record the final input identity after
success. Ordinary build tasks retain their original input identity.

The bounded preparation sweep admits obsolete candidates during inspection and
never removes the valid current root or adds newly discovered candidates.
Build, install, clean and local artifact consumers serialize their local operation
sections with `golem-temp/operation.lock`. Acquisition fails immediately if another
operation holds the lock. A terminated holder releases its OS lock; the next command repairs incomplete
outputs using task markers. Clean does not inspect or unpack package archives.
It validates explicit targets before deleting anything and preserves the stable
operation lock so another operation cannot acquire a replaced file.

Manifest loading reads without the application operation lock. Confirmed migration
writes and common-file generation acquire their own guarded sections. Warm common
files need no lock or rewrite. Build planning is read-only after these preparations.
Execution acquires the lock for repairs, unpacking and build writes, and uses the
loaded application without refreshing it on acquisition. Declining migration writes
nothing. REPL preparation and reload hold local sections, not a session-long lock.
Each operation owns a local guard; Context does not retain one. Intentional reload
finishes its preparation sections before the caller acquires its write guard.
Reload uses the same confirmed migration-before-load flow and validates the
application root before migration or common-file writes.
Reload preserves the original invocation directory and component selection.
MCP reload uses the server's startup confirmation for manifest migration, as it
does for other manifest questions. A call's command confirmation does not
authorize a manifest migration.
Deploy checks requirements and takes ownership before planning or applying grants.
It holds that section through build or package preparation and staging's final
local artifact reads, then releases it before activation and post-deploy actions.
Manifest trace protects metadata extraction; REPL setup protects directory and
history creation separately from build, deployment and the running session.
Remote streams and idle tool servers do not hold local protection. Standalone
custom commands protect dependency preparation; declared targets or directory writes keep the section
through command completion. Custom build steps retain the enclosing build section.
Same-application mutating CLI recursion inside a held section is unsupported and
fails with a contention diagnostic. There is no lock inheritance or bypass flag.

Package archives have separate per-digest cache locks because different applications
can share the cache. Verified warm reads do not acquire a population lock. On a
miss, population acquires the digest lock, rechecks, fetches and verifies before
atomic publication. It holds at most one digest lock and releases it before
extracting assets. Requirement inspection can populate this shared cache without
changing the application. These locks do not coordinate arbitrary editors, external programs
or different applications that deliberately share output paths.

Pack, publish dry-run and deployment without a build call the same preparation
operation without running component recipes. Installed metadata does not execute
the component to rediscover declarations already verified in the package. Install
uses the shared output policy, including structured success and quiet diagnostics;
project-relative persisted package locators use Unix separators.
Install uses ordinary context initialization, then reads the root manifest under
its own application lock. Full application loading validates package locks;
preload does not. A repeated install can therefore repair a mismatch between
the manifest and lockfile before the application is loaded.

Managed Go inspection accepts either the installed toolchain or the pinned
download on a supported platform. Check does not download or install it. A cold
offline build refuses before project writes; an online build retains on-demand
installation, and a warm offline build can use that installation. An explicit
`GOLEM_GO_TOOLCHAIN` override must name an existing toolchain.

`middleware-bootstrap/` supplies a small real Rust component for cold CLI tests.
Its variants export tools, middleware names and aliases. The tests start without
metadata or generated bridges and exercise both asymmetric bootstrap orders,
late duplicates, blocked chains, completed missing searches and explicit scopes.
Separate host recipes exercise shared preparations, command order, failed
producers and deterministic plans despite reversed manifest insertion order.
Existing template-build and incremental-build tests cover real component builds
and their observable behavior; placeholder components only isolate scheduling,
rejection and recovery.

Native metadata extraction and preinitialization are identified as actions that
execute user components. This host fixture does not qualify fuel, memory or
time limits for those native backends. Host action classification is not Tool
admission or a complete compiler/supplier inventory. Tool execution and its
bounded shared-engine capability remain separate integration work.

## Concrete 1.6 conversion input

`legacy/` and `current/` provide a manifest, build script, package manifest and
lockfile pair for the bridge. Both scripts copy a supplied valid `seed.wasm`;
neither installs a compiler or resolves dependencies. The application version in
the package manifest is a fixture version, not a published compiler version.

Apply these rules together, before running the converted build:

1. Keep `componentWasm` as the artifact used for extraction and deployment.
   Remove `outputWasm` and advance `manifestVersion` to `2.0.0`.
2. Remove the obsolete staged path from command targets. Remove the script's
   copy to that path. A build script is opaque to manifest conversion: review
   its contents, do not replace arbitrary matching text.
3. Preserve the script entry point, its source inputs and the actual component
   output. Record the script's program in the action inventory and resolve it
   when its command runs. Retain the CLI's known toolchain and preparation checks.
4. When changing the application package version, update both root versions in
   `package-lock.json` to match `package.json`. Preserve dependency versions,
   source identities and integrity values in a real lockfile; do not refresh
   them during build preflight. This minimal pair has no external packages.
5. Reject remaining manifest references to the removed staged path, including
   references in included manifests and presets. The existing manifest upgrade
   planner checks those references. It deliberately cannot inspect arbitrary
   program behavior or rewrite lockfiles and scripts safely.

These are bridge inputs and conversion rules, not a new automatic migration or
compatibility path. No compiler package, pipeline default or Tool mapping is
selected by this pair.
