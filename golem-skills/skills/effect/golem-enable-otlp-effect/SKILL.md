---
name: golem-enable-otlp-effect
description: "Enabling the built-in OpenTelemetry (OTLP) exporter for Effect-based Golem actors (agents). Use when exporting traces, logs, and metrics or adding Effect spans and structured log annotations."
---

# Enabling OpenTelemetry for an Effect Actor

The `golem-otlp-exporter` is a built-in Golem plugin that exports actor telemetry to an
OTLP-compatible collector over OTLP/HTTP. Enable the plugin in `golem.yaml`; do not add a
JavaScript OpenTelemetry exporter to the component.

`@golemcloud/effect-golem` automatically connects Effect's logger and tracer to the Golem host.
Consequently, normal `Effect.log*`, `Effect.withSpan`, and `Effect.annotateCurrentSpan` calls are
captured by the plugin without an application-provided logging or tracing Layer.

## Enable the Plugin

Add the plugin to the Effect component that should emit telemetry:

```yaml
components:
  my-app:service:
    plugins:
      - installationName: golem-otlp-exporter
        name: golem-otlp-exporter
        version: "1.5.8"
        parameters:
          endpoint: "http://localhost:4318"
          signals: "traces,logs,metrics"
```

### Plugin Parameters

| Parameter           | Required | Description                                                              |
| ------------------- | -------- | ------------------------------------------------------------------------ |
| `endpoint`          | Yes      | OTLP collector base URL, such as `http://localhost:4318`                 |
| `signals`           | No       | Comma-separated `traces`, `logs`, and/or `metrics`; defaults to `traces` |
| `headers`           | No       | Comma-separated `key=value` HTTP headers, such as `x-api-key=secret`     |
| `service-name-mode` | No       | `agent-id` (default) or `agent-type`                                     |

Deploy the updated application:

```shell
golem deploy --yes
```

New actors created from that component use the configured exporter. Existing plugin activation
can also be managed per actor with `golem actor activate-processor` and
`golem actor deactivate-processor`.

## Add Effect Spans and Logs

Use Effect v4 APIs rather than mechanically translating the TypeScript SDK's
`golem:api/context` span handles. `Effect.withSpan` scopes the host span around the Effect and
finishes it on success, failure, or interruption. Initial attributes belong in the `withSpan`
options; add attributes discovered during execution with `Effect.annotateCurrentSpan`.

```typescript
import { Effect, Schema } from "effect";
import { defineAgent, method } from "@golemcloud/effect-golem";

export const TracedAgent = defineAgent({
  name: "TracedAgent",
  mode: "durable",
  id: {
    instanceName: Schema.String,
  },
  methods: {
    doTracedWork: method({
      input: { taskName: Schema.String },
      success: Schema.String,
    }),
  },
}).implement({
  init: ({ instanceName }) => Effect.succeed(instanceName),
  methods: (instanceName) => ({
    doTracedWork: ({ taskName }) =>
      Effect.gen(function* () {
        yield* Effect.logInfo(`processing: ${taskName}`).pipe(
          Effect.annotateLogs({ instanceName, taskName }),
        );

        return "traced";
      }).pipe(
        Effect.withSpan("process-task", {
          attributes: { task: taskName },
        }),
      ),
  }),
});
```

Import the implemented actor module from `src/main.ts` so its top-level registration runs:

```typescript
import "./traced-agent.js";
```

When an attribute is only known after the span starts, annotate the current span inside its
scoped Effect:

```typescript
const processTask = Effect.gen(function* () {
  const queue = "priority";
  yield* Effect.annotateCurrentSpan({ queue, retryable: true });
  yield* Effect.logInfo("task accepted").pipe(Effect.annotateLogs({ queue }));
}).pipe(Effect.withSpan("process-task"));
```

The SDK converts Effect span attribute values to the string-valued attributes supported by
`golem:api/context@1.5.0`. Effect log annotations and log spans are rendered with the active host
trace and span IDs and emitted through `wasi:logging`; including `logs` in the plugin's `signals`
forwards them to the collector.

## What Gets Exported

### Traces

Golem creates invocation and host-operation spans automatically. The Effect SDK chains
`Effect.withSpan` spans under the invocation's host span, and Golem propagates trace context for
supported inbound HTTP and RPC paths. Failed scoped Effects mark their host spans as errors.

### Logs

Use Effect's logging APIs inside handlers:

```typescript
const logRequest = Effect.gen(function* () {
  yield* Effect.logInfo("request received");
  yield* Effect.logDebug("cache lookup").pipe(
    Effect.annotateLogs({ cacheKey: "item-42" }),
    Effect.withLogSpan("lookup"),
  );
});
```

Prefer these over the lower-level `Logging.log(...)` SDK API so log annotations and Effect log
spans are retained.

### Metrics

When `metrics` is included in `signals`, the exporter sends Golem runtime metrics including:

