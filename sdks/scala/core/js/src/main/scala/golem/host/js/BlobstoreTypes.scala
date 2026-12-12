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

package golem.host.js

import scala.scalajs.js
import scala.scalajs.js.annotation.JSName
import scala.scalajs.js.typedarray.Uint8Array

// ---------------------------------------------------------------------------
// wasi:blobstore  –  JS facade traits
// ---------------------------------------------------------------------------

// --- ContainerMetadata ---

@js.native
sealed trait JsContainerMetadata extends js.Object {
  def name: String         = js.native
  def createdAt: js.BigInt = js.native
}

// --- ObjectMetadata ---

@js.native
sealed trait JsObjectMetadata extends js.Object {
  def name: String         = js.native
  def container: String    = js.native
  def createdAt: js.BigInt = js.native
  def size: js.BigInt      = js.native
}

// --- ObjectId ---

@js.native
sealed trait JsObjectId extends js.Object {
  def container: String = js.native
  @js.annotation.JSName("object")
  def objectName: String = js.native
}

object JsObjectId {
  def apply(container: String, objectName: String): JsObjectId =
    js.Dynamic.literal("container" -> container, "object" -> objectName).asInstanceOf[JsObjectId]
}

// --- Resources (Container, OutgoingValue, IncomingValue) ---

@js.native
sealed trait JsBlobstoreContainer extends js.Object {
  def name(): String                                                                                = js.native
  def info(): JsContainerMetadata                                                                   = js.native
  def getData(name: String, start: js.BigInt, end: js.BigInt): js.Promise[JsBlobstoreIncomingValue] = js.native
  def writeData(name: String, data: JsBlobstoreOutgoingValue): js.Promise[Unit]                     = js.native
  def listObjects(): js.Promise[JsObjectNameStream]                                                 = js.native
  def deleteObject(name: String): js.Promise[Unit]                                                  = js.native
  def deleteObjects(names: js.Array[String]): js.Promise[Unit]                                      = js.native
  def hasObject(name: String): js.Promise[Boolean]                                                  = js.native
  def objectInfo(name: String): js.Promise[JsObjectMetadata]                                        = js.native
  def clear(): js.Promise[Unit]                                                                     = js.native
}

@js.native
sealed trait JsObjectNameIteratorResult extends js.Object {
  def done: Boolean = js.native
  def value: String = js.native
}

@js.native
sealed trait JsObjectNameIterator extends js.Object {
  def next(): js.Promise[JsObjectNameIteratorResult] = js.native
}

@js.native
sealed trait JsObjectNameStream extends js.Object {
  @JSName(js.Symbol.asyncIterator)
  def asyncIterator(): JsObjectNameIterator = js.native
}

@js.native
sealed trait JsByteIteratorResult extends js.Object {
  def done: Boolean = js.native
  def value: Int    = js.native
}

@js.native
sealed trait JsByteIterator extends js.Object {
  def next(): js.Promise[JsByteIteratorResult] = js.native
}

@js.native
sealed trait JsByteStream extends js.Object {
  @JSName(js.Symbol.asyncIterator)
  def asyncIterator(): JsByteIterator = js.native
}

@js.native
sealed trait JsBlobstoreOutgoingValue extends js.Object {
  def outgoingValueWriteBody(data: JsByteStream): Unit = js.native
}

@js.native
sealed trait JsBlobstoreIncomingValue extends js.Object {
  def incomingValueConsumeSync(): Uint8Array = js.native
  def size(): js.BigInt                      = js.native
}
