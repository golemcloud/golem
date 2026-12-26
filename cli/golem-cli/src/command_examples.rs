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

//! Per-subcommand `Examples:` blocks attached to clap definitions via
//! `#[command(after_help = ...)]`. These are surfaced in `--help` output and
//! are intended to give both humans and coding agents copy-pasteable starting
//! points for the most common usage of every CLI command. Example invocations
//! are drawn from the bundled skills under `golem-skills/skills/`.

// Top-level / app-scoped commands -----------------------------------------------------------------

pub const MCP_IMPORT: &str = "Select an import by its optional manifest name or unique full URL.
These commands do not add imports. Declare imports in mcp.imports first.
OAuth-protected upstreams need a stored grant obtained with authorize and complete;
declaring or deploying an import does not grant consent.
Use --manifest for OAuth before deployment. Deployed operations require a local
manifest that reproduces the import configuration and permission to view the
deployment summary. Identical deployed configurations cannot be distinguished by
CLI-only names. Output uses the declaration's name or null for an unnamed import;
import URLs are not echoed. For unnamed imports, replace <import-url> in completion
instructions with the original exact URL. Keep the printed --revision when
completing deployed consent.";

pub const NEW: &str = "Examples:
  # List available templates first
  golem-cli templates

  # Scaffold a new Rust application in ./my-app
  golem-cli new --template rust --yes my-app

  # Scaffold a new TypeScript application in the current directory
  golem-cli new --template ts --yes .

  # Scaffold a new Effect application in ./my-effect-app
  golem-cli new --template effect --yes my-effect-app

  # Add a new component to an existing application (run from app root)
  golem-cli new --template rust --component-name myapp:billing-service --yes .

  # Use a sub-template (e.g. snapshotting variant)
  golem-cli new --template rust/snapshotting --component-name myapp:orders --yes .";

pub const TEMPLATES: &str = "Examples:
  # List all available templates
  golem-cli templates

  # Filter by language or template name
  golem-cli templates rust
  golem-cli templates snapshotting";

pub const BUILD: &str = "Examples:
  # Build all components in the current application
  golem-cli build --yes

  # Build only selected components
  golem-cli build my-component another-component --yes

  # Run only the source-check step (fast, no compile)
  golem-cli build --step check --yes

  # Force a rebuild ignoring up-to-date checks
  golem-cli build --force-build --yes";

pub const GENERATE_BRIDGE: &str = "Examples:
  # Generate bridge SDK(s) for every agent in the application,
  # using each agent's own language by default
  golem-cli generate-bridge

  # Generate a TypeScript bridge SDK for a specific agent type
  golem-cli generate-bridge --language ts --actor-type-name CounterAgent

  # Restrict to one component and write into a chosen output directory
  golem-cli generate-bridge --component-name my-component --output-dir ./bridges";

pub const REPL: &str = "Examples:
  # Start the REPL for the component selected by the current directory
  golem-cli repl

  # Pick a specific component and language
  golem-cli repl my-component --language ts

  # Run a TypeScript script and exit
  golem-cli repl --script-file test.ts --yes

  # Run a one-liner script
  golem-cli repl --script 'agent.greet(\"Alice\")' --yes

  # Always start from a clean state (delete agents and environment)
  golem-cli repl --reset";

pub const SSH: &str = "Examples:
  # Open a command prompt on an existing agent through its bash tool
  golem-cli ssh 'MyAgent(\"m1\")'

  # Run one script and exit with its status
  golem-cli ssh 'MyAgent(\"m1\")' -c 'ls -l /data'

  # Start in a directory and stop any command still running after 30 seconds
  golem-cli ssh 'MyAgent(\"m1\")' --cwd /data --timeout 30
";

pub const DEPLOY: &str = "Examples:
  # Build, upload and activate everything (always pass --yes for non-interactive use)
  golem-cli deploy --yes

  # Iterative development: wipe agents and environment, then redeploy
  golem-cli deploy --yes --reset

  # Update existing running agents to the new component version
  golem-cli deploy --yes --update-actors automatic

  # Delete and recreate all agents using the new version
  golem-cli deploy --yes --redeploy-actors

  # Show what would change without applying anything
  golem-cli deploy --plan

  # Roll back to a specific deployment revision or version tag
  golem-cli deploy --revision 3 --yes
  golem-cli deploy --version v1.2.0 --yes

  # Deploy to a specific environment
  golem-cli deploy --yes -E staging
  golem-cli deploy --yes --cloud";

pub const CLEAN: &str = "Examples:
  # Clean all components in the application
  golem-cli clean

  # Clean only selected components
  golem-cli clean my-component another-component";

pub const UPDATE_AGENTS: &str = "Examples:
  # Try to automatically update all running agents of the application
  golem-cli update-actors

  # Restrict to selected components, manual mode, and wait for completion
  golem-cli update-actors my-component --update-mode manual --await

  # Do not wake up suspended agents (update applies on next wake-up)
  golem-cli update-actors --disable-wakeup";

pub const REDEPLOY_AGENTS: &str = "Examples:
  # Delete and recreate all running agents of the application using the current version
  golem-cli redeploy-actors

  # Restrict to selected components
  golem-cli redeploy-actors my-component";

pub const EXEC: &str = "Examples:
  # Custom commands are defined under `customCommands:` in the application's golem.yaml.
  # Discover what is available by running --help inside an application directory:
  golem-cli exec --help

  # Then run one of the listed commands
  golem-cli exec test
  golem-cli exec lint";

pub const MCP_SERVE: &str = "Examples:
  # Serve the management tools in the environment that the application manifest selects
  golem-cli mcp serve

  # Serve the management tools in the prod environment of the app application
  golem-cli -E app/prod mcp serve";

pub const OUTPUT_SCHEMA: &str = "Examples:
  # Print the full structured output JSON Schema
  golem-cli output-schema

  # List known structured output type names
  golem-cli output-schema --types

  # Print a pruned schema for one output type
  golem-cli output-schema --type agent.invoke

  # Print a pruned schema bundle for multiple output types
  golem-cli output-schema --type agent.oplog --type agent.stream

  # Use a different raw schema output format
  golem-cli --format yaml output-schema --type agent.invoke";

