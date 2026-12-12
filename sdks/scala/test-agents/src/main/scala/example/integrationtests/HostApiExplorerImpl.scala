/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package example.integrationtests

import golem.runtime.annotations.agentImplementation
import golem.wasi

import scala.annotation.unused
import scala.concurrent.Future
import golem.concurrent.Implicits.global

@agentImplementation()
final class HostApiExplorerImpl(@unused private val name: String) extends HostApiExplorer {

  override def exploreConfig(): Future[String]     = Future.successful(exploreConfigSync())
  override def exploreDurability(): Future[String] = Future.successful(exploreDurabilitySync())
  override def exploreContext(): Future[String]    = Future.successful(exploreContextSync())
  override def exploreOplog(): Future[String]      = Future.successful(exploreOplogSync())
  override def exploreKeyValue(): Future[String]   = exploreKeyValueAsync()
  override def exploreBlobstore(): Future[String]  = exploreBlobstoreAsync()
  override def exploreRdbms(): Future[String]      = exploreRdbmsAsync()

  override def exploreAll(): Future[String] = {
    def run(label: String, body: => Future[String]): Future[String] =
      try
        body
          .map(result => s"=== $label ===\n$result\n")
          .recover { case t: Throwable => s"=== $label === ERROR: ${t.getMessage}\n" }
      catch { case t: Throwable => Future.successful(s"=== $label === ERROR: ${t.getMessage}\n") }

    for {
      config     <- run("CONFIG", Future.successful(exploreConfigSync()))
      durability <- run("DURABILITY", Future.successful(exploreDurabilitySync()))
      context    <- run("CONTEXT", Future.successful(exploreContextSync()))
      oplog      <- run("OPLOG", Future.successful(exploreOplogSync()))
      keyValue   <- run("KEYVALUE", exploreKeyValueAsync())
      blobstore  <- run("BLOBSTORE", exploreBlobstoreAsync())
      rdbms      <- run("RDBMS", exploreRdbmsAsync())
    } yield config + durability + context + oplog + keyValue + blobstore + rdbms
  }

  private def exploreConfigSync(): String = {
    val sb        = new StringBuilder
    val allResult = wasi.Config.getAll()
    sb.append(s"Config.getAll() = $allResult\n")
    val getResult = wasi.Config.get("test-key")
    sb.append(s"Config.get('test-key') = $getResult\n")
    sb.toString()
  }

  private def exploreDurabilitySync(): String = {
    val sb     = new StringBuilder
    val result = golem.host.DurabilityApi.durable(
      "host-api-explorer",
      "durability",
      golem.host.DurabilityApi.DurableFunctionType.ReadLocal,
      ()
    )("durable-result")
    sb.append(s"DurabilityApi.durable() = $result\n")
    sb.toString()
  }

  private def exploreContextSync(): String = {
    val sb  = new StringBuilder
    val ctx = golem.host.ContextApi.currentContext()
    sb.append(s"traceId = ${ctx.traceId()}\n")
    sb.append(s"spanId = ${ctx.spanId()}\n")
    sb.append(s"parent = ${ctx.parent()}\n")
    val attrs = ctx.getAttributes(false).sortBy(_.key)
    sb.append(s"attributes (${attrs.size}):\n")
    attrs.foreach(a => sb.append(s"  ${a.key} = ${a.value}\n"))
    val headers = ctx.traceContextHeaders()
    sb.append(s"traceContextHeaders = $headers\n")

    val span = golem.host.ContextApi.startSpan("test-span")
    val ts   = span.startedAt()
    sb.append(s"span.startedAt() = DateTime(${ts.seconds}, ${ts.nanoseconds})\n")
    span.finish()

    sb.toString()
  }

  private def exploreOplogSync(): String = {
    val sb       = new StringBuilder
    val selfMeta = golem.HostApi.getSelfMetadata()
    val reader   = golem.host.OplogApi.GetOplog(selfMeta.agentId, BigInt(0))
    val batch    = reader.getNext()
    sb.append(s"OplogApi.GetOplog entries=${batch.map(_.size).getOrElse(0)}\n")
    batch.foreach { entries =>
      entries.take(5).foreach(e => sb.append(s"  $e\n"))
      if (entries.size > 5) sb.append(s"  ... and ${entries.size - 5} more\n")
    }
    sb.toString()
  }

  private def exploreKeyValueAsync(): Future[String] = {
    val sb     = new StringBuilder
    val bucket = wasi.KeyValue.Bucket.open("test-bucket")

    for {
      _           <- bucket.set("hello", "world".getBytes("UTF-8"))
      _            = sb.append(s"KeyValue set('hello', 'world') OK\n")
      got         <- bucket.get("hello")
      str          = got.map(b => new String(b, "UTF-8"))
      _            = sb.append(s"KeyValue get('hello') = $str\n")
      ex          <- bucket.exists("hello")
      _            = sb.append(s"KeyValue exists('hello') = $ex\n")
      missing     <- bucket.get("missing-key")
      _            = sb.append(s"KeyValue get('missing-key') = $missing\n")
      allKeys     <- bucket.keys()
      _            = sb.append(s"KeyValue keys() = $allKeys\n")
      _           <- bucket.delete("hello")
      _            = sb.append(s"KeyValue delete('hello') OK\n")
      afterDelete <- bucket.exists("hello")
    } yield {
      sb.append(s"KeyValue exists('hello') after delete = $afterDelete\n")
      sb.toString()
    }
  }

  private def exploreBlobstoreAsync(): Future[String] = {
    val sb = new StringBuilder

    for {
      exists1   <- wasi.Blobstore.containerExists("test-blob-container")
      _          = sb.append(s"containerExists('test-blob-container') = $exists1\n")
      container <- wasi.Blobstore.createContainer("test-blob-container")
      _          = sb.append(s"createContainer('test-blob-container') OK, name=${container.name()}\n")
      exists2   <- wasi.Blobstore.containerExists("test-blob-container")
      _          = sb.append(s"containerExists('test-blob-container') = $exists2\n")
      hasObj1   <- container.hasObject("greeting")
      _          = sb.append(s"hasObject('greeting') = $hasObj1\n")
      objects   <- container.listObjects()
      _          = sb.append(s"listObjects() = $objects\n")
      _         <- wasi.Blobstore.deleteContainer("test-blob-container")
    } yield {
      sb.append(s"deleteContainer('test-blob-container') OK\n")
      sb.toString()
    }
  }

  private def exploreRdbmsAsync(): Future[String] =
    for {
      pgResult <- golem.host.Rdbms.Postgres.open("postgresql://invalid:5432/test").flatMap {
                    case Left(err)   => Future.successful(Left(err))
                    case Right(conn) => conn.query("SELECT 1")
                  }
      myResult <- golem.host.Rdbms.Mysql.open("mysql://invalid:3306/test").flatMap {
                    case Left(err)   => Future.successful(Left(err))
                    case Right(conn) => conn.query("SELECT 1")
                  }
    } yield s"Rdbms.Postgres.query() = ${pgResult.left.map(_.getClass.getSimpleName)}\n" +
      s"Rdbms.Mysql.query() = ${myResult.left.map(_.getClass.getSimpleName)}\n"

}
