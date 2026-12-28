import { z } from "zod";
import {
  AgentStream,
  awaitPromise,
  completePromise,
  createPromise,
  Datetime,
  defineAgent,
  defineAgentClient,
  getAgentTypeByAgentId,
  getAllAgentTypes,
  getReflectedAgentType,
  golemAgent200Guest,
  guest,
  Invocation,
  isRemoteCallError,
  method,
  s,
  StreamError,
} from "@golemcloud/golem-ts-sdk";
import { type PromiseId } from "golem:api/host@1.5.0";
import * as process from "node:process";

const EnvVar = z.object({ key: z.string(), value: z.string() });

// A `PromiseId` is a nested host record carrying bigints; declare it as an
// explicit Standard Schema so it can be returned by a method.
const PromiseIdSchema = z.object({
  agentId: z.object({
    uuid: z.object({ highBits: s.u64(), lowBits: s.u64() }),
  }),
  fingerprint: z.object({ highBits: s.u64(), lowBits: s.u64() }),
  oplogIdx: s.u64(),
});

export const ChildAgent = defineAgent({
  name: "ChildAgent",
  id: { id: z.number() },
  methods: {
    process: method({ input: {}, returns: z.number() }),
    envVars: method({ input: {}, returns: z.array(EnvVar) }),
    longRpcCall: method({
      input: { durationInMillis: z.number() },
      returns: z.void(),
    }),
  },
});

export const ChildAgentImpl = ChildAgent.implement({
  init: ({ id }) => ({ id: id.id }),
  methods: {
    async process() {
      const sleepAmount = Math.random() * 1000 + 500;
      await sleep(sleepAmount);
      return this.id;
    },
    envVars() {
      return Object.entries(process.env).map(([key, value]) => ({
        key,
        value: value ?? "",
      }));
    },
    async longRpcCall({ durationInMillis }) {
      console.log(`Starting sleeping ${durationInMillis}ms`);
      await sleep(durationInMillis);
      console.log(`Finished sleeping ${durationInMillis}ms`);
    },
  },
});

const EphemeralReuseReport = z.object({
  value: z.string(),
  agentId: z.string(),
  invocationId: z.string(),
  category: z.string(),
  errorTag: z.string(),
  details: z.string(),
});

const ReflectionDiscoveryReport = z.object({
  listed: z.boolean(),
  typeName: z.string(),
  methodName: z.string(),
  firstValue: z.string(),
  secondValue: z.string(),
  missingName: z.boolean(),
  missingAgentId: z.boolean(),
});

const ReflectedEphemeralReport = z.object({
  value: z.string(),
  agentId: z.string(),
  invocationId: z.string(),
  proxyHasAgentId: z.boolean(),
});

export const EphemeralSingleUseAgent = defineAgent({
  name: "EphemeralSingleUseAgent",
  mode: "ephemeral",
  id: { value: z.string() },
  methods: {
    capture: method({ input: {}, returns: z.string() }),
  },
});

export const EphemeralSingleUseAgentImpl = EphemeralSingleUseAgent.implement({
  init: ({ id }) => ({ value: id.value }),
  methods: {
    capture() {
      return this.value;
    },
  },
});

const EphemeralReuseContract = defineAgentClient({
  methods: {
    capture: method({ input: {}, returns: z.string() }),
  },
});

export const TestAgent = defineAgent({
  name: "TestAgent",
  id: { id: z.string() },
  methods: {
    run: method({ input: { n: z.number() }, returns: z.array(z.number()) }),
    envVarTest: method({
      input: {},
      returns: z.object({ parent: z.array(EnvVar), child: z.array(EnvVar) }),
    }),
    longRpcCall: method({
      input: { durationInMillis: z.number() },
      returns: z.void(),
    }),
    ephemeralReuseTest: method({ input: {}, returns: EphemeralReuseReport }),
    reflectionDiscoveryTest: method({
      input: {},
      returns: ReflectionDiscoveryReport,
    }),
    reflectedEphemeralTest: method({
      input: {},
      returns: ReflectedEphemeralReport,
    }),
  },
});

