/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package golem.runtime.tool.host

import scala.scalajs.js
import scala.scalajs.js.annotation.JSImport

@js.native
@JSImport("wasm-rquickjs:import-abort", JSImport.Namespace)
private[golem] object ImportAbort extends js.Object {
  def withSignal[A](signal: js.Object, fn: js.Function0[A]): A = js.native
}

/** One explicit cancellation source for one native invocation import. */
private[golem] final class ImportCancellation {
  private var listeners  = List.empty[js.Function0[Unit]]
  val signal: js.Dynamic = js.Dynamic.literal(
    aborted = false,
    reason = js.Dynamic.literal(tag = "cancelled", `val` = "tool invocation cancelled"),
    addEventListener = (
      (_: String, listener: js.Function0[Unit], _: js.UndefOr[js.Object]) => {
        listeners = listener :: listeners
      }
    ): js.Function3[String, js.Function0[Unit], js.UndefOr[js.Object], Unit],
    removeEventListener = (
      (_: String, listener: js.Function0[Unit]) => {
        listeners = listeners.filterNot(_ == listener)
      }
    ): js.Function2[String, js.Function0[Unit], Unit]
  )

  def cancel(): Unit =
    if (!signal.aborted.asInstanceOf[Boolean]) {
      signal.aborted = true
      val active = listeners
      listeners = Nil
      active.foreach(_())
    }

  def run[A](call: => js.Promise[A]): js.Promise[A] =
    ImportAbort.withSignal(signal.asInstanceOf[js.Object], () => call)

  def check(): Unit =
    if (signal.aborted.asInstanceOf[Boolean]) throw js.JavaScriptException(signal.reason)
}