pub const COMPLETION: &str = "Examples:
  # Print bash completions to stdout
  golem-cli completion bash

  # Install bash completions for the current user
  golem-cli completion bash > ~/.local/share/bash-completion/completions/golem-cli

  # Other shells
  golem-cli completion zsh
  golem-cli completion fish
  golem-cli completion powershell";

// Agent commands -----------------------------------------------------------------------------------

pub const AGENT_CREATE: &str = "Examples:
  # Create a new agent without a key; prints its agent ID and fingerprint
  golem-cli actor create 'MyAgent()'

  # Create the keyed agent of a string parameter (note the shell quoting); fails when it exists
  golem-cli actor create --keyed 'ChatRoom(\"general\")'

  # Retry a create safely: the same idempotency key returns the same agent
  golem-cli actor create -i create-42 'MyAgent()'

  # Provide environment variables visible to the agent
  golem-cli actor create 'MyAgent(\"u-123\")' --env API_URL=https://api.example.com --env LOG_LEVEL=debug

  # Provide configuration values declared by the agent
  golem-cli actor create 'MyAgent()' --config max_retries=5 --config timeout_seconds=30

  # Create the agent in a specific environment
  golem-cli actor create 'staging/MyAgent(\"u-123\")'";

pub const AGENT_UPSERT: &str = "Examples:
  # Get the keyed agent of the parameters, and create it when it does not exist
  golem-cli actor upsert 'ChatRoom(\"general\")'

  # In a specific environment
  golem-cli actor upsert 'staging/ChatRoom(\"general\")'";

pub const AGENT_INVOKE: &str = "Examples:
  # Invoke a function with no arguments
  golem-cli actor invoke 'MyAgent()' get_status

  # Pass arguments using the agent's language syntax (Rust shown here);
  # quote the whole AGENT_ID and string arguments to protect them from the shell
  golem-cli actor invoke 'MyAgent(\"u-123\")' process_order '\"order-456\"' 42

  # Pass a record literal
  golem-cli actor invoke 'MyAgent(\"u-123\")' update_profile 'MyProfile { display_name: \"Alice\", age: Some(30) }'

  # Fire-and-forget (do not wait for the result)
  golem-cli actor invoke -t 'MyAgent()' start_background_job '\"job-123\"'

  # Use an explicit idempotency key (use \"-\" to auto-generate one)
  golem-cli actor invoke -i my-unique-key 'MyAgent()' do_work
  golem-cli actor invoke -i - 'MyAgent()' do_work

  # Schedule for the future (RFC 3339 / ISO 8601, UTC)
  golem-cli actor invoke --trigger --schedule-at 2027-03-15T10:30:00Z 'Reporter()' send_report

  # Stream only log entries, no invocation markers
  golem-cli actor invoke --logs-only 'MyAgent()' run

  # Address an agent in a specific environment
  golem-cli actor invoke 'staging/MyAgent(\"u-123\")' get_status";

pub const AGENT_GET: &str = "Examples:
  # Get full metadata for an agent (status, version, env, config, etc.)
  golem-cli actor get 'CounterAgent(\"my-counter\")'

  # Address an agent in a non-default environment
  golem-cli actor get 'staging/CounterAgent(\"my-counter\")'

  # Machine-readable output
  golem-cli actor get 'CounterAgent(\"my-counter\")' --format json";

pub const AGENT_DELETE: &str = "Examples:
  # Delete an agent (this drops its state permanently)
  golem-cli actor delete 'CounterAgent(\"my-counter\")'

  # Address an agent in a non-default environment
  golem-cli actor delete 'staging/CounterAgent(\"my-counter\")'

  # Skip the interactive confirmation, for example in a script
  golem-cli actor delete --yes 'CounterAgent(\"my-counter\")'";

pub const AGENT_LIST: &str = "Examples:
  # List all (durable) agents in the current environment
  golem-cli actor list

  # List agents of a specific agent type
  golem-cli actor list CounterAgent

  # List agents belonging to a specific component
  golem-cli actor list --component-name my-component

  # Filter on metadata; multiple --filter flags are AND-combined
  golem-cli actor list --filter 'status == Running' --filter 'key like counter'
  golem-cli actor list --filter 'env.region == us-east'

  # Include ephemeral agents (or only ephemeral ones)
  golem-cli actor list --mode all
  golem-cli actor list --mode ephemeral

  # Pagination
  golem-cli actor list --max-count 10
  golem-cli actor list CounterAgent --max-count 10 --scan-cursor '<cursor-from-previous-output>'

  # One page across all selected components; pass the page's `cursor` back for the next one
  golem-cli --format json actor list --page --max-count 10
  golem-cli --format json actor list --page --max-count 10 --scan-cursor '<cursor-of-previous-page>'

  # Force fresh status for each agent
  golem-cli actor list --precise

  # Watch mode (text output only, default 400ms refresh)
  golem-cli actor list --refresh
  golem-cli actor list --refresh=1000";

pub const AGENT_STREAM: &str = "Examples:
  # Stream stdout / stderr / log output from an agent
  golem-cli actor stream 'CounterAgent(\"my-counter\")'

  # Hide log levels and timestamps; show only payload entries
  golem-cli actor stream 'CounterAgent(\"my-counter\")' --stream-no-timestamp --stream-no-log-level --logs-only

  # In structured formats, each stream event is emitted as a separate document
  golem-cli --format json actor stream 'CounterAgent(\"my-counter\")'";

pub const AGENT_LOG: &str = "Examples:
  # Print the recorded stdout / stderr / log output of an agent, also of a failed one
  golem-cli actor log 'CounterAgent(\"my-counter\")'

  # In structured formats, each recorded entry is emitted as a separate document
  golem-cli --format json actor log 'CounterAgent(\"my-counter\")'

  # Read one page as one `agent.log-page` document; pass its `cursor` back for the next one
  golem-cli --format json actor log 'CounterAgent(\"my-counter\")' --page
  golem-cli --format json actor log 'CounterAgent(\"my-counter\")' --page --cursor '<cursor-of-previous-page>'";

