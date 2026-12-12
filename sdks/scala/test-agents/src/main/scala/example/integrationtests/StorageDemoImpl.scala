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
import golem.wasi.{Blobstore, Config, KeyValue}

import scala.annotation.unused
import scala.concurrent.Future
import golem.concurrent.Implicits.global

@agentImplementation()
final class StorageDemoImpl(@unused private val name: String) extends StorageDemo {

  override def keyValueDemo(): Future[String] = {
    val sb = new StringBuilder
    sb.append("=== KeyValue Demo ===\n")

    val bucket: KeyValue.Bucket = KeyValue.Bucket.open("demo-bucket")

    val testData = "hello world".getBytes("UTF-8")
    bucket
      .set("key1", testData)
      .flatMap { _ =>
        sb.append("set('key1', 'hello world') done\n")
        bucket.get("key1")
      }
      .flatMap { value =>
        sb.append(s"get('key1') = ${value.map(b => new String(b, "UTF-8"))}\n")
        bucket.exists("key1").flatMap { exists =>
          sb.append(s"exists('key1') = $exists\n")

          for {
            _      <- bucket.set("key2", "value2".getBytes("UTF-8"))
            _      <- bucket.set("key3", "value3".getBytes("UTF-8"))
            many   <- bucket.getMany(List("key1", "key2", "missing"))
            keys   <- bucket.keys()
            result <- {
              sb.append(s"keys() = ${keys.mkString(", ")}\n")

              sb.append(
                s"getMany(['key1','key2','missing']): ${many.map(_.map(_.length).getOrElse(-1)).mkString(", ")}\n"
              )

              bucket.delete("key1").flatMap(_ => bucket.exists("key1")).flatMap { afterDelete =>
                sb.append(s"delete('key1') done, exists now = $afterDelete\n")

                bucket.deleteMany(List("key2", "key3")).flatMap(_ => bucket.keys()).map { remaining =>
                  sb.append(s"deleteMany(['key2','key3']) done, keys now = ${remaining.mkString(", ")}\n")
                  sb.toString()
                }
              }
            }
          } yield result
        }
      }
  }

  override def blobstoreDemo(): Future[String] = {
    val sb = new StringBuilder
    sb.append("=== Blobstore Demo ===\n")

    val testData = "Hello, Blobstore!".getBytes("UTF-8")

    for {
      container      <- Blobstore.createContainer("demo-container")
      _               = sb.append(s"Created container: ${container.name()}\n")
      info            = container.info()
      _               = sb.append(s"Container info: name=${info.name} createdAt=${info.createdAt}\n")
      _              <- container.writeData("test-object.txt", testData)
      _               = sb.append(s"writeData('test-object.txt', ${testData.length} bytes) done\n")
      hasObj         <- container.hasObject("test-object.txt")
      _               = sb.append(s"hasObject('test-object.txt') = $hasObj\n")
      objInfo        <- container.objectInfo("test-object.txt")
      _               = sb.append(s"objectInfo: name=${objInfo.name} container=${objInfo.container} size=${objInfo.size}\n")
      data           <- container.getData("test-object.txt", 0L, testData.length.toLong - 1L)
      _               = sb.append(s"getData: '${new String(data, "UTF-8")}'\n")
      objects        <- container.listObjects()
      _               = sb.append(s"listObjects: ${objects.mkString(", ")}\n")
      _              <- container.deleteObject("test-object.txt")
      hasAfterDelete <- container.hasObject("test-object.txt")
      _               = sb.append(s"deleteObject done, hasObject now = $hasAfterDelete\n")
      _              <- container.writeData("obj1.txt", "a".getBytes)
      _              <- container.writeData("obj2.txt", "b".getBytes)
      _              <- container.deleteObjects(List("obj1.txt", "obj2.txt"))
      _               = sb.append("Bulk delete done.\n")
      _              <- container.clear()
      _               = sb.append("Container cleared.\n")
      existsAfter    <- Blobstore.containerExists("demo-container")
      _              <- Blobstore.deleteContainer("demo-container")
    } yield {
      sb.append(s"containerExists('demo-container') = $existsAfter\n")
      val src  = Blobstore.ObjectId("demo-container", "src-obj")
      val dest = Blobstore.ObjectId("demo-container", "dest-obj")
      sb.append(s"ObjectId types: src=$src dest=$dest\n")
      sb.append("Container deleted.\n")
      sb.toString()
    }
  }

  override def configDemo(): Future[String] = Future.successful {
    val sb = new StringBuilder
    sb.append("=== Config Demo ===\n")

    Config.get("test-key") match {
      case Right(Some(value))                     => sb.append(s"Config.get('test-key') = $value\n")
      case Right(None)                            => sb.append("Config.get('test-key') = None (not set)\n")
      case Left(Config.ConfigError.Upstream(msg)) => sb.append(s"Config upstream error: $msg\n")
      case Left(Config.ConfigError.Io(msg))       => sb.append(s"Config IO error: $msg\n")
    }

    Config.getAll() match {
      case Right(entries) =>
        sb.append(s"Config.getAll(): ${entries.size} entries\n")
        entries.foreach { case (k, v) => sb.append(s"  $k = $v\n") }
      case Left(err) =>
        val msg = err match {
          case Config.ConfigError.Upstream(m) => s"upstream: $m"
          case Config.ConfigError.Io(m)       => s"io: $m"
        }
        sb.append(s"Config.getAll() error: $msg\n")
    }

    sb.toString()
  }
}
