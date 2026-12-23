/**
 * Internal: convert a Golem retry policy AST into an Effect `Schedule`.
 *
 * Public surface lives on `src/Retry.ts`.
 *
 * @since 1.5.0
 */

import { Cause, Duration, Effect, Pull, Random, Schedule } from "effect"
import type * as RetryHost from "golem:api/retry@1.5.0"
import {
  Policy,
  type PredicateValueInput,
  RetryPolicyValidationError,
  toRawPolicy,
} from "../Retry.js"

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/**
 * Mapping from property name to the value seen by the predicate
 * evaluator. Property values follow the same coercion rules as
 * {@link PredicateValueInput} on the construction side.
 *
 * @since 1.5.0
 * @category models
 */
export interface PredicateContext {
  readonly [property: string]: PredicateValueInput
}

/**
 * Optional inputs to {@link toSchedule}.
 *
 * `properties` is consulted when the policy contains a `filtered-on`
 * (a.k.a. `Policy.onlyWhen(...)`) sub-tree: the function projects the
 * Effect's failure value (the `In` input of `Effect.retry(eff, sched)`)
 * to the property bag the predicate evaluates against. Omit it when the
 * policy has no predicate gates. The default returns an empty bag, so
 * predicates that need a property do not match.
 *
 * @since 1.5.0
 * @category models
 */
export interface ToScheduleOptions<In> {
  readonly properties?: (input: In) => PredicateContext
}

// ---------------------------------------------------------------------------
// Predicate evaluator (raw form)
// ---------------------------------------------------------------------------

/**
 * Evaluate a flattened {@link RetryHost.RetryPredicate} against an
 * in-memory property bag.
 *
 * Comparisons do not coerce text, integers or booleans into other types.
 * Numeric ordering applies only to integers. Unsafe numbers are not
 * integers. Pattern predicates apply only to strings and use a minimal
 * glob (`*` = any sequence, `?` = any single char).
 * Comparisons read inherited properties; `exists` checks only own properties.
 * Built-in schedules use host coercions instead of this public helper.
 *
 * @since 1.5.0
 * @category operations
 */
export const evaluatePredicate = (
  predicate: RetryHost.RetryPredicate,
  props: PredicateContext,
): boolean => {
  if (predicate.nodes.length === 0) return false
  const evalNode = (idx: number): boolean => {
    const node = predicate.nodes[idx]
    if (!node) return false
    switch (node.tag) {
      case "pred-true":
        return true
      case "pred-false":
        return false
      case "pred-and":
        return evalNode(node.val[0]) && evalNode(node.val[1])
      case "pred-or":
        return evalNode(node.val[0]) || evalNode(node.val[1])
      case "pred-not":
        return !evalNode(node.val)
      case "prop-exists":
        return Object.prototype.hasOwnProperty.call(props, node.val)
      case "prop-eq":
      case "prop-neq":
      case "prop-gt":
      case "prop-gte":
      case "prop-lt":
      case "prop-lte": {
        const propVal = props[node.val.propertyName]
        if (propVal === undefined) return false
        return compareTypedValues(node.tag, propVal, node.val.value)
      }
      case "prop-in": {
        const propVal = props[node.val.propertyName]
        if (propVal === undefined) return false
        return node.val.values.some((value) => compareTypedValues("prop-eq", propVal, value))
      }
      case "prop-matches":
      case "prop-starts-with":
      case "prop-contains": {
        const propVal = props[node.val.propertyName]
        return typeof propVal === "string" && matchPattern(node.tag, propVal, node.val.pattern)
      }
    }
  }
  return evalNode(0)
}