export const TestAgentImpl = TestAgent.implement({
  init: ({ id }) => ({ id: id.id }),
  methods: {
    async run({ n }) {
      const ids = Array.from({ length: n }, (_, i) => i);
      const chunks = arrayChunks(ids, 5);

      const result: number[] = [];
      for (const chunk of chunks) {
        console.log(`Processing chunk ${chunk}`);
        const promises = chunk.map(
          async (id) => await (await ChildAgent.client.upsert({ id })).process(),
        );
        result.push(...(await Promise.all(promises)));
      }
      return result;
    },
    async envVarTest() {
      const child = await (await ChildAgent.client.upsert({ id: 0 })).envVars();
      const parent = Object.entries(process.env).map(([key, value]) => ({
        key,
        value: value ?? "",
      }));
      return {
        parent,
        child,
      };
    },
    async longRpcCall({ durationInMillis }) {
      await (await ChildAgent.client.upsert({ id: 1000 })).longRpcCall({
        durationInMillis,
      });
    },
    async ephemeralReuseTest() {
      const client = await EphemeralSingleUseAgent.client.upsert({ value: "captured" });
      const first = await client.capture();
      const finalAgentId = first.metadata.agentId;

      try {
        await (await EphemeralReuseContract.getById(finalAgentId)).capture();
        throw new Error("ephemeral agent identity was unexpectedly reusable");
      } catch (error) {
        if (!isRemoteCallError(error)) throw error;
        if (error.cause.tag !== "not-found") {
          throw new Error(`expected not-found, got ${error.cause.tag}`);
        }
        return {
          value: first.value,
          agentId: finalAgentId.toString(),
          invocationId: first.metadata.invocationId.toString(),
          category: error.cause.tag,
          errorTag: error.cause.tag,
          details: error.cause.details,
        };
      }
    },
    async reflectionDiscoveryTest() {
      const targetName = `reflection-${this.id}`;
      const allTypes = await getAllAgentTypes();
      const reflected = await getReflectedAgentType("Counter");
      if (!reflected) throw new Error("Counter was not discovered");

      const method = reflected.method("get_value");
      if (!method) throw new Error("Counter.get_value was not discovered");

      // The ID of this agent names another agent type, so a Counter lookup by it finds nothing.
      let missingAgentIdResult = false;
      try {
        await reflected.client.getById(this.getId());
      } catch (error) {
        missingAgentIdResult =
          isRemoteCallError(error) && error.cause.tag === "not-found";
      }

      const firstClient = await reflected.client.upsert({ id: targetName });
      const first = await firstClient.method("get_value").invoke({});
      if (typeof first.value !== "string") {
        throw new Error(
          "expected reflected Counter.get_value to return a string",
        );
      }

      const concreteAgentId = await firstClient.agentId();
      const byAgentId = await getAgentTypeByAgentId(concreteAgentId);
      if (!byAgentId) {
        throw new Error("existing Counter type was not resolved");
      }

      const second = await (
        await byAgentId.client.getById(concreteAgentId)
      )
        .method("get_value")
        .invoke({});
      if (typeof second.value !== "string") {
        throw new Error(
          "expected rebound Counter.get_value to return a string",
        );
      }

      return {
        listed: allTypes.some((agentType) => agentType.name === reflected.name),
        typeName: reflected.name,
        methodName: method.name,
        firstValue: first.value,
        secondValue: second.value,
        missingName:
          (await getReflectedAgentType("MissingReflectionAgent")) === undefined,
        missingAgentId: missingAgentIdResult,
      };
    },
    async reflectedEphemeralTest() {
      const reflected = await getReflectedAgentType("EphemeralSingleUseAgent");
      if (!reflected || reflected.mode !== "ephemeral") {
        throw new Error(
          "EphemeralSingleUseAgent was not discovered as ephemeral",
        );
      }

      const fresh = await reflected.client.upsert({ value: "reflected" });
      let proxyHasAgentId = true;
      try {
        await fresh.agentId();
      } catch (error) {
        if (!(error instanceof TypeError)) throw error;
        proxyHasAgentId = false;
      }
      if ("client" in fresh) {
        throw new Error("ephemeral reflection returned a durable wrapper");
      }

      const invocation = await fresh.method("capture").invoke({});
      if (typeof invocation.value !== "string") {
        throw new Error(
          "expected reflected ephemeral capture to return a string",
        );
      }

      return {
        value: invocation.value,
        agentId: invocation.metadata.agentId.toString(),
        invocationId: invocation.metadata.invocationId.toString(),
        proxyHasAgentId,
      };
    },
  },
});

export const SimpleChildAgent = defineAgent({
  name: "SimpleChildAgent",
  id: { name: z.string() },
  methods: {
    value: method({ input: {}, returns: z.number() }),
  },
});

