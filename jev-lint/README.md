# Amp Jev linter

This is a generic, rule-driven source linter that uses Amp Jev decisions and cited reasoning. Rules live in `jev-lint/rules/*.yaml`, outside agent configuration. Humans and agents use the same Rust preparation command; the repository Amp plugin adds inference through the active thread. Policies can describe conventions, architectural boundaries, error handling, SDK contracts or other source-level requirements supported by the supplied evidence.

This is an opt-in development tool, not a CI gate or a replacement for Clippy, tests, or code review. Convention checks are the first examples: BuildContext field privacy, CLI output routing and registry structured logging. They do not restrict the rule engine to conventions. The inactive SDK template shows how to scope a separate SDK contract without applying Rust conventions to it. The linter assesses supplied source evidence; it does not execute programs or prove behavioral equivalence.

## Install and prepare locally

Use the repository Rust toolchain, cargo-make and Bun. Install the pinned scanner with `cargo install ast-grep --version 0.51.4 --locked` (or use an existing ast-grep 0.51.4 installation). The command never installs tools automatically. `--ast-grep PATH` selects a different binary location.

From the repository root:

```sh
cargo make jev-lint validate
cargo make check-jev-lint
cargo make jev-lint prepare
```

`prepare` writes JSON to stdout and makes **no model calls**. Its default compares HEAD with the working tree, including staged, unstaged and untracked files. Redirect JSON to an ignored local file if needed. For a branch or external PR, resolve the merge base first, then pass explicit revisions:

```sh
git merge-base origin/main HEAD
cargo make jev-lint prepare --base MERGE_BASE_SHA --head HEAD
```

Replace `MERGE_BASE_SHA` with the command's output. `--head` reads immutable committed source, not local edits. Omitting it reads the working tree. The rules always come from the current checkout, even with `--head`; the bundle records their hash. Inspect rules and source from an external PR before loading or running its plugin. Do not load plugin code from an untrusted checkout.

## Run with Amp

The checked-in `.amp/plugins/jev-lint.ts` entry point loads `jev-lint/amp.ts`. Each teammate uses their own Amp account; no shared credential or private plugin installation is required. Open this repository in Amp and reload plugins after checkout if the `jev_lint` tool is absent. Ask Amp, for example:

> Run jev_lint for my working-tree changes, in shadow mode, with at most 6 model calls.

For self-review or a teammate's PR, ask for the same tool with the resolved merge-base SHA as `base` and the exact candidate SHA as `head`. The standalone Amp CLI cannot directly call the decision API; the adapter runs inside an active Amp thread. It does not start another agent or thread.

The default is `maxCalls: 20`, `skipCompliant: false`. Every complete input gets Jev plus GPT-6.1 Sol reasoning. The last remaining call goes straight to reasoning. Jev failure also falls back to reasoning. Calls run sequentially, and there are no automatic retries. Cancellation takes effect between calls; it cannot cancel an already dispatched AI request.

`skipCompliant: true` is experimental: only a complete input with the evaluated `jev-1.14.0` response version and at least 0.70 probability of compliance can skip reasoning. A model version change disables skipping. These probabilities are not guarantees of correctness: a compliant Jev choice can disagree with reasoning even above this threshold. Keep shadow mode while adding or changing a rule. Prior small diagnostics do not establish whole-PR recall or general savings.

Jev uses Amp usage/credits. Reasoning uses Amp's normal routing for the selected model, including a linked subscription when supported; otherwise it can consume Amp credits. No fixed dollar cap is implied by the call budget. Small diagnostics measured sub-second Jev calls and roughly ten-second reasoning calls, not an SLA. Preparation also has a first-build cost. A 20-call shadow run can assess about ten complete candidates, not a large PR in full.

