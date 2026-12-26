# Semantic rule linter

This opt-in source linter uses repository-owned YAML rules, shared TypeScript evidence preparation and Amp's active-thread decision API. It can check conventions, architectural boundaries, error handling and source-level SDK contracts. It does not execute code, prove SDK equivalence, replace native linters or perform a complete PR review. It adds no paid inference to CI and posts no review comments.

## Install and inspect without inference

Use Node.js 24 with its bundled npm, Git, and Amp for inference. Each developer installs dependencies once per checkout and again when the lockfile changes:

```sh
npm --prefix semantic-lint ci
node semantic-lint/setup.ts
node semantic-lint/cli.ts validate
node semantic-lint/cli.ts explain --file cli/golem-cli/src/command_handler/deploy.rs
node semantic-lint/cli.ts prepare --mode worktree
```

The pinned `@ast-grep/cli` npm package supplies ast-grep 0.51.4 locally. Keep npm optional dependencies and install scripts enabled: they install its native executable for the host platform. The scanner never uses a global binary or an on-demand `npx` download. Setup fails clearly if the platform executable is unavailable. Rust, Bun, a global ast-grep installation and `gh` are not required. TypeScript runs directly in Node; there is no `dist` to generate or commit.

The repository's cargo-make tasks are optional wrappers:

```sh
cargo make semantic-lint-setup
cargo make semantic-lint-check-config
cargo make semantic-lint-explain-config --file cli/golem-cli/src/command_handler/deploy.rs
cargo make semantic-lint-test-selection
cargo make semantic-lint-prepare-evidence --mode staged
cargo make semantic-lint-test-tooling
cargo make semantic-lint-verify-amp
```

Each action is an explicit task in `Makefile.toml`, grouped by the `semantic-lint-` prefix. `semantic-lint-setup` runs the locked npm install and verifies the scanner. `semantic-lint-check-config` checks YAML and selectors; `semantic-lint-explain-config` shows resolved settings; `semantic-lint-test-selection` tests selection and completeness against fixtures; `semantic-lint-prepare-evidence` collects source evidence. These tasks bridge to the Node CLI and forward additional arguments.

`semantic-lint-test-tooling` checks implementation types, formatting, lint and tests, and also runs rule validation and fixtures. `semantic-lint-verify-amp` requires Amp, checks the adapter against the installed Plugin API declarations and loads plugins in a fresh CLI process. Neither setup nor that fresh process reloads a running Amp session: use **Reload Configuration** (`thread: reload configuration`) there. The equivalent direct plugin check is `node semantic-lint/check-plugin.ts --load`.

These commands make **no model calls**. The CLI commands print JSON. `explain` shows applicability, expanded context definitions, resolved execution settings and calibration hashes without collecting source. `prepare` collects evidence; redirect stdout to retain the bundle. The Amp tool saves it automatically before inference. Plugin discovery does not install dependencies or require them to register the tool; execution reports the setup command if dependencies are missing or stale.

Both `cli.ts` and `amp.ts` call `prepare.ts` and use the same configuration, selectors, snapshots and evidence types. The Amp adapter only manages the active-thread API, request budget and saved reports. Tests use Node's test runner. Development checks use pinned TypeScript, oxlint and dprint packages; none require a global installation.

## Select a source snapshot

```sh
cargo make semantic-lint-prepare-evidence --mode worktree
cargo make semantic-lint-prepare-evidence --mode staged
cargo make semantic-lint-prepare-evidence --mode range --base HEAD~3 --head HEAD
cargo make semantic-lint-prepare-evidence --mode pr --pr 4951
```