export const SimpleChildAgentImpl = SimpleChildAgent.implement({
  init: ({ id }) => ({ name: id.name }),
  methods: {
    async value() {
      return 1;
    },
  },
});

export const SelfRpcAgent = defineAgent({
  name: "SelfRpcAgent",
  id: { name: z.string() },
  methods: {
    doWork: method({ input: {}, returns: z.void() }),
    selfRpc: method({ input: {}, returns: z.void() }),
  },
});

export const SelfRpcAgentImpl = SelfRpcAgent.implement({
  init: ({ id }) => ({ name: id.name }),
  methods: {
    async doWork() {
      return;
    },
    async selfRpc() {
      return (await SelfRpcAgent.client.upsert({ name: this.name })).doWork();
    },
  },
});

export const TsCounter = defineAgent({
  name: "TsCounter",
  id: { name: z.string() },
  methods: {
    incBy: method({ input: { value: z.number() }, returns: z.void() }),
    getValue: method({ input: {}, returns: z.number() }),
    slowIncBy: method({
      input: { value: z.number(), delayMs: z.number() },
      returns: z.void(),
    }),
  },
});

export const TsCounterImpl = TsCounter.implement({
  init: () => ({ count: 0 }),
  methods: {
    incBy({ value }) {
      this.count += value;
    },
    getValue() {
      return this.count;
    },
    async slowIncBy({ value, delayMs }) {
      await sleep(delayMs);
      this.count += value;
    },
  },
});

export const TsBlockingAgent = defineAgent({
  name: "TsBlockingAgent",
  id: { name: z.string() },
  methods: {
    prepareBlock: method({ input: {}, returns: PromiseIdSchema }),
    doBlock: method({ input: {}, returns: z.number() }),
    waitForCancellation: method({ input: { outcome: z.string() }, returns: z.number() }),
    produceOnCancellation: method({ input: { outcome: z.string() }, returns: s.stream(s.u32()) }),
    getCompletedCount: method({ input: {}, returns: z.number() }),
  },
});

export const TsBlockingAgentImpl = TsBlockingAgent.implement({
  init: () => ({
    storedPromiseId: undefined as PromiseId | undefined,
    completedCount: 0,
  }),
  methods: {
    async prepareBlock() {
      const id = await createPromise();
      this.storedPromiseId = id;
      return id;
    },
    async doBlock() {
      if (!this.storedPromiseId) {
        throw new Error("prepareBlock() must be called first");
      }
      await awaitPromise(this.storedPromiseId);
      this.completedCount += 1;
      return this.completedCount;
    },
    async waitForCancellation({ outcome }, ctx) {
      await new Promise<void>((resolve) => {
        if (ctx.signal.aborted) resolve();
        else ctx.signal.addEventListener("abort", () => resolve(), { once: true });
      });
      if (outcome === "cancelled") ctx.signal.throwIfAborted();
      if (outcome === "failed") throw new Error("unrelated failure after cancellation");
      this.completedCount += 1;
      return this.completedCount;
    },
    produceOnCancellation({ outcome }, ctx) {
      const state = this;
      return AgentStream.from((async function* () {
        try {
          yield 31;
          await new Promise<void>((resolve) => {
            if (ctx.signal.aborted) resolve();
            else ctx.signal.addEventListener("abort", () => resolve(), { once: true });
          });
          if (outcome === "cancelled") ctx.signal.throwIfAborted();
          if (outcome === "failed") throw new Error("unrelated producer failure");
          yield 79;
        } finally {
          state.completedCount += 1;
        }
      })());
    },
    getCompletedCount() {
      return this.completedCount;
    },
  },
});

export const TsCancellationProbe = defineAgent({
  name: "TsCancellationProbe",
  id: { name: z.string() },
  methods: {
    waitForCancellation: method({ input: { label: z.string() }, returns: z.string() }),
    entered: method({ input: {}, returns: z.array(z.string()) }),
    completed: method({ input: {}, returns: z.array(z.string()) }),
  },
});

export const TsCancellationProbeImpl = TsCancellationProbe.implement({
  init: () => ({ ready: [] as string[], finished: [] as string[] }),
  methods: {
    async waitForCancellation({ label }, ctx) {
      await new Promise<void>((resolve) => {
        if (ctx.signal.aborted) resolve();
        else ctx.signal.addEventListener("abort", () => resolve(), { once: true });
        this.ready.push(label);
      });
      this.finished.push(label);
      return label;
    },
    entered() {
      return this.ready;
    },
    completed() {
      return this.finished;
    },
  },
});

