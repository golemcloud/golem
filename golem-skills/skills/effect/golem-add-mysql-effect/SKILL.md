---
name: golem-add-mysql-effect
description: "Uses MySQL from Effect-based Golem actors (agents) through @golemcloud/effect-golem/mysql. Use when connecting to MySQL, running SQL, or adding transactional MySQL operations to an Effect actor."
---

# Using MySQL from an Effect Actor

Use the Effect SDK's MySQL adapter. It implements Effect's SQL client API over the
`golem:rdbms/mysql@1.5.0` host interface. Native Node database drivers such as `mysql2` and
`@effect/sql-mysql2` cannot run in the Golem WebAssembly runtime.

## Imports

```typescript
import { Effect, Schema } from "effect";
import { SqlClient } from "effect/sql";
import { method } from "@golemcloud/effect-golem";
import { MySql, MySqlClient } from "@golemcloud/effect-golem/mysql";
```

Generated Effect projects already depend on `effect` and `@golemcloud/effect-golem`. Keep their
generated versions aligned; do not install a native MySQL driver.

## Prefer the Canonical `SqlClient` Service

`MySqlClient.layer` provides both the MySQL adapter service and Effect's canonical
`SqlClient.SqlClient` tag. Keep portable repository code on that generic tag and provide the Golem
adapter at the application boundary:

```typescript
const MySqlLive = MySqlClient.layer({
  connectionAddress: "mysql://user:password@localhost:3306/app",
});

const findNote = (noteId: number) =>
  Effect.gen(function* () {
    const sql = yield* SqlClient.SqlClient;
    return yield* sql<{ id: number; body: string }>`
      SELECT id, body FROM notes WHERE id = ${noteId}
    `;
  });

const runnable = findNote(1).pipe(Effect.provide(MySqlLive));
```

`SqlSchema`, `SqlResolver`, and `Migrator` from `effect/sql` use this same service for
schema decoding, batching, and migrations. Keep `MySql` imports only for MySQL-specific rich
parameter values or dialect behavior.

Direct `MySqlClient.make` remains supported for a simple implementation that constructs one client
and closes over it. Use `.layer` when generic services or repository layers receive the client
through Effect context.

## Open and Reuse a Connection

Pass a MySQL URL to `MySqlClient.make` in the actor's `init` Effect. Construct the client once and
return it as state before `methods` constructs the handlers, so
the implemented actor instance reuses one host connection:

```typescript
// In the existing .implement({ ... }) object:
init: ({ name }) => Effect.gen(function* () {
  const state = yield* Ref.make({ count: 0 });
  yield* Effect.logInfo("Counter constructed").pipe(Effect.annotateLogs({ name }));
  const sql = yield* MySqlClient.make({
    connectionAddress: "mysql://user:password@localhost:3306/app",
  });
  return { state, sql };
}),
methods: ({ state, sql }) => ({
  // Keep the existing handlers here, using state as before.
  checkMysql: () => sql`SELECT 'mysql-ok'`.values.pipe(
    Effect.flatMap((rows) => typeof rows[0]?.[0] === "string"
      ? Effect.succeed(rows[0][0])
      : Effect.die("Expected a MySQL string")),
    Effect.orDie,
  ),
}),
```

Import `Ref` from `effect`. Preserve all existing init work and state fields; return the client
alongside them. For the default counter template, remove `.implement<Ref.Ref<{ count: number }>>`
so the new `{ state, sql }` type is inferred (or update the explicit type). Keep every existing
handler in `methods: ({ state, sql }) => ({ ... })`; do not return handlers from `init`.

Do not open a new client in every method or wrap this client in a shorter-lived
`Effect.scoped(...)`. The host MySQL API has no explicit close operation; the SDK relies on the
host to reclaim an unreachable connection handle.

## Add a String Method to an Existing Actor

Add the method contract to the existing definition's `methods` map:

```typescript
checkMysql: method({
  input: {},
  success: Schema.String,
}),
```

Add a handler with the same TypeScript-cased property name to the object returned by `methods`.
Keep existing contracts and handlers unchanged unless the task requests otherwise.

The CLI actor type comes from the definition's `name`, not the exported TypeScript constant.
The default Effect template declares `name: "CounterAgent"`, so invoke it as
`CounterAgent("db-test")`. If you rename an actor, keep the matching actor key in `golem.yaml`
aligned:

```yaml
httpApi:
  deployments:
    local:
      - domain: test-app.localhost:9006
        agents:
          CounterAgent: {}
```

Changing only the exported constant name does not change the registered actor type.

For a positional query, use the statement's `.values` Effect. It returns
`ReadonlyArray<ReadonlyArray<unknown>>`, so explicitly validate the requested cell:

