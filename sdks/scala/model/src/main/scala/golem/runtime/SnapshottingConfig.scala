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

package golem.runtime

import scala.concurrent.duration.{Duration, FiniteDuration}

sealed trait Snapshotting {

  /**
   * This snapshotting with its kind resolved. An enabled snapshotting without a
   * declared kind takes application snapshots when the implementation has
   * custom byte or multipart snapshot hooks, and runtime images otherwise.
   */
  def resolveKind(customHooks: Boolean): Snapshotting = this match {
    case Snapshotting.Enabled(config, None) =>
      Snapshotting.Enabled(config, Some(if (customHooks) SnapshotKind.Application else SnapshotKind.RuntimeImage))
    case other => other
  }
}
object Snapshotting {
  case object Disabled extends Snapshotting

  /**
   * Enabled snapshotting: its trigger, and what a periodic snapshot holds.
   * `kind = None` is an undeclared kind, which the implementation resolves (see
   * `resolveKind`).
   */
  final case class Enabled(config: SnapshottingConfig, kind: Option[SnapshotKind] = None) extends Snapshotting

  // String constants for use in @agentDefinition(snapshotting = ...) annotations.
  // These provide IDE completion and avoid typos in stringly-typed annotation parameters.
  final val disabled: String             = "disabled"
  final val enabled: String              = "enabled"
  def periodic(duration: String): String = s"periodic($duration)"
  def everyN(count: Int): String         = s"every($count)"

  /**
   * Parses the `snapshotting` and `snapshotKind` values of `@agentDefinition`.
   * An empty kind is an undeclared kind; a kind needs enabled snapshotting.
   */
  def parse(value: String, kind: String): Either[String, Snapshotting] =
    if (kind.trim.isEmpty) parse(value)
    else
      for {
        snapshotting <- parse(value)
        parsedKind   <- SnapshotKind.parse(kind)
        enabled      <- snapshotting match {
                     case Disabled =>
                       Left("snapshotKind needs enabled snapshotting; declare a snapshotting trigger too")
                     case e: Enabled => Right(e.copy(kind = Some(parsedKind)))
                   }
      } yield enabled

  def parse(value: String): Either[String, Snapshotting] = {
    val trimmed = value.trim.toLowerCase
    trimmed match {
      case "disabled"                                        => Right(Disabled)
      case "enabled"                                         => Right(Enabled(SnapshottingConfig.Default))
      case s if s.startsWith("periodic(") && s.endsWith(")") =>
        val inner = s.substring("periodic(".length, s.length - 1).trim
        try {
          val dur = Duration(inner)
          if (!dur.isFinite) Left(s"periodic duration must be finite, got: $inner")
          else {
            val fd = FiniteDuration(dur.toNanos, scala.concurrent.duration.NANOSECONDS)
            if (fd.toNanos <= 0) Left(s"periodic duration must be positive, got: $inner")
            else Right(Enabled(SnapshottingConfig.Periodic(fd.toNanos)))
          }
        } catch {
          case _: NumberFormatException =>
            Left(s"invalid duration in periodic('$inner'). Use formats like '5 seconds', '500 millis', '1 minute'")
        }
      case s if s.startsWith("every(") && s.endsWith(")") =>
        val inner = s.substring("every(".length, s.length - 1).trim
        try {
          val n = inner.toInt
          if (n <= 0) Left(s"every count must be positive, got: $n")
          else Right(Enabled(SnapshottingConfig.EveryN(n)))
        } catch {
          case _: NumberFormatException => Left(s"invalid count in every('$inner'), expected a positive integer")
        }
      case other =>
        Left(
          s"invalid snapshotting value '$other'. Valid values: disabled, enabled, periodic(<duration>), every(<count>)"
        )
    }
  }
}

/** What a periodic snapshot of an agent holds. */
sealed trait SnapshotKind
object SnapshotKind {

  /** The state that the agent's snapshot hooks save. */
  case object Application extends SnapshotKind

  /**
   * An image of the agent's Wasm state. Periodic snapshots call no snapshot
   * hook; snapshot-based manual updates still do.
   */
  case object RuntimeImage extends SnapshotKind

  // String constants for use in @agentDefinition(snapshotKind = ...) annotations.
  // Without a type annotation they are constants, which annotation macros read as literals.
  final val application  = "application"
  final val runtimeImage = "runtime-image"

  def parse(value: String): Either[String, SnapshotKind] =
    value.trim.toLowerCase match {
      case "application"   => Right(Application)
      case "runtime-image" => Right(RuntimeImage)
      case other           =>
        Left(s"invalid snapshotKind value '$other'. Valid values: application, runtime-image")
    }
}

sealed trait SnapshottingConfig
object SnapshottingConfig {
  case object Default                    extends SnapshottingConfig
  final case class Periodic(nanos: Long) extends SnapshottingConfig
  final case class EveryN(count: Int)    extends SnapshottingConfig
}