// Only this fixture bypasses the SDK's serial-only declaration API. Dispatch is unchanged.
if (guest !== golemAgent200Guest) throw new Error("guest export aliases differ");
const discoverProbeTypes = guest.discoverAgentTypes;
const getProbeDefinition = guest.getDefinition;
function nonserialProbe(metadata: ReturnType<typeof getProbeDefinition>) {
  return metadata.typeName === "TsCancellationProbe" ? { ...metadata, serial: false } : metadata;
}
guest.discoverAgentTypes = () => discoverProbeTypes().map(nonserialProbe);
guest.getDefinition = () => nonserialProbe(getProbeDefinition());

export const TsCancelTester = defineAgent({
  name: "TsCancelTester",
  id: { name: z.string() },
  methods: {
    readCancellingStream: method({
      input: { blockerName: z.string(), outcome: z.string() },
      returns: z.string(),
    }),
    testAbortBeforeAwait: method({
      input: { counterName: z.string() },
      returns: z.string(),
    }),
    testAbortAfterComplete: method({
      input: { counterName: z.string() },
      returns: z.number(),
    }),
    testInvocationHandles: method({
      input: { counterName: z.string() },
      returns: z.object({
        triggeredStatus: z.string(),
        cancelCompleted: z.boolean(),
        rebuiltValue: z.number(),
        scheduledStatus: z.string(),
        cancelScheduled: z.boolean(),
        cancelledStatus: z.string(),
        awaitCancelled: z.string(),
        value: z.number(),
      }),
    }),
    testCancelRunning: method({
      input: { blockerName: z.string() },
      returns: z.object({
        runningStatus: z.string(),
        cancelAnswer: z.string(),
        completed: z.boolean(),
        result: z.number(),
        finalStatus: z.string(),
      }),
    }),
    testCollectedHandle: method({
      input: { blockerName: z.string() },
      returns: z.object({
        collected: z.boolean(),
        result: z.number(),
        finalStatus: z.string(),
      }),
    }),
  },
});

/**
 * Triggers `getCompletedCount` behind the blocked `doBlock` and leaves its handle reachable only
 * from a reference cycle, so only a garbage collection releases it. Returns its ID and a weak
 * reference that tells whether the handle was collected.
 */
async function triggerAndAbandon(
  blocker: Awaited<ReturnType<typeof TsBlockingAgent.client.upsert>>,
) {
  const handle = await blocker.getCompletedCount.trigger();
  const cycle: { handle: typeof handle; self?: unknown } = { handle };
  cycle.self = cycle;
  return { id: handle.id, weak: new WeakRef(handle) };
}

