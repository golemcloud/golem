---
name: golem-get-agent-metadata
description: "Checking actor (agent) metadata and status. Use when inspecting an actor's state, component revision, environment variables, update history, or current status."
---

# Getting Actor Metadata

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `actor get` — Check Actor Metadata

```shell
golem actor get <AGENT_ID>
```

Displays the actor's current metadata including:

- Component name and revision
- Actor ID (a UUID), actor type, key (`Type(parameters)`, only for keyed actors), origin (`keyed`, `created` without a key, or `forked`), and fingerprint of the actor incarnation
- Creation timestamp
- Component size and total linear memory size
- Environment variables (if any)
- Status (`Running`, `Idle`, `Suspended`, `Interrupted`, `Retrying`, `Failed`, `Exited`)
- Retry count
- Pending invocation count (if > 0)
- Last error
- Update history (pending, successful, and failed updates)
