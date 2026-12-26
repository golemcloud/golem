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

package golem.schema

import golem.schema.wire.{
  ConcreteCodec,
  WireTypes,
  WireValues,
  WireValuesReader,
  WitSchemaTypeBody,
  WitSchemaValueNode,
  WitSecretSpec
}

import scala.collection.immutable.ListMap
import scala.concurrent.{ExecutionContext, Future}
import scala.util.control.NonFatal

/**
 * Opaque, affine (take-once) holder for an owned `golem:core/types@2.0.0`
 * `secret` resource handle as it travels inside a [[SchemaValue]].
 */
final class GuestSecretHandle private (private var cell: Option[Any]) {
  private var borrows = 0

  /** True while the handle has not yet been transferred. */
  def isPresent: Boolean = synchronized(cell.isDefined)

  private[golem] def canTransfer: Boolean = synchronized(cell.isDefined && borrows == 0)

  /** Move the raw handle out, leaving this holder empty. */
  private[golem] def take(): Option[Any] = synchronized {
    if (borrows != 0) throw new IllegalStateException("secret is borrowed by a pending host call")
    val current = cell
    cell = None
    current
  }

  /** Borrow the raw handle without consuming it. */
  private[golem] def withHandle[T](f: Any => T): Option[T] = cell.map(f)

  private[golem] def withHandleAsync[T](f: Any => Future[T])(implicit ec: ExecutionContext): Option[Future[T]] =
    synchronized {
      cell.map { raw =>
        borrows += 1
        try
          f(raw).transform { result =>
            synchronized(borrows -= 1)
            result
          }
        catch {
          case NonFatal(error) =>
            borrows -= 1
            throw error
        }
      }
    }

  /**
   * Return a raw handle that was taken for a call the host never received.
   * Restricted to the SDK; the holder must be empty.
   */
  private[golem] def giveBack(raw: Any): Unit = {
    if (cell.isDefined) throw new IllegalStateException("cannot give back a handle to a holder that is not empty")
    cell = Some(raw)
  }
}

object GuestSecretHandle {

  implicit val intoSchema: IntoSchema[GuestSecretHandle] =
    new IntoSchema[GuestSecretHandle] {
      override lazy val graph: SchemaGraph =
        SchemaGraph(
          ListMap.empty,
          SchemaType(SchemaTypeBody.SecretType(SecretSpec(SchemaType(SchemaTypeBody.StringType))))
        )

      override def toValue(handle: GuestSecretHandle): SchemaValue =
        SchemaValue.SecretValue(handle)
    }

  implicit val fromSchema: FromSchema[GuestSecretHandle] =
    new FromSchema[GuestSecretHandle] {
      override def fromValue(value: SchemaValue): Either[FromSchemaError, GuestSecretHandle] = value match {
        case SchemaValue.SecretValue(handle) => Right(handle)
        case other                           => Left(FromSchemaError(s"expected secret handle, got $other"))
      }
    }

  implicit val concreteCodec: ConcreteCodec[GuestSecretHandle] = new ConcreteCodec[GuestSecretHandle] {
    override def write(value: GuestSecretHandle, out: WireValues): Int =
      out.add(WitSchemaValueNode.SecretValue(value))

    override def read(in: WireValuesReader, index: Int): GuestSecretHandle =
      in.at(index) { case WitSchemaValueNode.SecretValue(handle) => handle }

    override def describe(out: WireTypes): Int =
      out.add(WitSchemaTypeBody.SecretType(WitSecretSpec(ConcreteCodec.string.describe(out), None)))
  }

  /** Wrap a freshly acquired owned raw handle in a take-once holder. */
  private[golem] def fromRaw(raw: Any): GuestSecretHandle = new GuestSecretHandle(Some(raw))
}
