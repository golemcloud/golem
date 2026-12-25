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

package golem.host

import golem.HostApi
import golem.schema.{IntoSchema, SchemaValue}
import golem.schema.wire.SchemaWire
import zio.test._

import scala.scalajs.js
import scala.scalajs.js.typedarray.Uint8Array

object OplogEntryRoundtripSpec extends ZIOSpecDefault {
  import OplogApi._

  private val invocationUuid           = new java.util.UUID(-81985529216486896L, -1089357896855742841L)
  private def invocationUuidJs: js.Any = golem.host.js.JsUuid.fromUuid(invocationUuid)

  /**
   * A valid `typed-schema-value` JS facade, produced through the same encode
   * pipeline the host uses, so the parse round-trip is meaningful.
   */
  private val sampleTypedJs: js.Any =
    SchemaWireInterop
      .typedToJs(SchemaWire.typedSchemaValueToWit(IntoSchema[Int].toTyped(42)))
      .asInstanceOf[js.Any]

  private def ts(seconds: Int = 1700000000, nanos: Int = 500000000): js.Dynamic =
    js.Dynamic.literal(
      seconds = js.BigInt(seconds.toString),
      nanoseconds = nanos
    )

  private def wrapEntry(tag: String, v: js.Dynamic): js.Dynamic =
    js.Dynamic.literal(tag = tag, `val` = v)

  private def uuidJs(high: Long, low: Long): js.Any =
    golem.host.js.JsUuid.fromUuid(new java.util.UUID(high, low))

  private def pairJs(issuer: String, subject: String): js.Dynamic =
    js.Dynamic.literal(issuer = issuer, subject = subject)

  /**
   * A user at the root, an agent as the immediate caller, and two tokens, one
   * without a maker.
   */
  private def callerJs: js.Dynamic =
    js.Dynamic.literal(
      original = js.Dynamic.literal(
        tag = "user",
        `val` = js.Dynamic.literal(pair = pairJs("http://test-idp.com", "bob"), authenticatedAt = ts(1700000001, 0))
      ),
      immediate = js.Dynamic.literal(
        tag = "agent",
        `val` = js.Dynamic.literal(
          pair = pairJs("https://golem.example", "agent:relay"),
          agentId = js.Dynamic.literal(uuid = uuidJs(3L, 4L)),
          agentType = "Relay",
          environmentId = js.Dynamic.literal(uuid = uuidJs(5L, 6L))
        )
      ),
      tokens = js.Array[js.Any](
        js.Dynamic.literal(id = uuidJs(7L, 8L), maker = pairJs("https://golem.example", "account:1")),
        js.Dynamic.literal(id = uuidJs(9L, 10L))
      )
    )

  private val expectedCaller = PublicCaller(
    original = PublicPrincipal.User(
      PublicPrincipalRef("http://test-idp.com", "bob"),
      ContextApi.DateTime(BigInt(1700000001), 0)
    ),
    immediate = PublicPrincipal.Agent(
      PublicPrincipalRef("https://golem.example", "agent:relay"),
      golem.AgentId(new java.util.UUID(3L, 4L)),
      "Relay",
      new java.util.UUID(5L, 6L)
    ),
    tokens = List(
      PublicTokenProvenance(
        new java.util.UUID(7L, 8L),
        Some(PublicPrincipalRef("https://golem.example", "account:1"))
      ),
      PublicTokenProvenance(new java.util.UUID(9L, 10L), None)
    )
  )

  private def simpleTimestampEntry(v: js.Dynamic): js.Dynamic =
    js.Dynamic.literal(timestamp = v)

  // --- Simple timestamp-only entries ---

  private def createEntry(neverLive: Boolean): js.Dynamic =
    wrapEntry(
      "create",
      js.Dynamic.literal(
        timestamp = ts(),
        agentId = golem.host.js.JsAgentId(golem.host.js.JsUuid.fromUuid(invocationUuid)),
        agentTypeName = "ConfiguredAgent",
        ownerKind = "component-agent",
        componentRevision = js.BigInt("3"),
        env = js.Array[js.Any](),
        createdBy = "account",
        environmentId = "environment",
        componentSize = js.BigInt("1024"),
        initialTotalLinearMemorySize = js.BigInt("65536"),
        initialActivePlugins = js.Array[js.Any](),
        neverLive = neverLive
      )
    )