pub const AGENT_UPDATE: &str = "Examples:
  # Update one agent in automatic mode (default), to the current deployed revision
  golem-cli actor update 'Counter(\"my-counter\")'

  # Switch to manual update mode
  golem-cli actor update 'Counter(\"my-counter\")' manual

  # Pin to a specific target revision and wait for completion
  golem-cli actor update 'Counter(\"my-counter\")' automatic 3 --await

  # Do not wake suspended agents; update applies on next wake-up
  golem-cli actor update 'Counter(\"my-counter\")' --disable-wakeup";

pub const AGENT_RESUME: &str = "Examples:
  # Resume an interrupted agent
  golem-cli actor resume 'CounterAgent(\"my-counter\")'

  # Address an agent in a non-default environment
  golem-cli actor resume 'staging/CounterAgent(\"my-counter\")'";

pub const AGENT_SIMULATE_CRASH: &str = "Examples:
  # Simulate a crash on an agent (a durable agent recovers automatically)
  golem-cli actor simulate-crash 'CounterAgent(\"my-counter\")'

  # Skip the interactive confirmation, for example in a script
  golem-cli actor simulate-crash --yes 'CounterAgent(\"my-counter\")'

  # Useful test loop: invoke, crash, invoke again, verify state survived
  golem-cli actor invoke   'Counter(\"c1\")' increment
  golem-cli actor simulate-crash --yes 'Counter(\"c1\")'
  golem-cli actor invoke   'Counter(\"c1\")' get_value";

pub const AGENT_OPLOG: &str = "Examples:
  # Stream the entire oplog of an agent
  golem-cli actor oplog 'CounterAgent(\"my-counter\")'

  # Continue from a specific oplog index
  golem-cli actor oplog 'CounterAgent(\"my-counter\")' --from 100

  # Filter using a Lucene query
  golem-cli actor oplog 'CounterAgent(\"my-counter\")' --query 'error'
  golem-cli actor oplog 'CounterAgent(\"my-counter\")' --query 'function_name:increment'

  # In structured formats, each oplog entry is emitted as a separate document
  golem-cli --format json actor oplog 'CounterAgent(\"my-counter\")'

  # Read one page as one `agent.oplog-page` document; pass its `cursor` back for the next one
  golem-cli --format json actor oplog 'CounterAgent(\"my-counter\")' --query 'error' --page
  golem-cli --format json actor oplog 'CounterAgent(\"my-counter\")' --query 'error' --page --cursor '<cursor-of-previous-page>'

  # Explore the oplog in an interactive viewer served locally (loads pages on demand, opens the browser)
  golem-cli actor oplog 'CounterAgent(\"my-counter\")' --serve

  # Write a self-contained HTML viewer of the oplog and open it in the browser
  golem-cli actor oplog 'CounterAgent(\"my-counter\")' --html oplog.html --open

  # Export an obfuscated report for a bug report: a header, one document per entry and a coverage document
  golem-cli --format json actor oplog 'CounterAgent(\"my-counter\")' --obfuscate

  # Write the obfuscated report into an HTML viewer and open it
  golem-cli actor oplog 'CounterAgent(\"my-counter\")' --obfuscate --html report.html --open";

pub const AGENT_TIMELINE: &str = "Examples:
  # Show the first page of an agent's timeline
  golem-cli actor timeline 'CounterAgent(\"my-counter\")'

  # Show the next page, with the cursor of the previous one
  golem-cli actor timeline 'CounterAgent(\"my-counter\")' --cursor '<cursor-of-previous-page>'

  # Read one page as one `agent.timeline` document
  golem-cli --format json actor timeline 'CounterAgent(\"my-counter\")'";

pub const AGENT_DIFF: &str = "Examples:
  # Compare two agents from the start, and show where they part
  golem-cli actor diff 'CounterAgent(\"c1\")' 'CounterAgent(\"c2\")'

  # Find where the recorded histories first differ, entry by entry
  golem-cli actor diff 'CounterAgent(\"c1\")' 'CounterAgent(\"c2\")' --align entry

  # Show the next page, with the cursor and the alignment of the previous one
  golem-cli actor diff 'CounterAgent(\"c1\")' 'CounterAgent(\"c2\")' --align entry --cursor '<cursor-of-previous-page>'

  # Read one page as one `agent.diff` document
  golem-cli --format json actor diff 'CounterAgent(\"c1\")' 'CounterAgent(\"c2\")'";

pub const AGENT_REVERT: &str = "Examples:
  # Undo the agent's last N invocations
  golem-cli actor revert 'CounterAgent(\"c1\")' --number-of-invocations 1

  # Or revert state to a specific oplog index (use `actor oplog` to find one)
  golem-cli actor revert 'CounterAgent(\"c1\")' --last-oplog-index 42

  # The two flags are mutually exclusive";

pub const INVOCATION_GET: &str = "Examples:
  # Show an invocation by the idempotency key it was made with
  golem-cli invocation get --actor 'CounterAgent(\"my-counter\")' --idempotency-key my-key-123

  # Show an invocation by its ID, as printed by `invocation list`
  golem-cli invocation get '<AGENT ID>.<UUID>'

  # The same key used for two methods: choose one
  golem-cli invocation get --actor 'CounterAgent(\"my-counter\")' --idempotency-key my-key-123 --method increment";

pub const INVOCATION_LIST: &str = "Examples:
  # List the invocations of an agent, newest change first
  golem-cli invocation list --actor 'CounterAgent(\"my-counter\")'

  # Only pending and scheduled invocations of one method
  golem-cli invocation list --actor 'CounterAgent(\"my-counter\")' --operation increment --status pending --status scheduled

  # Invocations that changed in a time range, 20 per page
  golem-cli invocation list --actor 'CounterAgent(\"my-counter\")' --since 2026-01-01T00:00:00Z --until 2026-01-02T00:00:00Z --page-size 20

  # The next page, with the cursor printed by the previous one
  golem-cli invocation list --actor 'CounterAgent(\"my-counter\")' --cursor <CURSOR>";

