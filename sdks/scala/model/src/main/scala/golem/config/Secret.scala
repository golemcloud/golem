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

package golem.config

import golem.schema.GuestSecretHandle
import zio.blocks.schema.Schema

import scala.concurrent.Future

/** The algorithm of a message authentication code. */
sealed abstract class MacAlgorithm(private[golem] val wireName: String) extends Product with Serializable

object MacAlgorithm {
  case object HmacSha1   extends MacAlgorithm("hmac-sha1")
  case object HmacSha256 extends MacAlgorithm("hmac-sha256")
}

/** A signature as the sender encoded it. */
sealed trait MacSignature extends Product with Serializable

object MacSignature {

  /** Hexadecimal text, in upper or lower case. */
  final case class Hex(text: String) extends MacSignature

  /** Standard base64 text with padding. */
  final case class Base64(text: String) extends MacSignature

  /** The raw MAC bytes. */
  final case class Raw(bytes: Array[Byte]) extends MacSignature
}

final class Secret[T](
  private[golem] val path: List[String],
  private[golem] val loader: () => Future[T],
  private[golem] val handleLoader: () => GuestSecretHandle,
  private[golem] val macVerifier: (MacAlgorithm, Array[Byte], MacSignature) => Future[Boolean]
) {
  def get: Future[T] = loader()

  /** Acquire an owned handle without revealing the configured secret. */
  def handle(): GuestSecretHandle = handleLoader()

  /**
   * Checks the signature of `message` with the current value of this secret,
   * without exposing the key to the agent.
   *
   * The result is `false` for a signature that does not match, does not decode,
   * or has another length. The agent needs `hold` on the secret, and does not
   * need `reveal`.
   */
  def verifyMac(algorithm: MacAlgorithm, message: Array[Byte], signature: MacSignature): Future[Boolean] =
    macVerifier(algorithm, message, signature)
}

object Secret {
  implicit def schema[A](implicit underlying: Schema[A]): Schema[Secret[A]] =
    underlying.transform[Secret[A]](
      a =>
        new Secret[A](
          Nil,
          () => Future.successful(a),
          () => throw new IllegalStateException("secret handles are available only for configured secrets"),
          (_, _, _) => throw new IllegalStateException("signatures can be verified only with configured secrets")
        ),
      _ => throw new IllegalStateException("secrets cannot be synchronously unwrapped; use Secret.get")
    )
}