export const TsCancelTesterImpl = TsCancelTester.implement({
  init: ({ id }) => ({ name: id.name }),
  methods: {
    async readCancellingStream({ blockerName, outcome }) {
      const blocker = await TsBlockingAgent.client.upsert({ name: blockerName });
      const source = await blocker.produceOnCancellation({ outcome });
      const values: number[] = [];
      try {
        for await (const value of source) values.push(value);
        return `${values.join(",")}|completed`;
      } catch (error) {
        if (!(error instanceof StreamError)) throw error;
        return `${values.join(",")}|${error.failure.tag}`;
      }
    },
    /**
     * Starts an abortable RPC call to TsCounter.slowIncBy, aborts after a
     * short delay, and returns "aborted" if the AbortError is caught.
     */
    async testAbortBeforeAwait({ counterName }) {
      const counter = await TsCounter.client.upsert({ name: counterName });
      const controller = new AbortController();

      // Abort after 100ms — slowIncBy takes 5000ms so it is still pending.
      setTimeout(() => controller.abort("cancelled by test"), 100);

      try {
        await counter.slowIncBy(
          { value: 1, delayMs: 5000 },
          { signal: controller.signal },
        );
        return "unexpected:completed";
      } catch (e: any) {
        if (e === "cancelled by test" || e?.name === "AbortError") {
          return "aborted";
        }
        return `unexpected:error:${String(e)}`;
      }
    },

    /**
     * Starts an abortable RPC call, awaits completion, then aborts (a no-op).
     * Returns the counter value.
     */
    async testAbortAfterComplete({ counterName }) {
      const counter = await TsCounter.client.upsert({ name: counterName });
      const controller = new AbortController();

      // Completes quickly.
      await counter.incBy({ value: 5 }, { signal: controller.signal });

      // Abort after completion — a no-op.
      controller.abort("late abort");

      return await counter.getValue();
    },

    /**
     * Triggers and schedules TsCounter calls, then inspects, awaits, cancels
     * and rebuilds their invocation handles.
     */
    async testInvocationHandles({ counterName }) {
      const counter = await TsCounter.client.upsert({ name: counterName });

      const triggered = await counter.incBy.trigger({ value: 3 });
      await triggered.awaitResult();
      const triggeredStatus = await triggered.status();
      const cancelCompleted = await triggered.cancel();

      const read = await counter.getValue.trigger();
      const rebuiltValue = await Invocation.get(
        read.id,
        TsCounter.methods.getValue,
      ).awaitResult();

      const scheduled = await counter.incBy.schedule(
        Datetime.fromDate(new Date(Date.now() + 3_600_000)),
        { value: 100 },
      );
      const scheduledStatus = await scheduled.status();
      const cancelScheduled = await scheduled.cancel();
      const cancelledStatus = await scheduled.status();
      let awaitCancelled = "unexpected:completed";
      try {
        await scheduled.awaitResult();
      } catch (error) {
        awaitCancelled = isRemoteCallError(error)
          ? error.cause.tag
          : `unexpected:error:${String(error)}`;
      }

      return {
        triggeredStatus,
        cancelCompleted,
        rebuiltValue,
        scheduledStatus,
        cancelScheduled,
        cancelledStatus,
        awaitCancelled,
        value: await counter.getValue(),
      };
    },

    /**
     * Triggers TsBlockingAgent.doBlock, waits until it started, and requests
     * the cancellation of the running invocation, which ignores the request.
     * Then completes the promise it waits for and awaits its result.
     */
    async testCancelRunning({ blockerName }) {
      const blocker = await TsBlockingAgent.client.upsert({ name: blockerName });
      const promiseId = await blocker.prepareBlock();
      const running = await blocker.doBlock.trigger();

      let runningStatus = await running.status();
      for (let i = 0; i < 300 && runningStatus === "pending"; i++) {
        await sleep(100);
        runningStatus = await running.status();
      }

      let cancelAnswer: string;
      try {
        cancelAnswer = (await running.cancel())
          ? "requested"
          : "unexpected:not-pending";
      } catch (error) {
        cancelAnswer = isRemoteCallError(error)
          ? `unexpected:${error.cause.tag}`
          : `unexpected:error:${String(error)}`;
      }

      const completed = await completePromise(
        promiseId as unknown as PromiseId,
        new Uint8Array(),
      );
      const result = await running.awaitResult();
      return {
        runningStatus,
        cancelAnswer,
        completed,
        result,
        finalStatus: await running.status(),
      };
    },

    /**
     * Abandons the handle of an invocation that is pending behind a blocked one, and lets a
     * garbage collection release it while a handle rebuilt from its ID awaits the invocation.
     * Then unblocks the target. Releasing a handle must not cancel its invocation or end the
     * other handle's await.
     */
    async testCollectedHandle({ blockerName }) {
      const blocker = await TsBlockingAgent.client.upsert({ name: blockerName });
      const promiseId = await blocker.prepareBlock();
      const running = await blocker.doBlock.trigger();
      const { id, weak } = await triggerAndAbandon(blocker);
      const rebuilt = Invocation.get(id, TsBlockingAgent.methods.getCompletedCount);
      const awaiting = rebuilt.awaitResult();
      await collectGarbage();
      const collected = weak.deref() === undefined;
      await completePromise(promiseId as unknown as PromiseId, new Uint8Array());
      await running.awaitResult();
      const result = await awaiting;
      return { collected, result, finalStatus: await rebuilt.status() };
    },
  },
});

export const TsCancelCallerAgent = defineAgent({
  name: "TsCancelCallerAgent",
  id: { name: z.string() },
  methods: {
    prepareAbort: method({ input: {}, returns: PromiseIdSchema }),
    callAndAbort: method({
      input: { targetName: z.string() },
      returns: z.string(),
    }),
    getLastOutcome: method({ input: {}, returns: z.string() }),
  },
});

