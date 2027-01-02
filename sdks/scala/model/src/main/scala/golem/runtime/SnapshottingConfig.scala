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

sealed trait Snapshotting
object Snapshotting {
  case object Disabled                                 extends Snapshotting
  final case class Enabled(config: SnapshottingConfig) extends Snapshotting

  // String constants for use in @agentDefinition(snapshotting = ...) annotations.
  // These provide IDE completion and avoid typos in stringly-typed annotation parameters.
  final val disabled: String             = "disabled"
  final val enabled: String              = "enabled"
  def periodic(duration: String): String = s"periodic($duration)"
  def everyN(count: Int): String         = s"every($count)"

  /**
   * Parses the `snapshotting` and `idleAdmissionPause` parameters of
   * `@agentDefinition`.
   */
  def parse(value: String, idleAdmissionPause: Option[String]): Either[String, Snapshotting] =
    parse(value).flatMap { snapshotting =>
      (snapshotting, idleAdmissionPause) match {
        case (_, None)                      => Right(snapshotting)
        case (Disabled, Some(_))            => Left("idleAdmissionPause applies only to an agent with enabled snapshotting")
        case (Enabled(config), Some(pause)) =>
          parseNanos("idleAdmissionPause", pause).flatMap { nanos =>
            if (nanos < 0) Left(s"idleAdmissionPause must not be negative, got: $pause")
            else Right(Enabled(config.copy(idleAdmissionPauseNanos = Some(nanos))))
          }
      }
    }

  private def parseNanos(name: String, value: String): Either[String, Long] =
    try {
      Duration(value) match {
        case finite: FiniteDuration => Right(finite.toNanos)
        case _                      => Left(s"$name duration must be finite, got: $value")
      }
    } catch {
      case _: NumberFormatException =>
        Left(s"invalid duration in $name('$value'). Use formats like '5 seconds', '500 millis', '1 minute'")
    }

  def parse(value: String): Either[String, Snapshotting] = {
    val trimmed = value.trim.toLowerCase
    trimmed match {
      case "disabled"                                        => Right(Disabled)
      case "enabled"                                         => Right(Enabled(SnapshottingConfig(SnapshottingTrigger.Default)))
      case s if s.startsWith("periodic(") && s.endsWith(")") =>
        val inner = s.substring("periodic(".length, s.length - 1).trim
        parseNanos("periodic", inner).flatMap { nanos =>
          if (nanos <= 0) Left(s"periodic duration must be positive, got: $inner")
          else Right(Enabled(SnapshottingConfig(SnapshottingTrigger.Periodic(nanos))))
        }
      case s if s.startsWith("every(") && s.endsWith(")") =>
        val inner = s.substring("every(".length, s.length - 1).trim
        try {
          val n = inner.toInt
          if (n <= 0) Left(s"every count must be positive, got: $n")
          else Right(Enabled(SnapshottingConfig(SnapshottingTrigger.EveryN(n))))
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

/**
 * When the agent takes an automatic snapshot, and how long a due one may stop
 * the start of new invocations, so that a busy agent becomes idle for it. The
 * server default applies without `idleAdmissionPauseNanos`.
 */
final case class SnapshottingConfig(trigger: SnapshottingTrigger, idleAdmissionPauseNanos: Option[Long] = None)

sealed trait SnapshottingTrigger
object SnapshottingTrigger {
  case object Default                    extends SnapshottingTrigger
  final case class Periodic(nanos: Long) extends SnapshottingTrigger
  final case class EveryN(count: Int)    extends SnapshottingTrigger
}
