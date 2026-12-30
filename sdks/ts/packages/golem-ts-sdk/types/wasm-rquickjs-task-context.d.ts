/** Framework scheduling on the component-model task that captured the handle. */
declare module 'wasm-rquickjs:task-context' {
  const token: unique symbol;
  export interface Token { readonly [token]: never }
  /** Retains the current task until close, or until the handle is collected. */
  export function capture(): Token;
  export function isCurrent(token: Token): boolean;
  /** Queues a callback on the captured task. Throws for a closed handle. */
  export function enqueue(token: Token, callback: () => void): void;
  /** Releases the handle. Already queued callbacks still run. Idempotent. */
  export function close(token: Token): void;
}