export const TsCancelCallerAgentImpl = TsCancelCallerAgent.implement({
  init: ({ id }) => ({
    name: id.name,
    lastOutcome: "none",
    abortPromise: undefined as PromiseId | undefined,
  }),
  methods: {
    async prepareAbort() {
      const id = await createPromise();
      this.abortPromise = id;
      return id;
    },
    async callAndAbort({ targetName }) {
      if (!this.abortPromise) throw new Error("prepareAbort() must be called first");
      const blocker = await TsBlockingAgent.client.upsert({ name: targetName });
      const controller = new AbortController();
      void awaitPromise(this.abortPromise).then(() => controller.abort("cancelled by test"));

      try {
        await blocker.doBlock({ signal: controller.signal });
        this.lastOutcome = "unexpected:completed";
      } catch (e: any) {
        if (e === "cancelled by test" || e?.name === "AbortError") {
          this.lastOutcome = "aborted";
        } else {
          this.lastOutcome = `unexpected:error:${String(e)}`;
        }
      }
      return this.lastOutcome;
    },
    getLastOutcome() {
      return this.lastOutcome;
    },
  },
});

const U32 = s.u32() as unknown as z.ZodType<number, number>;
const U32Stream = s.stream(U32) as unknown as z.ZodType<
  AgentStream<number>,
  AgentStream<number>
>;
const StringStream = s.stream(z.string()) as unknown as z.ZodType<
  AgentStream<string>,
  AgentStream<string>
>;
const U32List = z.array(U32);
const NestedStreamInput = z.object({
  labels: StringStream,
  values: U32Stream,
});
const NestedStreamItem = z.object({
  label: z.string(),
  values: U32Stream,
}) as z.ZodType<
  { label: string; values: AgentStream<number> },
  { label: string; values: AgentStream<number> }
>;
const NestedStreamItemStream = s.stream<{
  label: string;
  values: AgentStream<number>;
}>(NestedStreamItem);
const StreamingRpcReport = z.object({
  inputOnly: U32List,
  outputOnly: U32List,
  simultaneous: U32List,
  forwarded: U32List,
  nestedLabels: z.array(z.string()),
  nestedValues: U32List,
  nestedItemLabels: z.array(z.string()),
  nestedItemValues: z.array(U32List),
  firstSibling: z.array(z.string()),
  secondSibling: U32List,
  outputFirst: U32,
  afterConsumerReturn: U32,
});

export const TsStreamingRpcTarget = defineAgent({
  name: "TsStreamingRpcTarget",
  id: { name: z.string() },
  methods: {
    consume: method({
      input: { input: s.stream(s.u32()) },
      returns: U32List,
    }),
    consumeFirst: method({
      input: { input: s.stream(s.u32()) },
      returns: s.u32(),
    }),
    produce: method({
      input: { values: U32List },
      returns: s.stream(s.u32()),
    }),
    transform: method({
      input: { input: s.stream(s.u32()) },
      returns: s.stream(s.u32()),
    }),
    forward: method({
      input: { input: s.stream(s.u32()) },
      returns: s.stream(s.u32()),
    }),
    consumeNested: method({
      input: { input: NestedStreamInput },
      returns: z.tuple([z.array(z.string()), U32List]),
    }),
    produceNestedItems: method({
      input: {},
      returns: NestedStreamItemStream,
    }),
    produceSiblings: method({
      input: {},
      returns: z.tuple([StringStream, U32Stream]),
    }),
    produceError: method({ input: {}, returns: s.stream(s.u32()) }),
    ping: method({ input: {}, returns: s.u32() }),
    incrementScalar: method({ input: {}, returns: s.u32() }),
  },
});

export const TsStreamingRpcTargetImpl = TsStreamingRpcTarget.implement({
  init: () => ({ scalar: 0 }),
  methods: {
    async consume({ input }) {
      return collect(input);
    },
    async consumeFirst({ input }) {
      const first = await input.next();
      await input.return();
      if (first.done) {
        throw new Error("expected at least one input stream value");
      }
      return first.value;
    },
    produce({ values }) {
      return AgentStream.from(values);
    },
    transform({ input }) {
      return AgentStream.from(
        (async function* () {
          for await (const value of input) {
            yield value * 10;
          }
        })(),
      );
    },
    forward({ input }) {
      return input;
    },
    async consumeNested({ input }) {
      return [
        await collect(input.labels),
        await collect(input.values),
      ] as const;
    },
    produceNestedItems() {
      return AgentStream.from([
        { label: "first", values: AgentStream.from([1, 2]) },
        { label: "second", values: AgentStream.from([3, 4, 5]) },
      ]);
    },
    produceSiblings() {
      return [
        AgentStream.from(["a", "b"]),
        AgentStream.from(Array.from({ length: 64 }, (_, value) => value)),
      ] as const;
    },
    produceError() {
      return AgentStream.from(
        (async function* () {
          yield 1;
          throw new Error("ts-producer-failed");
        })(),
      );
    },
    ping() {
      return 42;
    },
    incrementScalar() {
      this.scalar += 1;
      return this.scalar;
    },
  },
});