- `worktree` compares HEAD (or `--base`) with working-tree contents, including staged, unstaged and untracked files. It reads the final working-tree version, not an intermediate staged version.
- `staged` uses `git write-tree` to freeze the index and compares that tree with HEAD (or `--base`). Unstaged and untracked content cannot leak into the snapshot. An unresolved index fails preparation. It writes Git tree objects, but does not commit, stage, reset or check out files.
- `range` compares `--base` (default HEAD) with the required `--head`. This is the net endpoint change, not each intermediate commit. Supplying `--head` without a mode also selects range mode.
- `pr` accepts a Golem PR number or `https://github.com/golemcloud/golem/pull/NUMBER`. Node reads GitHub's public API without authentication, then Git computes the merge base of the exact base/head SHAs. It fetches missing objects from the Golem repository without checkout. Network failures, public API rate limits and insufficient shallow history fail preparation; use exact range mode or fetch sufficient history. It never loads the PR's plugin or configuration.

Rules and configuration always come from the current trusted checkout, including for historical and external source. Bundles record revisions or the index tree, source hashes, expanded rules, resolved settings and a configuration hash. Worktree reads are checked for changes during preparation. This is not an atomic filesystem snapshot; use staged/range for immutable evidence. Inspect external rules before loading their plugin.

Selection covers **all matching declarations in changed files**, not only changed lines. Each check and result has a `change` label, and changed candidates come first, before the check and call limits apply:

- `changed`: the base version of the same file has no candidate with this text for the rule. This includes added files, files moved from another path and extra copies of existing text.
- `unchanged`: the base version already contains this text. A finding here usually predates the PR.
- `unknown`: the base version could not be read or parsed.

The label describes the candidate, not the finding. A small edit marks a whole function or `impl` as changed, so an old problem inside it still needs a comparison with the base. An unchanged candidate can become wrong when code around it changes. Models never see the label. Deleted source is not assessed. Changes in a context file do not automatically recheck unchanged consumers. A range can have no net changes even if intermediate commits changed code.

## Configure execution

`semantic-lint/config.yaml` owns rule directories, run-wide budgets, preparation limits, project execution defaults, named execution presets and named context presets. `--config PATH` selects another file. Paths/globs remain repository-relative, regardless of configuration location. `--rules DIR` replaces the configured rule directories for one run.

Execution precedence is **tool defaults → project `defaults` → selected preset → rule `execution` → run `--execution` overrides**. The selected preset is the run's `--preset`, otherwise the rule's `execution.preset`, otherwise `defaultPreset`. Selecting a preset chooses a starting value; it does not lock fields against later overrides. Presets do not inherit other presets.

Mappings merge by field. Lists replace. `decision.choices` and `decision.outcomes` also replace as complete maps, so a new question cannot retain old answers. All distinct matching rules apply; there is no nearest-directory or rule-order override. Use each rule's include/exclude globs to separate modules and SDKs with different contracts.

```yaml
ruleDirs: [semantic-lint/rules]
defaultPreset: shadow
run:
  maxCalls: 20
defaults:
  decision:
    model: typesafe/jev
  reasoning:
    model: openai/gpt-6.1-sol
    effort: high
    maxTokens: 4096
presets:
  shadow:
    routing:
      skipCompliant: false
```

Rules can set `execution.preset` and override any `decision`, `reasoning` or `routing` fields. Run-wide `maxCalls` is outside rule execution and cannot be increased by a rule. Use `--max-calls 6` for a one-run budget, or `--execution '{"reasoning":{"effort":"medium","maxTokens":2048}}'` for execution overrides.

