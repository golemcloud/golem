---
name: golem-add-ignite-moonbit
description: "Using golem:rdbms/ignite2 from a MoonBit Golem actor (agent). Use when the user asks to connect to Apache Ignite 2, run SQL over Ignite, or use Ignite from MoonBit actor code."
---

# Using Apache Ignite from a MoonBit Actor

The MoonBit SDK already includes the generated package for `golem:rdbms/ignite2@1.5.0`.

## Add the Package Import

In the component's `moon.pkg`, add an alias for the package:

```text
import {
  "golemcloud/golem_sdk/interface/golem/rdbms/ignite2" @ignite,
}
```

## Open a Connection

Ignite uses thin-client URLs like `ignite://host:10800`.

```moonbit
let conn = @ignite.DbConnection::open("ignite://127.0.0.1:10800")
  .unwrap_or_error()
```

The RDBMS functions are `pub async fn`, so call them from an `async` function, such as a
`pub async fn` actor method. Each call returns a `Result`; `unwrap_or_error()` raises its error,
which an `async` function may do.

## Query Data

Ignite placeholders use `?`.

```moonbit
let result = conn.query(
  "SELECT ?",
  [@ignite.DbValue::DbString("hello")],
).unwrap_or_error()

let row = result.rows[0]
let value = row.values[0]

let message = match value {
  @ignite.DbValue::DbString(value) => value
  _ => abort("unexpected Ignite value")
}
```

## Execute Statements

```moonbit
let _ = conn.execute(
  #|CREATE TABLE IF NOT EXISTS notes (
  #|  id INT PRIMARY KEY,
  #|  body VARCHAR
  #|) WITH "CACHE_NAME=notes"
  ,
  [],
).unwrap_or_error()
```

Include `WITH "CACHE_NAME=..."` when creating tables through Ignite SQL.

## Transactions

```moonbit
let tx = conn.begin_transaction().unwrap_or_error()
let _ = tx.execute(
  "INSERT INTO notes (id, body) VALUES (?, ?)",
  [@ignite.DbValue::DbInt(1), @ignite.DbValue::DbString("hello")],
).unwrap_or_error()
tx.commit().unwrap_or_error()
```

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; wait for each operation to complete before starting the next when order matters. The database adapter serializes transaction access. On Ignite, a stream from
`tx.query_stream(...)` does not hold the transaction: another statement of that transaction can
run between two `get_next()` calls.