export const TsStreamingRpcCaller = defineAgent({
  name: "TsStreamingRpcCaller",
  id: { name: z.string() },
  methods: {
    run: method({ input: {}, returns: StreamingRpcReport }),
    earlyOutputDropThenPing: method({
      input: {},
      returns: z.tuple([U32, U32]),
    }),
    callProducerError: method({ input: {}, returns: U32List }),
    callStreamFree: method({ input: {}, returns: s.u32() }),
  },
});

export const TsStreamingRpcCallerImpl = TsStreamingRpcCaller.implement({
  init: ({ id }) => ({ name: id.name }),
  methods: {
    async run() {
      const target = await TsStreamingRpcTarget.client.upsert({ name: this.name });

      const inputOnly = await target.consume({
        input: AgentStream.from([1, 2, 3]),
      });
      const outputOnly = await collect(
        await target.produce({ values: [4, 5, 6] }),
      );
      const simultaneous = await collect(
        await target.transform({ input: AgentStream.from([7, 8, 9]) }),
      );
      const forwarded = await collect(
        await target.forward({ input: AgentStream.from([12, 13, 14]) }),
      );
      const [nestedLabels, nestedValues] = await target.consumeNested({
        input: {
          labels: AgentStream.from(["left", "right"]),
          values: AgentStream.from([10, 11]),
        },
      });

      const nestedItemLabels: string[] = [];
      const nestedItemValues: number[][] = [];
      for await (const item of await target.produceNestedItems()) {
        nestedItemLabels.push(item.label);
        nestedItemValues.push(await collect(item.values));
      }

      const [first, second] = await target.produceSiblings();
      const firstSibling = await collect(first);
      const secondSibling = await collect(second);

      const consumedFirst = await target.consumeFirst({
        input: AgentStream.from([30, 31, 32]),
      });
      if (consumedFirst !== 30) {
        throw new Error(`expected first input value, got ${consumedFirst}`);
      }

      const cancellableOutput = await target.produce({
        values: [100, 101, 102],
      });
      const outputFirstResult = await cancellableOutput.next();
      if (outputFirstResult.done) {
        throw new Error("expected at least one output stream value");
      }
      await cancellableOutput.return();

      return {
        inputOnly,
        outputOnly,
        simultaneous,
        forwarded,
        nestedLabels,
        nestedValues,
        nestedItemLabels,
        nestedItemValues,
        firstSibling,
        secondSibling,
        outputFirst: outputFirstResult.value,
        afterConsumerReturn: await target.ping(),
      };
    },
    async earlyOutputDropThenPing() {
      const target = await TsStreamingRpcTarget.client.upsert({ name: this.name });
      const input = AgentStream.from(
        (async function* () {
          for (let value = 0; value < 100_000; value++) {
            yield value;
          }
        })(),
      );
      const output = await target.transform({ input });
      const first = await output.next();
      if (first.done) {
        throw new Error("expected transformed output");
      }
      await output.return();
      return [first.value, await target.ping()];
    },
    async callProducerError() {
      const client = await TsStreamingRpcTarget.client.upsert({ name: this.name });
      return collect(
        await client.produceError(),
      );
    },
    async callStreamFree() {
      return (await TsStreamingRpcTarget.client.upsert({ name: this.name })).incrementScalar();
    },
  },
});

function sleep(ms: number) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function collect<T>(stream: AgentStream<T>): Promise<T[]> {
  const values: T[] = [];
  for await (const value of stream) {
    values.push(value);
  }
  return values;
}

function arrayChunks<T>(array: T[], chunkSize: number): T[][] {
  const chunks: T[][] = [];

  for (let i = 0; i < array.length; i += chunkSize) {
    chunks.push(array.slice(i, i + chunkSize));
  }

  return chunks;
}

interface GcSnapshotState {
  name: string;
  completed: number;
  checksum: number;
  restored: boolean;
}

const gcSnapshotValue = (state: GcSnapshotState) => ({
  name: state.name,
  completed: state.completed,
  checksum: state.checksum,
});

const collectGarbage = async () => {
  // `gc` defers the collection to the next event-loop turn.
  (globalThis as unknown as { gc: () => void }).gc();
  await sleep(0);
  await sleep(0);
};