const evaluateSchedulePredicate = (
  predicate: RetryHost.RetryPredicate,
  props: PredicateContext,
): boolean => {
  if (predicate.nodes.length === 0) return false
  const propertyValue = (name: string): string | bigint | boolean | undefined => {
    if (!Object.prototype.hasOwnProperty.call(props, name)) return undefined
    const value = props[name]
    if (typeof value === "number" && !Number.isSafeInteger(value)) {
      throw new TypeError("Integer must be a safe number or bigint")
    }
    const normalized = typeof value === "number" ? BigInt(value) : value
    if (
      typeof normalized === "bigint" &&
      (normalized < -(1n << 63n) || normalized > (1n << 63n) - 1n)
    ) {
      throw new TypeError("Integer is outside the signed 64-bit range")
    }
    return normalized
  }
  const evalNode = (idx: number): boolean | undefined => {
    const node = predicate.nodes[idx]
    if (!node) return false
    switch (node.tag) {
      case "pred-true":
        return true
      case "pred-false":
        return false
      case "pred-and": {
        const left = evalNode(node.val[0])
        if (left === false) return false
        const right = evalNode(node.val[1])
        return right === false ? false : left === undefined ? undefined : right
      }
      case "pred-or": {
        const left = evalNode(node.val[0])
        if (left === true) return true
        const right = evalNode(node.val[1])
        return right === true ? true : left === undefined ? undefined : right
      }
      case "pred-not": {
        const inner = evalNode(node.val)
        return inner === undefined ? undefined : !inner
      }
      case "prop-exists":
        return Object.prototype.hasOwnProperty.call(props, node.val)
      case "prop-eq":
      case "prop-neq":
      case "prop-gt":
      case "prop-gte":
      case "prop-lt":
      case "prop-lte": {
        const propVal = propertyValue(node.val.propertyName)
        if (propVal === undefined) return undefined
        return compareValues(node.tag, propVal, node.val.value)
      }
      case "prop-in": {
        const propVal = propertyValue(node.val.propertyName)
        if (propVal === undefined) return undefined
        let firstError: unknown
        for (const value of node.val.values) {
          try {
            if (compareValues("prop-eq", propVal, value)) return true
          } catch (error) {
            firstError ??= error
          }
        }
        if (firstError !== undefined) throw firstError
        return false
      }
      case "prop-matches":
      case "prop-starts-with":
      case "prop-contains": {
        const propVal = propertyValue(node.val.propertyName)
        if (propVal === undefined) return undefined
        if (typeof propVal === "boolean") throw new TypeError("Cannot coerce boolean to text")
        return matchPattern(node.tag, propVal.toString(), node.val.pattern)
      }
    }
  }
  return evalNode(0) === true
}

const valueToJs = (v: RetryHost.PredicateValue): string | bigint | boolean => {
  switch (v.tag) {
    case "text":
      return v.val
    case "integer":
      return v.val
    case "boolean":
      return v.val
  }
}

const toBigIntSafe = (value: PredicateValueInput): bigint | undefined => {
  if (typeof value === "bigint") return value
  if (typeof value === "number" && Number.isSafeInteger(value)) return BigInt(value)
  return undefined
}

const compareTypedValues = (
  op: "prop-eq" | "prop-neq" | "prop-gt" | "prop-gte" | "prop-lt" | "prop-lte",
  prop: PredicateValueInput,
  raw: RetryHost.PredicateValue,
): boolean => {
  const expected = valueToJs(raw)
  const actualInteger = toBigIntSafe(prop)
  const expectedInteger = typeof expected === "bigint" ? expected : undefined
  if (op === "prop-eq" || op === "prop-neq") {
    const equal =
      (typeof prop === "string" && typeof expected === "string" && prop === expected) ||
      (typeof prop === "boolean" && typeof expected === "boolean" && prop === expected) ||
      (actualInteger !== undefined &&
        expectedInteger !== undefined &&
        actualInteger === expectedInteger)
    return op === "prop-eq" ? equal : !equal
  }
  if (actualInteger === undefined || expectedInteger === undefined) return false
  switch (op) {
    case "prop-gt":
      return actualInteger > expectedInteger
    case "prop-gte":
      return actualInteger >= expectedInteger
    case "prop-lt":
      return actualInteger < expectedInteger
    case "prop-lte":
      return actualInteger <= expectedInteger
  }
}

const compareValues = (
  op: "prop-eq" | "prop-neq" | "prop-gt" | "prop-gte" | "prop-lt" | "prop-lte",
  prop: string | bigint | boolean,
  raw: RetryHost.PredicateValue,
): boolean => {
  let actual = prop
  const expected = valueToJs(raw)
  if (typeof actual === "string" && typeof expected === "bigint") {
    if (/^[+-]?[0-9]+$/.exec(actual)?.[0] !== actual) {
      throw new TypeError("Cannot coerce text to integer")
    }
    actual = BigInt(actual)
    if (actual < -(1n << 63n) || actual > (1n << 63n) - 1n) {
      throw new TypeError("Integer is outside the signed 64-bit range")
    }
  } else if (typeof actual === "bigint" && typeof expected === "string") {
    actual = actual.toString()
  } else if (typeof actual !== typeof expected) {
    throw new TypeError(`Cannot coerce ${typeof actual} to ${typeof expected}`)
  }
  let ordering: number
  if (typeof actual === "string" && typeof expected === "string") {
    const encoder = new TextEncoder()
    const left = encoder.encode(actual)
    const right = encoder.encode(expected)
    ordering = 0
    for (let index = 0; index < Math.min(left.length, right.length); index++) {
      if (left[index] !== right[index]) {
        ordering = left[index] < right[index] ? -1 : 1
        break
      }
    }
    if (ordering === 0) ordering = left.length - right.length
  } else {
    ordering = actual === expected ? 0 : actual < expected ? -1 : 1
  }
  switch (op) {
    case "prop-eq":
      return ordering === 0
    case "prop-neq":
      return ordering !== 0
    case "prop-gt":
      return ordering > 0
    case "prop-gte":
      return ordering >= 0
    case "prop-lt":
      return ordering < 0
    case "prop-lte":
      return ordering <= 0
  }
}

