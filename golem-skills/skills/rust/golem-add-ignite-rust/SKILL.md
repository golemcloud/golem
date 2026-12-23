---
name: golem-add-ignite-rust
description: "Using golem:rdbms/ignite2 from a Rust Golem actor (agent). Use when the user asks to connect to Apache Ignite 2, run SQL over Ignite, or use Ignite from Rust actor code."
---

# Using Apache Ignite from a Rust Actor

`golem-rust` already exposes the host bindings for `golem:rdbms/ignite2@1.5.0`, so you do not need an extra crate.

Every connection, transaction and result-stream function is an `async fn` that takes owned
arguments (`String` statements, `Vec<DbValue>` parameters). Call them from an `async fn` actor
method and `.await` each call.

## Imports

```rust
use golem_rust::bindings::golem::rdbms::ignite2::{
    DbConnection,
    DbValue,
};
```

## Open a Connection

Ignite uses thin-client URLs like `ignite://host:10800`.

```rust
let conn = DbConnection::open("ignite://127.0.0.1:10800".to_string())
    .await
    .map_err(|err| format!("{err:?}"))?;
```

If the user asks for a method that returns a plain `String`, keep the public method signature as
`String` and handle host errors inside the method with `expect(...)` or `panic!(...)` rather than
changing the signature to `Result<String, _>`.

## Query Data

Ignite placeholders use `?`.

```rust
let result = conn
    .query(
        "SELECT ?".to_string(),
        vec![DbValue::DbString("hello".to_string())],
    )
    .await
    .map_err(|err| format!("{err:?}"))?;

let row = result.rows.first().ok_or("query returned no rows")?;
let value = row.values.first().ok_or("query returned no columns")?;

let message = match value {
    DbValue::DbString(value) => value.clone(),
    other => return Err(format!("unexpected Ignite value: {other:?}")),
};
```

## Execute Statements

```rust
conn.execute(
    r#"CREATE TABLE IF NOT EXISTS notes (
           id INT PRIMARY KEY,
           body VARCHAR
       ) WITH "CACHE_NAME=notes""#
        .to_string(),
    vec![],
)
.await
.map_err(|err| format!("{err:?}"))?;
```

When creating Ignite tables through SQL, include `WITH "CACHE_NAME=..."`.

## Transactions

```rust
let tx = conn
    .begin_transaction()
    .await
    .map_err(|err| format!("{err:?}"))?;

tx.execute(
    "INSERT INTO notes (id, body) VALUES (?, ?)".to_string(),
    vec![DbValue::DbInt(1), DbValue::DbString("hello".to_string())],
)
.await
.map_err(|err| format!("{err:?}"))?;

tx.commit().await.map_err(|err| format!("{err:?}"))?;
```

If you need transactional tables, create them with `ATOMICITY=TRANSACTIONAL` in the table options.

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; await each operation before starting the next when order matters. The database adapter serializes transaction access. On Ignite, a stream from
`tx.query_stream(...)` does not hold the transaction: another statement of that transaction can run
between two `get_next()` calls.
