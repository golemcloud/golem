/**
 * Interface the runtime exposes to agents and tools for discovering and
 * invoking ambient tools — tools registered by other components in the
 * same Golem environment.
 * Mirrors the structure of `golem:agent/host`, but keyed on tool name
 * (rather than agent-id), and without the agent-instance constructor
 * step (tools are stateless invocables).
 */
declare module 'golem:tool/host@0.1.0' {
  import * as golemAgent200Host from 'golem:agent/host@2.0.0';
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  import * as golemTool010Common from 'golem:tool/common@0.1.0';
  import * as golemTool010Streams from 'golem:tool/streams@0.1.0';
  import * as wasiClocks030SystemClock from 'wasi:clocks/system-clock@0.3.0';
  /**
   * Returns every tool **the calling agent has access to** in
   * the current environment, per the manifest's per-env and
   * per-agent binding rules (§5.6 / §6.4.3). The set returned
   * is exactly the set the calling agent could `tool-rpc.invoke-and-await`
   * against; tools the calling agent has no binding for are
   * excluded. Mirrors the *function shape* of
   * `golem:agent/host`'s `get-all-agent-types`, with the
   * addition of per-caller access filtering. Order is
   * unspecified; callers that
   * want a stable ordering should sort by
   * `lookup-name`.
   */
  export function getAllTools(): Promise<RegisteredTool[]>;
  /**
   * Returns the registered tool with the given name iff the
   * calling agent has access to it (per the same per-env and
   * per-agent binding rules as `get-all-tools`). Returns `none`
   * either if the tool is not registered or if the calling agent
   * has no binding for it; the two cases are not distinguished.
   */
  export function getTool(name: string): Promise<RegisteredTool | undefined>;
  /**
   * Creates caller stdin endpoints. The writer and closure watcher remain
   * with the caller; the source is moved into one invocation. Before passing
   * the source to `invoke-and-await`, either select a writer terminal or drive
   * the writer concurrently with the invocation. An open source is valid
   * while a concurrent producer can make progress; writing only after the
   * synchronous invocation returns can deadlock. SDK convenience adapters
   * must start their producer pump before awaiting the invocation terminal.
   */
  export function createStdin(): Promise<[ToolStdinWriter, ToolStdin, ToolStdinClosed]>;
  /**
   * Transfers an SDK-native input stream across the component boundary and
   * pumps it into a directional stdin attachment. This is equivalent to
   * `create-stdin` plus a caller-owned pump, but also supports non-numeric
   * stream items that cannot rendezvous within one Component Model task.
   */
  export function createStdinFromStream(source: AsyncIterable<ByteStreamItem>): ToolStdin;
  /**
   * Creates the output target and caller-readable stream before invocation.
   * Dropping the reader cancels only this attachment's consumer role.
   */
  export function createOutput(): Promise<[ToolOutput, AsyncIterable<ByteStreamItem>]>;
  export class ToolStdinWriter {
    /**
     * @throws StreamWriteError
     */
    write(bytes: Uint8Array): Promise<void>;
    /**
     * @throws StreamWriteError
     */
    finish(): Promise<void>;
    /**
     * @throws StreamWriteError
     */
    fail(reason: ByteStreamFailure): Promise<void>;
  }
  export class ToolStdin {
  }
  export class ToolStdinClosed {
    wait(): Promise<ByteStreamCloseCause>;
  }
  export class ToolOutput {
  }
  export class ToolRpc {
    /**
     * Binds an ordinary tool client to its configured tool name.
     */
    constructor(toolName: string);
    /**
     * Creates a tool RPC resource without trapping on invalid caller input.
     * @throws RpcError
     */
    static create(toolName: string): ToolRpc;
    /**
     * Returns after independent top-level work is durably accepted. Dropping
     * the handle detaches observation without cancelling the work.
     * @throws RpcError
     */
    trigger(commandPath: string[], input: TypedSchemaValue, stdin: ToolStdin | undefined): Promise<Invocation>;
    /**
     * Durably accepts structured work for execution no earlier than the
     * deadline. The invocation handle can cancel the work before it starts.
     * @throws RpcError
     */
    schedule(scheduledTime: Datetime, commandPath: string[], input: TypedSchemaValue): Promise<Invocation>;
    /**
     * Waits for the structured terminal. The result is `none` for a command
     * that declares no result, and otherwise a value of its declared result
     * type. The host does not compare that type with the one that the caller
     * expects. Callers that supplied stdout or
     * stderr must drive this wait and every already-created reader
     * concurrently. Callers that manually created an open stdin must likewise
     * drive its writer concurrently; see `create-stdin`.
     * @throws RpcError
     */
    invokeAndAwait(commandPath: string[], input: TypedSchemaValue, stdin: ToolStdin | undefined, stdout: ToolOutput | undefined, stderr: ToolOutput | undefined): Promise<SchemaValueTree | undefined>;
  }
  export type Tool = golemTool010Common.Tool;
  export type ByteStreamFailure = golemTool010Streams.ByteStreamFailure;
  export type ByteStreamItem = golemTool010Streams.ByteStreamItem;
  export type ByteStreamCloseCause = golemTool010Streams.ByteStreamCloseCause;
  export type StreamWriteError = golemTool010Streams.StreamWriteError;
  export type SchemaValueTree = golemCore200Types.SchemaValueTree;
  export type TypedSchemaValue = golemCore200Types.TypedSchemaValue;
  export type ComponentId = golemCore200Types.ComponentId;
  export type RpcError = golemCore200Types.RpcError;
  export type Invocation = golemAgent200Host.Invocation;
  export type Datetime = wasiClocks030SystemClock.Instant;
  /**
   * A tool registered in the environment, addressable by name from
   * any agent or other tool. `definition` carries the full metadata;
   * `implemented-by` identifies the component that registers the
   * tool with the runtime — a Golem component exporting
   * `golem:tool/guest` for native tools, the runtime-internal
   * MCP-import bridge component for tools projected from
   * `mcp.imports` (§5.7.2), or the runtime itself (a synthesized
   * component-id) for host-implemented privileged tools (§4.6).
   */
  export type RegisteredTool = {
    /** Stable leaf name used to construct tool-rpc, independent of adapters. */
    lookupName: string;
    definition: Tool;
    implementedBy: ComponentId;
  };
  export type Result<T, E> = { tag: 'ok', val: T } | { tag: 'err', val: E };
}
