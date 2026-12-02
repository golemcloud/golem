---
name: golem-add-ignite-ts
description: "Using golem:rdbms/ignite2 from a TypeScript Golem agent. Use when the user asks to connect to Apache Ignite 2, run SQL over Ignite, or use Ignite from TypeScript agent code."
---

# Using Apache Ignite from a TypeScript Agent

The TypeScript SDK ships a typed Apache Ignite 2 helper built on the
`golem:rdbms/ignite2@1.5.0` host interface. Connection `query`, `queryValues`, `execute`,
`begin` and `transaction`, and transaction `query`, `queryValues`, `execute`, `run`,
`commit` and `rollback` all return promises; await them. Connection `close()` is currently a synchronous no-op;
resources are GC-managed, not deterministically released by `close()`. Failures throw a typed `IgniteError`.

## Imports

```ts
import { Ignite } from "@golemcloud/golem-ts-sdk";
```

- `Ignite.open(url, options?)` — open a connection.
- `Ignite.*` — explicit rich-type parameter wrappers (`Ignite.string`, `Ignite.int`, `Ignite.uuid`, …).

## Open a Connection

Ignite uses thin-client URLs like `ignite://host:10800`.

```ts
const conn = await Ignite.open("ignite://127.0.0.1:10800");
```

## Query Data

Ignite placeholders use `?`. Plain JS values are encoded automatically
(string → `db-string`, integer → `db-int`/`db-long`, etc.); wrap a value in an
`Ignite.*` helper to pin an exact type. Rows come back as decoded
`{ columnName: value }` records.

```ts
const result = await conn.query('SELECT ? AS "message"', ["hello"]);
const message = result.rows[0]?.message as string;
```

Quote aliases to preserve their case; Ignite uppercases unquoted identifiers.

## Execute Statements

Include `WITH "CACHE_NAME=..."` when creating tables through Ignite SQL.

```ts
await conn.execute(
  `CREATE TABLE IF NOT EXISTS notes (
     id INT PRIMARY KEY,
     body VARCHAR
   ) WITH "CACHE_NAME=notes"`,
);
```

## SQL Transaction Limits

The SDK exposes `transaction`, `begin`, `commit`, and `rollback`, but these do not
guarantee SQL atomicity on Ignite 2.17. Verify commit and rollback behavior for the
deployed server version, cache configuration, and thin-client path before relying
on a SQL transaction.

The test framework enables `IGNITE_ALLOW_DML_INSIDE_TRANSACTION` for DML inside
transactions over `TRANSACTIONAL` caches; neither alone guarantees SQL rollback.
The table above does not configure that cache mode. The upstream
[JDBC documentation](https://ignite.apache.org/docs/ignite2/2.17.0/SQL/JDBC/jdbc-driver)
describes a different client path, not this thin-client API.

## Concurrency

Statements on one connection or one transaction run one at a time, in the order the
agent issued them: a later statement waits for the earlier ones, it does not fail.
Statements on different connections run in parallel, so open one connection per
independent unit of work when you want to run them concurrently.