pub const INVOCATION_TIMELINE: &str = "Examples:
  # Show the first page of the timeline of an invocation, by its ID as `invocation list` prints it
  golem-cli invocation timeline '<AGENT ID>.<UUID>'

  # Show the next page, with the cursor of the previous one
  golem-cli invocation timeline '<AGENT ID>.<UUID>' --cursor '<cursor-of-previous-page>'";

pub const INVOCATION_DIFF: &str = "Examples:
  # Compare two runs of one method, by their IDs as `invocation list` prints them
  golem-cli invocation diff '<AGENT ID>.<UUID>' '<AGENT ID>.<UUID>'

  # Find where the recorded histories first differ, entry by entry
  golem-cli invocation diff '<AGENT ID>.<UUID>' '<AGENT ID>.<UUID>' --align entry

  # Show the next page, with the cursor and the alignment of the previous one
  golem-cli invocation diff '<AGENT ID>.<UUID>' '<AGENT ID>.<UUID>' --align entry --cursor '<cursor-of-previous-page>'";

pub const INVOCATION_CANCEL: &str = "Examples:
  # Cancel a still-pending invocation by its idempotency key
  golem-cli invocation cancel --actor 'CounterAgent(\"my-counter\")' --idempotency-key my-key-123

  # Address an agent in a non-default environment
  golem-cli invocation cancel --actor 'staging/CounterAgent(\"my-counter\")' --idempotency-key my-key-123

  # Cancel by invocation ID
  golem-cli invocation cancel '<component UUID>/CounterAgent(\"my-counter\").<UUID>'

  # Request the cancellation of a running invocation and wait until it ends
  golem-cli invocation cancel --await --actor 'CounterAgent(\"my-counter\")' --idempotency-key my-key-123";

pub const INVOCATION_TRACE: &str = "Examples:
  # Show the call tree below an invocation
  golem-cli invocation trace '<agent ID>.<UUID>'

  # Read at most 20 invocations of the tree
  golem-cli invocation trace '<agent ID>.<UUID>' --max-nodes 20";

pub const AGENT_FILES: &str = "Examples:
  # List the agent's root filesystem
  golem-cli actor files 'CounterAgent(\"c1\")'

  # List a specific directory
  golem-cli actor files 'CounterAgent(\"c1\")' /data

  # Load an unloaded agent and list its live directory instead of its newest snapshot
  golem-cli actor files 'CounterAgent(\"c1\")' /data --latest

  # Machine-readable output
  golem-cli actor files 'CounterAgent(\"c1\")' --format json";

pub const AGENT_FILE_CONTENTS: &str = "Examples:
  # Save a file using its guest basename in the current directory
  golem-cli actor file-contents 'CounterAgent(\"c1\")' /data/log.txt

  # Save the contents to a local file
  golem-cli actor file-contents 'CounterAgent(\"c1\")' /data/log.txt --output ./log.txt

  # Stream the raw file bytes to stdout
  golem-cli actor file-contents 'CounterAgent(\"c1\")' /data/log.txt --output -

  # Load an unloaded agent and read its live file instead of its newest snapshot
  golem-cli actor file-contents 'CounterAgent(\"c1\")' /data/log.txt --latest

  # Read the file a*b.log by the escaped name that a listing gives
  golem-cli actor file-contents 'CounterAgent(\"c1\")' '/data/a\\*b.log'

  # Machine-readable metadata about the saved file
  golem-cli --format json actor file-contents 'CounterAgent(\"c1\")' /data/log.txt --output ./log.txt";

pub const AGENT_ACTIVATE_PROCESSOR: &str = "Examples:
  # First list the processor installations of the agent's component:
  golem-cli component get my-component

  # Activate by installation name
  golem-cli actor activate-processor --processor-name audit 'CounterAgent(\"c1\")'";

pub const AGENT_DEACTIVATE_PROCESSOR: &str = "Examples:
  # First list the processor installations of the agent's component:
  golem-cli component get my-component

  # Deactivate by installation name
  golem-cli actor deactivate-processor --processor-name audit 'CounterAgent(\"c1\")'";

// Agent type commands ------------------------------------------------------------------------------

pub const AGENT_TYPE_LIST: &str = "Examples:
  # List all deployed agent types in the current environment
  golem-cli actor-type list

  # JSON output for scripting
  golem-cli actor-type list --format json";

pub const AGENT_TYPE_GET: &str = "Examples:
  # Show metadata of a deployed agent type (functions, parameters, mode, ...)
  golem-cli actor-type get CounterAgent

  # JSON output
  golem-cli actor-type get CounterAgent --format json";

// Component commands -------------------------------------------------------------------------------

pub const COMPONENT_LIST: &str = "Examples:
  # List all deployed components in the current environment
  golem-cli component list

  # JSON output for scripting
  golem-cli component list --format json";

pub const COMPONENT_GET: &str = "Examples:
  # Get current revision metadata for the component selected by cwd
  golem-cli component get

  # Pick a component by name
  golem-cli component get my-component

  # Pick a specific revision
  golem-cli component get my-component 3

  # The output also lists installed plugins per agent-type, with priorities
  golem-cli component get my-component --format json";

pub const COMPONENT_UPDATE_AGENTS: &str = "Examples:
  # Update all running agents of the selected component to the current version
  golem-cli component update-actors my-component

  # Manual update mode, wait for completion
  golem-cli component update-actors my-component --update-mode manual --await

  # Do not wake suspended agents
  golem-cli component update-actors my-component --disable-wakeup";

pub const COMPONENT_REDEPLOY_AGENTS: &str = "Examples:
  # Delete and recreate all running agents of the selected component
  golem-cli component redeploy-actors my-component";

