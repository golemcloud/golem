---
name: golem-add-mysql-moonbit
description: "Using golem:rdbms/mysql from a MoonBit Golem actor (agent). Use when the user asks to connect to MySQL, run SQL, or use MySQL from MoonBit actor code."
---

# Using MySQL from a MoonBit Actor

The MoonBit SDK already includes the generated package for `golem:rdbms/mysql@1.5.0`.

## Add the Package Import

In the component's `moon.pkg`, add an alias for the package:

```text
import {
  "golemcloud/golem_sdk/interface/golem/rdbms/mysql" @mysql,
}
```

## Open a Connection

```moonbit
let conn = @mysql.DbConnection::open("mysql://user:password@localhost:3306/app")
  .unwrap_or_error()
```

The RDBMS functions are `pub async fn`, so call them from an `async` function, such as a
`pub async fn` actor method. Each call returns a `Result`; `unwrap_or_error()` raises its error,
which an `async` function may do.

## Query Data

MySQL placeholders use `?`.

```moonbit
let result = conn.query(
  "SELECT ?",
  [@mysql.DbValue::Varchar("hello")],
).unwrap_or_error()

let row = result.rows[0]
let value = row.values[0]

let message = match value {
  @mysql.DbValue::Varchar(value) => value
  @mysql.DbValue::Text(value) => value
  @mysql.DbValue::Tinytext(value) => value
  @mysql.DbValue::Mediumtext(value) => value
  @mysql.DbValue::Longtext(value) => value
  @mysql.DbValue::Fixchar(value) => value
  _ => abort("unexpected MySQL value")
}
```

## Execute Statements

```moonbit
let _ = conn.execute(
  "INSERT INTO notes (id, body) VALUES (?, ?)",
  [@mysql.DbValue::Int(1), @mysql.DbValue::Varchar("hello")],
).unwrap_or_error()
```

## Transactions

```moonbit
let tx = conn.begin_transaction().unwrap_or_error()
let _ = tx.execute(
  "UPDATE notes SET body = ? WHERE id = ?",
  [@mysql.DbValue::Varchar("updated"), @mysql.DbValue::Int(1)],
).unwrap_or_error()
tx.commit().unwrap_or_error()
```

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; wait for each operation to complete before starting the next when order matters. The database adapter serializes transaction connection and cursor access. A stream from `tx.query_stream(...)` holds the physical connection of
the transaction until `get_next()` returns `None` or the stream is dropped, so read it to the end
or drop it before you call the next statement of that transaction from the same task.
