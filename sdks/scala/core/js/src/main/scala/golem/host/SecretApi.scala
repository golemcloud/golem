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

package golem.host

import golem.config.{MacAlgorithm, MacSignature}
import golem.host.js.JsSecretResource
import golem.host.js.schema.{JsSchemaGraph, JsSchemaValueTree}
import golem.runtime.autowire.SchemaPayload
import golem.schema.{FromSchema, GuestSecretHandle, IntoSchema}

import scala.scalajs.js
import scala.scalajs.js.annotation.JSImport
import scala.scalajs.js.typedarray._
import java.nio.charset.StandardCharsets.UTF_8
import scala.concurrent.Future
import golem.concurrent.Implicits.global

object SecretApi {

  /** Reveal an owned secret by borrowing its handle. */
  def reveal[A](handle: GuestSecretHandle)(implicit into: IntoSchema[A], from: FromSchema[A]): Future[A] =
    reveal(handle, SchemaPayload.graph[A]).map { tree =>
      SchemaPayload.decode[A](tree) match {
        case Right(value) => value
        case Left(error)  => throw new IllegalArgumentException(s"Failed to decode revealed secret: $error")
      }
    }

  private[golem] def reveal(handle: GuestSecretHandle, expected: JsSchemaGraph): Future[JsSchemaValueTree] =
    handle
      .withHandleAsync(raw => RevealModule.reveal(raw.asInstanceOf[JsSecretResource], expected).toFuture)
      .getOrElse(throw new IllegalStateException("secret handle was already transferred"))

  /**
   * Checks the signature of `message` with the current value of a received
   * secret, as [[golem.config.Secret.verifyMac]] does.
   */
  def verifyMac(
    handle: GuestSecretHandle,
    algorithm: MacAlgorithm,
    message: Array[Byte],
    signature: MacSignature
  ): Future[Boolean] = {
    val (bytes, encoding) = signature match {
      case MacSignature.Hex(text)    => (text.getBytes(UTF_8), "hex": js.UndefOr[String])
      case MacSignature.Base64(text) => (text.getBytes(UTF_8), "base64": js.UndefOr[String])
      case MacSignature.Raw(raw)     => (raw, js.undefined)
    }
    handle
      .withHandleAsync(raw =>
        VerifyMacModule
          .verifyMac(
            raw.asInstanceOf[JsSecretResource],
            algorithm.wireName,
            toUint8Array(message),
            toUint8Array(bytes),
            encoding
          )
          .toFuture
      )
      .getOrElse(throw new IllegalStateException("secret handle was already transferred"))
  }

  private def toUint8Array(bytes: Array[Byte]): Uint8Array = {
    val copy = bytes.toTypedArray
    new Uint8Array(copy.buffer, copy.byteOffset, copy.length)
  }

  @js.native
  @JSImport("golem:secrets/verify-mac@0.1.0", JSImport.Namespace)
  private object VerifyMacModule extends js.Object {
    def verifyMac(
      key: JsSecretResource,
      algorithm: String,
      message: Uint8Array,
      signature: Uint8Array,
      encoding: js.UndefOr[String]
    ): js.Promise[Boolean] = js.native
  }

  @js.native
  @JSImport("golem:secrets/reveal@0.1.0", JSImport.Namespace)
  private object RevealModule extends js.Object {
    def reveal(secret: JsSecretResource, expected: JsSchemaGraph): js.Promise[JsSchemaValueTree] = js.native
  }
}
