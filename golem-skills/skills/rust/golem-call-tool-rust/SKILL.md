---
name: golem-call-tool-rust
description: "Calls a typed Golem function (tool) from Rust. Use when invoking generated built-in or MCP imported function clients, a function provider, or handling declared and protocol errors."
---

# Call a Golem function from Rust

## Call an existing function through a generated client

Load `golem-generating-tool-clients` for built-in releases and MCP imports. Add the
function to the Rust component's `dependencies.tools` and configure its runtime binding
separately. `golem build` automatically generates the client without an explicit
bridge selection. Add a local Cargo dependency on the generated crate, relative
to the consumer manifest:

```toml
[dependencies]
bash-tool-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/bash-tool-guest-client" }
```

Inside an async actor method, call the built-in `bash` release `0.4.0`:

```rust
use bash_tool_guest_client::BashClient;

let client = BashClient::new();
match client.run("printf 'hello\\n'".into(), "".into(), 600, None).await {
    Ok(run) => {
        let collected = run.collect().await;
        match (collected.result, collected.stdout) {
            (Ok(result), Ok(stdout)) => println!(
                "exit {}: {}",
                result.exit_code,
                String::from_utf8_lossy(&stdout.unwrap_or_default())
            ),
            (Err(error), _) => eprintln!("tool invocation failed: {error}"),
            (_, Err(failure)) => eprintln!("stdout failed: {failure:?}"),
        }
    }
    Err(error) => eprintln!("tool invocation failed: {error}"),
}
```

Bash streams the script's stdout and stderr while it runs, so `run` returns a
`ToolInvocation`. Its result holds only `exit_code` and `cwd`; check `exit_code`
when a nonzero exit should fail the actor method. `collect()` drains both outputs
concurrently and keeps the result and each output's outcome apart; read the
outputs yourself to see them as they arrive. Use the generated signature for MCP
structured results rather than assuming the call returns a string.

## Call from a definition owned by the application

`#[tool_definition]` generates a `<Tool>Client`. Its async methods return
`Result<T, ToolError<E>>`, where `E` is the function's declared error type:

```rust
use golem_rust::agentic::ToolError;

let client = EchoClient::default();
match client.echo("hello".to_string()).await {
    Ok(value) => println!("{value}"),
    Err(ToolError::Tool(error)) => eprintln!("declared tool error: {error:?}"),
    Err(error) => eprintln!("tool invocation failed: {error}"),
}
```

The default client targets the definition's function name. Use the generated named-target constructor
only when deployment assigns another function registration name. Do not treat protocol errors as the
function's declared domain error. Drop or finish any stream handles according to the generated method
signature.
