---
name: golem-call-tool-moonbit
description: "Calls a generated typed Golem function (tool) client from MoonBit. Use when invoking built-in or MCP imported functions, a function provider, or handling typed function errors."
---

# Call a Golem function from MoonBit

## Call an existing function through a generated client

Load `golem-generating-tool-clients` for built-in releases and MCP imports. Add the
function to the MoonBit component's `dependencies.tools` and configure its runtime
binding separately. `golem build` automatically generates the client without an
explicit bridge selection. Add the generated module to the application's `moon.work`
workspace and import it from `moon.mod` (`moon.mod` cannot declare path dependencies), then import
`"bash-tool-guest-client/client" @bash` in the consumer's `moon.pkg`.
Call the built-in `bash` release `0.4.0` inside an async actor method:

```moonbit
let client = @bash.BashClient::new()
defer client.drop()
match client.run("printf 'hello\\n'", "", 600U, None) {
  Ok(run) => {
    let collected = run.collect()
    match (collected.result, collected.stdout) {
      (Ok(result), Ok(Some(stdout))) if result.exit_code == 0 =>
        @utf8.decode_lossy(stdout[:])
      _ => "bash failed"
    }
  }
  Err(_) => "bash failed"
}
```

Handle the actual function error as appropriate for the actor, and check the script's
exit code in the successful result. Bash streams the script's stdout and stderr
while it runs, so the generated method starts a `TypedToolInvocation`
synchronously; its result holds only `exit_code` and `cwd`. Use its `collect()`
helper from async code to drain both outputs and check result, stdout, and stderr
outcomes independently, or read its `stdout` and `stderr` streams as they arrive.

## Call from a definition owned by the application

`#derive.tool` generates `<Tool>Client` in `golem_tool_clients.mbt`:

```moonbit
async fn call_echo() -> Result[String, @tool.ToolError[@tool.NoToolError]] {
  let client = EchoClient::new()
  defer client.drop()
  client.echo("hello")
}
```

Call generated function methods from an `async fn`; MoonBit has no `await` keyword.
Use `new_for(name)` when targeting another registration name. Generated signatures preserve custom
errors and stream capabilities; handle the returned `@tool.ToolError[E]` rather than assuming every
failure is a domain error. Always call `drop()` when finished, and never edit the generated client.
