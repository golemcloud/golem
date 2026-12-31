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

package golem

import zio.test._

object PackageExportsCompileSpec extends ZIOSpecDefault {

  def spec = suite("PackageExportsCompileSpec")(
    test("DurabilityMode.wireValue returns correct strings") {
      assertTrue(
        golem.DurabilityMode.Durable.wireValue() == "durable",
        golem.DurabilityMode.Ephemeral.wireValue() == "ephemeral"
      )
    },
    test("DurabilityMode.fromWireValue parses durable") {
      assertTrue(golem.DurabilityMode.fromWireValue("durable").contains(golem.DurabilityMode.Durable))
    },
    test("DurabilityMode.fromWireValue parses ephemeral") {
      assertTrue(golem.DurabilityMode.fromWireValue("ephemeral").contains(golem.DurabilityMode.Ephemeral))
    },
    test("DurabilityMode.fromWireValue is case-insensitive") {
      assertTrue(
        golem.DurabilityMode.fromWireValue("DURABLE").contains(golem.DurabilityMode.Durable),
        golem.DurabilityMode.fromWireValue("Ephemeral").contains(golem.DurabilityMode.Ephemeral)
      )
    },
    test("DurabilityMode.fromWireValue returns None for unknown") {
      assertTrue(
        golem.DurabilityMode.fromWireValue("unknown").isEmpty,
        golem.DurabilityMode.fromWireValue("").isEmpty,
        golem.DurabilityMode.fromWireValue(null).isEmpty
      )
    },
    test("DurabilityMode.toString matches wireValue") {
      assertTrue(
        golem.DurabilityMode.Durable.toString == "durable",
        golem.DurabilityMode.Ephemeral.toString == "ephemeral"
      )
    },
    test("InvocationResult exposes its payload as value") {
      val agentId  = golem.AgentId(java.util.UUID.fromString("0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d"))
      val metadata = golem.runtime.rpc.InvocationMetadata(
        agentId,
        golem.InvocationId(
          golem.InvocationId.Owner.Agent(agentId),
          java.util.UUID.fromString("3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9")
        )
      )
      val result = golem.runtime.rpc.InvocationResult(metadata, 42)
      assertTrue(result.value == 42)
    }
  )
}
