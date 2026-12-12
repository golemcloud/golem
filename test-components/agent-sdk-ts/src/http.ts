import { z } from "zod";
import { writeFileSync } from "node:fs";
import {
  defineAgent,
  method,
  http,
  s,
  KeyValue,
  Result,
  createWebhook,
  type InvocationContext,
} from "@golemcloud/golem-ts-sdk";

// Response schemas for comprehensive HTTP method testing
const ResourceUpdate = z.object({
  name: z.string().optional(),
  description: z.string().optional(),
  enabled: z.boolean().optional(),
});

const ResourceResponse = z.object({
  id: z.string(),
  updated: z.boolean(),
  method: z.string(),
});

function queryEcho(
  values: number[] | undefined,
  labels: Map<number, boolean> | undefined,
): string[] {
  return [
    `values:${values === undefined ? "none" : values.join(",")}`,
    `labels:${
      labels === undefined
        ? "none"
        : [...labels]
            .sort(([a], [b]) => a - b)
            .map(([k, v]) => `${k}=${v}`)
            .join(",")
    }`,
  ];
}

export const HttpAgent = defineAgent({
  name: "HttpAgent",
  id: { agentName: z.string() },
  http: http.mount("/http-agents/{agentName}", {
    exposeFiles: [{ route: "/query-file", path: "/query.txt" }],
  }),
  methods: {
    queryValues: method({
      input: {
        values: z.array(z.number().int().nonnegative()),
        item: z.string(),
        search: z.string(),
        trace: z.string(),
        labels: KeyValue(z.boolean(), { keySchema: s.u32() }),
      },
      returns: z.array(z.string()),
      http: http.get("/query/{item}?q={search}", {
        headers: { "x-request-id": "trace" } as const,
      }),
    }),
    queryExplicit: method({
      input: {
        values: z.array(z.number().int().nonnegative()),
        labels: KeyValue(z.boolean(), { keySchema: s.u32() }),
      },
      returns: z.array(z.string()),
      http: http.post("/query-explicit?values={values}&labels={labels}"),
    }),
    queryOptional: method({
      input: {
        values: s.option(z.array(z.number().int().nonnegative())),
        labels: s.option(KeyValue(z.boolean(), { keySchema: s.u32() })),
      },
      returns: z.array(z.string()),
      http: http.get("/query-optional"),
    }),
    queryScalar: method({
      input: { value: s.u32() },
      returns: s.u32(),
      http: [http.head("/query-head"), http.del("/query-delete")],
    }),
    queryBody: method({
      input: {
        values: z.array(z.number().int().nonnegative()),
        labels: KeyValue(z.boolean(), { keySchema: s.u32() }),
      },
      returns: z.array(z.string()),
      http: http.post("/query-body"),
    }),
    stringPathVar: method({
      input: { pathVar: z.string() },
      returns: z.object({ value: z.string() }),
      http: http.get("/string-path-var/{pathVar}"),
    }),

    multiPathVars: method({
      input: { first: z.string(), second: z.string() },
      returns: z.object({ joined: z.string() }),
      http: http.get("/multi-path-vars/{first}/{second}"),
    }),

    remainingPath: method({
      input: { tail: z.string() },
      returns: z.object({ tail: z.string() }),
      http: http.get("/rest/{*tail}"),
    }),

    pathAndQuery: method({
      input: { itemId: z.string(), limit: z.number() },
      returns: z.object({ id: z.string(), limit: z.number() }),
      http: http.get("/path-and-query/{itemId}?limit={limit}"),
    }),

    pathAndHeader: method({
      input: { resourceId: z.string(), requestId: z.string() },
      returns: z.object({ resourceId: z.string(), requestId: z.string() }),
      http: http.get("/path-and-header/{resourceId}", {
        headers: { "x-request-id": "requestId" } as const,
      }),
    }),

    jsonBody: method({
      input: { id: z.string(), name: z.string(), count: z.number() },
      returns: z.object({ ok: z.boolean() }),
      http: http.post("/json-body/{id}"),
    }),

    unrestrictedUnstructuredBinary: method({
      input: { bucket: z.string(), payload: s.unstructuredBinary() },
      returns: z.number(),
      http: http.post("/unrestricted-unstructured-binary/{bucket}"),
    }),

    restrictedUnstructuredBinary: method({
      input: {
        bucket: z.string(),
        payload: s.unstructuredBinary({ mimeTypes: ["image/gif"] }),
      },
      returns: z.number(),
      http: http.post("/restricted-unstructured-binary/{bucket}"),
    }),

    noContent: method({
      input: {},
      returns: z.void(),
      http: http.get("/resp/no-content"),
    }),

    jsonResponse: method({
      input: {},
      returns: z.object({ value: z.string() }),
      http: http.get("/resp/json"),
    }),

    optionalResponse: method({
      input: { found: z.boolean() },
      returns: z.object({ value: z.string() }).optional(),
      http: http.get("/resp/optional/{found}"),
    }),

    resultOkOrErr: method({
      input: { ok: z.boolean() },
      returns: s.result(
        z.object({ value: z.string() }),
        z.object({ error: z.string() }),
      ),
      http: http.get("/resp/result-json-json/{ok}"),
    }),

    resultVoidErr: method({
      input: {},
      returns: s.result(z.void(), z.object({ error: z.string() })),
      http: http.post("/resp/result-void-json"),
    }),

    resultJsonVoid: method({
      input: {},
      returns: s.result(z.object({ value: z.string() }), z.void()),
      http: http.get("/resp/result-json-void"),
    }),

    binaryResponse: method({
      input: {},
      returns: s.unstructuredBinary(),
      http: http.get("/resp/binary"),
    }),

    patchResource: method({
      input: { id: z.string(), update: ResourceUpdate },
      returns: ResourceResponse,
      http: http.patch("/resource/{id}"),
    }),

    patchPartial: method({
      input: { id: z.string() },
      returns: ResourceResponse,
      http: http.patch("/resource/{id}/partial"),
    }),
  },
});

