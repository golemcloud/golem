---
name: golem-add-ignite-scala
description: "Using Apache Ignite from a Scala Golem actor (agent) through golem.host.Rdbms.Ignite. Use when the user asks to connect to Apache Ignite 2, run SQL over Ignite, or use Ignite from Scala actor code."
---

# Using Apache Ignite from a Scala Actor

The Scala SDK already wraps `golem:rdbms/ignite2@1.5.0` in `golem.host.Rdbms`.

## Imports

```scala
import golem.host.Rdbms
import golem.host.Rdbms._

import scala.concurrent.Future
import scala.scalajs.concurrent.JSExecutionContext.Implicits.queue
```

## Open a Connection

Ignite uses thin-client URLs like `ignite://host:10800`.

```scala
Rdbms.Ignite.open("ignite://127.0.0.1:10800")
```

`open`, `query`, `execute`, `beginTransaction`, `commit`, and `rollback` all return
`Future[Either[DbError, T]]` instead of throwing. Chain them with `flatMap` and match on the
`Either`; a plain `for` over `Either` does not compile.

If the user asks for a method that returns a string, declare it as `Future[String]` and turn a
`Left` into a failed future inside the method (e.g. with
`.flatMap(_.fold(e => Future.failed(new RuntimeException(e.toString)), Future.successful))`)
rather than changing the result type to `Future[Either[DbError, String]]`.

## Query Data

Ignite placeholders use `?`.

```scala
val message: Future[Either[DbError, String]] =
  Rdbms.Ignite.open("ignite://127.0.0.1:10800").flatMap {
    case Left(err)   => Future.successful(Left(err))
    case Right(conn) =>
      conn.query("SELECT ?", List(IgniteDbValue.DbString("hello"))).map { queried =>
        for {
          result <- queried
          row    <- result.rows.headOption.toRight(DbError.Other("query returned no rows"))
          value  <- row.values.headOption.toRight(DbError.Other("query returned no columns"))
          text   <- value match {
                      case IgniteDbValue.DbString(value) => Right(value)
                      case other                         => Left(DbError.Other(s"Unexpected Ignite value: $other"))
                    }
        } yield text
      }
  }
```

## Execute Statements

```scala
val created: Future[Either[DbError, Long]] =
  conn.execute(
    """CREATE TABLE IF NOT EXISTS notes (
      |    id INT PRIMARY KEY,
      |    body VARCHAR
      |) WITH "CACHE_NAME=notes"""".stripMargin,
    List.empty,
  )
```

When creating Ignite tables through SQL, include `WITH "CACHE_NAME=..."`.

## Transactions

```scala
val inserted: Future[Either[DbError, Unit]] =
  conn.beginTransaction().flatMap {
    case Left(err) => Future.successful(Left(err))
    case Right(tx) =>
      tx.execute(
        "INSERT INTO notes (id, body) VALUES (?, ?)",
        List(IgniteDbValue.DbInt(1), IgniteDbValue.DbString("hello")),
      ).flatMap {
        case Left(err) => tx.rollback().map(_ => Left(err))
        case Right(_)  => tx.commit()
      }
  }
```

If you need transactional tables, create them with `ATOMICITY=TRANSACTIONAL` in the table options.

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; start each operation after the previous one completes when order matters. The database adapter serializes transaction access. On Ignite, another statement on the transaction can run between two stream reads.
