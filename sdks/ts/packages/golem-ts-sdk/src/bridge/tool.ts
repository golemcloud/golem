// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

import {
  ToolRpc,
  createStdin,
  createOutput,
  type ByteStreamFailure,
  type ByteStreamItem,
} from 'golem:tool/host@0.1.0';
import { withSignal } from 'wasm-rquickjs:import-abort';
import { Invocation as HostInvocation } from 'golem:agent/host@2.0.0';
import type { InvocationId } from '../invocationId';
import { Invocation } from './agent';
export { InvocationId } from '../invocationId';
export { ToolResultDecoder } from '../internal/tool/resultDecoder';
export type ToolError = import('golem:core/types@2.0.0').ToolError;
export type RpcError = import('golem:core/types@2.0.0').RpcError;
import {
  preflightWitTypedSchemaValue,
  typedSchemaValueFromWit,
  typedSchemaValueToWit,
  typedSchemaValueToWitAsync,
  type TypedSchemaValue,
} from '../internal/schema-model';
import { relinquishSchemaValueCapabilities } from '../schema/codec';
import type { ToolResultDecoder } from '../internal/tool/resultDecoder';
import { discardUnsentToolInput, withWireValueOwnership } from '../tool';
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
    SettledToolResult<Awaited<ReturnType<ToolRpc['invokeAndAwait']>>>
  >;
  cancel(): void;
}

export interface ToolClientTransport {
  accept?(
    commandPath: readonly string[],
    input: Parameters<ToolRpc['trigger']>[1],
    stdin: ToolInputStream | undefined,
    at: Parameters<ToolRpc['schedule']>[0] | undefined,
  ): Promise<HostInvocation>;
  getInvocation?(id: InvocationId): HostInvocation;
  start(
    commandPath: readonly string[],
    input: Parameters<ToolRpc['invokeAndAwait']>[1],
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
    getInvocation: (id) => HostInvocation.get(id.toWit()),
    async accept(commandPath, input, stdin, at) {
      let transferred = false;
      let endpoints: Awaited<ReturnType<typeof createStdin>> | undefined;
      try {
        rpc ??= reflected ? ToolRpc.create(toolName) : new ToolRpc(toolName);
        endpoints = stdin === undefined || at !== undefined ? undefined : await createStdin();
        if (endpoints) void pumpToolStdin(stdin!, endpoints[0], endpoints[2]);
        transferred = true;
        return at
          ? await rpc.schedule(at, [...commandPath], input)
          : await rpc.trigger([...commandPath], input, endpoints?.[1]);
      } finally {
        if (!transferred) {
          for (const endpoint of endpoints ?? []) {
            try {
              (endpoint as { [Symbol.dispose]?: () => void })[Symbol.dispose]?.();
            } catch {
              /* Release all unsent endpoints. */
            }
          }
          await discardUnsentToolInput(input);
        }
      }
    },
    start(commandPath, input, stdin, withStdout, withStderr) {
      rpc ??= reflected ? ToolRpc.create(toolName) : new ToolRpc(toolName);
      // The endpoints are host calls; the outputs and result wait for them. A cancel before
      // the invocation starts aborts the import directly, so the host is never called.
      const controller = new AbortController();
      let started = false;
      const invocation = startToolInvocation(
        rpc,
        [...commandPath],
        input,
        stdin,
        withStdout,
        withStderr,
        controller,
      );
      void invocation.then(
        () => {
          started = true;
        },
        () => {},
      );
      const deferred = deferredInvocation(invocation, withStdout, withStderr);
      return {
        ...deferred,
        cancel() {
          if (!started) controller.abort({ tag: 'cancelled', val: 'tool invocation cancelled' });
          deferred.cancel();
        },
      };
    },
  };
}