  def spec = suite("OplogEntryRoundtripSpec")(
    test("Create from dynamic keeps the never-live mark") {
      val marked   = OplogEntry.fromJs(createEntry(neverLive = true))
      val unmarked = OplogEntry.fromJs(createEntry(neverLive = false))
      assertTrue(
        marked.asInstanceOf[OplogEntry.Create].params.neverLive,
        !unmarked.asInstanceOf[OplogEntry.Create].params.neverLive,
        marked.asInstanceOf[OplogEntry.Create].params.agentId == golem.AgentId(invocationUuid),
        marked.asInstanceOf[OplogEntry.Create].params.agentTypeName.contains("ConfiguredAgent"),
        marked.asInstanceOf[OplogEntry.Create].params.componentRevision == BigInt(3)
      )
    },
    test("Suspend from dynamic") {
      val raw    = wrapEntry("suspend", js.Dynamic.literal(timestamp = ts()))
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.Suspend],
        parsed.timestamp.seconds == BigInt(1700000000)
      )
    },
    test("Interrupted from dynamic") {
      val raw    = wrapEntry("interrupted", js.Dynamic.literal(timestamp = ts()))
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.Interrupted])
    },
    test("Exited from dynamic") {
      val raw    = wrapEntry("exited", js.Dynamic.literal(timestamp = ts()))
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.Exited])
    },
    test("BeginRemoteWrite from dynamic") {
      val raw    = wrapEntry("begin-remote-write", js.Dynamic.literal(timestamp = ts()))
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.BeginRemoteWrite])
    },
    test("Restart from dynamic") {
      val raw    = wrapEntry("restart", js.Dynamic.literal(timestamp = ts()))
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.Restart])
    },
    test("Resumed from dynamic") {
      val raw    = wrapEntry("resumed", js.Dynamic.literal(timestamp = ts()))
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.Resumed],
        parsed.timestamp.seconds == BigInt(1700000000),
        parsed.asInstanceOf[OplogEntry.Resumed].params.requester.isEmpty
      )
    },
    test("RecoverySucceeded from dynamic") {
      val raw    = wrapEntry("recovery-succeeded", js.Dynamic.literal(timestamp = ts()))
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.RecoverySucceeded],
        parsed.timestamp.seconds == BigInt(1700000000)
      )
    },
    // --- Single-field parameter entries ---

    test("Error from dynamic") {
      val raw = wrapEntry(
        "error",
        js.Dynamic.literal(
          timestamp = ts(),
          kind = "recovery",
          error = "something failed",
          retryFrom = js.BigInt("5")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val e      = parsed.asInstanceOf[OplogEntry.Error]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.Error],
        e.params.kind == OplogErrorKind.Recovery,
        e.params.invocationId.isEmpty,
        e.params.error == "something failed",
        e.params.retryFrom == BigInt(5)
      )
    },
    test("AgentInvocationFailed with invocation ID and start index from dynamic") {
      val raw = wrapEntry(
        "agent-invocation-failed",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = invocationUuidJs,
          error = "method gave up",
          startIndex = js.BigInt("17"),
          awaitsSettlement = true
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.AgentInvocationFailed]
      assertTrue(
        parsed.params.invocationId == invocationUuid,
        parsed.params.error == "method gave up",
        parsed.params.startIndex == BigInt(17),
        parsed.params.awaitsSettlement
      )
    },
    test("AgentInvocationSettled with invocation ID and consumed fuel from dynamic") {
      val raw = wrapEntry(
        "agent-invocation-settled",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = invocationUuidJs,
          consumedFuel = js.BigInt("4242")
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.AgentInvocationSettled]
      assertTrue(
        parsed.params.invocationId == invocationUuid,
        parsed.params.consumedFuel == 4242L
      )
    },
    test("EndRemoteWrite from dynamic") {
      val raw = wrapEntry(
        "end-remote-write",
        js.Dynamic.literal(
          timestamp = ts(),
          beginIndex = js.BigInt("20")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.EndRemoteWrite],
        parsed.asInstanceOf[OplogEntry.EndRemoteWrite].params.beginIndex == BigInt(20)
      )
    },
    test("GrowMemory from dynamic") {
      val raw = wrapEntry(
        "grow-memory",
        js.Dynamic.literal(
          timestamp = ts(),
          delta = js.BigInt("65536")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.GrowMemory],
        parsed.asInstanceOf[OplogEntry.GrowMemory].params.delta == BigInt(65536)
      )
    },
    test("MemorySizeReconciled preserves an absolute byte count") {
      val raw = wrapEntry(
        "memory-size-reconciled",
        js.Dynamic.literal(timestamp = ts(), bytes = js.BigInt("9007199254741009"))
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.MemorySizeReconciled]
      assertTrue(
        parsed.params.bytes == BigInt("9007199254741009"),
        parsed.timestamp.seconds == BigInt(1700000000)
      )
    },
    test("CancelPendingInvocation from dynamic") {
      val raw = wrapEntry(
        "cancel-invocation",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = invocationUuidJs
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.CancelPendingInvocation],
        parsed.asInstanceOf[OplogEntry.CancelPendingInvocation].params.invocationId == invocationUuid,
        parsed.asInstanceOf[OplogEntry.CancelPendingInvocation].params.requester.isEmpty
      )
    },
    test("BeginRemoteTransaction from dynamic") {
      val raw = wrapEntry(
        "begin-remote-transaction",
        js.Dynamic.literal(
          timestamp = ts(),
          transactionId = "tx-1"
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.BeginRemoteTransaction],
        parsed.asInstanceOf[OplogEntry.BeginRemoteTransaction].params.transactionId == "tx-1"
      )
    },
    test("PreCommitRemoteTransaction from dynamic") {
      val raw = wrapEntry(
        "pre-commit-remote-transaction",
        js.Dynamic.literal(
          timestamp = ts(),
          beginIndex = js.BigInt("30")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.PreCommitRemoteTransaction],
        parsed.asInstanceOf[OplogEntry.PreCommitRemoteTransaction].params.beginIndex == BigInt(30)
      )
    },
    test("PreRollbackRemoteTransaction from dynamic") {
      val raw = wrapEntry(
        "pre-rollback-remote-transaction",
        js.Dynamic.literal(
          timestamp = ts(),
          beginIndex = js.BigInt("31")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.PreRollbackRemoteTransaction])
    },
    test("CommittedRemoteTransaction from dynamic") {
      val raw = wrapEntry(
        "committed-remote-transaction",
        js.Dynamic.literal(
          timestamp = ts(),
          beginIndex = js.BigInt("32")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.CommittedRemoteTransaction])
    },
    test("RolledBackRemoteTransaction from dynamic") {
      val raw = wrapEntry(
        "rolled-back-remote-transaction",
        js.Dynamic.literal(
          timestamp = ts(),
          beginIndex = js.BigInt("33")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.RolledBackRemoteTransaction])
    },
    // --- Complex entries ---

    test("AgentInvocationStarted preserves the snapshot invocation ID and wallet pin") {
      val raw = wrapEntry(
        "agent-invocation-started",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = js.Dynamic.literal(highBits = js.BigInt("123"), lowBits = js.BigInt("456")),
          invocation = js.Dynamic.literal(tag = "save-snapshot", `val` = js.Dynamic.literal(caller = callerJs)),
          walletPin = js.Dynamic.literal(
            walletToken = js.Dynamic.literal(
              walletIdHash = new Uint8Array(js.Array[Short](1, 2, 255)),
              generation = js.BigInt("7")
            ),
            scopeCardId = js.Dynamic.literal(
              uuid = js.Dynamic.literal(highBits = js.BigInt("10"), lowBits = js.BigInt("20"))
            )
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.AgentInvocationStarted].params
      assertTrue(
        parsed.invocationId.contains(new java.util.UUID(123L, 456L)),
        parsed.caller.contains(expectedCaller),
        parsed.walletPin.walletToken.walletIdHash.toSeq == Seq[Byte](1, 2, -1),
        parsed.walletPin.walletToken.generation == BigInt(7),
        parsed.walletPin.scopeCardId.contains(new java.util.UUID(10L, 20L))
      )
    },
    test("SetRetryPolicy from dynamic") {
      val raw = wrapEntry(
        "set-retry-policy",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = js.Dynamic.literal(anchor = js.BigInt("3"), ordinal = js.BigInt("4")),
          policy = js.Dynamic.literal(
            name = "default",
            priority = 10,
            predicate = js.Dynamic.literal(nodes = js.Array[js.Any]()),
            policy = js.Dynamic.literal(nodes = js.Array[js.Any]())
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val p      = parsed.asInstanceOf[OplogEntry.SetRetryPolicy].params
      assertTrue(
        parsed.isInstanceOf[OplogEntry.SetRetryPolicy],
        p.invocationId.contains(OplogApi.DurableInvocationId(BigInt(3), BigInt(4))),
        p.name == "default",
        p.priority == 10,
        p.predicateJson == """{"nodes":[]}""",
        p.policyJson == """{"nodes":[]}"""
      )
    },
    test("RemoveRetryPolicy from dynamic") {
      val raw = wrapEntry(
        "remove-retry-policy",
        js.Dynamic.literal(
          timestamp = ts(),
          name = "default"
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val p      = parsed.asInstanceOf[OplogEntry.RemoveRetryPolicy].params
      assertTrue(
        parsed.isInstanceOf[OplogEntry.RemoveRetryPolicy],
        p.invocationId.isEmpty,
        p.name == "default"
      )
    },
    test("Log from dynamic") {
      val raw = wrapEntry(
        "log",
        js.Dynamic.literal(
          timestamp = ts(),
          level = "info",
          context = "main",
          message = "Agent started",
          traceContext = js.Dynamic.literal(traceId = "trace-1", spanId = "span-1")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val l      = parsed.asInstanceOf[OplogEntry.Log]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.Log],
        l.params.invocationId.isEmpty,
        l.params.level == LogLevel.Info,
        l.params.context == "main",
        l.params.message == "Agent started",
        l.params.traceContext.contains(LogTraceContext("trace-1", "span-1"))
      )
    },
    test("Log from dynamic keeps the invocation that wrote it") {
      val raw = wrapEntry(
        "log",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = invocationUuidJs,
          level = "stdout",
          context = "",
          message = "hello"
        )
      )
      val l = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.Log]
      assertTrue(
        l.params.invocationId.contains(invocationUuid),
        l.params.message == "hello"
      )
    },
    test("AgentInvocationReturned retains the early result and its invocation metadata") {
      val raw = wrapEntry(
        "agent-invocation-returned",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = invocationUuidJs,
          result = sampleTypedJs,
          methodName = "stream-values",
          componentRevision = js.BigInt("7")
        )
      )
      val returned = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.AgentInvocationReturned]
      assertTrue(
        returned.params.result.value == SchemaValue.S32Value(42),
        returned.params.invocationId == invocationUuid,
        returned.params.methodName.contains("stream-values"),
        returned.params.componentRevision == 7L
      )
    },
    test("AgentInvocationFinished with response from dynamic (agent-method result)") {
      val raw = wrapEntry(
        "agent-invocation-finished",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = invocationUuidJs,
          result = js.Dynamic.literal(
            tag = "agent-method",
            `val` = js.Dynamic.literal(output = sampleTypedJs)
          ),
          consumedFuel = js.BigInt("1000"),
          componentRevision = js.BigInt("1"),
          awaitsSettlement = true
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val c      = parsed.asInstanceOf[OplogEntry.AgentInvocationFinished]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.AgentInvocationFinished],
        c.params.response.isDefined == true,
        c.params.response.map(_.value).contains(SchemaValue.S32Value(42)),
        c.params.consumedFuel == 1000L,
        c.params.invocationId == invocationUuid,
        c.params.awaitsSettlement
      )
    },
    test("AgentInvocationFinished without response from dynamic (manual-update result)") {
      val raw = wrapEntry(
        "agent-invocation-finished",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = invocationUuidJs,
          result = js.Dynamic.literal(tag = "manual-update"),
          consumedFuel = js.BigInt("0"),
          componentRevision = js.BigInt("1"),
          awaitsSettlement = false
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.AgentInvocationFinished],
        parsed.asInstanceOf[OplogEntry.AgentInvocationFinished].params.response == None,
        !parsed.asInstanceOf[OplogEntry.AgentInvocationFinished].params.awaitsSettlement
      )
    },
    test("HostCall from dynamic") {
      val raw = wrapEntry(
        "imported-function-invoked",
        js.Dynamic.literal(
          timestamp = ts(),
          functionName = "wasi:io/read",
          request = sampleTypedJs,
          response = sampleTypedJs,
          durableFunctionType = js.Dynamic.literal(tag = "read-remote")
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val i      = parsed.asInstanceOf[OplogEntry.HostCall]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.HostCall],
        i.params.functionName == "wasi:io/read",
        i.params.request.value == SchemaValue.S32Value(42),
        i.params.response.value == SchemaValue.S32Value(42),
        i.params.wrappedFunctionType == DurabilityApi.DurableFunctionType.ReadRemote
      )
    },
    test("Start durable host-call marker parses span lifecycle data") {
      val raw = wrapEntry(
        "start",
        js.Dynamic.literal(
          timestamp = ts(1700000001, 100),
          parentStartIndex = js.undefined,
          functionName = "wasi:io/read",
          invocationId = js.Dynamic.literal(anchor = js.BigInt("1"), ordinal = js.BigInt("2")),
          observationalOwner = js.BigInt("11"),
          request = sampleTypedJs,
          durableFunctionType = js.Dynamic.literal(tag = "read-remote"),
          spanStarted = js.Dynamic.literal(
            spanId = "span-1",
            traceId = "trace-1",
            traceStates = js.Array("vendor=opaque", "sampled=true"),
            parentSpanId = "parent-1",
            links = js.Array(
              js.Dynamic.literal(
                traceId = "other-trace",
                spanId = "other-span",
                traceStates = js.Array("other-vendor=value")
              )
            ),
            startedAt = ts(1700000002, 200),
            attributes = js.Array(
              js.Dynamic.literal(
                key = "operation",
                value = js.Dynamic.literal(tag = "string", `val` = "read")
              )
            ),
            kind = "client"
          ),
          denial = "access denied"
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val s      = parsed.asInstanceOf[OplogEntry.Start]
      val span   = s.params.spanStarted.get
      assertTrue(
        parsed.isInstanceOf[OplogEntry.Start],
        s.params.timestamp == ContextApi.DateTime(BigInt(1700000001), 100),
        s.params.functionName == "wasi:io/read",
        s.params.invocationId.contains(OplogApi.DurableInvocationId(BigInt(1), BigInt(2))),
        s.params.observationalOwner.contains(BigInt(11)),
        s.params.request.isDefined,
        s.params.wrappedFunctionType == DurabilityApi.DurableFunctionType.ReadRemote,
        s.params.denial.contains("access denied"),
        span.spanId == "span-1",
        span.traceId == "trace-1",
        span.traceStates == List("vendor=opaque", "sampled=true"),
        span.parentSpanId.contains("parent-1"),
        span.links == List(SpanLink("other-trace", "other-span", List("other-vendor=value"))),
        span.startedAt == ContextApi.DateTime(BigInt(1700000002), 200),
        span.attributes == List(ContextApi.Attribute("operation", ContextApi.AttributeValue.StringValue("read"))),
        span.kind == SpanKind.Client
      )
    },
    test("End durable host-call marker parses span outcome and attributes") {
      val raw = wrapEntry(
        "end",
        js.Dynamic.literal(
          timestamp = ts(1700000003, 300),
          startIndex = js.BigInt("12"),
          response = js.undefined,
          forcedCommit = true,
          spanFinished = js.Dynamic.literal(
            spanId = "span-1",
            finishedAt = ts(1700000004, 400),
            outcome = "failed"
          ),
          spanAttributes = js.Dynamic.literal(
            spanId = "span-1",
            attributes = js.Array(
              js.Dynamic.literal(
                key = "error.type",
                value = js.Dynamic.literal(tag = "string", `val` = "timeout")
              )
            )
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val e      = parsed.asInstanceOf[OplogEntry.End]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.End],
        e.params.timestamp == ContextApi.DateTime(BigInt(1700000003), 300),
        e.params.startIndex == BigInt(12),
        e.params.response == None,
        e.params.forcedCommit,
        e.params.spanFinished.contains(
          SpanFinished("span-1", ContextApi.DateTime(BigInt(1700000004), 400), SpanOutcome.Failed)
        ),
        e.params.spanAttributes.contains(
          SpanAttributes(
            "span-1",
            List(ContextApi.Attribute("error.type", ContextApi.AttributeValue.StringValue("timeout")))
          )
        )
      )
    },
    test("Cancelled durable host-call marker parses cancelled span outcome") {
      val raw = wrapEntry(
        "cancelled",
        js.Dynamic.literal(
          timestamp = ts(1700000005, 500),
          startIndex = js.BigInt("13"),
          partial = sampleTypedJs,
          spanFinished = js.Dynamic.literal(
            spanId = "span-2",
            finishedAt = ts(1700000006, 600),
            outcome = "cancelled"
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val c      = parsed.asInstanceOf[OplogEntry.Cancelled]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.Cancelled],
        c.params.timestamp == ContextApi.DateTime(BigInt(1700000005), 500),
        c.params.startIndex == BigInt(13),
        c.params.partial.exists(_.value == SchemaValue.S32Value(42)),
        c.params.spanFinished.contains(
          SpanFinished("span-2", ContextApi.DateTime(BigInt(1700000006), 600), SpanOutcome.Cancelled)
        )
      )
    },
    test("Span lifecycle fields are optional on durable host-call markers") {
      val start = OplogEntry
        .fromJs(
          wrapEntry(
            "start",
            js.Dynamic.literal(
              timestamp = ts(),
              parentStartIndex = js.undefined,
              functionName = "fn",
              invocationId = js.undefined,
              observationalOwner = js.undefined,
              request = js.undefined,
              durableFunctionType = js.Dynamic.literal(tag = "read-local"),
              spanStarted = js.undefined,
              denial = js.undefined
            )
          )
        )
        .asInstanceOf[OplogEntry.Start]
      val end = OplogEntry
        .fromJs(
          wrapEntry(
            "end",
            js.Dynamic.literal(
              timestamp = ts(),
              startIndex = js.BigInt("14"),
              response = js.undefined,
              forcedCommit = false,
              spanFinished = js.undefined,
              spanAttributes = js.undefined
            )
          )
        )
        .asInstanceOf[OplogEntry.End]
      val cancelled = OplogEntry
        .fromJs(
          wrapEntry(
            "cancelled",
            js.Dynamic.literal(
              timestamp = ts(),
              startIndex = js.BigInt("15"),
              partial = js.undefined,
              spanFinished = js.undefined
            )
          )
        )
        .asInstanceOf[OplogEntry.Cancelled]
      assertTrue(
        start.params.spanStarted.isEmpty,
        start.params.denial.isEmpty,
        end.params.spanFinished.isEmpty,
        end.params.spanAttributes.isEmpty,
        cancelled.params.spanFinished.isEmpty,
        start.params.parentStartIndex.isEmpty,
        start.params.invocationId.isEmpty,
        start.params.observationalOwner.isEmpty,
        start.params.request.isEmpty,
        end.params.response.isEmpty,
        cancelled.params.partial.isEmpty
      )
    },
    test("CreateResource from dynamic") {
      val raw = wrapEntry(
        "create-resource",
        js.Dynamic.literal(
          timestamp = ts(),
          id = js.BigInt("1"),
          name = "handle",
          owner = "golem:api"
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val cr     = parsed.asInstanceOf[OplogEntry.CreateResource]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.CreateResource],
        cr.params.resourceId == BigInt(1),
        cr.params.name == "handle",
        cr.params.owner == "golem:api"
      )
    },
    test("DropResource from dynamic") {
      val raw = wrapEntry(
        "drop-resource",
        js.Dynamic.literal(
          timestamp = ts(),
          id = js.BigInt("1"),
          name = "handle",
          owner = "golem:api"
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.isInstanceOf[OplogEntry.DropResource])
    },
    test("ActivatePlugin from dynamic") {
      val raw = wrapEntry(
        "activate-plugin",
        js.Dynamic.literal(
          timestamp = ts(),
          plugin = js.Dynamic.literal(
            installationId =
              js.Dynamic.literal(uuid = js.Dynamic.literal(highBits = js.BigInt("0"), lowBits = js.BigInt("1"))),
            installationName = "first",
            pluginPriority = 10,
            pluginName = "my-plugin",
            pluginVersion = "1.0",
            parameters = js.Array(js.Tuple2("key", "val"))
          ),
          requester = callerJs
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val params = parsed.asInstanceOf[OplogEntry.ActivatePlugin].params
      val p      = params.plugin
      assertTrue(
        parsed.isInstanceOf[OplogEntry.ActivatePlugin],
        p.installationId == new java.util.UUID(0L, 1L),
        p.installationName == "first",
        p.name == "my-plugin",
        p.parameters == Map("key" -> "val"),
        params.requester == expectedCaller
      )
    },
    test("DeactivatePlugin from dynamic") {
      val raw = wrapEntry(
        "deactivate-plugin",
        js.Dynamic.literal(
          timestamp = ts(),
          plugin = js.Dynamic.literal(
            installationId =
              js.Dynamic.literal(uuid = js.Dynamic.literal(highBits = js.BigInt("0"), lowBits = js.BigInt("2"))),
            installationName = "second",
            pluginPriority = 20,
            pluginName = "my-plugin",
            pluginVersion = "2.0",
            parameters = js.Array[js.Any]()
          ),
          requester = callerJs
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.DeactivatePlugin],
        parsed.asInstanceOf[OplogEntry.DeactivatePlugin].params.requester == expectedCaller
      )
    },
    test("Revert from dynamic") {
      val raw = wrapEntry(
        "revert",
        js.Dynamic.literal(
          timestamp = ts(),
          droppedRegion = js.Dynamic.literal(start = js.BigInt("0"), end = js.BigInt("10")),
          restoredRevision = js.BigInt("3"),
          requester = callerJs
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val r      = parsed.asInstanceOf[OplogEntry.Revert]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.Revert],
        r.params.start == BigInt(0),
        r.params.end == BigInt(10),
        r.params.restoredRevision == BigInt(3),
        r.params.requester == expectedCaller
      )
    },
    test("The entries of control effects keep their requester from dynamic") {
      def withRequester(tag: String): OplogEntry =
        OplogEntry.fromJs(wrapEntry(tag, js.Dynamic.literal(timestamp = ts(), requester = callerJs)))
      val cancel = OplogEntry.fromJs(
        wrapEntry(
          "cancel-pending-invocation",
          js.Dynamic.literal(timestamp = ts(), invocationId = invocationUuidJs, requester = callerJs)
        )
      )
      val requesters = List(
        withRequester("resumed").asInstanceOf[OplogEntry.Resumed].params.requester,
        cancel.asInstanceOf[OplogEntry.CancelPendingInvocation].params.requester,
        Some(withRequester("simulated-crash").asInstanceOf[OplogEntry.SimulatedCrash].params.requester),
        Some(withRequester("resume-requested").asInstanceOf[OplogEntry.ResumeRequested].params.requester)
      )
      assertTrue(
        requesters == List.fill(4)(Some(expectedCaller)),
        cancel.asInstanceOf[OplogEntry.CancelPendingInvocation].params.invocationId == invocationUuid
      )
    },
    test("FailedUpdate with details from dynamic") {
      val raw = wrapEntry(
        "failed-update",
        js.Dynamic.literal(
          timestamp = ts(),
          targetRevision = js.BigInt("3"),
          details = "compile error"
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.FailedUpdate],
        parsed.asInstanceOf[OplogEntry.FailedUpdate].params.details == Some("compile error")
      )
    },
    test("FailedUpdate without details from dynamic") {
      val raw = wrapEntry(
        "failed-update",
        js.Dynamic.literal(
          timestamp = ts(),
          targetRevision = js.BigInt("3"),
          details = js.undefined
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(parsed.asInstanceOf[OplogEntry.FailedUpdate].params.details == None)
    },
    test("PendingUpdate auto-update from dynamic") {
      val raw = wrapEntry(
        "pending-update",
        js.Dynamic.literal(
          timestamp = ts(),
          targetRevision = js.BigInt("5"),
          description = js.Dynamic.literal(tag = "auto-update"),
          requester = callerJs
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.PendingUpdate],
        parsed.asInstanceOf[OplogEntry.PendingUpdate].params.updateDescription == UpdateDescription.AutoUpdate,
        parsed.asInstanceOf[OplogEntry.PendingUpdate].params.requester == expectedCaller
      )
    },
    test("PendingUpdate snapshot-based from dynamic") {
      val snapshotData = new scala.scalajs.js.typedarray.Uint8Array(js.Array[Short](1, 2, 3))
      val raw          = wrapEntry(
        "pending-update",
        js.Dynamic.literal(
          timestamp = ts(),
          targetRevision = js.BigInt("5"),
          description = js.Dynamic.literal(
            tag = "snapshot-based",
            `val` = js.Dynamic.literal(
              payload = snapshotData,
              mimeType = "application/octet-stream",
              filesystemSnapshot = "u-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9"
            )
          ),
          requester = callerJs
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val ud     = parsed.asInstanceOf[OplogEntry.PendingUpdate].params.updateDescription
      assertTrue(
        parsed.isInstanceOf[OplogEntry.PendingUpdate],
        ud.isInstanceOf[UpdateDescription.SnapshotBased],
        ud.asInstanceOf[UpdateDescription.SnapshotBased].data.toList == List[Byte](1, 2, 3),
        ud.asInstanceOf[UpdateDescription.SnapshotBased]
          .filesystemSnapshot
          .contains(
            "u-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9"
          )
      )
    },
    test("Snapshot with filesystem snapshot from dynamic") {
      val snapshotData = new scala.scalajs.js.typedarray.Uint8Array(js.Array[Short](4, 5))
      val raw          = wrapEntry(
        "snapshot",
        js.Dynamic.literal(
          timestamp = ts(),
          state = js.Dynamic.literal(
            tag = "application",
            `val` = js.Dynamic.literal(data = snapshotData, mimeType = "application/octet-stream")
          ),
          filesystemSnapshot = "p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9"
        )
      )
      val parsed      = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.Snapshot]
      val application = parsed.state.asInstanceOf[SnapshotState.Application]
      assertTrue(
        application.data.toList == List[Byte](4, 5),
        application.mimeType == "application/octet-stream",
        parsed.filesystemSnapshot.contains("p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9")
      )
    },
    test("Snapshot without filesystem snapshot from dynamic") {
      val snapshotData = new scala.scalajs.js.typedarray.Uint8Array(js.Array[Short](4, 5))
      val raw          = wrapEntry(
        "snapshot",
        js.Dynamic.literal(
          timestamp = ts(),
          state = js.Dynamic.literal(
            tag = "application",
            `val` = js.Dynamic.literal(data = snapshotData, mimeType = "application/octet-stream")
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.Snapshot]
      assertTrue(parsed.filesystemSnapshot.isEmpty)
    },
    test("runtime image Snapshot from dynamic") {
      val raw = wrapEntry(
        "snapshot",
        js.Dynamic.literal(
          timestamp = ts(),
          state = js.Dynamic.literal(
            tag = "runtime-image",
            `val` = js.Dynamic.literal(
              binding = js.Dynamic.literal(
                componentRevision = js.BigInt("3"),
                wasmHash = new Uint8Array(js.Array[Short](9, 8)),
                formatVersion = 2
              ),
              base = js.Dynamic.literal(tag = "link", `val` = js.BigInt("18446744073709551615")),
              size = js.BigInt("4096"),
              digest = new Uint8Array(js.Array[Short](4, 255)),
              openEntries = js.Dynamic.literal(
                invocations = js.Array(js.BigInt("5"), js.BigInt("18446744073709551615")),
                calls = js.Array(js.BigInt("12"))
              )
            )
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.Snapshot]
      val image  = parsed.state.asInstanceOf[SnapshotState.RuntimeImage]
      assertTrue(
        image.binding.componentRevision == 3L,
        image.binding.wasmHash.toList == List[Byte](9, 8),
        image.binding.formatVersion == 2L,
        image.base == RuntimeImageBase.Link(BigInt("18446744073709551615")),
        image.size == BigInt(4096),
        image.digest.toList == List[Byte](4, -1),
        image.openEntries ==
          RuntimeImageOpenEntries(List(BigInt(5), BigInt("18446744073709551615")), List(BigInt(12))),
        parsed.filesystemSnapshot.isEmpty
      )
    },
    test("full runtime image Snapshot from dynamic") {
      val raw = wrapEntry(
        "snapshot",
        js.Dynamic.literal(
          timestamp = ts(),
          state = js.Dynamic.literal(
            tag = "runtime-image",
            `val` = js.Dynamic.literal(
              binding = js.Dynamic.literal(
                componentRevision = js.BigInt("1"),
                wasmHash = new Uint8Array(js.Array[Short](1)),
                formatVersion = 1
              ),
              base = js.Dynamic.literal(tag = "full"),
              size = js.BigInt("10"),
              digest = new Uint8Array(js.Array[Short](1)),
              openEntries = js.Dynamic.literal(invocations = js.Array[js.BigInt](), calls = js.Array[js.BigInt]())
            )
          )
        )
      )
      val image =
        OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.Snapshot].state.asInstanceOf[SnapshotState.RuntimeImage]
      assertTrue(image.base == RuntimeImageBase.Full)
    },
    test("SnapshotConfirmed from dynamic") {
      val raw = wrapEntry(
        "snapshot-confirmed",
        js.Dynamic.literal(
          timestamp = ts(),
          filesystemSnapshot = "p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9"
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.SnapshotConfirmed]
      assertTrue(parsed.filesystemSnapshot == "p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9")
    },
    test("SpanClosed from dynamic") {
      val raw = wrapEntry(
        "span-closed",
        js.Dynamic.literal(
          timestamp = ts(1700000007, 700),
          resourceStartIndex = js.BigInt("14"),
          spanFinished = js.Dynamic.literal(
            spanId = "span-3",
            finishedAt = ts(1700000008, 800),
            outcome = "completed"
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.SpanClosed]
      assertTrue(
        parsed.timestamp == ContextApi.DateTime(BigInt(1700000007), 700),
        parsed.resourceStartIndex.contains(BigInt(14)),
        parsed.spanFinished ==
          SpanFinished("span-3", ContextApi.DateTime(BigInt(1700000008), 800), SpanOutcome.Completed)
      )
    },
    test("SpanClosed without resource start index from dynamic") {
      val raw = wrapEntry(
        "span-closed",
        js.Dynamic.literal(
          timestamp = ts(),
          resourceStartIndex = js.undefined,
          spanFinished = js.Dynamic.literal(
            spanId = "span-4",
            finishedAt = ts(),
            outcome = "failed"
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.SpanClosed]
      assertTrue(parsed.resourceStartIndex.isEmpty, parsed.spanFinished.outcome == SpanOutcome.Failed)
    },
    test("RpcWaiterRegistered from dynamic") {
      val raw = wrapEntry(
        "rpc-waiter-registered",
        js.Dynamic.literal(
          timestamp = ts(1700000010, 100),
          invocationId = js.Dynamic.literal(highBits = js.BigInt("1"), lowBits = js.BigInt("2")),
          waiterAgentId =
            js.Dynamic.literal(uuid = js.Dynamic.literal(highBits = js.BigInt("3"), lowBits = js.BigInt("4"))),
          waiterEnvironmentId =
            js.Dynamic.literal(uuid = js.Dynamic.literal(highBits = js.BigInt("5"), lowBits = js.BigInt("6"))),
          waiterFingerprint = js.Dynamic.literal(highBits = js.BigInt("7"), lowBits = js.BigInt("8"))
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.RpcWaiterRegistered]
      assertTrue(
        parsed.timestamp == ContextApi.DateTime(BigInt(1700000010), 100),
        parsed.invocationId == new java.util.UUID(1L, 2L),
        parsed.waiterAgentId == golem.AgentId(new java.util.UUID(3L, 4L)),
        parsed.waiterEnvironmentId == new java.util.UUID(5L, 6L),
        parsed.waiterFingerprint == new java.util.UUID(7L, 8L)
      )
    },
    test("RpcWaitersWoken from dynamic") {
      val raw = wrapEntry(
        "rpc-waiters-woken",
        js.Dynamic.literal(
          timestamp = ts(),
          invocationId = js.Dynamic.literal(highBits = js.BigInt("9"), lowBits = js.BigInt("10"))
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.RpcWaitersWoken]
      assertTrue(parsed.invocationId == new java.util.UUID(9L, 10L))
    },
    test("FilesystemOrderingPoint from dynamic") {
      val raw = wrapEntry(
        "filesystem-ordering-point",
        js.Dynamic.literal(
          timestamp = ts(1700000009, 900),
          anchor = js.BigInt("21"),
          point = js.BigInt("3")
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.FilesystemOrderingPoint]
      assertTrue(
        parsed.timestamp == ContextApi.DateTime(BigInt(1700000009), 900),
        parsed.anchor == BigInt(21),
        parsed.point == BigInt(3)
      )
    },
    test("InvocationCancelRequested from dynamic") {
      val raw = wrapEntry(
        "invocation-cancel-requested",
        js.Dynamic.literal(timestamp = ts(), invocationId = invocationUuidJs)
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.InvocationCancelRequested]
      assertTrue(parsed.invocationId == invocationUuid, parsed.entityParentStartIndex.isEmpty)
    },
    test("InvocationCancelRequested keeps the entity Start index of each request") {
      def request(start: Int) = OplogEntry
        .fromJs(
          wrapEntry(
            "invocation-cancel-requested",
            js.Dynamic.literal(
              timestamp = ts(),
              invocationId = invocationUuidJs,
              entityParentStartIndex = js.BigInt(start.toString)
            )
          )
        )
        .asInstanceOf[OplogEntry.InvocationCancelRequested]
      val first  = request(12)
      val second = request(49)
      assertTrue(
        first.invocationId == second.invocationId,
        first.entityParentStartIndex.contains(BigInt(12)),
        second.entityParentStartIndex.contains(BigInt(49))
      )
    },
    test("InvocationCancelDelivered from dynamic") {
      val raw = wrapEntry(
        "invocation-cancel-delivered",
        js.Dynamic.literal(timestamp = ts(), invocationId = invocationUuidJs)
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.InvocationCancelDelivered]
      assertTrue(parsed.invocationId == invocationUuid)
    },
    test("AwaitedRpc from dynamic") {
      val raw = wrapEntry(
        "awaited-rpc",
        js.Dynamic.literal(timestamp = ts(), invocationId = invocationUuidJs, recordKind = "acknowledged")
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.AwaitedRpc]
      assertTrue(parsed.invocationId == invocationUuid, parsed.recordKind == "acknowledged")
    },
    test("SuccessfulUpdate from dynamic") {
      val raw = wrapEntry(
        "successful-update",
        js.Dynamic.literal(
          timestamp = ts(),
          targetRevision = js.BigInt("3"),
          newComponentSize = js.BigInt("2048"),
          newActivePlugins = js.Array(
            js.Dynamic.literal(
              installationId =
                js.Dynamic.literal(uuid = js.Dynamic.literal(highBits = js.BigInt("0"), lowBits = js.BigInt("3"))),
              installationName = "third",
              pluginPriority = 30,
              pluginName = "p1",
              pluginVersion = "1.0",
              parameters = js.Array[js.Any]()
            )
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val su     = parsed.asInstanceOf[OplogEntry.SuccessfulUpdate]
      assertTrue(
        parsed.isInstanceOf[OplogEntry.SuccessfulUpdate],
        su.params.newComponentSize == BigInt(2048),
        su.params.newActivePlugins.size == 1,
        su.params.newActivePlugins.head.name == "p1"
      )
    },
    test("PendingAgentInvocation with exported-function from dynamic") {
      val raw = wrapEntry(
        "pending-agent-invocation",
        js.Dynamic.literal(
          timestamp = ts(),
          notBefore = ts(1800000000, 123),
          invocation = js.Dynamic.literal(
            tag = "exported-function",
            `val` = js.Dynamic.literal(
              invocationId = invocationUuidJs,
              methodName = "increment",
              functionInput = sampleTypedJs,
              traceId = "trace-1",
              traceStates = js.Array[String](),
              invocationContext = js.Array[js.Any](),
              caller = callerJs
            )
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val inv    = parsed.asInstanceOf[OplogEntry.PendingAgentInvocation].params.invocation
      assertTrue(
        parsed.isInstanceOf[OplogEntry.PendingAgentInvocation],
        parsed
          .asInstanceOf[OplogEntry.PendingAgentInvocation]
          .params
          .notBefore
          .contains(
            ContextApi.DateTime(BigInt(1800000000), 123)
          ),
        inv.isInstanceOf[AgentInvocation.ExportedFunction],
        inv.asInstanceOf[AgentInvocation.ExportedFunction].params.functionName == "increment",
        inv.asInstanceOf[AgentInvocation.ExportedFunction].params.invocationId == invocationUuid,
        inv.asInstanceOf[AgentInvocation.ExportedFunction].params.caller == expectedCaller,
        inv
          .asInstanceOf[AgentInvocation.ExportedFunction]
          .params
          .input
          .flatMap(_.headOption)
          .map(_.value)
          .contains(SchemaValue.S32Value(42))
      )
    },
    test("nested invocation UUIDs preserve both unsigned halves") {
      val tags = List("agent-method-invocation", "agent-initialization", "process-oplog-entries", "external-tool")
      val ids  = tags.map { tag =>
        val invocation = js.Dynamic.literal(
          tag = tag,
          `val` = js.Dynamic.literal(
            invocationId = invocationUuidJs,
            methodName = "increment",
            toolName = "tool",
            functionInput = sampleTypedJs,
            input = sampleTypedJs,
            constructorParameters = sampleTypedJs,
            traceId = "trace-1",
            traceStates = js.Array[String](),
            invocationContext = js.Array[js.Any](),
            caller = callerJs
          )
        )
        val started = OplogEntry
          .fromJs(
            wrapEntry(
              "agent-invocation-started",
              js.Dynamic.literal(
                timestamp = ts(),
                invocationId = invocationUuidJs,
                invocation = invocation,
                walletPin = js.Dynamic.literal(
                  walletToken = js.Dynamic.literal(walletIdHash = new Uint8Array(0), generation = js.BigInt("7"))
                )
              )
            )
          )
          .asInstanceOf[OplogEntry.AgentInvocationStarted]
          .params
          .invocationId
        val pending = OplogEntry
          .fromJs(
            wrapEntry(
              "pending-agent-invocation",
              js.Dynamic.literal(timestamp = ts(), invocation = invocation)
            )
          )
          .asInstanceOf[OplogEntry.PendingAgentInvocation]
          .params
          .invocation match {
          case AgentInvocation.ExportedFunction(p)        => p.invocationId
          case AgentInvocation.AgentInitialization(id, _) => id
          case AgentInvocation.ProcessOplogEntries(id, _) => id
          case AgentInvocation.ExternalTool(id, _)        => id
          case other                                      => throw new AssertionError(s"Unexpected invocation: $other")
        }
        started.contains(invocationUuid) && pending == invocationUuid
      }
      assertTrue(ids.forall(identity))
    },
    test("every invocation kind with a caller gives both roles and the tokens") {
      val kinds = List(
        "agent-method-invocation",
        "agent-initialization",
        "external-tool",
        "process-oplog-entries",
        "save-snapshot",
        "load-snapshot"
      )
      val callers = kinds.map { tag =>
        val invocation = js.Dynamic.literal(
          tag = tag,
          `val` = js.Dynamic.literal(
            invocationId = invocationUuidJs,
            methodName = "increment",
            toolName = "tool",
            functionInput = sampleTypedJs,
            input = sampleTypedJs,
            constructorParameters = sampleTypedJs,
            snapshot = js.Dynamic.literal(data = new Uint8Array(0), mimeType = "application/octet-stream"),
            traceId = "trace-1",
            traceStates = js.Array[String](),
            invocationContext = js.Array[js.Any](),
            caller = callerJs
          )
        )
        val started = OplogEntry
          .fromJs(
            wrapEntry(
              "agent-invocation-started",
              js.Dynamic.literal(
                timestamp = ts(),
                invocationId = invocationUuidJs,
                invocation = invocation,
                walletPin = js.Dynamic.literal(
                  walletToken = js.Dynamic.literal(walletIdHash = new Uint8Array(0), generation = js.BigInt("7"))
                )
              )
            )
          )
          .asInstanceOf[OplogEntry.AgentInvocationStarted]
          .params
          .caller
        val pending = OplogEntry
          .fromJs(
            wrapEntry(
              "pending-agent-invocation",
              js.Dynamic.literal(timestamp = ts(), invocation = invocation)
            )
          )
          .asInstanceOf[OplogEntry.PendingAgentInvocation]
          .params
          .invocation match {
          case AgentInvocation.ExportedFunction(p)       => p.caller
          case AgentInvocation.AgentInitialization(_, c) => c
          case AgentInvocation.ExternalTool(_, c)        => c
          case AgentInvocation.ProcessOplogEntries(_, c) => c
          case AgentInvocation.SaveSnapshot(c)           => c
          case AgentInvocation.LoadSnapshot(c)           => c
          case other                                     => throw new AssertionError(s"Unexpected invocation: $other")
        }
        (tag, started, pending)
      }
      assertTrue(
        callers.forall { case (_, started, pending) =>
          started.contains(expectedCaller) && pending == expectedCaller
        }
      )
    },
    test("PendingAgentInvocation with manual-update from dynamic") {
      val raw = wrapEntry(
        "pending-agent-invocation",
        js.Dynamic.literal(
          timestamp = ts(),
          invocation = js.Dynamic.literal(
            tag = "manual-update",
            `val` = js.Dynamic.literal(targetRevision = js.BigInt("7"), requester = callerJs)
          )
        )
      )
      val parsed = OplogEntry.fromJs(raw)
      val inv    = parsed.asInstanceOf[OplogEntry.PendingAgentInvocation].params.invocation
      assertTrue(
        inv.isInstanceOf[AgentInvocation.ManualUpdate],
        inv.asInstanceOf[AgentInvocation.ManualUpdate].componentRevision == BigInt(7),
        inv.asInstanceOf[AgentInvocation.ManualUpdate].requester == expectedCaller
      )
    },
    test("CompletionDiscarded from dynamic") {
      val raw = wrapEntry(
        "completion-discarded",
        js.Dynamic.literal(timestamp = ts(), startIndex = js.BigInt("42"))
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.CompletionDiscarded],
        parsed.asInstanceOf[OplogEntry.CompletionDiscarded].params.startIndex == BigInt(42),
        parsed.timestamp.seconds == BigInt(1700000000)
      )
    },
    test("CompletionDelivered from dynamic") {
      val raw = wrapEntry(
        "completion-delivered",
        js.Dynamic.literal(timestamp = ts(), startIndex = js.BigInt("43"))
      )
      val parsed = OplogEntry.fromJs(raw)
      assertTrue(
        parsed.isInstanceOf[OplogEntry.CompletionDelivered],
        parsed.asInstanceOf[OplogEntry.CompletionDelivered].params.startIndex == BigInt(43),
        parsed.timestamp.seconds == BigInt(1700000000)
      )
    },
    test("OplogProcessorCheckpoint preserves the source component revision") {
      val raw = wrapEntry(
        "oplog-processor-checkpoint",
        js.Dynamic.literal(
          timestamp = ts(),
          plugin = js.Dynamic.literal(
            installationId =
              js.Dynamic.literal(uuid = js.Dynamic.literal(highBits = js.BigInt("0"), lowBits = js.BigInt("5"))),
            installationName = "checkpoint-installation",
            pluginName = "processor",
            pluginVersion = "1.0",
            parameters = js.Array[js.Tuple2[String, String]]()
          ),
          sourceComponentRevision = js.BigInt("9007199254740993"),
          targetAgentId =
            js.Dynamic.literal(uuid = js.Dynamic.literal(highBits = js.BigInt("3"), lowBits = js.BigInt("4"))),
          confirmedUpTo = js.BigInt("11"),
          sendingUpTo = js.BigInt("15"),
          lastBatchStart = js.BigInt("12")
        )
      )
      val parsed = OplogEntry.fromJs(raw).asInstanceOf[OplogEntry.OplogProcessorCheckpoint].params
      assertTrue(
        parsed.plugin.installationId == new java.util.UUID(0L, 5L),
        parsed.plugin.installationName == "checkpoint-installation",
        parsed.sourceComponentRevision == BigInt("9007199254740993"),
        parsed.targetAgentId == golem.AgentId(new java.util.UUID(3L, 4L)),
        parsed.confirmedUpTo == BigInt(11),
        parsed.sendingUpTo == BigInt(15),
        parsed.lastBatchStart == BigInt(12)
      )
    },
    // --- Edge cases ---

    test("unknown oplog entry tag throws") {
      val raw = js.Dynamic.literal(tag = "unknown-entry", `val` = js.Dynamic.literal())
      assertTrue(scala.util.Try(OplogEntry.fromJs(raw)).isFailure)
    },
    test("LogLevel.fromString covers all variants") {
      assertTrue(
        LogLevel.fromString("stdout") == LogLevel.Stdout,
        LogLevel.fromString("stderr") == LogLevel.Stderr,
        LogLevel.fromString("trace") == LogLevel.Trace,
        LogLevel.fromString("debug") == LogLevel.Debug,
        LogLevel.fromString("info") == LogLevel.Info,
        LogLevel.fromString("warn") == LogLevel.Warn,
        LogLevel.fromString("error") == LogLevel.Error,
        LogLevel.fromString("critical") == LogLevel.Critical,
        LogLevel.fromString("unknown") == LogLevel.Info
      )
    }
  )
}