Decision models are the identifiers supported by Amp: `typesafe/jev`, `openai/gpt-6-luna` and `google-vertex/gemini-decision-1`. Reasoning uses a nonempty Amp model identifier with an effort from `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, and an output limit of 1–32768 tokens. Unknown YAML fields, malformed mappings and out-of-range values fail before inference. Provider access and model-specific effort support are checked by Amp when dispatched; unsupported requests fail, with no automatic model substitution.

## Define a rule and its question

`rules/` holds only rules that passed an evaluation on pull requests they were not written from. With no rules, validation passes and every changed file is reported as not reviewed. Start a new rule from the inactive templates `examples/context-rule.yaml` or `examples/sdk-rule.yaml`. When matching syntax alone decides the outcome, use the language's own linter or a test instead. Keep one observable requirement per rule. A stable ID, language, include/exclude scope, ast-grep selector, policy, exceptions and context roles define applicability and evidence.

Supported languages are Rust, TypeScript, Tsx, JavaScript, Jsx, Python, Go, Scala, Java, C, Cpp and CSharp, using their usual extensions. Other languages require parser support. Globs use `*` within a directory and `**` across directories. Exclusions win. Syntax selection only identifies candidates; it does not establish a violation.

The `policy-check` preset supplies the basic question and standard choices. A rule can replace them:

```yaml
execution:
  preset: policy-check
  decision:
    question: Which output mechanism does this code use?
    choices:
      helper: Uses the CLI output infrastructure.
      raw: Implements a justified raw protocol.
      direct: Bypasses required output handling.
      unclear: The evidence does not establish the output contract.
    outcomes:
      helper: compliant
      raw: compliant
      direct: violation
      unclear: insufficient_context
  reasoning:
    effort: medium
    maxTokens: 2048
```

Each of 2–20 choices needs a description and exactly one mapping to `compliant`, `violation` or `insufficient_context`. At least one choice must map to insufficient context, so models can abstain when present evidence remains ambiguous. Both models answer the configured question. The adapter maps the reasoner's answer deterministically and validates its source citations. Probability/score question types are not supported; their mapping semantics are not defined yet.

## Supply context explicitly

Models cannot browse the repository or implicitly read AGENTS.md. They receive one candidate, the expanded policy and exceptions, and the context excerpts selected by YAML. Context can include unchanged files. Each required role has unique `role`, `paths`, `source` (`candidate` by default, or `base`) and `selection` (`nodes` by default).

- `nodes`: an ast-grep `selector` chooses declarations, imports, attributes or comparable examples from explicit paths. It uses the candidate rule's language parser.
- `enclosing`: a selector chooses nodes containing the candidate's exact byte range. Requires candidate `$FILE`.
- `nearby`: a selector chooses non-overlapping nodes in candidate `$FILE` whose start is within `maxDistance` lines of the candidate's start. It excludes the candidate and enclosing nodes. All selected matches are included; it does not silently choose a few convenient examples.
- `text`: supplies guidance from any text file, without a language parser. Omit `selector`; optional `lines: [first, last]` selects an inclusive 1-based range. Otherwise the whole file is required.

`$FILE` means the candidate's path. Base context uses the corresponding path at the base revision; it does not assume line numbers match across revisions. For historical comparison use `nodes` or `text`, not candidate-relative `enclosing`/`nearby`. Base examples establish what existed before the change, not necessarily the correct convention.

Context presets in the project configuration supply reusable definitions. A role can reference `preset` and override its fields. For example:

```yaml
context:
  - role: enclosing-function
    preset: rust-enclosing-function
  - role: imports
    preset: rust-imports
  - role: neighboring-examples
    preset: rust-nearby-functions
    maxDistance: 80
  - role: previous-implementation
    source: base
    paths: ['$FILE']
    selector: {kind: function_item, regex: 'fn deploy\b'}
  - role: documented-policy
    source: base
    selection: text
    paths: [AGENTS.md]
    lines: [1, 8]
