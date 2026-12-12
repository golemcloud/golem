// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

import {
  ToolRpc,
  createStdin,
  createOutput,
  type ByteStreamFailure,
  type ByteStreamItem,
  type FutureInvokeResult,
} from 'golem:tool/host@0.1.0';
export type ToolError = import('golem:core/types@2.0.0').ToolError;
export type ToolRpcError = import('golem:core/types@2.0.0').ToolRpcError;
import {
  preflightWitTypedSchemaValue,
  typedSchemaValueFromWit,
  typedSchemaValueToWit,
  typedSchemaValueToWitAsync,
  type TypedSchemaValue,
} from '../internal/schema-model';
import { relinquishSchemaValueCapabilities } from '../schema/codec';
import { withWireValueOwnership } from '../tool';
import {
  decodedToolError,
  deferredToolResult,
  mapSettledToolResult,
  ownToolResult,
  settleToolResult,
  toolStreamFailureFromError,
  type SettledToolResult,
  type ToolInputStream,
  type ToolResultObserver,
} from '../internal/tool/startedToolInvocation';

export type { CollectedToolInvocation } from '../internal/tool/startedToolInvocation';

export {
  mapSettledToolResult,
  resultFromSettledToolResult,
  settleToolResult,
  startedToolInvocation,
  ToolStreamError,
  type SettledToolResult,
  type StartedToolInvocation,
  type ToolInputStream,
} from '../internal/tool/startedToolInvocation';

export interface ToolInvocationResult {
  readonly result?: TypedSchemaValue;
}

export interface RawToolInvocation {
  readonly stdout?: AsyncIterable<ByteStreamItem>;
  readonly stderr?: AsyncIterable<ByteStreamItem>;
  readonly settledResult: Promise<
    SettledToolResult<Awaited<ReturnType<FutureInvokeResult['get']>>>
  >;
  cancel(): void;
}

export interface ToolClientTransport {
  start(
    commandPath: readonly string[],
    input: Parameters<ToolRpc['asyncInvokeAndAwait']>[1],
    stdin: ToolInputStream | undefined,
    stdout: boolean,
    stderr: boolean,
  ): RawToolInvocation;
}

export function createToolClientTransport(
  toolName: string,
  reflected = false,
): ToolClientTransport {
  let rpc: ToolRpc | undefined;
  return {
    start(commandPath, input, stdin, withStdout, withStderr) {
      rpc ??= reflected ? ToolRpc.create(toolName) : new ToolRpc(toolName);
      // The endpoints and admission are host calls; the outputs and result wait for them.
      return deferredInvocation(
        startToolInvocation(rpc, [...commandPath], input, stdin, withStdout, withStderr),
        withStdout,
        withStderr,
      );
    },
  };
}

async function startToolInvocation(
  rpc: ToolRpc,
  commandPath: string[],
  input: Parameters<ToolRpc['asyncInvokeAndAwait']>[1],
  stdin: ToolInputStream | undefined,
  withStdout: boolean,
  withStderr: boolean,
): Promise<RawToolInvocation> {
  const inputEndpoints = stdin === undefined ? undefined : await createStdin();
  const stdoutEndpoints = withStdout ? await createOutput() : undefined;
  const stderrEndpoints = withStderr ? await createOutput() : undefined;
  const future = await rpc.asyncInvokeAndAwait(
    commandPath,
    input,
    inputEndpoints?.[1],
    stdoutEndpoints?.[0],
    stderrEndpoints?.[0],
  );
  if (inputEndpoints) void pumpToolStdin(stdin!, inputEndpoints[0], inputEndpoints[2]);
  let detached = false;
  let delivered = false;
  let disposed = false;
  let unclaimed: Parameters<typeof withWireValueOwnership>[0] | undefined;
  let resolveDetachment!: () => void;
  const dispose = () => {
    if (disposed) return;
    disposed = true;
    try {
      (future as { [Symbol.dispose]?: () => void })[Symbol.dispose]?.();
    } catch {
      // Preserve the result terminal while releasing its observer.
    }
  };
  const releaseTerminal = () => {
    if (delivered) return;
    const value = unclaimed;
    unclaimed = undefined;
    if (value !== undefined) {
      // The wire ownership seam closes streams and disposes every capability,
      // including endpoints a typed decoder has not reached.
      void Promise.resolve()
        .then(() =>
          withWireValueOwnership(value, () => {
            throw new Error('tool result observer is detached');
          }),
        )
        .catch(() => {});
    }
  };
  const observer: ToolResultObserver = {
    get detached() {
      return detached;
    },
    detachment: new Promise<void>((resolve) => {
      resolveDetachment = resolve;
    }),
    delivered() {
      delivered = true;
      unclaimed = undefined;
    },
    discard: releaseTerminal,
    detach() {
      if (detached) return;
      detached = true;
      resolveDetachment();
      releaseTerminal();
    },
  };
  let result: Promise<Awaited<ReturnType<FutureInvokeResult['get']>>>;
  try {
    result = future.get();
  } catch (reason) {
    result = Promise.reject(reason);
  }
  const settledResult = ownToolResult(
    settleToolResult(result).then((outcome) => {
      const error =
        outcome.status === 'rejected' ? (outcome.reason as ToolRpcError | undefined) : undefined;
      const value =
        outcome.status === 'fulfilled'
          ? outcome.value.result
          : error?.tag === 'remote-tool-error' && error.val?.tag === 'custom-error'
            ? error.val.val?.payload
            : undefined;
      if (value !== undefined) {
        // Lifting clears owned wire nodes. Retain endpoint identities until
        // the public result is delivered, not merely until a mapper lifts it.
        unclaimed = {
          ...value,
          value: {
            ...value.value,
            valueNodes: value.value.valueNodes.map((node) => ({ ...node })),
          },
        };
      }
      if (detached) releaseTerminal();
      dispose();
      return outcome;
    }),
    observer,
  );
  return {
    stdout: stdoutEndpoints?.[1],
    stderr: stderrEndpoints?.[1],
    settledResult,
    cancel: () => {
      if (!disposed) future.cancel();
    },
  };
}

