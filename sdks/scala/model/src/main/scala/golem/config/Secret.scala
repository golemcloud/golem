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

final class Secret[T](
  private[golem] val path: List[String],
  private[golem] val loader: () => Future[T],
  private[golem] val handleLoader: () => GuestSecretHandle
) {
  def get: Future[T] = loader()

  /** Acquire an owned handle without revealing the configured secret. */
  def handle(): GuestSecretHandle = handleLoader()
}

object Secret {
  implicit def schema[A](implicit underlying: Schema[A]): Schema[Secret[A]] =
    underlying.transform[Secret[A]](
      a =>
        new Secret[A](
          Nil,
          () => Future.successful(a),
          () => throw new IllegalStateException("secret handles are available only for configured secrets")
        ),
      _ => throw new IllegalStateException("secrets cannot be synchronously unwrapped; use Secret.get")
    )
}
