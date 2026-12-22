---
name: golem-add-mysql-scala
description: "Using MySQL from a Scala Golem actor (agent) through golem.host.Rdbms.Mysql. Use when the user asks to connect to MySQL, run SQL, or use MySQL from Scala actor code."
---

# Using MySQL from a Scala Actor

The Scala SDK already wraps `golem:rdbms/mysql@1.5.0` in `golem.host.Rdbms`.

## Imports

```scala
import golem.host.Rdbms
import golem.host.Rdbms._

import scala.concurrent.Future
import scala.scalajs.concurrent.JSExecutionContext.Implicits.queue
```

## Open a Connection

```scala
Rdbms.Mysql.open("mysql://user:password@localhost:3306/app")
```

`open`, `query`, `execute`, `beginTransaction`, `commit`, and `rollback` all return
`Future[Either[DbError, T]]` instead of throwing. Chain them with `flatMap` and match on the
`Either`; a plain `for` over `Either` does not compile. Actor methods that use the database return a
`Future`.

## Query Data

MySQL placeholders use `?`.

```scala
val message: Future[Either[DbError, String]] =
  Rdbms.Mysql.open("mysql://user:password@localhost:3306/app").flatMap {
    case Left(err)   => Future.successful(Left(err))
    case Right(conn) =>
      conn.query("SELECT ?", List(MysqlDbValue.VarChar("hello"))).map { queried =>
        for {
          result <- queried
          row    <- result.rows.headOption.toRight(DbError.Other("query returned no rows"))
          value  <- row.values.headOption.toRight(DbError.Other("query returned no columns"))
          text   <- value match {
                      case MysqlDbValue.VarChar(value)    => Right(value)
                      case MysqlDbValue.Text(value)       => Right(value)
                      case MysqlDbValue.TinyText(value)   => Right(value)
                      case MysqlDbValue.MediumText(value) => Right(value)
                      case MysqlDbValue.LongText(value)   => Right(value)
                      case MysqlDbValue.FixChar(value)    => Right(value)
                      case other => Left(DbError.Other(s"Unexpected MySQL value: $other"))
                    }
        } yield text
      }
  }
```

## Execute Statements

```scala
val affected: Future[Either[DbError, Long]] =
  conn.execute(
    "INSERT INTO notes (id, body) VALUES (?, ?)",
    List(MysqlDbValue.IntVal(1), MysqlDbValue.VarChar("hello")),
  )
```

## Transactions

```scala
val updated: Future[Either[DbError, Unit]] =
  conn.beginTransaction().flatMap {
    case Left(err) => Future.successful(Left(err))
    case Right(tx) =>
      tx.execute(
        "UPDATE notes SET body = ? WHERE id = ?",
        List(MysqlDbValue.VarChar("updated"), MysqlDbValue.IntVal(1)),
      ).flatMap {
        case Left(err) => tx.rollback().map(_ => Left(err))
        case Right(_)  => tx.commit()
      }
  }
```

## Concurrency

Pool calls on one connection handle may overlap. Overlapping operations have no issue-order guarantee; start each operation after the previous one completes when order matters. The database adapter serializes transaction connection and cursor access. On MySQL, a transaction stream retains the physical connection until exhaustion or drop; read or drop it before waiting for another statement on that transaction.
