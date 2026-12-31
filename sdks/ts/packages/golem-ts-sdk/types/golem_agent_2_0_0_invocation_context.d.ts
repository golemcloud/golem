/**
 * Describes the invocation that runs the calling code. `invocation-id` and `caller` read
 * values recorded with the start of the invocation, so neither is a durable call.
 */
declare module 'golem:agent/invocation-context@2.0.0' {
  import * as golemAgent200Common from 'golem:agent/common@2.0.0';
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  /**
   * Returns the ID of the running invocation. A nested tool call returns the ID of the
   * enclosing invocation. Returns none outside an invocation: during component initialization,
   * in snapshot save and load, and in oplog processing.
   */
  export function invocationId(): CurrentInvocationId | undefined;
  /**
   * Returns the caller of the invocation that the calling code belongs to: the invocation whose
   * task makes the call, also after that invocation returned its result or settled. Code that
   * no invocation started gets the agent itself in both roles.
   */
  export function caller(): InvocationCaller;
  /**
   * Returns whether a cancel request of the running invocation is recorded. A request is
   * recorded when it arrives, so a loop that never waits sees it too. Each call is a durable
   * read: replay returns the recorded answer. Returns false outside an invocation.
   * A task that an invocation left can still ask after the invocation settled. It then reads the
   * request of its own invocation, if that was recorded before the settlement. A
   * `cancel-requested` future taken then never resolves, so such a task asks here instead.
   * The body of a tool reads the cancel request of its own tool call. A request of the enclosing
   * invocation also requests the tool calls that it has running.
   * Cancellation is cooperative: the invocation decides how to react. A request never stops
   * running code by itself.
   */
  export function isCancelRequested(): boolean;
  /**
   * Returns a future that resolves when the cancel request of the running invocation reaches
   * the guest code: at the first point after the request where all of the agent's guest code
   * waits and no import holds it. Other guest tasks of the agent that keep running delay it.
   * It can still be pending while `is-cancel-requested` already returns true. A future taken
   * after the request reached the guest code resolves at once. In the body of a tool, the future
   * waits for the cancel request of its own tool call.
   * The future never resolves outside an invocation, when it is taken after the invocation
   * settled, or when the invocation settles before the request reaches it. After the settlement,
   * `is-cancel-requested` still tells whether the invocation was asked to cancel.
   * A guest blocked inside a synchronous import receives the request only after the import
   * returns.
   */
  export function cancelRequested(): Promise<void>;
  export type CurrentInvocationId = golemCore200Types.InvocationId;
  export type InvocationCaller = golemAgent200Common.Caller;
}
