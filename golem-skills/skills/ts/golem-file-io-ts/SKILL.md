---
name: golem-file-io-ts
description: "Reading and writing files from a TypeScript Golem actor (agent). Use when the user asks to read files, write files, or do filesystem operations from actor code in TypeScript."
---

# File I/O in TypeScript Golem Actors

## Overview

Golem TypeScript actors run in a QuickJS-based WASM runtime that provides `node:fs` and `node:fs/promises` modules for filesystem operations. Use these to read files provisioned via the Initial File System (IFS) or to write temporary data.

To provision files into an actor's filesystem, load the `golem-add-initial-files` skill. To understand the full runtime environment, load the `golem-js-runtime` skill.

## Reading Files

### Synchronous

```typescript
import * as fs from 'node:fs';

const content = fs.readFileSync('/data/config.json', 'utf-8');
```

### Asynchronous

```typescript
import * as fsp from 'node:fs/promises';

const content = await fsp.readFile('/data/config.json', 'utf-8');
```

### Reading Binary Files

```typescript
import * as fs from 'node:fs';

const buffer = fs.readFileSync('/data/image.png');
// buffer is a Buffer (Uint8Array subclass)
```

## Writing Files

Only files provisioned with `read-write` permission (or files in non-provisioned paths) can be written to.

```typescript
import * as fs from 'node:fs';

fs.writeFileSync('/tmp/output.txt', 'Hello, world!');
```

### Asynchronous

```typescript
import * as fsp from 'node:fs/promises';

await fsp.writeFile('/tmp/output.json', JSON.stringify(data));
```

## Checking File Existence

```typescript
import * as fs from 'node:fs';

if (fs.existsSync('/data/config.json')) {
  const content = fs.readFileSync('/data/config.json', 'utf-8');
}
```

## Listing Directories

```typescript
import * as fs from 'node:fs';

const files = fs.readdirSync('/data');
// files is string[]
```

## Complete Actor Example

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
import * as fs from 'node:fs';

export const FileReaderAgent = defineAgent({
  name: 'FileReaderAgent',
  id: { name: z.string() },
  methods: {
    readGreeting: method({ input: {}, returns: z.string() }),
    writeLog: method({ input: { message: z.string() }, returns: z.void() }),
  },
});

export const FileReaderAgentImpl = FileReaderAgent.implement({
  init: () => ({}),
  methods: {
    readGreeting() {
      const content = fs.readFileSync('/data/greeting.txt', 'utf-8');
      return content.trim();
    },
    writeLog({ message }) {
      fs.appendFileSync('/tmp/agent.log', message + '\n');
    },
  },
});
```

## Key Constraints

- Use `node:fs` or `node:fs/promises` — they are fully supported in the QuickJS runtime
- Files provisioned via `golem-add-initial-files` with `read-only` permission cannot be written to
- The filesystem is per-actor-instance — each actor has its own isolated filesystem
- File changes within an actor are persistent across invocations (durable state)