pub const COMPONENT_MANIFEST_TRACE: &str = "Examples:
  # Trace manifest properties and ordered config inputs without built components
  golem-cli component manifest-trace
  golem-cli component manifest-trace my-component

  # Incrementally build and show agent types, validated config and code defaults
  golem-cli component manifest-trace my-component --build

  # Config payloads are masked by default. Only reveal them in a trusted terminal.
  golem-cli component manifest-trace --build --show-secrets";

// Environment commands -----------------------------------------------------------------------------

pub const ENVIRONMENT_LIST: &str = "Examples:
  # List application environments known to the current server
  golem-cli environment list

  # Restrict to a specific server profile
  golem-cli environment list --profile cloud";

pub const ENVIRONMENT_SYNC_DEPLOYMENT_OPTIONS: &str = "Examples:
  # Compare the application manifest's deployment options with what is on the
  # selected environment, and apply differences after confirmation
  golem-cli environment sync-deployment-options

  # Non-interactive use
  golem-cli environment sync-deployment-options --yes";

// API commands -------------------------------------------------------------------------------------

pub const API_DEPLOYMENT_GET: &str = "Examples:
  # Show the API deployment serving the given domain
  golem-cli api deployment get api.example.com";

pub const API_DEPLOYMENT_LIST: &str = "Examples:
  # List API deployments in the current environment
  golem-cli api deployment list";

pub const API_SECURITY_SCHEME_CREATE: &str = "Examples:
  # Create a Google OIDC security scheme
  golem-cli api security-scheme create my-oidc \\
    --provider-type google \\
    --client-id my-client-id \\
    --client-secret my-client-secret \\
    --scope openid --scope email \\
    --redirect-url https://api.example.com/auth/callback

  # Create a custom OIDC provider (issuer URL and display name required)
  golem-cli api security-scheme create my-custom \\
    --provider-type custom \\
    --custom-provider-name MyOIDC \\
    --custom-issuer-url https://issuer.example.com \\
    --client-id my-client-id \\
    --client-secret my-client-secret \\
    --redirect-url https://api.example.com/auth/callback

  # Create the security scheme, or update it if it already exists
  golem-cli api security-scheme create my-oidc \\
    --provider-type google \\
    --client-id my-client-id \\
    --client-secret my-client-secret \\
    --redirect-url https://api.example.com/auth/callback \\
    --update-existing";

pub const API_SECURITY_SCHEME_GET: &str = "Examples:
  # Show details of a security scheme
  golem-cli api security-scheme get my-oidc";

pub const API_SECURITY_SCHEME_UPDATE: &str = "Examples:
  # Replace the scope list of an existing security scheme
  golem-cli api security-scheme update my-oidc --scope openid --scope profile

  # Rotate the client secret
  golem-cli api security-scheme update my-oidc --client-secret new-secret";

pub const API_SECURITY_SCHEME_DELETE: &str = "Examples:
  # Delete a security scheme
  golem-cli api security-scheme delete my-oidc";

pub const API_SECURITY_SCHEME_LIST: &str = "Examples:
  # List all security schemes in the current environment
  golem-cli api security-scheme list";

pub const API_DOMAIN_LIST: &str = "Examples:
  # List registered API domains
  golem-cli api domain list";

pub const API_DOMAIN_REGISTER: &str = "Examples:
  # Register a new domain (DNS for the domain must be prepared separately)
  golem-cli api domain register api.example.com";

pub const API_DOMAIN_DELETE: &str = "Examples:
  # Unregister a domain
  golem-cli api domain delete api.example.com";

// Plugin commands ----------------------------------------------------------------------------------

pub const PLUGIN_LIST: &str = "Examples:
  # List all plugins registered for the current account
  golem-cli plugin list

  # List plugins owned by another account
  golem-cli plugin list --account owner@example.com

  # Account IDs are also accepted
  golem-cli plugin list --account-id 2f6b30d9-bac2-4c67-9d4f-12ea89ba2211";

pub const PLUGIN_GET: &str = "Examples:
  # Show details by name and version
  golem-cli plugin get my-plugin 1.0.0

  # Show details by ID
  golem-cli plugin get --id 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";

pub const PLUGIN_REGISTER: &str = "Examples:
  # Register a plugin from a manifest file on disk
  golem-cli plugin register ./my-plugin.json

  # Read the manifest from stdin (e.g. piped from a generator)
  cat my-plugin.json | golem-cli plugin register -

  # Register for an explicitly selected account
  golem-cli plugin register ./my-plugin.json --account owner@example.com";

pub const PLUGIN_UNREGISTER: &str = "Examples:
  # Unregister by name and version
  golem-cli plugin unregister my-plugin 1.0.0

  # Unregister by ID
  golem-cli plugin unregister --id 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";

// Profile commands ---------------------------------------------------------------------------------

pub const PROFILE_NEW: &str = "Examples:
  # Interactive setup
  golem-cli profile new

  # Non-interactive: define a profile pointing at a self-hosted server with a static token
  golem-cli profile new my-staging \\
    --url https://staging.example.com \\
    --static-token sometoken \\
    --default-format json \\
    --set-active";

pub const PROFILE_LIST: &str = "Examples:
  # List all global CLI profiles
  golem-cli profile list";

pub const PROFILE_SWITCH: &str = "Examples:
  # Make a different profile the active default
  golem-cli profile switch my-staging";

pub const PROFILE_GET: &str = "Examples:
  # Show details of the active profile
  golem-cli profile get

  # Show details of a specific profile
  golem-cli profile get my-staging";

pub const PROFILE_DELETE: &str = "Examples:
  # Remove a profile from the global config
  golem-cli profile delete my-staging";

pub const PROFILE_CONFIG_SET_FORMAT: &str = "Examples:
  # Set the default output format for a profile
  golem-cli profile config my-staging set-format json
  golem-cli profile config my-staging set-format toon
  golem-cli profile config my-staging set-format text";

// Server commands ----------------------------------------------------------------------------------

