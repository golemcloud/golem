---
name: golem-add-postgres-scala
description: "Using PostgreSQL from a Scala Golem actor (agent) through golem.host.Rdbms.Postgres. Use when the user asks to connect to PostgreSQL, run SQL, or use Postgres from Scala actor code."
---

# Using PostgreSQL from a Scala Actor

The Scala SDK already wraps `golem:rdbms/postgres@1.5.0` in `golem.host.Rdbms`.

## Imports

```scala
import golem.host.Rdbms
import golem.host.Rdbms._

import scala.concurrent.Future
import scala.scalajs.concurrent.JSExecutionContext.Implicits.queue
```

## Open a Connection

```scala
Rdbms.Postgres.open("postgres://user:password@localhost:5432/app")
```

`open`, `query`, `execute`, `beginTransaction`, `commit`, and `rollback` all return
`Future[Either[DbError, T]]` instead of throwing. Chain them with `flatMap` and match on the
`Either`; a plain `for` over `Either` does not compile. Actor methods that use the database return a
`Future`.

## Query Data

PostgreSQL placeholders use `$1`, `$2`, ...

```scala
val message: Future[Either[DbError, String]] =
  Rdbms.Postgres.open("postgres://user:password@localhost:5432/app").flatMap {
    case Left(err)   => Future.successful(Left(err))
    case Right(conn) =>
      conn.query("SELECT $1::text", List(PostgresDbValue.Text("hello"))).map { queried =>
        for {
          result <- queried
          row    <- result.rows.headOption.toRight(DbError.Other("query returned no rows"))
          value  <- row.values.headOption.toRight(DbError.Other("query returned no columns"))
          text   <- value match {
                      case PostgresDbValue.Text(value)    => Right(value)
                      case PostgresDbValue.VarChar(value) => Right(value)
                      case PostgresDbValue.BpChar(value)  => Right(value)
                      case other                          => Left(DbError.Other(s"Unexpected PostgreSQL value: $other"))
                    }
        } yield text
      }
  }
```

## Execute Statements

```scala
val affected: Future[Either[DbError, Long]] =
  conn.execute(
    "INSERT INTO notes (id, body) VALUES ($1, $2)",
    List(PostgresDbValue.Int4(1), PostgresDbValue.Text("hello")),
  )
```

## Transactions

```scala
val updated: Future[Either[DbError, Unit]] =
  conn.beginTransaction().flatMap {
    case Left(err) => Future.successful(Left(err))
    case Right(tx) =>
      tx.execute(
        "UPDATE notes SET body = $1 WHERE id = $2",
        List(PostgresDbValue.Text("updated"), PostgresDbValue.Int4(1)),
      ).flatMap {
        case Left(err) => tx.rollback().map(_ => Left(err))
        case Right(_)  => tx.commit()
      }
  }
```

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; start each operation after the previous one completes when order matters. The database adapter serializes transaction connection and cursor access. On PostgreSQL, a transaction stream retains the physical connection until exhaustion or drop; read or drop it before waiting for another statement on that transaction.