/**
 * Translate a glob (`*` = any sequence, `?` = exactly one) into a regex
 * source. All other regex metacharacters are escaped.
 */
const globToRegexSource = (pattern: string): string => {
  let src = "^"
  for (const ch of pattern) {
    if (ch === "*") src += ".*"
    else if (ch === "?") src += "."
    else src += ch.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
  }
  return src + "$"
}

const matchPattern = (
  op: "prop-matches" | "prop-starts-with" | "prop-contains",
  prop: string,
  pattern: string,
): boolean => {
  switch (op) {
    case "prop-starts-with":
      return prop.startsWith(pattern)
    case "prop-contains":
      return prop.includes(pattern)
    case "prop-matches": {
      try {
        return new RegExp(globToRegexSource(pattern)).test(prop)
      } catch {
        return false
      }
    }
  }
}

// ---------------------------------------------------------------------------
// Schedule builder (raw form)
// ---------------------------------------------------------------------------

const isPolicy = (value: Policy | RetryHost.RetryPolicy): value is Policy => value instanceof Policy

const nanosToDuration = (n: bigint): Duration.Duration => Duration.nanos(n)

/**
 * Produce an Effect `Schedule` from a Golem retry policy.
 *
 * Accepts either an SDK-side {@link Policy} (validated on the way in) or
 * a raw `RetryPolicy` returned by the host (e.g. via `getPolicyByName`,
 * `resolvePolicy`).
 *
 * The schedule produced runs entirely in JS — the host does NOT see
 * retries as `RetryAttempt` oplog entries. Use this when you want to
 * compose with `Schedule.tapInput` / `Schedule.zipRight` /
 * `Effect.retry`-with-typed-errors. Use {@link useScoped} /
 * {@link withPolicy} when you want host-driven retries that participate
 * in the durability oplog (e.g. cross-`SUSPEND` survival).
 *
 * **Node mapping:**
 *
 * - `immediate` → `Schedule.spaced(0)`
 * - `never` → `Schedule.recurs(0)` (returns Done on the first step)
 * - `periodic(d)` → `Schedule.spaced(d)`
 * - `exponential(b, k)` → `Schedule.exponential(b, k)`
 * - `fibonacci(a, b)` → custom step seeded with both values
 * - `count-box(n, inner)` → check the count before stepping `inner`
 * - `time-box(d, inner)` → check elapsed time before stepping `inner`
 * - `clamp-delay(lo, hi, inner)` → `Schedule.modifyDelay(inner, clamp(lo, hi))`
 * - `add-delay(d, inner)` → `Schedule.addDelay(inner, () => d)`
 * - `jitter(f, inner)` → `Schedule.modifyDelay(inner, scale ∈ [1-f, 1+f))`
 * - `filtered-on(pred, inner)` → check the predicate before stepping `inner`
 * - `and-then(a, b)` → `Schedule.andThen(a, b)`
 * - `policy-union(a, b)` → `union(a, b)`: step both branches on every input.
 *   Predicate rejection skips a branch for that input only. Use the smallest
 *   active delay; finish when both branches are done.
 * - `policy-intersect(a, b)` → `Schedule.both(a, b)` (continues if both, MAX delay)
 *
 * **Approximations vs. host execution** (the host is the canonical
 * truth; this is a JS-side transliteration):
 *
 * - `time-box(limit, inner)` is bounded by *elapsed* time (`elapsed < limit`).
 *   The next attempt may therefore start AFTER the box expires when
 *   `inner`'s next delay overshoots the remaining budget. The host may
 *   choose to skip such attempts; this implementation does not.
 * - `filtered-on(pred, inner)` checks the predicate before the inner step. It is
 *   re-evaluated on every step against the input projection. If it
 *   returns `false`, the inner subtree yields `Cause.done` for *that
 *   step only* — composed via `policy-union` / `policy-intersect` the
 *   neighbour's decision still wins, and on the next input whose
 *   predicate is `true` the subtree participates again. At the top
 *   level (no neighbour) "predicate false" terminates the schedule, as
 *   expected.
 * - `jitter(factor, ...)` samples uniformly on `[1-factor, 1+factor)`.
 *   For `factor > 1`, negative scales are clamped to `0`, which biases
 *   the distribution toward zero (a spike at zero rather than uniform).
 *   `factor = 0` is a no-op (delay unchanged).
 * - Predicate comparisons follow host text/integer coercions. Pass
 *   `bigint` for signed 64-bit integers outside JS's safe-integer range.
 *   Missing properties give up the filtered branch, including under
 *   negation. Invalid coercions terminate evaluation instead of selecting
 *   a fallback schedule.
 *
 * Use {@link useScoped} / {@link withPolicy} (host-driven retries) when
 * you need exact host parity.
 *
 * @since 1.5.0
 * @category combinators
 */