pub const SERVER_RUN: &str = "Examples:
  # Run a local Golem server with default ports
  golem-cli server run

  # Bind the main API to a different port
  golem-cli server run --router-port 8080

  # Start from a clean data directory after confirming the resolved path
  golem-cli server run --clean

  # Start clean in an approved non-interactive workflow
  golem-cli server run --clean --yes

  # Persist data and agent filesystems in a chosen location
  golem-cli server run --data-dir ./my-data --actor-filesystem-root ./agent-fs

  # Write actual port assignments to a JSON file (handy for scripts)
  golem-cli server run --ports-file ./ports.json

  # Run with a configuration file, e.g. Postgres storage and a secret admin token
  golem-cli server run --config ./golem-server.toml

  # Print the default configuration as a starting point for a configuration file
  golem --dump-config-default-toml";

pub const SERVER_CLEAN: &str = "Examples:
  # Wipe the data directory of the discovered application manifest
  # (localServer.dataDir), or the platform default if no manifest is found
  golem-cli server clean

  # Skip the prompt after independently verifying the resolved data directory
  golem-cli server clean --yes

  # Ignore any discovered manifest and wipe the platform default data directory
  golem-cli server clean -X

  # Wipe the data directory of a server that runs with a configuration file
  golem-cli server clean --config ./golem-server.toml";

// Account commands ---------------------------------------------------------------------------------

pub const ACCOUNT_GET: &str = "Examples:
  # Show details of the currently authenticated account
  golem-cli account get

  # Show details of a specific account by ID
  golem-cli account get --account-id 2f6b30d9-bac2-4c67-9d4f-12ea89ba2211

  # Show details by email
  golem-cli account get --account owner@example.com";

pub const ACCOUNT_UPDATE: &str = "Examples:
   # Update the current account's name
   golem-cli account update 'Alice Smith'

   # Update a specific account by email
   golem-cli account update 'Alice Smith' --account owner@example.com";

pub const ACCOUNT_NEW: &str = "Examples:
  # Add a new account
  golem-cli account new 'Alice Smith' alice@example.com";

pub const ACCOUNT_DELETE: &str = "Examples:
  # Delete the current account
  golem-cli account delete

  # Delete a specific account by email
  golem-cli account delete --account owner@example.com";

pub const ACCOUNT_USAGE_SHOW: &str = "Examples:
  golem-cli account usage show
  golem-cli account usage show --period 2026-08 --account owner@example.com";

pub const ACCOUNT_USAGE_HISTORY: &str = "Examples:
  golem-cli account usage history
  golem-cli account usage history --last 3 --account-id 2f6b30d9-bac2-4c67-9d4f-12ea89ba2211";

pub const ACCOUNT_LIMITS_SHOW: &str = "Examples:
  golem-cli account limits show
  golem-cli account limits show --account owner@example.com";

pub const ACCOUNT_LIMITS_SET: &str = "Examples:
  golem-cli account limits set --max-storage-per-actor 1048576
  golem-cli account limits set --max-memory-per-actor 2097152 --account owner@example.com";

pub const ACCOUNT_LIMITS_UNSET: &str = "Examples:
  golem-cli account limits unset --max-storage-per-actor
  golem-cli account limits unset --max-memory-per-actor --account owner@example.com";

pub const ACCOUNT_PERMISSION_SHARE_LIST: &str = "Examples:
  # List permission shares owned by the current account
  golem-cli account permission-share list

  # List permission shares received by the current account
  golem-cli account permission-share list --received

  # List shares owned by another account
  golem-cli account permission-share list --account owner@example.com";

pub const ACCOUNT_PERMISSION_SHARE_GET: &str = "Examples:
  # Get a permission share by ID
  golem-cli account permission-share get 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";

pub const ACCOUNT_PERMISSION_SHARE_GET_BY_NAME: &str = "Examples:
  # Get a permission share by name from the current account
  golem-cli account permission-share get-by-name staging-access

  # Select its owner by email
  golem-cli account permission-share get-by-name staging-access --account owner@example.com";

pub const ACCOUNT_PERMISSION_SHARE_NEW: &str = "Examples:
  # Share permissions with another account
  # (owners are <account-email>/<app>/<env>[/<component>], the recipient is the target account)
  golem-cli account permission-share new target@example.com staging-access \\
    --lower-positive 'environment(owner@example.com/my-app/staging) @ target@example.com : view : *' \\
    --lower-positive 'component(owner@example.com/my-app/staging/*) @ target@example.com : view : *'

  # Add a lower negative grant by repeating the flag
  golem-cli account permission-share new target@example.com staging-access \\
    --lower-positive 'environment(owner@example.com/my-app/staging) @ target@example.com : view : *' \\
    --lower-negative 'component(owner@example.com/my-app/staging/*) @ target@example.com : delete : *'

  # Create the share for an explicitly selected owner
  golem-cli account permission-share new target@example.com staging-access --account owner@example.com";

pub const ACCOUNT_PERMISSION_SHARE_UPDATE: &str = "Examples:
  # Replace lower permission grants on an existing share
  golem-cli account permission-share update 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890 \\
    --lower-positive 'environment(owner@example.com/my-app/staging) @ target@example.com : view : *'

  # Rename while replacing grants
  golem-cli account permission-share update 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890 \\
    --name staging-access-v2 \\
    --lower-positive 'environment(owner@example.com/my-app/staging) @ target@example.com : view : *'";

pub const ACCOUNT_PERMISSION_SHARE_DELETE: &str = "Examples:
  # Delete a permission share by ID
  golem-cli account permission-share delete 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";

// Card commands ------------------------------------------------------------------------------------

pub const CARD_LIST: &str = "Examples:
  # List cards owned by the current account
  golem-cli card list

  # List cards owned by a specific account
  golem-cli card list --account-id 2f6b30d9-bac2-4c67-9d4f-12ea89ba2211

  # Account email is also accepted
  golem-cli card list --account owner@example.com

  # List only environment-default and agent-initial account cards
  golem-cli card list --include-environment-defaults --include-actor-initials

  # List cards in an agent's runtime wallet
  golem-cli card list --actor shopping-cart/123";

