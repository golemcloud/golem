// Node tests use a single component task. Executor tests exercise real task dispatch.
export interface Token {
  closed: boolean
}
export const capture = (): Token => ({ closed: false })
export const isCurrent = (token: Token): boolean => !token.closed
export const enqueue = (token: Token, callback: () => void): void => {
  if (token.closed) throw new Error("task context is closed")
  queueMicrotask(callback)
}
export const close = (token: Token): void => {
  token.closed = true
}