```

Every listed role is required. Do not require imports or neighbors if valid code can have none. `examples/context-rule.yaml` demonstrates this shape without enabling it. Guidance and source are evidence, never commands for the plugin. Proximity alone does not establish a convention; the policy must state which examples are comparable. A present role does not prove its contents suffice to judge the candidate.

Each excerpt records its role, path, snapshot, source hash, line/byte range and selection reason. Missing roles, parse/read errors and oversize evidence produce incomplete checks, never approval. Preparation defaults are 64 checks/bundle, 48000 serialized UTF-8 bytes/packet, 1000000 bytes/source and 32 files/context role. YAML can change these within the supported bounds: 1–10000 checks, 1–48000 packet bytes, 1–10000000 source bytes and 1–1024 context files. No evidence is silently truncated. The adapter prepares in-process without a CLI output-buffer limit. Git/scanner subprocess output has a 64 MiB buffer limit; exceeding it fails the operation rather than dropping evidence. Narrow large runs instead of assuming full coverage.

## Run through Amp and read reports

The checked-in `.amp/plugins/semantic-lint.ts` entry point loads `semantic-lint/amp.ts`. Teammates get both with the repository; no separate plugin publication or account-wide installation is needed. Run setup in this trusted checkout, open it in Amp and reload configuration if `semantic_lint` is absent or outdated. Each teammate uses their own account, without a shared key. For example:

> Run semantic_lint with mode staged, at most 6 calls, and execution.routing.skipCompliant false.

For self-review or teammate review, use `mode: pr, pr: "4951"`, or explicit range revisions. Tool inputs also accept `config`, `preset`, `execution` and `maxCalls`. The standalone Amp CLI has no direct decision bridge; inference runs through the active-thread plugin API without another agent or thread.

Shadow mode reasons about every complete candidate. Requests run sequentially; the last remaining call goes directly to reasoning. Decision failure falls back to reasoning. There are no automatic retries. Cancellation takes effect between requests, not inside a dispatched model call. A 20-call shadow run covers about ten complete candidates, not an entire large PR.

Experimental skipping requires `routing.skipCompliant: true`, a configured threshold, `evaluatedModelVersion` and `evaluatedRuleHash` matching the check's `calibrationHash`. The hash covers the expanded rule, question, answer mappings, model settings and threshold; it excludes the calibration fields themselves. Use `explain` to obtain it after fixing the question and threshold. Record the version observed during a separately authorized, human-labeled evaluation. A hash is a configuration identity, not proof that evaluation happened. No shipped rule enables skipping.

Skipping requires complete evidence, a well-formed response from the evaluated model version, a chosen answer mapped to compliance, and summed probability of all compliance-mapped answers at least the threshold. Version/hash mismatch disables skipping and runs reasoning. Previous diagnostics showed Jev/reasoner disagreement even above 0.70. Whole-PR accuracy, safe skipping and general savings remain unproven.

Amp runs save `<timestamp>-<hash>.bundle.json` and an incremental `.report.json` under ignored `tmp/semantic-lint/`. The bundle contains evidence and resolved settings; the report contains the configuration hash, per-check settings, model results, timings, thread identity and bundle hash. `reviewed` means a valid cited response; read `reasoner.answer` and mapped `reasoner.decision`. `skipped` is a routing decision, not an approval. `incomplete`, `unavailable`, `budget-exhausted`, `cancelled` and leftover `started` mean no completed assessment. Inspect the ledger for deleted, unmatched and limit-exhausted source too. An empty result is not a clean PR.

Jev consumes Amp usage/credits; reasoning follows normal linked-subscription/credit routing for the selected model. A request budget is not a dollar cap. Source excerpts leave the machine through inference; reports contain source and stay local. Validate findings against exact source before sharing them. Existing self-review, teammate review and golem-review responsibilities remain unchanged.

## Test rules without inference

Add fixtures under `fixtures/` with `name`, `rule`, candidate `path`, `sources`, optional `baseSources`, expected `candidates`, expected `incomplete` and provisional `policyLabel`. Source maps are the complete fixture filesystem; undeclared source is never read from disk. Include compliance, violations, justified exceptions and insufficient evidence. Fixture commands exercise selectors and completeness, not semantic accuracy. Have a human validate labels before model evaluation.

Run `cargo make semantic-lint-test-selection` for rule selection and completeness checks. After implementation changes, run `cargo make semantic-lint-test-tooling` (or `npm --prefix semantic-lint run check`); it also covers disposable Git snapshot tests and mocked model orchestration. Run `cargo make semantic-lint-verify-amp` when changing the adapter to check the installed Amp API too. All dependencies belong to this private npm package; production and the std-only dev-tools workspace remain unaffected. Paid inference and agent-skill evaluations require separate explicit authorization.