```typescript
checkMysql: () =>
  Effect.gen(function* () {
    const rows = yield* sql`SELECT 'mysql-ok'`.values;
    const value = rows[0]?.[0];

    if (typeof value !== "string") {
      return yield* Effect.die(
        "Expected MySQL row 0, column 0 to contain a string",
      );
    }

    return value;
  }).pipe(Effect.orDie),
```

The handler succeeds with a plain `string`; it does not expose a result wrapper in the actor
method contract. Make sure the handler explicitly returns `value`; `.values` yields all positional
rows, not the first cell. The success-only handler converts unexpected SQL failures to defects
with `Effect.orDie`. For an expected domain failure, declare a matching `error` schema and map the
SQL failure to that type. Defects fail the invocation; they do not guarantee retry.

## Query Rows

A normal `SELECT` returns row records keyed by column name. There is no MySQL-specific `queryOne`
helper; inspect the returned array and define the missing-row behavior explicitly:

```typescript
const findNote = (noteId: number) =>
  sql`
    SELECT id, body
    FROM notes
    WHERE id = ${noteId}
    LIMIT 1
  `.pipe(
    Effect.map((rows) => {
      const row = (rows as ReadonlyArray<{ id: number; body: string }>)[0];

      return row;
    }),
  );
```

MySQL `BIGINT` values decode to JavaScript `bigint`, while ordinary integer types decode to
`number`. Decimal and JSON columns decode to strings; parse JSON explicitly when needed.

## Parameters and Statements

Use tagged-template interpolations for values. The adapter compiles interpolations to MySQL `?`
placeholders and encodes ordinary JavaScript strings, numbers, booleans, bigints, `Uint8Array`
values, dates, `null`, and `undefined`:

```typescript
const insertNote = Effect.gen(function* () {
  yield* sql`
    INSERT INTO notes (id, body)
    VALUES (${1}, ${"hello"})
  `;
});
```

Use `MySql` wrappers when the exact database type matters:

```typescript
const insertTypedNote = Effect.gen(function* () {
  yield* sql`
    INSERT INTO notes (id, body)
    VALUES (${MySql.int(1)}, ${MySql.varchar("hello")})
  `;
});
```

Do not write placeholders manually or construct host `DbValue` records. Plain objects and arrays
are not parameters; use `MySql.json(value)` for a JSON value.

For affected-row counts, use the statement's `.raw` Effect. MySQL writes return a `bigint`:

```typescript
const deleteNote = (noteId: number) =>
  sql`DELETE FROM notes WHERE id = ${noteId}`.raw.pipe(
    Effect.map((affected) => (affected as bigint) > 0n),
  );
```

## Initialize External State Idempotently

MySQL data is external and is not part of a Golem actor snapshot. Initialization can run again
after an update or load, so make it idempotent:

```typescript
const initializeNotes = Effect.gen(function* () {
  yield* sql`
    CREATE TABLE IF NOT EXISTS notes (
      id INT PRIMARY KEY,
      body VARCHAR(255) NOT NULL
    )
  `;
});
```

Use MySQL's `INSERT IGNORE` when an initial row may already exist; do not use PostgreSQL's
`ON CONFLICT` syntax.

## Transactions

Use `withTransaction` rather than manually managing host transaction objects. It commits when the
Effect succeeds and rolls back on typed failure, defect, or interruption:

```typescript
const updateNote = Effect.gen(function* () {
  yield* sql.withTransaction(
    Effect.gen(function* () {
      yield* sql`
        UPDATE notes
        SET body = ${"updated"}
        WHERE id = ${1}
      `;
      yield* sql`
        INSERT INTO notes (id, body)
        VALUES (${2}, ${"created together"})
      `;
    }),
  );
});
```

Nested `withTransaction` calls use savepoints. Do not invent public `begin`, `commit`, `rollback`,
`close`, or `end` methods on `MySqlClient`.

## Key Constraints

- Import the adapter from `@golemcloud/effect-golem/mysql`, not a native Node driver.
- Prefer repository code that consumes `SqlClient.SqlClient`; provide it with `MySqlClient.layer`.
- Use `SqlSchema`, `SqlResolver`, and `Migrator` from `effect/sql` with the same adapter
  layer when their schema, batching, or migration behavior is needed.
- Return Effects from actor handlers; do not replace them with `async` functions.
- Reuse one `MySqlClient` per implemented actor instance.
- Declare every added handler in the actor's `methods` map with an Effect Schema.
- Use `.values` when the result must be read by row and column position.
- Use tagged-template interpolation rather than manual MySQL placeholders.
- Let host retry policy handle retryable SQL host failures. A returned `SqlError` still needs
  handling or mapping at the method boundary; `Effect.orDie` does not guarantee retry.
- Keep external database initialization idempotent because snapshots do not include MySQL state.