| Metric                           | Type    | Description                       |
| -------------------------------- | ------- | --------------------------------- |
| `golem.invocation.count`         | Counter | Actor method invocations          |
| `golem.invocation.duration_ns`   | Counter | Invocation duration               |
| `golem.invocation.fuel_consumed` | Counter | Fuel consumed by invocations      |
| `golem.invocation.pending_count` | Counter | Queued invocation requests, not current queue depth |
| `golem.host_call.count`          | Counter | Internal host calls               |
| `golem.log.count`                | Counter | Emitted log entries               |
| `golem.memory.initial_bytes`     | Gauge   | Initially allocated memory        |
| `golem.memory.total_bytes`       | Gauge   | Total allocated memory            |
| `golem.memory.growth_bytes`      | Counter | Memory growth since start         |
| `golem.component.size_bytes`     | Gauge   | Component size                    |
| `golem.error.count`              | Counter | Recorded errors                   |
| `golem.interruption.count`       | Counter | Interrupt requests                |
| `golem.exit.count`               | Counter | Process exit signals              |
| `golem.restart.count`            | Counter | Fresh state creations             |
| `golem.resources.created`        | Counter | Internal resources created        |
| `golem.resources.dropped`        | Counter | Internal resources dropped        |
| `golem.resources.active`         | Gauge   | Active internal resources         |
| `golem.update.success_count`     | Counter | Successful updates                |
| `golem.update.failure_count`     | Counter | Failed updates                    |
| `golem.transaction.committed`    | Counter | Committed remote transactions     |
| `golem.transaction.rolled_back`  | Counter | Rolled-back remote transactions   |
| `golem.snapshot.size_bytes`      | Counter | Snapshot size                     |
| `golem.oplog_processor.lag`      | Gauge   | Oplog processor delivery lag      |

Metrics include `service.name`, `golem.agent.id` (the actor ID, a UUID), `golem.agent.type`
(when the actor has a type), and `golem.component.version` attributes.

These are emitted OTLP names. A collector or Prometheus backend can normalize dots to underscores
and add suffixes; use the backend's observed names when writing queries, not as the exporter contract.

## Export Semantics

- Durable `Start`, `End`, and `Cancelled` metadata drives span lifecycle. Long-lived spans retain their origin trace across invocations; failed or retrying attempts do not prematurely close the logical span. Logs use their recorded trace context.
- Stream summaries use bounded event/outcome metric labels and aggregate item counts; they do not emit a span per item. Active resource and memory values are gauges, and metric labels avoid resource IDs and payload values.
- In `agent-id` service-name mode, `service.name` is the actor ID. In `agent-type` mode it is the actor type name, which excludes constructor parameters; `golem.agent.id` still identifies the actor.
- Collector export is best effort. Accepted source state advances when a send fails, and traces, logs, and metrics are still attempted independently. Exactly-once plugin batch delivery is not exactly-once collector delivery.
- Fork/revert cannot retract telemetry already accepted by a collector. Source deletion does not provide a terminal signal, so no successful close is invented. Switching plugin instances can lose open-span state; continuity is deferred to GOL-667.

## Local Observability Stack

The Golem repository includes an OTLP Collector, Jaeger, Prometheus, Loki, and Grafana setup:

```shell
docker compose -f docker-examples/otlp-collector/docker-compose.yml up -d
```

It exposes OTLP/HTTP on port 4318, Jaeger on port 16686, Prometheus on port 9090, and Grafana on
port 3000. Point the plugin's `endpoint` at `http://localhost:4318`.

## Per-Environment Configuration

Use an environment preset when collector configuration differs by environment. The reserved
`app-env:production` name applies only to the `production` environment and does not become the
default custom preset for local deployments:

```yaml
components:
  my-app:service:
    plugins:
      - installationName: golem-otlp-exporter
        name: golem-otlp-exporter
        version: "1.5.8"
        parameters:
          endpoint: "http://localhost:4318"
          signals: "traces,logs,metrics"
    presets:
      app-env:production:
        pluginsMergeMode: replace
        plugins:
          - installationName: golem-otlp-exporter
            name: golem-otlp-exporter
            version: "1.5.8"
            parameters:
              endpoint: "https://otel.prod.example.com:4318"
              headers: "x-api-key={{ OTLP_API_KEY }}"
              signals: "traces,logs,metrics"
```

## Key Constraints

- Keep OTLP exporter setup in `golem.yaml`; `@golemcloud/effect-golem` has no OTLP or plugin
  installation helper.
- Use `Effect.withSpan` and `Effect.annotateCurrentSpan`; there is no public
  `Tracing.startSpan(...)` wrapper.
- Use `Effect.logInfo`, `Effect.logDebug`, and `Effect.annotateLogs`; do not invent
  `Logging.info(...)` or another SDK logger.
- Do not manually finish an Effect span. Its scoped lifetime is managed by `Effect.withSpan`.
- Do not provide `Logging.layer` or `Tracing.layer` in an actor. The SDK dispatcher installs both.
- Do not add `@effect/opentelemetry`, a Node OpenTelemetry SDK, or a second OTLP exporter inside
  the QuickJS WebAssembly component.
- Keep the generated `effect` and `@golemcloud/effect-golem` versions aligned, and do not edit
  files under `golem-temp/`.
