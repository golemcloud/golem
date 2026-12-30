---
name: golem-tools-middleware-ts
description: "Defines typed or universal Golem function (tool) middleware in TypeScript. Use for validation, policy, auditing, or function adapters."
---

# Function middleware in TypeScript

Call `.middleware(...)` on the presented definition. Omit `wraps` for transparent middleware;
provide another definition in `wraps` for an adapter:

```typescript
import { ToolInvokeError, toolDefinition } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod/v4';

const echo = toolDefinition('echo').body((body) =>
  body.positional('value', z.string()).returns(z.string()),
);

echo.middleware({
  name: 'echo-policy',
  implementation: {
    echo: async ({ value }, { underlying }) => {
      if (value.length === 0) {
        throw new ToolInvokeError({
          tag: 'constraint-violation',
          val: 'value is empty',
        });
      }
      return underlying.echo({ value });
    },
  },
});
```

Use `universalToolMiddleware(...)` only when middleware must inspect arbitrary function metadata and
raw typed values. Prefer typed middleware whenever the surface is known. The exact handler context
and result shape follows the command's arguments, declared errors, and streams; let TypeScript
infer it rather than casting. Use `underlying` only during the middleware handler; it may make
multiple calls before the handler settles. Do not retain it for later invocations. Do not reuse
transferred streams or permission-card handles. Returned stdout and stderr may be consumed lazily
after the handler returns; forward, consume, or cancel each channel independently. Golem checks each underlying call against the calling actor's function permissions, using the command and arguments the next layer receives, so an adapter that changes them needs the actor to hold grants for both forms.

## Run on each call, or let a reused result skip the middleware

Golem can reuse the result of a read-only command that declares a TTL. Middleware still runs on each
call by default, also when the result of the function is reused, so audits, approvals and rate limits
see every call. Set `skipOnCacheHit: true` in the options of `.middleware(...)` or `universalToolMiddleware(...)`
only if nobody depends on the middleware running, for example when it only reformats a result.

Golem then stores the result of the middleware too, if each call that the middleware made to the
underlying function had a reusable result, and the stored result expires with the first of them. A
later call skips this middleware only if every middleware between it and the function also allows it.
