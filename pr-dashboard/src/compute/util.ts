// Ordering on strings by code unit, so equal inputs always sort the same on every platform.
export const byKey = (a: string, b: string): number => Number(a > b) - Number(a < b)

export const uniq = <A>(xs: Iterable<A>): Array<A> => [...new Set(xs)]

// Everything reachable from start through next, in the order found. Items for which skip is true are
// never entered.
export const reachable = (
  start: Iterable<string>,
  next: (item: string) => Iterable<string>,
  skip: (item: string) => boolean = () => false
): Set<string> => {
  const seen = new Set<string>()
  const queue = [...start]
  while (queue.length > 0) {
    for (const item of next(queue.shift() as string)) {
      if (!seen.has(item) && !skip(item)) {
        seen.add(item)
        queue.push(item)
      }
    }
  }
  return seen
}
