export const hasDeclaredField = (value: unknown, name: string): boolean => {
  if (value === null || typeof value !== "object") return false
  for (
    let owner = value;
    owner !== null && owner !== Object.prototype;
    owner = Object.getPrototypeOf(owner)
  ) {
    if (Object.hasOwn(owner, name)) return true
  }
  return false
}

export const readDeclaredField = (value: unknown, name: string): unknown =>
  hasDeclaredField(value, name) ? (value as Record<string, unknown>)[name] : undefined