pub const CARD_GET: &str = "Examples:
  # Get a card by ID
  golem-cli card get 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";

pub const CARD_REVOKE: &str = "Examples:
  # Revoke a card and all of its descendants after confirmation
  golem-cli card revoke 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890

  # Revoke without interactive confirmation
  golem-cli card revoke 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890 --yes";

// API token commands -------------------------------------------------------------------------------

pub const API_TOKEN_LIST: &str = "Examples:
  # List API tokens for the current account
  golem-cli api-token list";

pub const API_TOKEN_NEW: &str = "Examples:
  # Create a new long-lived token (default expires year 2100)
  golem-cli api-token new

  # The token secret is printed once in this command's output, including with --format json.
  # Store it securely; it cannot be retrieved later.

  # Create a token that expires on a specific RFC 3339 timestamp
  golem-cli api-token new --expires-at 2027-01-01T00:00:00Z";

pub const API_TOKEN_DELETE: &str = "Examples:
  # Delete a token by ID (use `api-token list` to find IDs)
  golem-cli api-token delete 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";

// Secret commands ----------------------------------------------------------------------------------

pub const SECRET_CREATE: &str = "Examples:
  # Create a string secret, prompting for the value (hidden input)
  golem-cli secret create apiKey --type String

  # Nested path (paths are dot-separated; casing is normalized)
  golem-cli secret create db.password --type String --value 's3cret'

  # Read the value from STDIN
  printenv DB_PASSWORD | golem-cli secret create db.password --type String --value-stdin

  # Create the secret without a value
  golem-cli secret create apiKey --type String --no-value

  # Create a secret with allowed destinations
  golem-cli secret create apiKey --type String --value 'sk-abc123' --destination https://api.example.com --destination 'https://*.example.org'

  # Create the secret, or update its value if it already exists
  golem-cli secret create apiKey --type String --value 'sk-abc123' --update-existing

  # Also replace the existing destinations
  golem-cli secret create apiKey --type String --value 'sk-abc123' --update-existing --destination https://api.example.com

  # Also replace an existing secret that has a different type (asks for confirmation)
  golem-cli secret create retries --type u32 --value 3 --update-existing --replace-on-type-change

  # Type and value use the project's language syntax (or JSON):
  #   --type String   for Rust
  #   --type string   for TypeScript";

pub const SECRET_GET: &str = "Examples:
  # Get secret metadata by path (values are never returned)
  golem-cli secret get apiKey

  # Get secret metadata by ID
  golem-cli secret get --id sec-12345";

pub const SECRET_UPDATE: &str = "Examples:
  # Update a secret's value (path or --id)
  golem-cli secret update apiKey --value 'new-value'
  golem-cli secret update --id sec-12345 --value 'new-value'

  # Prompt for the new value (hidden input)
  golem-cli secret update apiKey

  # Read the new value from STDIN
  printenv API_KEY | golem-cli secret update apiKey --value-stdin

  # Replace destinations without reading or changing the value
  golem-cli secret update apiKey --destination https://api.example.com --destination 'https://*.example.org'

  # Update the value and destinations together
  golem-cli secret update apiKey --value 'new-value' --destination https://api.example.com

  # Remove the value of a secret
  golem-cli secret update apiKey --unset

  # Remove the value and replace destinations together
  golem-cli secret update apiKey --unset --destination https://api.example.com";

pub const SECRET_DELETE: &str = "Examples:
  # Delete a secret by path or by ID (asks for confirmation)
  golem-cli secret delete apiKey
  golem-cli secret delete --id sec-12345

  # Delete without confirmation
  golem-cli secret delete apiKey --yes";

pub const SECRET_LIST: &str = "Examples:
  # List secrets in the current environment
  golem-cli secret list

  # Include environment ID and secret ID columns in text output
  golem-cli secret list --ids";

// Shared config commands ---------------------------------------------------------------------------

pub const SHARED_CONFIG_CREATE: &str = "Examples:
  # Create a value (paths are dot-separated)
  golem-cli shared-config create limits.maxRetries --type u32 --value 3

  # Create the shared config value uninitialized
  golem-cli shared-config create limits.maxRetries --type u32 --no-value

  # Type and value use the project's language syntax (or JSON):
  #   --type String   for Rust
  #   --type string   for TypeScript";

pub const SHARED_CONFIG_GET: &str = "Examples:
  # Get a value by path
  golem-cli shared-config get limits.maxRetries

  # Get a value by ID
  golem-cli shared-config get --id 8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";

// Retry policy commands ----------------------------------------------------------------------------

pub const RETRY_POLICY_CREATE: &str = "Examples:
  # Create a retry policy for transient HTTP errors
  golem-cli retry-policy create http-transient \\
    --priority 10 \\
    --predicate '{ \"propIn\": { \"property\": \"status-code\", \"values\": [502, 503, 504] } }' \\
    --policy '{ \"countBox\": { \"maxRetries\": 5, \"inner\": { \"exponential\": { \"baseDelay\": \"200ms\", \"factor\": 2.0 } } } }'

  # Create the retry policy, or update it if it already exists
  golem-cli retry-policy create http-transient \\
    --priority 20 \\
    --predicate '{ \"propIn\": { \"property\": \"status-code\", \"values\": [502, 503, 504] } }' \\
    --policy '{ \"countBox\": { \"maxRetries\": 3, \"inner\": { \"exponential\": { \"baseDelay\": \"200ms\", \"factor\": 2.0 } } } }' \\
    --update-existing";

pub const RETRY_POLICY_LIST: &str = "Examples:
  # List retry policies in the current environment
  golem-cli retry-policy list";

pub const RETRY_POLICY_GET: &str = "Examples:
  # Get a retry policy by name
  golem-cli retry-policy get http-transient

  # Or by ID
  golem-cli retry-policy get --id rp-12345";