export const toSchedule = <In = unknown>(
  policy: Policy | RetryHost.RetryPolicy,
  opts?: ToScheduleOptions<In>,
): Effect.Effect<Schedule.Schedule<unknown, In>, RetryPolicyValidationError> =>
  Effect.gen(function* () {
    const raw = isPolicy(policy) ? yield* toRawPolicy(policy) : policy
    const props = opts?.properties ?? (() => ({}) as PredicateContext)
    return Schedule.fromStep(
      Effect.gen(function* () {
        let start: number | undefined
        let elapsed = 0
        const step = yield* Schedule.toStep(buildSchedule<In>(raw, 0, props, () => elapsed))
        return (now: number, input: In) =>
          Effect.suspend(() => {
            start ??= now
            elapsed = Math.max(elapsed, now - start)
            return step(now, input)
          })
      }),
    )
  })

/**
 * Erase the schedule's `Output` type to `unknown` while preserving its
 * `Input`, `Error` and `Env` parameters. Used at every internal
 * recursion site so combinator outputs (`Duration.Duration`, `[A, B]`,
 * `number`, …) don't leak into the public `Schedule<unknown, In>`
 * return type.
 */
const erase = <Out, In, E, R>(
  s: Schedule.Schedule<Out, In, E, R>,
): Schedule.Schedule<unknown, In, E, R> => Schedule.map(s, (_) => undefined as unknown)

const buildSchedule = <In>(
  policy: RetryHost.RetryPolicy,
  rootIdx: number,
  props: (input: In) => PredicateContext,
  elapsed: () => number,
): Schedule.Schedule<unknown, In> => {
  const node = policy.nodes[rootIdx]
  if (!node) {
    // Defensive: malformed policy — terminate immediately.
    return erase(Schedule.recurs(0))
  }
  switch (node.tag) {
    case "immediate":
      return erase(Schedule.spaced(Duration.zero))
    case "never":
      return erase(Schedule.recurs(0))
    case "periodic":
      return erase(Schedule.spaced(nanosToDuration(node.val)))
    case "exponential":
      return erase(Schedule.exponential(nanosToDuration(node.val.baseDelay), node.val.factor))
    case "fibonacci":
      return erase(makeFibonacciSchedule(node.val.first, node.val.second))
    case "count-box": {
      const inner = buildSchedule<In>(policy, node.val.inner, props, elapsed)
      return Schedule.fromStep(
        Effect.map(Schedule.toStep(inner), (step) => {
          let attempts = 0
          return (now: number, input: In) =>
            Effect.suspend(() => {
              if (attempts >= node.val.maxRetries) return Cause.done(undefined)
              attempts++
              return step(now, input)
            })
        }),
      )
    }
    case "time-box": {
      const inner = buildSchedule<In>(policy, node.val.inner, props, elapsed)
      return erase(withinElapsed(inner, nanosToDuration(node.val.limit), elapsed))
    }
    case "clamp-delay": {
      const inner = buildSchedule<In>(policy, node.val.inner, props, elapsed)
      const minimum = nanosToDuration(node.val.minDelay)
      const maximum = nanosToDuration(node.val.maxDelay)
      return erase(
        Schedule.modifyDelay(inner, ({ duration: delay }) =>
          Effect.succeed(Duration.clamp(Duration.fromInputUnsafe(delay), { minimum, maximum })),
        ),
      )
    }
    case "add-delay": {
      const inner = buildSchedule<In>(policy, node.val.inner, props, elapsed)
      const extra = nanosToDuration(node.val.delay)
      return erase(Schedule.addDelay(inner, () => Effect.succeed(extra)))
    }
    case "jitter": {
      const inner = buildSchedule<In>(policy, node.val.inner, props, elapsed)
      const factor = node.val.factor
      return erase(
        Schedule.modifyDelay(inner, ({ duration: delay }) =>
          Effect.map(Random.next, (r) => {
            // r ∈ [0, 1) → scale ∈ [1-f, 1+f)
            const scale = Math.max(0, 1 - factor + r * 2 * factor)
            // Multiply via millis to avoid `Duration.times`'s integer-bigint
            // coercion on nanos-backed Durations (rounds to whole millis).
            const ms = Duration.toMillis(Duration.fromInputUnsafe(delay))
            return Duration.millis(ms * scale)
          }),
        ),
      )
    }
    case "filtered-on": {
      const inner = buildSchedule<In>(policy, node.val.inner, props, elapsed)
      const subPredicate = node.val.predicate
      return erase(
        Schedule.fromStep(
          Effect.map(
            Schedule.toStep(inner),
            (step) => (now: number, input: In) =>
              Effect.suspend(() =>
                evaluateSchedulePredicate(subPredicate, props(input))
                  ? step(now, input)
                  : Cause.done(undefined),
              ),
          ),
        ),
      )
    }
    case "and-then": {
      const left = buildSchedule<In>(policy, node.val[0], props, elapsed)
      const right = buildSchedule<In>(policy, node.val[1], props, elapsed)
      return erase(Schedule.concat(left, right))
    }
    case "policy-union": {
      const left = buildSchedule<In>(policy, node.val[0], props, elapsed)
      const right = buildSchedule<In>(policy, node.val[1], props, elapsed)
      return union(left, right)
    }
    case "policy-intersect": {
      const left = buildSchedule<In>(policy, node.val[0], props, elapsed)
      const right = buildSchedule<In>(policy, node.val[1], props, elapsed)
      return erase(Schedule.max([left, right]) as Schedule.Schedule<Duration.Duration, In>)
    }
  }
}

