/** Keep forwarding aliases out of record enumeration and serialization. */
export const nonEnumerableAliases = <T extends object>(value: T, ...keys: (keyof T)[]): T => {
  for (const key of keys) {
    Object.defineProperty(value, key, {
      ...Object.getOwnPropertyDescriptor(value, key),
      enumerable: false,
    })
  }
  return value
}