async function pumpToolStdin(
  source: ToolInputStream,
  writer: Awaited<ReturnType<typeof createStdin>>[0],
  closed: Awaited<ReturnType<typeof createStdin>>[2],
): Promise<void> {
  let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
  try {
    reader = source.getReader();
    const closure = closed.wait().then(() => ({ tag: 'closed' }) as const);
    while (true) {
      const next = await Promise.race([
        reader.read().then((value) => ({ tag: 'next', value }) as const),
        closure,
      ]);
      if (next.tag === 'closed') {
        await reader.cancel();
        return;
      }
      if (next.value.done) {
        await writer.finish();
        return;
      }
      if (!(next.value.value instanceof Uint8Array)) {
        throw new TypeError('tool stdin yielded a non-byte chunk');
      }
      if (next.value.value.byteLength === 0) {
        continue;
      }
      await writer.write(next.value.value);
    }
  } catch (error) {
    const reason: ByteStreamFailure = toolStreamFailureFromError(error);
    try {
      await writer.fail(reason);
    } catch {
      // The consumer may have selected the terminal while the source failed.
    }
    try {
      await reader?.cancel(error);
    } catch {
      // Source cancellation is best-effort after the attachment has failed.
    }
  } finally {
    reader?.releaseLock();
  }
}

export interface ToolClientRuntime {
  start(
    commandPath: readonly string[],
    input: TypedSchemaValue,
    stdin: ToolInputStream | undefined,
    stdout: boolean,
    stderr: boolean,
  ): {
    stdout?: AsyncIterable<ByteStreamItem>;
    stderr?: AsyncIterable<ByteStreamItem>;
    settledResult: Promise<SettledToolResult<ToolInvocationResult>>;
    cancel(): void;
  };
}

export function createToolClientRuntime(
  toolName: string,
  transport: ToolClientTransport = createToolClientTransport(toolName),
): ToolClientRuntime {
  return {
    start(commandPath, input, stdin, stdout, stderr) {
      try {
        return start(typedSchemaValueToWit(input));
      } catch (reason) {
        if (requiresAsyncSchemaStreamEncoding(reason)) {
          const invocation = typedSchemaValueToWitAsync(input)
            .then(start)
            .catch((reason) => {
              relinquishSchemaValueCapabilities(input.value);
              return {
                settledResult: Promise.resolve({ status: 'rejected' as const, reason }),
                cancel() {},
              };
            });
          return deferredInvocation(invocation, stdout, stderr);
        }
        return {
          settledResult: Promise.resolve({ status: 'rejected', reason }),
          cancel() {},
        };
      }

      function start(wireInput: Parameters<ToolClientTransport['start']>[1]) {
        let invocation: RawToolInvocation;
        try {
          invocation = transport.start(commandPath, wireInput, stdin, stdout, stderr);
        } catch (reason) {
          return {
            settledResult: Promise.resolve({ status: 'rejected' as const, reason }),
            cancel() {},
          };
        }
        return {
          stdout: invocation.stdout,
          stderr: invocation.stderr,
          settledResult: mapSettledToolResult(invocation.settledResult, (value) => ({
            result: value.result === undefined ? undefined : typedSchemaValueFromWit(value.result),
          })),
          cancel: () => invocation.cancel(),
        };
      }
    },
  };
}