// Predicate rejection skips a branch for one input. Schedule.min permanently
// removes done branches, so step both sides on each input to retain that policy.
const union = <In>(
  left: Schedule.Schedule<unknown, In>,
  right: Schedule.Schedule<unknown, In>,
): Schedule.Schedule<unknown, In> =>
  Schedule.fromStep(
    Effect.gen(function* () {
      const steps = yield* Effect.all([Schedule.toStep(left), Schedule.toStep(right)])
      return (now: number, input: In) =>
        Effect.forEach(steps, (step) =>
          Pull.matchEffect(step(now, input), {
            onSuccess: ([, delay]) => Effect.succeed(delay),
            onDone: () => Effect.succeed(undefined),
            onFailure: Effect.failCause,
          }),
        ).pipe(
          Effect.flatMap((delays) => {
            const active = delays.filter((delay) => delay !== undefined)
            if (active.length === 0) return Cause.done(undefined)
            return Effect.succeed([undefined, active.reduce(Duration.min)] as const)
          }),
        )
    }),
  )

const withinElapsed = <Out, In, E, R>(
  inner: Schedule.Schedule<Out, In, E, R>,
  limit: Duration.Duration,
  elapsed: () => number,
): Schedule.Schedule<Out, In, E, R> =>
  Schedule.fromStep(
    Effect.map(Schedule.toStep(inner), (step) => {
      const limitMillis = Duration.toMillis(limit)
      return (now: number, input: In) =>
        elapsed() >= limitMillis ? Cause.done(undefined as Out) : step(now, input)
    }),
  )

/**
 * Two-seed Fibonacci: emits `first`, `second`, `first+second`,
 * `second + (first+second)`, … always sleeping for the just-emitted
 * delay. Sequence in nanoseconds (bigint) — millisecond conversion only
 * happens for the returned `Duration.Duration`.
 */
const makeFibonacciSchedule = (
  firstNanos: bigint,
  secondNanos: bigint,
): Schedule.Schedule<Duration.Duration> =>
  Schedule.fromStep(
    Effect.sync(() => {
      let a = firstNanos
      let b = secondNanos
      let n = 0
      return (_now: number, _input: unknown) =>
        Effect.sync(() => {
          let out: bigint
          if (n === 0) {
            out = a
            n = 1
          } else if (n === 1) {
            out = b
            n = 2
          } else {
            out = a + b
            a = b
            b = out
          }
          const dur = Duration.nanos(out)
          return [dur, dur] as const
        })
    }),
  )
