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

import golem.HostApi
import golem.runtime.annotations.agentImplementation
import zio.blocks.schema.json.JsonCodecDeriver
import zio.blocks.schema.Schema

import scala.annotation.unused
import scala.concurrent.Future
import golem.concurrent.Implicits.global
@agentImplementation()
final class JsonPromiseDemoImpl(@unused private val name: String) extends JsonPromiseDemo {

  private var savedPromiseId: Option[HostApi.PromiseId] = None

  override def jsonRoundtrip(): Future[String] = {
    val sb    = new StringBuilder
    val codec = implicitly[Schema[PromisePayload]].derive(JsonCodecDeriver)
    sb.append("=== JSON Promise Roundtrip Demo ===\n")

    val payload = PromisePayload("hello from json promise", 42)
    val encoded = codec.encode(payload)
    sb.append(s"encoded JSON bytes length=${encoded.length}\n")

    codec.decode(encoded) match {
      case Right(decoded) =>
        sb.append(s"decoded: message=${decoded.message}, count=${decoded.count}\n")
        sb.append(s"roundtrip matches=${decoded == payload}\n")
      case Left(err) =>
        sb.append(s"decode error: $err\n")
    }

    for {
      promiseId  <- HostApi.createPromise()
      _           = sb.append(s"createPromise ok\n")
      completed  <- HostApi.completePromiseJson(promiseId, payload)
      _           = sb.append(s"completePromiseJson ok=$completed\n")
      rawPromise <- HostApi.createPromise()
      rawData     = "raw-bytes-test".getBytes("UTF-8")
      rawOk      <- HostApi.completePromise(rawPromise, rawData)
      _           = sb.append(s"completePromise (raw bytes) ok=$rawOk\n")
      saved      <- HostApi.createPromise()
    } yield {
      savedPromiseId = Some(saved)
      sb.append(s"created saved promise for blockingDemo\n")
      sb.result()
    }
  }

  override def blockingDemo(): Future[String] = {
    val sb = new StringBuilder
    sb.append("=== Promise Complete + Idempotency Demo ===\n")

    val completed = savedPromiseId match {
      case Some(promiseId) =>
        val data = "blocking-test-data".getBytes("UTF-8")
        for {
          ok  <- HostApi.completePromise(promiseId, data)
          _    = sb.append(s"completePromise (cross-invocation) ok=$ok\n")
          ok2 <- HostApi.completePromise(promiseId, "duplicate".getBytes("UTF-8"))
        } yield {
          sb.append(s"completePromise (duplicate) ok=$ok2 (expected false)\n")
          savedPromiseId = None
        }

      case None =>
        sb.append("No saved promise. Call jsonRoundtrip() first.\n")
        Future.successful(())
    }

    completed.map { _ =>
      val key = HostApi.generateIdempotencyKey()
      sb.append(s"generateIdempotencyKey=$key\n")
      sb.result()
    }
  }
}