pub const RETRY_POLICY_UPDATE: &str = "Examples:
  # Change priority of an existing policy
  golem-cli retry-policy update http-transient --priority 15

  # Replace the predicate or policy JSON
  golem-cli retry-policy update http-transient --predicate '{ \"propIn\": { \"property\": \"status-code\", \"values\": [503, 504] } }'";

pub const RETRY_POLICY_DELETE: &str = "Examples:
  # Delete a retry policy by name or by ID
  golem-cli retry-policy delete http-transient
  golem-cli retry-policy delete --id rp-12345";

// Resource (quota) commands ------------------------------------------------------------------------

pub const RESOURCE_CREATE: &str = "Examples:
  # A rate-based quota: 100 calls per minute, capped at 1000
  golem-cli resource create api-calls \\
    --limit '{\"type\":\"Rate\",\"value\":100,\"period\":\"minute\",\"max\":1000}'

  # A capacity-based quota with a custom unit label
  golem-cli resource create tokens \\
    --limit '{\"type\":\"Capacity\",\"value\":500000}' --unit token --units tokens

  # A concurrency cap that rejects extra requests instead of throttling them
  golem-cli resource create concurrent-jobs \\
    --limit '{\"type\":\"Concurrency\",\"value\":4}' --enforcement-action reject

  # Create the resource definition, or update it if it already exists
  golem-cli resource create concurrent-jobs \\
    --limit '{\"type\":\"Concurrency\",\"value\":8}' --update-existing";

pub const RESOURCE_UPDATE: &str = "Examples:
  # Raise the limit on an existing rate quota
  golem-cli resource update api-calls --limit '{\"type\":\"Rate\",\"value\":200,\"period\":\"minute\",\"max\":2000}'

  # Switch the enforcement action
  golem-cli resource update api-calls --enforcement-action terminate";

pub const RESOURCE_DELETE: &str = "Examples:
  # Delete a quota resource by name or by ID
  golem-cli resource delete api-calls
  golem-cli resource delete --id res-12345";

pub const RESOURCE_GET: &str = "Examples:
  # Get a quota resource by name
  golem-cli resource get api-calls

  # Or by ID
  golem-cli resource get --id res-12345";

pub const RESOURCE_LIST: &str = "Examples:
  # List quota resources in the current environment
  golem-cli resource list";

// Tool commands -----------------------------------------------------------------------------------

pub const TOOL_LIST: &str = "Examples:
  # List tools in the selected environment's current deployment
  golem-cli function list";

pub const TOOL_GET: &str = "Examples:
  # Get a deployed tool by name
  golem-cli function get search";

pub const TOOL_MIDDLEWARE_LIST: &str = "Examples:\n  golem-cli function middleware list";
pub const TOOL_MIDDLEWARE_GET: &str = "Examples:\n  golem-cli function middleware get audit";
pub const TOOL_MIDDLEWARE_GRANT_CREATE: &str = "Examples:\n  golem-cli function middleware grant create --release-id 00000000-0000-0000-0000-000000000001\n\n  golem-cli function middleware grant create --account publisher@example.com --name audit --version 1.2.0";
pub const TOOL_MIDDLEWARE_GRANT_LIST: &str =
    "Examples:\n  golem-cli function middleware grant list";

pub const TOOL_GRANT_CREATE: &str = "Examples:
  # Grant a release by ID to the selected environment
  golem-cli function grant create --release-id 00000000-0000-0000-0000-000000000001

  # Grant a release by publisher, name, and version
  golem-cli function grant create --account publisher@example.com --name search --version 1.2.0";

pub const TOOL_GRANT_LIST: &str = "Examples:
  # List active grants in the selected environment
  golem-cli function grant list";

pub const TOOL_GRANT_GET: &str = "Examples:
  # Get an active grant by ID
  golem-cli function grant get 00000000-0000-0000-0000-000000000001";

pub const TOOL_GRANT_DELETE: &str = "Examples:
  # Delete an administrator-managed grant by ID
  golem-cli function grant delete 00000000-0000-0000-0000-000000000001";

pub const TOOL_GRANT_RESTORE: &str = "Examples:
  # Restore a deleted grant by ID
  golem-cli function grant restore 00000000-0000-0000-0000-000000000001";

pub const TOOL_RELEASE_LIST: &str = "Examples:
  # List releases owned by the authenticated account
  golem-cli function release list

  # List releases for a specific account ID
  golem-cli function release list --account-id 00000000-0000-0000-0000-000000000001";

pub const TOOL_RELEASE_GET: &str = "Examples:
  # Get a published tool release by ID
  golem-cli function release get 00000000-0000-0000-0000-000000000001";

pub const TOOL_RELEASE_DE_PUBLISH: &str = "Examples:
  # Prevent new deployments and grants from using a release
  golem-cli function release de-publish 00000000-0000-0000-0000-000000000001";

pub const TOOL_RELEASE_RESTORE: &str = "Examples:
  # Make a de-published release available again
  golem-cli function release restore 00000000-0000-0000-0000-000000000001";

#[cfg(test)]
mod tests {
    use super::{ACCOUNT_PERMISSION_SHARE_NEW, ACCOUNT_PERMISSION_SHARE_UPDATE};
    use golem_common::model::card::parse_permission_grant;
    use test_r::test;

    #[test]
    fn permission_share_example_grants_parse() {
        for examples in [
            ACCOUNT_PERMISSION_SHARE_NEW,
            ACCOUNT_PERMISSION_SHARE_UPDATE,
        ] {
            let grants = examples
                .lines()
                .filter_map(|line| {
                    let line = line.trim();
                    line.strip_prefix("--lower-positive ")
                        .or_else(|| line.strip_prefix("--lower-negative "))
                })
                .map(|grant| grant.trim_end_matches(['\\', ' ']).trim_matches('\''))
                .collect::<Vec<_>>();
            assert!(!grants.is_empty());
            for grant in grants {
                parse_permission_grant(grant)
                    .unwrap_or_else(|err| panic!("example grant {grant:?} does not parse: {err}"));
            }
        }
    }
}
