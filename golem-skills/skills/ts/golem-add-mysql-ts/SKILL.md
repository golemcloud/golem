---
name: golem-add-mysql-ts
description: "Using golem:rdbms/mysql from a TypeScript Golem actor (agent). Use when the user asks to connect to MySQL, run SQL, or use MySQL from TypeScript actor code."
---

# Using MySQL from a TypeScript Actor

The TypeScript SDK ships a typed MySQL helper built on the
`golem:rdbms/mysql@1.5.0` host interface. Connection `query`, `queryValues`, `execute`,
`begin` and `transaction`, and transaction `query`, `queryValues`, `execute`, `run`,
`commit` and `rollback` all return promises; await them. Connection `close()` is currently a synchronous no-op;
resources are GC-managed, not deterministically released by `close()`. Failures throw a typed `MySqlError`.

## Imports

```ts
import { MySql } from "@golemcloud/golem-ts-sdk";
```

- `MySql.open(url, options?)` — open a connection.
- `MySql.*` — explicit rich-type parameter wrappers (`MySql.varchar`, `MySql.int`, `MySql.decimal`, …).

## Open a Connection

```ts
const conn = await MySql.open("mysql://user:password@localhost:3306/app");
```

## Query Data

MySQL placeholders use `?`. Plain JS values are encoded automatically
(string → `varchar`, integer → `int`/`bigint`, etc.); wrap a value in a `MySql.*`
helper to pin an exact type. Rows come back as decoded `{ columnName: value }`
records.

```ts
const result = await conn.query("SELECT ? AS message", ["hello"]);
const message = result.rows[0]?.message as string;
```

## Execute Statements

`execute` returns the number of affected rows.

```ts
const affected = await conn.execute("INSERT INTO notes (id, body) VALUES (?, ?)", [
  1,
  "hello",
]);
```

## Transactions

Run a block inside a transaction — it commits on success and attempts rollback if
the callback or commit fails, preserving the original error even if rollback fails:

```ts
await conn.transaction(async (tx) => {
  await tx.execute("UPDATE notes SET body = ? WHERE id = ?", ["updated", 1]);
});
```

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; await each operation before starting the next when order matters. The database adapter serializes transaction connection and cursor access. On MySQL, a transaction stream retains the physical connection until exhaustion or drop; read or drop it before awaiting another statement on that transaction.
