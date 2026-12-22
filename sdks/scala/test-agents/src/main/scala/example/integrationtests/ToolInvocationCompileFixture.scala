/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package example.integrationtests

import golem.{Datetime, InvocationId}
import golem.runtime.annotations._
import golem.runtime.rpc.Invocation
import golem.tool.ToolError

import scala.concurrent.Future

@toolDefinition
trait AcceptanceNamesTool {
  @arg("at", scope = "global")
  def acceptanceNamesTool(__at: String): String
  def run(__lookupName: String, __at2: String): String
  def nested(prefix: String): AcceptanceNamesNested
}

@toolDefinition(name = "nested")
trait AcceptanceNamesNested {
  def inspect(__at: String, __lookupName: String): String
}

object ToolInvocationCompileFixture {
  type Accepted[E, A] = Future[Either[ToolError[E], Invocation[Either[ToolError[E], A]]]]

  def trigger(client: MiddlewareFixtureToolClient): Accepted[MiddlewareFixtureError, String] =
    client.callTrigger("config", "value")

  def schedule(client: MiddlewareFixtureToolClient, at: Datetime): Accepted[MiddlewareFixtureError, String] =
    client.callScheduleAt("config", "value", at)

  def nestedTrigger(client: MiddlewareFixtureToolClient): Accepted[Nothing, String] =
    client.nested("config", "prefix").inspectTrigger("name")

  def nestedSchedule(client: MiddlewareFixtureToolClient, at: Datetime): Accepted[Nothing, String] =
    client.nested("config", "prefix").inspectScheduleAt("name", at)

  def reconstruct(
    client: MiddlewareFixtureToolClient,
    id: InvocationId
  ): Invocation[Either[ToolError[MiddlewareFixtureError], String]] =
    client.callInvocation(id)

  def nestedReconstruct(
    client: MiddlewareFixtureToolClient,
    id: InvocationId
  ): Invocation[Either[ToolError[Nothing], String]] =
    client.nested("config", "prefix").inspectInvocation(id)

  def namesTrigger(client: AcceptanceNamesToolClient): Accepted[Nothing, String] =
    client.runTrigger("global", "lookup argument", "authored time")

  def namesSchedule(client: AcceptanceNamesToolClient, at: Datetime): Accepted[Nothing, String] =
    client.runScheduleAt("global", "lookup argument", "authored time", at)

  def nestedNamesTrigger(client: AcceptanceNamesToolClient): Accepted[Nothing, String] =
    client.nested("global", "prefix").inspectTrigger("lookup argument")

  def nestedNamesSchedule(client: AcceptanceNamesToolClient, at: Datetime): Accepted[Nothing, String] =
    client.nested("global", "prefix").inspectScheduleAt("lookup argument", at)
}