// Each RPC client is owned by a reference cycle, so only a garbage collection releases it, at a
// point that depends on the heap. The snapshot does not contain the heap: a restored agent has
// none of the clients created before the snapshot, so its collections release different clients
// than the original run's did.
export const TsGcSnapshotDriver = defineAgent({
  name: "TsGcSnapshotDriver",
  id: { name: z.string() },
  snapshotting: { everyNInvocations: 2 },
  methods: {
    run: method({
      input: { count: z.number(), collectAt: z.number() },
      returns: z.number(),
    }),
    inspect: method({
      input: {},
      returns: z.object({
        completed: z.number(),
        checksum: z.number(),
        restored: z.boolean(),
      }),
    }),
  },
});

export const TsGcSnapshotDriverImpl = TsGcSnapshotDriver.implement({
  init: ({ id }): GcSnapshotState => ({
    name: id.name,
    completed: 0,
    checksum: 0,
    restored: false,
  }),
  methods: {
    async run({ count, collectAt }) {
      const targetId = { name: this.name + "-target" };
      for (let i = 0; i < count; i++) {
        if (i === collectAt) {
          await collectGarbage();
        }
        const client = await TsCounter.client.upsert(targetId);
        const cycle: { client: typeof client; self?: unknown } = { client };
        cycle.self = cycle;
        await client.incBy({ value: 1 });
        const observed = await client.getValue();
        this.completed++;
        if (observed !== this.completed) {
          throw new Error(`provider count ${observed} != ${this.completed}`);
        }
        this.checksum += observed;
      }
      return this.completed;
    },
    inspect() {
      return {
        completed: this.completed,
        checksum: this.checksum,
        restored: this.restored,
      };
    },
  },
  snapshot: {
    save() {
      return new TextEncoder().encode(JSON.stringify(gcSnapshotValue(this)));
    },
    load(bytes: Uint8Array): GcSnapshotState {
      return { ...JSON.parse(new TextDecoder().decode(bytes)), restored: true };
    },
  },
});

interface InputGcState {
  name: string;
  restored: boolean;
  reads: number;
  retained: unknown[];
}

async function retainInputCycle(state: InputGcState, reads: number) {
  const client = await TsStreamingRpcTarget.client.upsert({ name: state.name });
  const stream = await client.produce({ values: [20, 21, 22] });
  for (let index = 0; index < reads; index++) {
    const item = await stream.next();
    if (item.done || item.value !== 20 + index)
      throw new Error("incorrect stream item");
    state.reads++;
  }
  const cycle: { stream: typeof stream; self?: unknown } = { stream };
  cycle.self = cycle;
  if (!state.restored) state.retained.push(cycle);
}

export const TsInputGc = defineAgent({
  name: "TsInputGc",
  id: { name: z.string() },
  snapshotting: { everyNInvocations: 1 },
  methods: {
    promise: method({ input: {}, returns: PromiseIdSchema }),
    run: method({
      input: { reads: z.number(), gate: PromiseIdSchema },
      returns: z.void(),
    }),
    inspect: method({
      input: {},
      returns: z.object({
        restored: z.boolean(),
        reads: z.number(),
        retained: z.number(),
      }),
    }),
    continuation: method({ input: {}, returns: U32List }),
  },
});

export const TsInputGcImpl = TsInputGc.implement({
  init: ({ id }): InputGcState => ({
    name: id.name,
    restored: false,
    reads: 0,
    retained: [],
  }),
  methods: {
    promise() {
      return createPromise();
    },
    async run({ reads, gate }) {
      await retainInputCycle(this, reads);
      // Both executions make the same timer calls. Only reachability differs.
      await collectGarbage();
      await awaitPromise(gate as PromiseId);
    },
    inspect() {
      return {
        restored: this.restored,
        reads: this.reads,
        retained: this.retained.length,
      };
    },
    async continuation() {
      const client = await TsStreamingRpcTarget.client.upsert({ name: this.name });
      return collect(
        await client.produce({ values: [30, 31, 32] }),
      );
    },
  },
  snapshot: {
    save() {
      return new TextEncoder().encode(
        JSON.stringify({ name: this.name, reads: this.reads }),
      );
    },
    load(bytes: Uint8Array): InputGcState {
      return {
        ...JSON.parse(new TextDecoder().decode(bytes)),
        restored: true,
        retained: [],
      };
    },
  },
});