export const HttpAgentImpl = HttpAgent.implement({
  init: ({ id }) => {
    writeFileSync("/query.txt", "query file");
    return { agentName: id.agentName };
  },
  methods: {
    queryValues({ values, item, search, trace, labels }) {
      return [item, search, trace, ...queryEcho(values, labels)];
    },
    queryExplicit({ values, labels }) {
      return queryEcho(values, labels);
    },
    queryOptional({ values, labels }) {
      return queryEcho(values, labels);
    },
    queryScalar({ value }) {
      return value;
    },
    queryBody({ values, labels }) {
      return queryEcho(values, labels);
    },
    stringPathVar({ pathVar }) {
      return { value: pathVar };
    },
    multiPathVars({ first, second }) {
      return { joined: `${first}:${second}` };
    },
    remainingPath({ tail }) {
      return { tail };
    },
    pathAndQuery({ itemId, limit }) {
      return { id: itemId, limit };
    },
    pathAndHeader({ resourceId, requestId }) {
      return { resourceId, requestId };
    },
    jsonBody({ id, name, count }) {
      return { ok: true };
    },
    unrestrictedUnstructuredBinary({ bucket, payload }) {
      if (payload.tag === "url") {
        return -1;
      } else {
        return payload.val.byteLength;
      }
    },
    restrictedUnstructuredBinary({ bucket, payload }) {
      if (payload.tag === "url") {
        return -1;
      } else {
        return payload.val.byteLength;
      }
    },
    noContent() {},
    jsonResponse() {
      return { value: "ok" };
    },
    optionalResponse({ found }) {
      return found ? { value: "yes" } : undefined;
    },
    resultOkOrErr({ ok }) {
      return ok ? Result.ok({ value: "ok" }) : Result.err({ error: "boom" });
    },
    resultVoidErr() {
      return Result.err({ error: "fail" });
    },
    resultJsonVoid() {
      return Result.ok({ value: "ok" });
    },
    binaryResponse() {
      return {
        tag: "inline" as const,
        val: new Uint8Array([1, 2, 3, 4]),
        mimeType: "application/octet-stream",
      };
    },
    patchResource({ id, update }) {
      return {
        id: id,
        updated: true,
        method: "PATCH",
      };
    },
    patchPartial({ id }) {
      return {
        id: id,
        updated: true,
        method: "PATCH",
      };
    },
  },
});

export const CorsAgent = defineAgent({
  name: "CorsAgent",
  id: { agentName: z.string() },
  http: http.mount("/cors-agents/{agentName}", {
    cors: ["https://mount.example.com"],
  }),
  methods: {
    // GET endpoint adds additional CORS on top of mount
    wildcard: method({
      input: {},
      returns: z.object({ ok: z.boolean() }),
      http: http.get("/wildcard", { cors: ["*"] }), // union with mount CORS
    }),

    // GET endpoint inherits mount CORS if empty
    inherited: method({
      input: {},
      returns: z.object({ ok: z.boolean() }),
      http: http.get("/inherited"),
    }),

    // POST endpoint requiring preflight
    preflight: method({
      input: { body: z.object({ name: z.string() }) },
      returns: z.object({ received: z.string() }),
      http: http.post("/preflight-required", {
        cors: ["https://app.example.com"],
      }),
    }),
  },
});

export const CorsAgentImpl = CorsAgent.implement({
  init: ({ id }) => ({ agentName: id.agentName }),
  methods: {
    wildcard() {
      return { ok: true };
    },
    inherited() {
      return { ok: true };
    },
    preflight({ body }) {
      return { received: body.name };
    },
  },
});

