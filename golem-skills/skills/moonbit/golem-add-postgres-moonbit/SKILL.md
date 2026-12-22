---
name: golem-add-postgres-moonbit
description: "Using golem:rdbms/postgres from a MoonBit Golem actor (agent). Use when the user asks to connect to PostgreSQL, run SQL, or use PostgreSQL from MoonBit actor code."
---

# Using PostgreSQL from a MoonBit Actor

The MoonBit SDK already includes the generated package for `golem:rdbms/postgres@1.5.0`.

## Add the Package Import

In the component's `moon.pkg`, add an alias for the package:

```text
import {
  "golemcloud/golem_sdk/interface/golem/rdbms/postgres" @pg,
}
```

## Open a Connection

```moonbit
let conn = @pg.DbConnection::open("postgres://user:password@localhost:5432/app")
  .unwrap_or_error()
```

The RDBMS functions are `pub async fn`, so call them from an `async` function, such as a
`pub async fn` actor method. Each call returns a `Result`; `unwrap_or_error()` raises its error,
which an `async` function may do.

## Query Data

PostgreSQL placeholders use `$1`, `$2`, ...

```moonbit
let result = conn.query(
  "SELECT $1::text",
  [@pg.DbValue::Text("hello")],
).unwrap_or_error()

let row = result.rows[0]
let value = row.values[0]

let message = match value {
  @pg.DbValue::Text(value) => value
  @pg.DbValue::Varchar(value) => value
  @pg.DbValue::Bpchar(value) => value
  _ => abort("unexpected PostgreSQL value")
}
```

## Execute Statements

```moonbit
let _ = conn.execute(
  "INSERT INTO notes (id, body) VALUES ($1, $2)",
  [@pg.DbValue::Int4(1), @pg.DbValue::Text("hello")],
).unwrap_or_error()
```

## Transactions

```moonbit
let tx = conn.begin_transaction().unwrap_or_error()
let _ = tx.execute(
  "UPDATE notes SET body = $1 WHERE id = $2",
  [@pg.DbValue::Text("updated"), @pg.DbValue::Int4(1)],
).unwrap_or_error()
tx.commit().unwrap_or_error()
```

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; wait for each operation to complete before starting the next when order matters. The database adapter serializes transaction connection and cursor access. A stream from `tx.query_stream(...)` holds the physical connection of
the transaction until `get_next()` returns `None` or the stream is dropped, so read it to the end
or drop it before you call the next statement of that transaction from the same task.
