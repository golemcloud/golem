package toolstreaming

import golem.BaseAgent
import golem.concurrent.Implicits.global
import golem.runtime.SnapshotKind
import golem.runtime.annotations.*

import scala.concurrent.Future
import scala.scalajs.js

/**
 * An agent whose invocation waits for timers with state in local variables, for the tests of runtime images that are
 * taken while invocations run.
 */
@agentDefinition(snapshotting = "enabled", snapshotKind = SnapshotKind.runtimeImage)
trait InFlightWalker extends BaseAgent {
  class Id(val name: String)

  /** Two workers at once, whose timers have different lengths. */
  def walk(tag: String): Future[String]

  /** The results of `walk` so far. */
  def finished(): Future[List[String]]
}

@agentImplementation()
final class InFlightWalkerImpl(name: String) extends InFlightWalker {
  private var results: List[String] = Nil

  /** Waits `count` times and adds the number of each step to a running sum. */
  private def steps(name: String, millis: Int, count: Int, log: js.Array[String]): Future[Unit] = {
    def from(step: Int, sum: Int): Future[Unit] =
      if (step > count) Future.unit
      else
        Clock.waitFor(js.BigInt(s"${millis}000000")).toFuture.flatMap { _ =>
          log.push(s"$name-$step:${sum + step}")
          from(step + 1, sum + step)
        }
    from(1, 0)
  }

  override def walk(tag: String): Future[String] = {
    val log   = js.Array[String]()
    val slow  = steps(s"$tag-slow", 1000, 3, log)
    val quick = steps(s"$tag-quick", 700, 4, log)
    for {
      _ <- slow
      _ <- quick
    } yield {
      val result = log.join(" ")
      results = results :+ result
      result
    }
  }

  override def finished(): Future[List[String]] = Future.successful(results)
}