The tool saves a source bundle and an incrementally written report under ignored `tmp/jev-lint/`. Reports identify the thread, source bundle hash, revisions, elapsed time and per-check states. `reviewed` means a valid cited model response, not compliance: read `reasoner.decision`. `skipped` is a Jev routing choice, not an approval. `incomplete`, `unavailable`, `budget-exhausted`, `cancelled`, or a leftover `started` state mean no completed assessment. Inspect the ledger too: deleted files, unsupported source and check-limit overflow can appear there without a model result. An empty report does not mean a clean PR. Do not retry an interrupted call automatically; its billing outcome may be unknown.

The packet's source excerpts leave the machine through Amp inference. Keep sensitive material out of a run and follow your Amp account's data settings. Reports contain source and model responses; they are local, ignored and not posted to GitHub or golem-review automatically. Reviewers validate findings against the exact source before sharing them. The normal self-review and golem-review processes still apply.

## Add a rule

Copy a rule in `rules/` or the inactive `examples/sdk-rule.yaml`. Use one policy per rule, with a stable lowercase ID. A rule has:

- `language`: an ast-grep language paired with file extensions. Supported names are Rust, TypeScript, Tsx, JavaScript, Jsx, Python, Go, Scala, Java, C, Cpp and CSharp. Other SDK languages need explicit support before use.
- `scope.paths`: repository-relative include globs, with literal path separators. `*` stays within a directory; `**` crosses directories. `scope.exclude` removes paths from this rule only.
- `selector`: an ast-grep rule object that selects a meaningful syntax node. It narrows candidates; it does not decide whether they violate the policy.
- `policy` and `exceptions`: the requirement and observable reasons a departure is allowed. Name the existing owner or contract rather than asking for generic code quality.
- `context`: required evidence roles, each with `role`, `paths` and its own `selector`. `$FILE` means the candidate's file. Context paths are root-relative and use the same language parser. Supply full owning functions or contract declarations when a fragment could hide an exception.

All matching rules apply. There is no nearest-directory override or ordering-based precedence. Make scopes disjoint, or add exclusions, when a module has a different convention. For example, scope an Effect SDK rule to `sdks/effect/**/*.ts` and exclude generated output; a separate TypeScript SDK rule can target `sdks/ts/**/*.ts`. Narrow crate rules independently. These examples do not assert that a Python SDK exists in this checkout.

Selection inspects **all matching declarations in changed files**, including unchanged declarations. It does not filter by changed lines. Findings can therefore predate the PR; compare them with the base before attributing them to the author. Deleted source is not reviewed. One changed context file does not automatically recheck unchanged consumers. SQL literal policy can inspect a Rust function containing a query, but this release has no SQL-language parser or cross-language context roles.

Missing required roles and parse/read errors prevent assessment. Packets are capped at 48,000 serialized UTF-8 bytes, source files at 1 MB, context selection at 32 files per role and bundles at 64 checks. Oversized evidence is retained as incomplete instead of truncated and passed off as complete. JSON output or report size can still exceed the inference packet cap. Narrow selectors and scopes when a limit is reached. Models see only the supplied evidence; a present context role is not proof that its contents suffice.

Add compliant, violating, exception and insufficient-context examples to `fixtures/`. Each YAML list entry provides `name`, `rule`, candidate `path`, a `sources` map, expected `candidates`, expected `incomplete`, and a provisional `policyLabel`. `cargo make jev-lint fixtures` runs the real selectors and verifies candidate counts and completeness. It does **not** assert semantic correctness or call models. Have another reviewer check the policy labels before using fixtures to evaluate model accuracy. Fixtures never read undeclared sources from disk.

Run `cargo make check-jev-lint` after edits. It validates YAML, selectors, fixtures, Rust checks and process-free orchestration tests. The preparer is an independent Cargo workspace under `dev-tools/jev-lint`, like the existing standalone generators; it does not add model or scanner dependencies to the production workspace. Native CI tasks remain unchanged. Rule changes need source review and optional explicit shadow runs, not automatic paid inference in CI.
