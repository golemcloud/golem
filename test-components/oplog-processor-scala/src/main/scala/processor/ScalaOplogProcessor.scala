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

package processor

import golem.OplogProcessor
import golem.concurrent.Implicits.global
import golem.config.Config
import zio.blocks.schema.{Modifier, Schema}

import scala.concurrent.Future
import scala.scalajs.js
import scala.scalajs.js.JSConverters.*
import scala.scalajs.js.annotation.JSExportTopLevel

object ScalaOplogProcessor {
  final case class Settings(batchLimit: Int, labels: List[String]) derives Schema

  final case class Installation(
    callbackUrl: Option[String],
    @Modifier.config("golem.config.default", """{"batchLimit":16,"labels":["scala-default"]}""")
    settings: Settings
  ) derives Schema

  @JSExportTopLevel("oplogProcessor")
  val guest: js.Object = OplogProcessor.guest[Installation](process)

  private def process(batch: OplogProcessor.Batch, config: Config[Installation]): Future[Either[String, Unit]] = {
    val installation = config.value
    installation.callbackUrl match {
      case None      => Future.successful(Right(()))
      case Some(url) =>
        val invocations = batch.entries.collect {
          case entry if entry.tag == "agent-invocation-started" => entry.value.asInstanceOf[js.Dynamic].operation
        }.collect {
          case operation if operation.tag.asInstanceOf[String] == "agent-method" =>
            js.Dynamic.literal(fn_name = operation.selectDynamic("val").asInstanceOf[String])
        }
        val body = js.Dynamic.literal(
          source_worker_id = batch.agentId.uuid.toString,
          first_entry_index = batch.firstEntryIndex.toString,
          entry_count = batch.entries.size,
          invocations = invocations.toJSArray,
          settings = js.Dynamic.literal(
            batch_limit = installation.settings.batchLimit,
            labels = installation.settings.labels.toJSArray
          )
        )
        val request = js.Dynamic.literal(
          method = "POST",
          headers = js.Dictionary("Content-Type" -> "application/json"),
          body = js.JSON.stringify(body)
        )
        js.Dynamic.global.fetch(url, request).asInstanceOf[js.Promise[js.Dynamic]].toFuture.flatMap { response =>
          response.text().asInstanceOf[js.Promise[String]].toFuture.map { _ =>
            if (response.ok.asInstanceOf[Boolean]) Right(())
            else Left(s"Processor callback returned HTTP ${response.status.asInstanceOf[Int]}")
          }
        }
    }
  }
}
