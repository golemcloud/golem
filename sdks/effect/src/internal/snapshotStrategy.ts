/**
 * The save and restore functions of the SDK's built-in snapshot strategies, such as
 * `Snapshot.ref()`. A strategy whose functions are all built in derives the snapshot from the
 * state, so it is not custom code. The set holds functions, so a spread copy of a built-in
 * strategy stays built in.
 */
const builtInFunctions = new WeakSet<object>()

/** Marks `fn` as a function of a built-in snapshot strategy and returns it. */
export const builtIn = <F extends (...args: never[]) => unknown>(fn: F): F => {
  builtInFunctions.add(fn)
  return fn
}

/**
 * Whether the snapshot strategy of an implementation has a save or a restore function that the
 * user wrote. A strategy with only `databases`, or with built-in functions, is not custom.
 */
export const isCustomStrategy = (strategy: unknown): boolean => {
  if (typeof strategy !== "object" || strategy === null) return false
  const { save, restore } = strategy as { readonly save?: unknown; readonly restore?: unknown }
  return [save, restore].some((fn) => typeof fn === "function" && !builtInFunctions.has(fn))
}