interface DeferredToolInvocation<Result> {
  stdout?: AsyncIterable<ByteStreamItem>;
  stderr?: AsyncIterable<ByteStreamItem>;
  settledResult: Promise<SettledToolResult<Result>>;
  cancel(): void;
}

function deferredInvocation<Result>(
  invocation: Promise<DeferredToolInvocation<Result>>,
  hasStdout: boolean,
  hasStderr: boolean,
): DeferredToolInvocation<Result> {
  let cancelled = false;
  let started: DeferredToolInvocation<Result> | undefined;
  void invocation.then(
    (value) => {
      started = value;
      if (cancelled) value.cancel();
    },
    () => {},
  );
  return {
    stdout: hasStdout ? deferredOutput(invocation, 'stdout') : undefined,
    stderr: hasStderr ? deferredOutput(invocation, 'stderr') : undefined,
    settledResult: deferredToolResult(invocation),
    cancel() {
      if (started) started.cancel();
      else cancelled = true;
    },
  };
}

function deferredOutput(
  invocation: Promise<DeferredToolInvocation<unknown>>,
  channel: 'stdout' | 'stderr',
): AsyncIterable<ByteStreamItem> {
  return {
    async *[Symbol.asyncIterator]() {
      const output = (await invocation)[channel];
      if (!output) throw new TypeError(`required ${channel} stream is missing`);
      yield* output;
    },
  };
}

function requiresAsyncSchemaStreamEncoding(error: unknown): boolean {
  return (
    error instanceof Error &&
    error.message.includes('native schema value streams require asynchronous encoding')
  );
}

export type ToolRuntimeError<Declared> =
  | { readonly tag: 'rpc'; readonly error: ToolRpcError }
  | { readonly tag: 'tool'; readonly error: Declared };

function implementationObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}
function hasOwn(value: object, key: PropertyKey): boolean {
  return Object.prototype.hasOwnProperty.call(value, key);
}
function isDenseStringList(value: unknown): value is string[] {
  if (!Array.isArray(value)) return false;
  for (let i = 0; i < value.length; i++)
    if (!(i in value) || typeof value[i] !== 'string') return false;
  return true;
}
function isTypedSchemaValue(value: unknown): boolean {
  try {
    preflightWitTypedSchemaValue(value as Parameters<typeof preflightWitTypedSchemaValue>[0]);
    return true;
  } catch {
    return false;
  }
}
function isToolError(value: unknown): value is ToolError {
  if (!implementationObject(value) || typeof value.tag !== 'string' || !hasOwn(value, 'val'))
    return false;
  switch (value.tag) {
    case 'invalid-tool-name':
    case 'invalid-input':
    case 'constraint-violation':
    case 'invalid-result':
      return typeof value.val === 'string';
    case 'invalid-command-path':
      return isDenseStringList(value.val);
    case 'custom-error':
      return (
        implementationObject(value.val) &&
        typeof value.val.name === 'string' &&
        isTypedSchemaValue(value.val.payload)
      );
    default:
      return false;
  }
}
export function isRpcError(value: unknown): value is ToolRpcError {
  if (!implementationObject(value) || typeof value.tag !== 'string') return false;
  switch (value.tag) {
    case 'cancelled':
      return true;
    case 'protocol-error':
    case 'denied':
    case 'not-found':
    case 'remote-internal-error':
    case 'resource-exhausted':
      return hasOwn(value, 'val') && typeof value.val === 'string';
    case 'remote-tool-error':
      return hasOwn(value, 'val') && isToolError(value.val);
    default:
      return false;
  }
}
export function splitToolRpcError<Declared>(
  error: ToolRpcError,
  decodeCustomError: (name: string, payload: TypedSchemaValue) => Declared,
): ToolRuntimeError<Declared> {
  if (error.tag !== 'remote-tool-error' || error.val.tag !== 'custom-error')
    return { tag: 'rpc', error };
  return decodedToolError({
    tag: 'tool',
    error: decodeCustomError(error.val.val.name, typedSchemaValueFromWit(error.val.val.payload)),
  });
}