async function startToolInvocation(
  rpc: ToolRpc,
  commandPath: string[],
  input: Parameters<ToolRpc['invokeAndAwait']>[1],
  stdin: ToolInputStream | undefined,
  withStdout: boolean,
  withStderr: boolean,
  controller: AbortController,
): Promise<RawToolInvocation> {
  let inputEndpoints: Awaited<ReturnType<typeof createStdin>> | undefined;
  let stdoutEndpoints: Awaited<ReturnType<typeof createOutput>> | undefined;
  let stderrEndpoints: Awaited<ReturnType<typeof createOutput>> | undefined;
  try {
    inputEndpoints = stdin === undefined ? undefined : await createStdin();
    stdoutEndpoints = withStdout ? await createOutput() : undefined;
    stderrEndpoints = withStderr ? await createOutput() : undefined;
  } catch (error) {
    // Until the invocation takes them, the start owns the input and the endpoints it opened.
    for (const endpoint of [...(inputEndpoints ?? []), stdoutEndpoints?.[0]]) {
      try {
        (endpoint as { [Symbol.dispose]?: () => void } | undefined)?.[Symbol.dispose]?.();
      } catch {
        /* Release all unsent endpoints. */
      }
    }
    await discardUnsentToolInput(input);
    throw error;
  }
  const result = Promise.resolve().then(async () => {
    if (controller.signal.aborted) {
      for (const endpoint of [inputEndpoints?.[1], stdoutEndpoints?.[0], stderrEndpoints?.[0]]) {
        try {
          (endpoint as { [Symbol.dispose]?: () => void } | undefined)?.[Symbol.dispose]?.();
        } catch {
          /* Continue releasing unsent attachments. */
        }
      }
      return withWireValueOwnership(input, () => {
        throw controller.signal.reason;
      });
    }
    return withSignal(controller.signal, () =>
      rpc.invokeAndAwait(
        commandPath,
        input,
        inputEndpoints?.[1],
        stdoutEndpoints?.[0],
        stderrEndpoints?.[0],
      ),
    );
  });
  if (inputEndpoints) void pumpToolStdin(stdin!, inputEndpoints[0], inputEndpoints[2]);
  let detached = false;
  let delivered = false;
  let disposed = false;
  let unclaimed: Parameters<typeof withWireValueOwnership>[0] | undefined;
  let resolveDetachment!: () => void;
  const dispose = () => {
    if (disposed) return;
    disposed = true;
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
  const settledResult = ownToolResult(
    settleToolResult(result).then((outcome) => {
      const error =
        outcome.status === 'rejected' ? (outcome.reason as RpcError | undefined) : undefined;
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
      if (!disposed) controller.abort({ tag: 'cancelled', val: 'tool invocation cancelled' });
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
  accept?<T>(
    commandPath: readonly string[],
    input: TypedSchemaValue,
    stdin: ToolInputStream | undefined,
    at: Parameters<ToolRpc['schedule']>[0] | undefined,
    resultDecoder: ToolResultDecoder | undefined,
    decode: (result: ToolInvocationResult) => T,
    onError: (error: unknown) => never,
  ): Promise<Invocation<T>>;
  getInvocation?<T>(
    id: InvocationId,
    resultDecoder: ToolResultDecoder | undefined,
    decode: (result: ToolInvocationResult) => T,
    onError: (error: unknown) => never,
  ): Invocation<T>;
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
  const wrap = <T>(
    raw: HostInvocation,
    resultDecoder: ToolResultDecoder | undefined,
    decode: (result: ToolInvocationResult) => T,
    onError: (error: unknown) => never,
  ) =>
    Invocation.fromTool(
      raw,
      (terminal) => {
        if (terminal.tag === 'err') return onError(terminal.val);
        return decode({
          result: terminal.val === undefined ? undefined : typedSchemaValueFromWit(terminal.val),
        });
      },
      resultDecoder,
    );
  return {
    async accept(commandPath, input, stdin, at, resultDecoder, decode, onError) {
      if (!transport.accept) throw new Error('The transport does not support invocation handles');
      const encoded = await typedSchemaValueToWitAsync(input);
      try {
        return wrap(
          await transport.accept(commandPath, encoded, stdin, at),
          resultDecoder,
          decode,
          onError,
        );
      } catch (error) {
        return onError(error);
      }
    },
    getInvocation(id, resultDecoder, decode, onError) {
      if (!transport.getInvocation)
        throw new Error('The transport does not support invocation handles');
      try {
        return wrap(transport.getInvocation(id), resultDecoder, decode, onError);
      } catch (error) {
        return onError(error);
      }
    },
    start(commandPath, input, stdin, stdout, stderr) {
      let cancelled = false;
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
          const deferred = deferredInvocation(invocation, stdout, stderr);
          return {
            ...deferred,
            cancel() {
              cancelled = true;
              deferred.cancel();
            },
          };
        }
        return {
          settledResult: Promise.resolve({ status: 'rejected', reason }),
          cancel() {},
        };
      }

      function start(wireInput: Parameters<ToolClientTransport['start']>[1]) {
        if (cancelled) {
          void withWireValueOwnership(wireInput, () => {
            throw { tag: 'cancelled', val: 'tool invocation cancelled' };
          }).catch(() => {});
          return {
            settledResult: Promise.resolve({
              status: 'rejected' as const,
              reason: { tag: 'cancelled', val: 'tool invocation cancelled' },
            }),
            cancel() {},
          };
        }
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
  | { readonly tag: 'rpc'; readonly error: RpcError }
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
  if (!implementationObject(value) || typeof value.tag !== 'string') return false;
  if (value.tag === 'cancelled') return true;
  if (!hasOwn(value, 'val')) return false;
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
export function isRpcError(value: unknown): value is RpcError {
  if (!implementationObject(value) || typeof value.tag !== 'string') return false;
  switch (value.tag) {
    case 'cancelled':
    case 'conflict':
    case 'reentrant-call':
    case 'protocol-error':
    case 'denied':
    case 'not-found':
    case 'remote-internal-error':
    case 'resource-exhausted':
      return hasOwn(value, 'val') && typeof value.val === 'string';
    case 'remote-tool-error':
      return hasOwn(value, 'val') && isToolError(value.val);
    case 'remote-agent-error':
      if (!implementationObject(value.val) || !hasOwn(value.val, 'val')) return false;
      switch (value.val.tag) {
        case 'invalid-input':
        case 'invalid-method':
        case 'invalid-type':
        case 'invalid-agent-id':
          return typeof value.val.val === 'string';
        case 'custom-error':
          return isTypedSchemaValue(value.val.val);
        default:
          return false;
      }
    default:
      return false;
  }
}
export function splitToolRpcError<Declared>(
  error: RpcError,
  decodeCustomError: (name: string, payload: TypedSchemaValue) => Declared,
): ToolRuntimeError<Declared> {
  if (error.tag !== 'remote-tool-error' || error.val.tag !== 'custom-error')
    return { tag: 'rpc', error };
  return decodedToolError({
    tag: 'tool',
    error: decodeCustomError(error.val.val.name, typedSchemaValueFromWit(error.val.val.payload)),
  });
}