// PrincipalAgent — reports who called. Each handler reads the caller from the
// invocation context (its second argument); the context is not part of the
// method input, so it consumes no wire field and is NOT bound from the HTTP
// path/query/header. The result carries the kind of the original principal and
// its `PrincipalRef` (absent for an anonymous caller) as plain data.
// Exercised by `custom_api/agent_http_principal_ts.rs`.
const CallerReport = z.object({
  kind: z.string(),
  ref: s.option(s.principalRef()),
});

export const PrincipalAgent = defineAgent({
  name: "PrincipalAgent",
  id: { agentName: z.string() },
  http: http.mount("/principal-agent/{agentName}"),
  methods: {
    // only the caller
    echoPrincipal: method({
      input: {},
      returns: z.object({ value: CallerReport }),
      http: http.get("/echo-principal"),
    }),

    // The caller alongside foo / bar bound from the path
    echoPrincipal2: method({
      input: { foo: z.string(), bar: z.number() },
      returns: z.object({
        value: CallerReport,
        foo: z.string(),
        bar: z.number(),
      }),
      http: http.get("/echo-principal-mid/{foo}/{bar}"),
    }),

    echoPrincipal3: method({
      input: { foo: z.string(), bar: z.number() },
      returns: z.object({
        value: CallerReport,
        foo: z.string(),
        bar: z.number(),
      }),
      http: http.get("/echo-principal-last/{foo}/{bar}"),
    }),

    authedPrincipal: method({
      input: {},
      returns: z.object({ value: CallerReport }),
      http: http.get("/authed-principal", { auth: true }),
    }),
    authedReadonly: method({
      input: {},
      returns: z.string(),
      readOnly: true,
      http: http.get("/authed-readonly", { auth: true }),
    }),
    authedReadonlyPrincipal: method({
      input: {},
      returns: z.object({ value: CallerReport }),
      readOnly: true,
      http: http.get("/authed-readonly-principal", { auth: true }),
    }),

    // Writes that count their runs, so a retry with the same `Idempotency-Key` shows
    // whether the call ran again: for a signed-in caller, and for an anonymous one.
    authedIncrement: method({
      input: {},
      returns: z.number(),
      http: http.post("/authed-increment", { auth: true }),
    }),
    increment: method({
      input: {},
      returns: z.number(),
      http: http.post("/increment"),
    }),
  },
});

const callerReport = (ctx: InvocationContext) => ({
  kind: ctx.caller.original.kind,
  ref: ctx.caller.original.ref,
});

export const PrincipalAgentImpl = PrincipalAgent.implement({
  init: ({ id }) => ({ agentName: id.agentName, count: 0 }),
  methods: {
    echoPrincipal(_input, ctx) {
      return { value: callerReport(ctx) };
    },
    echoPrincipal2({ foo, bar }, ctx) {
      return { value: callerReport(ctx), foo, bar };
    },
    echoPrincipal3({ foo, bar }, ctx) {
      return { value: callerReport(ctx), foo, bar };
    },
    authedPrincipal(_input, ctx) {
      return { value: callerReport(ctx) };
    },
    authedReadonly() {
      return this.agentName;
    },
    authedReadonlyPrincipal(_input, ctx) {
      return { value: callerReport(ctx) };
    },
    authedIncrement() {
      this.count += 1;
      return this.count;
    },
    increment() {
      this.count += 1;
      return this.count;
    },
  },
});

export const WebhookAgent = defineAgent({
  name: "WebhookAgent",
  id: { agentName: z.string() },
  http: http.mount("/webhook-agents/{agentName}", {
    webhookSuffix: "/webhook-agent",
  }),
  methods: {
    setTestServerUrl: method({
      input: { testServerUrl: z.string() },
      returns: z.void(),
      http: http.post("/set-test-server-url"),
    }),

    // Webhook callback dance
    testWebhook: method({
      input: {},
      returns: z.object({ payloadLength: z.number() }),
      http: http.post("/test-webhook"),
    }),
  },
});

export const WebhookAgentImpl = WebhookAgent.implement({
  init: () => ({ testServerUrl: "" }),
  methods: {
    setTestServerUrl({ testServerUrl }) {
      this.testServerUrl = testServerUrl;
    },
    async testWebhook() {
      const webhook = createWebhook();
      await fetch(this.testServerUrl!, {
        method: "POST",
        headers: {
          Accept: "application/json",
          "Content-Type": "application/json",
        },
        body: JSON.stringify({ webhookUrl: await webhook.getUrl() }),
      });

      const data = await webhook;

      return { payloadLength: data.bytes().byteLength };
    },
  },
});
