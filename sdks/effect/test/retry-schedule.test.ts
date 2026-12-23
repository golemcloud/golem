import { describe, expect, it } from "@effect/vitest"
import { Cause, Duration, Effect, Pull, Random, Ref, Result, Schedule } from "effect"
import * as Retry from "../src/Retry.js"

/**
 * Drive a schedule deterministically, collecting every emitted
 * `[output, delay]` pair (and noting if/why it terminated). The fake
 * `now` clock advances in lockstep with the schedule's reported delays
 * so a `spaced(d)` schedule sees consistent input timing.
 */
const collect = <Out, In, E, R>(
  schedule: Schedule.Schedule<Out, In, E, R>,
  inputs: ReadonlyArray<In>,
  initialNow = 0,
): Effect.Effect<
  {
    decisions: Array<{ output: Out; delayMillis: number }>
    done: boolean
    doneOutput?: Out
  },
  E,
  R
> =>
  Effect.gen(function* () {
    const step = yield* Schedule.toStep(schedule)
    let now = initialNow
    const decisions: Array<{ output: Out; delayMillis: number }> = []
    let done = false
    let doneOutput: Out | undefined
    for (const input of inputs) {
      const result = yield* Pull.matchEffect(step(now, input), {
        onSuccess: (r) => Effect.succeed({ kind: "next" as const, result: r }),
        onFailure: Effect.failCause,
        onDone: (out) => Effect.succeed({ kind: "done" as const, out }),
      })
      if (result.kind === "done") {
        done = true
        doneOutput = result.out
        break
      }
      const [output, delay] = result.result
      const delayMillis = Duration.toMillis(delay)
      decisions.push({ output, delayMillis })
      now += delayMillis
    }
    return { decisions, done, doneOutput }
  })

describe("Retry.toSchedule — leaf strategies", () => {
  it.effect("immediate emits zero-delay decisions forever", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(Retry.Policy.immediate())
      const { decisions, done } = yield* collect(schedule, [null, null, null, null, null])
      expect(done).toBe(false)
      expect(decisions).toHaveLength(5)
      for (const d of decisions) expect(d.delayMillis).toBe(0)
    }),
  )

  it.effect("never terminates on the first decision", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(Retry.Policy.never())
      const { decisions, done } = yield* collect(schedule, [null, null, null])
      expect(done).toBe(true)
      expect(decisions).toHaveLength(0)
    }),
  )

  it.effect("periodic spaces decisions by the configured delay", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(Retry.Policy.periodic(Duration.millis(250)))
      const { decisions, done } = yield* collect(schedule, [null, null, null, null])
      expect(done).toBe(false)
      expect(decisions.map((d) => d.delayMillis)).toEqual([250, 250, 250, 250])
    }),
  )

  it.effect("exponential grows by the configured factor", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(Retry.Policy.exponential(Duration.millis(100), 2))
      const { decisions } = yield* collect(schedule, [null, null, null, null, null])
      expect(decisions.map((d) => d.delayMillis)).toEqual([100, 200, 400, 800, 1600])
    }),
  )

  it.effect("fibonacci honours both seeds", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(
        Retry.Policy.fibonacci(Duration.millis(100), Duration.millis(150)),
      )
      const { decisions } = yield* collect(schedule, [null, null, null, null, null, null])
      // first=100, second=150, then a+b sequence.
      expect(decisions.map((d) => d.delayMillis)).toEqual([100, 150, 250, 400, 650, 1050])
    }),
  )
})

describe("Retry.toSchedule — combinators", () => {
  for (const exhausted of ["zero-count", "zero-time", "spent-count"] as const) {
    for (const status of [503, false]) {
      it.effect(`${exhausted} hands off without reading status=${status}`, () =>
        Effect.gen(function* () {
          const filtered = Retry.Policy.periodic(Duration.millis(50)).onlyWhen(
            Retry.Predicate.eq("status", 503),
          )
          const bounded =
            exhausted === "zero-time"
              ? filtered.within(Duration.zero)
              : filtered.maxRetries(exhausted === "zero-count" ? 0 : 1)
          let reads = 0
          const schedule = yield* Retry.toSchedule<{ status: number | boolean }>(
            bounded.andThen(Retry.Policy.periodic(Duration.millis(200))),
            {
              properties: (input) => {
                reads++
                return input
              },
            },
          )
          const inputs = exhausted === "spent-count" ? [{ status: 503 }, { status }] : [{ status }]
          const { decisions } = yield* collect(schedule, inputs)
          expect(decisions.map((d) => d.delayMillis)).toEqual(
            exhausted === "spent-count" ? [50, 200] : [200],
          )
          expect(reads).toBe(exhausted === "spent-count" ? 1 : 0)
        }),
      )
    }
  }

  it.effect("count-box (maxRetries) caps the number of recurrences", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(Retry.Policy.immediate().maxRetries(3))
      const { decisions, done } = yield* collect(schedule, [null, null, null, null, null, null])
      // recurs(3) yields attempt <= 3 → 3 decisions, then done.
      expect(decisions).toHaveLength(3)
      expect(done).toBe(true)
    }),
  )

  it.effect("clamp-delay clamps the inner delay into [min, max]", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(
        Retry.Policy.exponential(Duration.millis(50), 4).clamp(
          Duration.millis(100),
          Duration.millis(500),
        ),
      )
      const { decisions } = yield* collect(schedule, [null, null, null, null, null])
      // Raw exponential: 50, 200, 800, 3200, 12800.
      // After clamp(100, 500): 100, 200, 500, 500, 500.
      expect(decisions.map((d) => d.delayMillis)).toEqual([100, 200, 500, 500, 500])
    }),
  )

  it.effect("add-delay adds a fixed delay on top of the inner output", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(
        Retry.Policy.periodic(Duration.millis(100)).addDelay(Duration.millis(25)),
      )
      const { decisions } = yield* collect(schedule, [null, null, null])
      expect(decisions.map((d) => d.delayMillis)).toEqual([125, 125, 125])
    }),
  )

  it.effect("jitter scales each delay into [d·(1-f), d·(1+f)]", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(
        Retry.Policy.periodic(Duration.millis(100)).withJitter(0.2),
      )
      const { decisions } = yield* collect(
        schedule,
        Array.from({ length: 100 }, () => null),
      )
      for (const d of decisions) {
        expect(d.delayMillis).toBeGreaterThanOrEqual(80)
        expect(d.delayMillis).toBeLessThanOrEqual(120)
      }
      // Verify we actually saw variation (deterministic via the test
      // Random — values will differ across attempts).
      const min = Math.min(...decisions.map((d) => d.delayMillis))
      const max = Math.max(...decisions.map((d) => d.delayMillis))
      expect(max - min).toBeGreaterThan(0)
    }).pipe(Random.withSeed("retry-schedule-jitter-test")),
  )

  it.effect("and-then runs left to completion, then right", () =>
    Effect.gen(function* () {
      const left = Retry.Policy.periodic(Duration.millis(50)).maxRetries(2)
      const right = Retry.Policy.periodic(Duration.millis(200)).maxRetries(2)
      const schedule = yield* Retry.toSchedule(left.andThen(right))
      const { decisions, done } = yield* collect(schedule, [null, null, null, null, null, null])
      expect(decisions.map((d) => d.delayMillis)).toEqual([50, 50, 200, 200])
      expect(done).toBe(true)
    }),
  )

  it.effect("policy-intersect uses the MAX delay and stops with the more restrictive", () =>
    Effect.gen(function* () {
      const left = Retry.Policy.periodic(Duration.millis(100)).maxRetries(2)
      const right = Retry.Policy.periodic(Duration.millis(50)).maxRetries(5)
      const schedule = yield* Retry.toSchedule(left.intersect(right))
      const { decisions, done } = yield* collect(schedule, [null, null, null, null, null])
      // Both must continue. Left runs out after 2 decisions → schedule done.
      // Each delay = MAX(100, 50) = 100.
      expect(decisions).toHaveLength(2)
      expect(decisions.map((d) => d.delayMillis)).toEqual([100, 100])
      expect(done).toBe(true)
    }),
  )

  it.effect("policy-union uses the MIN delay and stops only when both are done", () =>
    Effect.gen(function* () {
      const left = Retry.Policy.periodic(Duration.millis(100)).maxRetries(2)
      const right = Retry.Policy.periodic(Duration.millis(50)).maxRetries(5)
      const schedule = yield* Retry.toSchedule(left.union(right))
      const { decisions, done } = yield* collect(schedule, [null, null, null, null, null, null])
      // Continues while either wants. Min(100, 50) = 50 throughout.
      expect(decisions).toHaveLength(5)
      expect(decisions.map((d) => d.delayMillis)).toEqual([50, 50, 50, 50, 50])
      expect(done).toBe(true)
    }),
  )

  it.effect("filtered-on stops when the predicate rejects the input", () =>
    Effect.gen(function* () {
      type Err = { code: number }
      const policy = Retry.Policy.immediate().onlyWhen(
        Retry.Predicate.gte(Retry.Props.statusCode, 500),
      )
      const schedule = yield* Retry.toSchedule<Err>(policy, {
        properties: (e) => ({ [Retry.Props.statusCode]: e.code }),
      })
      const inputs: Array<Err> = [
        { code: 503 },
        { code: 502 },
        { code: 404 }, // < 500, predicate false → stop
        { code: 500 },
      ]
      const { decisions, done } = yield* collect(schedule, inputs)
      expect(decisions).toHaveLength(2)
      expect(done).toBe(true)
    }),
  )

  it.effect(
    "filtered-on inside union: branch is skipped per-input (re-enables on later true input)",
    () =>
      Effect.gen(function* () {
        type Err = { code: number }
        const filtered = Retry.Policy.periodic(Duration.millis(50)).onlyWhen(
          Retry.Predicate.gte(Retry.Props.statusCode, 500),
        )
        const fallback = Retry.Policy.periodic(Duration.millis(200))
        const schedule = yield* Retry.toSchedule<Err>(filtered.union(fallback), {
          properties: (e) => ({ [Retry.Props.statusCode]: e.code }),
        })
        const inputs: Array<Err> = [
          { code: 500 }, // filtered active → MIN(50, 200) = 50
          { code: 404 }, // filtered skipped → fallback alone = 200
          { code: 500 }, // filtered active again → MIN(50, 200) = 50
          { code: 500 }, // filtered active → 50
        ]
        const { decisions } = yield* collect(schedule, inputs)
        // Predicate rejection skips this input without removing the branch
        // from the union. The next matching input can use its delay again.
        expect(decisions.map((d) => d.delayMillis)).toEqual([50, 200, 50, 50])
      }),
  )

  it.effect("rejected outer filters preserve the inner retry count and backoff", () =>
    Effect.gen(function* () {
      const filtered = Retry.Policy.exponential(Duration.millis(1), 2)
        .maxRetries(2)
        .onlyWhen(Retry.Predicate.eq("flag", 503))
        .onlyWhen(Retry.Predicate.eq("status", 503))
      const schedule = yield* Retry.toSchedule(
        filtered.union(Retry.Policy.periodic(Duration.millis(200))),
        {
          properties: (input: Record<string, number | boolean>) => input,
        },
      )
      const { decisions } = yield* collect(schedule, [
        { flag: false },
        { flag: false, status: 404 },
        { flag: 503, status: 503 },
        { flag: 503, status: 503 },
        { flag: 503, status: 503 },
      ])
      expect(decisions.map((d) => d.delayMillis)).toEqual([200, 200, 1, 2, 200])
    }),
  )

  it.effect("time-box may overshoot when inner's next delay exceeds the remaining budget", () =>
    Effect.gen(function* () {
      // Inner asks for 1000ms periodic; budget is 500ms. The first
      // decision still emits a 1000ms delay because elapsed (0) is
      // within the box; only the SECOND decision is rejected (elapsed
      // 1000 > 500). Documented as an approximation.
      const policy = Retry.Policy.periodic(Duration.seconds(1)).within(Duration.millis(500))
      const schedule = yield* Retry.toSchedule(policy)
      const { decisions, done } = yield* collect(schedule, [null, null, null])
      expect(decisions).toHaveLength(1)
      expect(decisions[0].delayMillis).toBe(1000)
      expect(done).toBe(true)
    }),
  )

  it.effect(
    "time-box starts when the policy is first evaluated, even if its inner filter skips",
    () =>
      Effect.gen(function* () {
        type Err = { code: number }
        const gated = Retry.Policy.periodic(Duration.millis(10))
          .onlyWhen(Retry.Predicate.gte(Retry.Props.statusCode, 500))
          .within(Duration.millis(100))
        const fallback = Retry.Policy.periodic(Duration.millis(200))
        const schedule = yield* Retry.toSchedule<Err>(gated.union(fallback), {
          properties: (e) => ({ [Retry.Props.statusCode]: e.code }),
        })

        const { decisions } = yield* collect(schedule, [
          { code: 404 }, // gated branch skips, fallback advances elapsed time by 200ms
          { code: 500 }, // gated branch is eligible, but its 100ms box has expired
        ])

        expect(decisions.map((d) => d.delayMillis)).toEqual([200, 200])
      }),
  )

  it.effect("an inner time-box includes time spent waiting for its outer filter", () =>
    Effect.gen(function* () {
      const gated = Retry.Policy.periodic(Duration.millis(10))
        .within(Duration.millis(100))
        .onlyWhen(Retry.Predicate.eq(Retry.Props.statusCode, 503))
      const fallback = Retry.Policy.periodic(Duration.millis(200))
      const schedule = yield* Retry.toSchedule<number>(gated.union(fallback), {
        properties: (status) => ({ [Retry.Props.statusCode]: status }),
      })

      const { decisions } = yield* collect(schedule, [404, 503])

      expect(decisions.map((d) => d.delayMillis)).toEqual([200, 200])
      const repeated = yield* collect(schedule, [503], 1000)
      expect(repeated.decisions.map((d) => d.delayMillis)).toEqual([10])
    }),
  )

  it.effect("discarded decisions do not advance the time-box clock", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(
        Retry.Policy.immediate().within(Duration.millis(100)),
      )
      const step = yield* Schedule.toStep(schedule)

      yield* step(1000, undefined)
      void step(1200, undefined)

      expect((yield* Effect.exit(step(1050, undefined)))._tag).toBe("Success")
      const done = yield* Pull.matchEffect(step(1100, undefined), {
        onSuccess: () => Effect.succeed(false),
        onFailure: Effect.failCause,
        onDone: () => Effect.succeed(true),
      })
      expect(done).toBe(true)
    }),
  )

  it.effect("root elapsed time cannot move backward while an outer filter skips", () =>
    Effect.gen(function* () {
      const gated = Retry.Policy.periodic(Duration.millis(10))
        .within(Duration.millis(100))
        .onlyWhen(Retry.Predicate.eq(Retry.Props.statusCode, 503))
      const schedule = yield* Retry.toSchedule<number>(
        gated.union(Retry.Policy.periodic(Duration.millis(200))),
        { properties: (status) => ({ [Retry.Props.statusCode]: status }) },
      )
      const step = yield* Schedule.toStep(schedule)
      const delays: number[] = []
      for (const [now, status] of [
        [1000, 404],
        [1200, 404],
        [1090, 503],
      ]) {
        const delay = yield* Pull.matchEffect(step(now, status), {
          onSuccess: ([, duration]) => Effect.succeed(Duration.toMillis(duration)),
          onFailure: Effect.failCause,
          onDone: () => Effect.succeed(-1),
        })
        delays.push(delay)
      }
      expect(delays).toEqual([200, 200, 200])
    }),
  )

  it.effect("jitter with factor 0 leaves the delay unchanged", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(
        Retry.Policy.periodic(Duration.millis(120)).withJitter(0),
      )
      const { decisions } = yield* collect(schedule, [null, null, null, null])
      for (const d of decisions) expect(d.delayMillis).toBe(120)
    }),
  )

  it.effect("jitter with factor > 1 stays in [0, 1+f) (clamp-at-zero approximation)", () =>
    Effect.gen(function* () {
      const schedule = yield* Retry.toSchedule(
        Retry.Policy.periodic(Duration.millis(100)).withJitter(2),
      )
      const { decisions } = yield* collect(
        schedule,
        Array.from({ length: 200 }, () => null),
      )
      for (const d of decisions) {
        expect(d.delayMillis).toBeGreaterThanOrEqual(0)
        // factor=2 → upper bound (1+f)·d = 3·100 = 300.
        expect(d.delayMillis).toBeLessThanOrEqual(300)
      }
    }).pipe(Random.withSeed("retry-schedule-jitter-overscale-test")),
  )
})

describe("Retry.toSchedule — host integration", () => {
  it.effect("accepts a raw RetryPolicy returned by the host", () =>
    Effect.gen(function* () {
      // Build a raw policy by going through the public encoder, then feed
      // the raw form back into toSchedule (simulating a host fetch).
      const raw = yield* Retry.toRawPolicy(Retry.Policy.periodic(Duration.millis(75)))
      const schedule = yield* Retry.toSchedule(raw)
      const { decisions } = yield* collect(schedule, [null, null, null])
      expect(decisions.map((d) => d.delayMillis)).toEqual([75, 75, 75])
    }),
  )

  it.effect("Effect.retry with the produced schedule retries the right number of times", () =>
    Effect.gen(function* () {
      const calls = yield* Ref.make(0)
      const failing = Effect.gen(function* () {
        const n = yield* Ref.updateAndGet(calls, (c) => c + 1)
        if (n < 4) return yield* Effect.fail(new Error(`attempt ${n}`))
        return n
      })
      const schedule = yield* Retry.toSchedule(Retry.Policy.immediate().maxRetries(5))
      const result = yield* failing.pipe(Effect.retry(schedule))
      expect(result).toBe(4)
      expect(yield* Ref.get(calls)).toBe(4)
    }),
  )

  it.effect("Effect.retry stops once the schedule is exhausted", () =>
    Effect.gen(function* () {
      const calls = yield* Ref.make(0)
      const failing = Effect.gen(function* () {
        yield* Ref.update(calls, (c) => c + 1)
        return yield* Effect.fail(new Error("nope"))
      })
      const schedule = yield* Retry.toSchedule(Retry.Policy.immediate().maxRetries(2))
      const exit = yield* Effect.exit(failing.pipe(Effect.retry(schedule)))
      expect(exit._tag).toBe("Failure")
      // 1 initial attempt + 2 retries = 3 calls.
      expect(yield* Ref.get(calls)).toBe(3)
    }),
  )

  it.effect("propagates RetryPolicyValidationError when the policy is malformed", () =>
    Effect.gen(function* () {
      // Negative jitter factor → validation failure.
      const policy = Retry.Policy.immediate().withJitter(-1)
      const exit = yield* Effect.exit(Retry.toSchedule(policy))
      expect(exit._tag).toBe("Failure")
      if (exit._tag === "Failure") {
        const found = Cause.findError(exit.cause)
        expect(Result.isSuccess(found)).toBe(true)
        if (Result.isSuccess(found)) {
          expect(found.success).toBeInstanceOf(Retry.RetryPolicyValidationError)
        }
      }
    }),
  )
})

describe("Retry.evaluatePredicate", () => {
  it.each(["abc", "503", 1.5])("keeps typed public equality for status=%s", (status) =>
    Effect.gen(function* () {
      const raw = yield* Retry.toRawPredicate(Retry.Predicate.eq("status", 503))
      expect(Retry.evaluatePredicate(raw, { status })).toBe(false)
    }).pipe(Effect.runSync),
  )

  it.effect("schedules validate numeric properties while the public evaluator stays total", () =>
    Effect.gen(function* () {
      const integer = Retry.Predicate.eq("value", 503)
      const text = Retry.Predicate.startsWith("value", "9")
      for (const value of [
        Number.MAX_SAFE_INTEGER + 1,
        1.5,
        Infinity,
        1n << 63n,
        -(1n << 63n) - 1n,
      ]) {
        for (const predicate of [integer, text]) {
          const raw = yield* Retry.toRawPredicate(predicate)
          expect(Retry.evaluatePredicate(raw, { value })).toBe(false)
          const schedule = yield* Retry.toSchedule(Retry.Policy.immediate().onlyWhen(predicate), {
            properties: () => ({ value }),
          })
          const exit = yield* Effect.exit(collect(schedule, [null]))
          expect(exit._tag).toBe("Failure")
        }
      }
      for (const value of [
        Number.MAX_SAFE_INTEGER,
        Number.MIN_SAFE_INTEGER,
        (1n << 63n) - 1n,
        -(1n << 63n),
      ]) {
        const raw = yield* Retry.toRawPredicate(Retry.Predicate.eq("value", value))
        expect(Retry.evaluatePredicate(raw, { value })).toBe(true)
      }
    }),
  )

  it.effect(
    "schedules ignore inherited properties while the public helper keeps plain lookups",
    () =>
      Effect.gen(function* () {
        for (const property of ["constructor", "toString"]) {
          const unequal = yield* Retry.toRawPredicate(Retry.Predicate.neq(property, "retryable"))
          const exists = yield* Retry.toRawPredicate(Retry.Predicate.exists(property))
          expect(Retry.evaluatePredicate(unequal, {})).toBe(true)
          expect(Retry.evaluatePredicate(exists, {})).toBe(false)
          for (const predicate of [
            Retry.Predicate.eq(property, "retryable"),
            Retry.Predicate.oneOf(property, ["retryable"]),
            Retry.Predicate.startsWith(property, "retry"),
          ]) {
            const raw = yield* Retry.toRawPredicate(predicate.not())
            expect(Retry.evaluatePredicate(raw, {})).toBe(true)
            expect(Retry.evaluatePredicate(raw, { [property]: "stop" })).toBe(true)
            const filtered = Retry.Policy.periodic(Duration.millis(50)).onlyWhen(predicate)
            const fallback = Retry.Policy.periodic(Duration.millis(200))
            for (const policy of [filtered.union(fallback), filtered.andThen(fallback)]) {
              const schedule = yield* Retry.toSchedule(policy)
              const { decisions } = yield* collect(schedule, [null])
              expect(decisions.map((decision) => decision.delayMillis)).toEqual([200])
            }
          }
        }
      }),
  )

  it.effect("schedules preserve missing properties and follow host coercions", () =>
    Effect.gen(function* () {
      const missing = Retry.Predicate.eq("status", 503)
      const cases: Array<[Retry.Predicate, Retry.PredicateContext, boolean]> = [
        [missing.not(), {}, false],
        [missing.or(Retry.Predicate.always()), {}, true],
        [missing.and(Retry.Predicate.never()).not(), {}, true],
        [missing.or(Retry.Predicate.never()).not(), {}, false],
        [missing, { status: "503" }, true],
        [Retry.Predicate.gt("status", "10"), { status: 9 }, true],
        [Retry.Predicate.gt("text", "\uE000"), { text: "\u{10000}" }, true],
        [Retry.Predicate.lt("flag", true), { flag: false }, true],
        [Retry.Predicate.startsWith("status", "50"), { status: 503 }, true],
        [Retry.Predicate.oneOf("status", [false, 503]), { status: "503" }, true],
      ]
      for (const [predicate, properties, expected] of cases) {
        const schedule = yield* Retry.toSchedule(Retry.Policy.immediate().onlyWhen(predicate), {
          properties: () => properties,
        })
        const { decisions } = yield* collect(schedule, [null])
        expect(decisions.length === 1).toBe(expected)
      }
      for (const status of [false, "abc", 1.5, "0x1f7", "5_03", "503\n", "9223372036854775808"]) {
        const schedule = yield* Retry.toSchedule(Retry.Policy.immediate().onlyWhen(missing), {
          properties: () => ({ status }),
        })
        const exit = yield* Effect.exit(collect(schedule, [null]))
        expect(exit._tag).toBe("Failure")
      }
      const oneOf = yield* Retry.toSchedule(
        Retry.Policy.immediate().onlyWhen(Retry.Predicate.oneOf("status", [false, 502])),
        { properties: () => ({ status: "503" }) },
      )
      const exit = yield* Effect.exit(collect(oneOf, [null]))
      expect(exit._tag).toBe("Failure")
      const shortCircuit = yield* Retry.toRawPredicate(Retry.Predicate.always().or(missing))
      expect(Retry.evaluatePredicate(shortCircuit, { status: false })).toBe(true)
    }),
  )

  it.effect("missing filters give up their branch while coercion errors propagate", () =>
    Effect.gen(function* () {
      const missing = Retry.Predicate.eq("status", 503)
      const filtered = Retry.Policy.periodic(Duration.millis(50)).onlyWhen(missing.not())
      const fallback = Retry.Policy.periodic(Duration.millis(200))
      for (const policy of [
        filtered.union(fallback),
        fallback.union(filtered),
        filtered.andThen(fallback),
      ]) {
        const schedule = yield* Retry.toSchedule(policy)
        const { decisions } = yield* collect(schedule, [null])
        expect(decisions.map((d) => d.delayMillis)).toEqual([200])
      }
      const intersect = yield* Retry.toSchedule(filtered.intersect(fallback))
      const { decisions, done } = yield* collect(intersect, [null])
      expect(decisions).toHaveLength(0)
      expect(done).toBe(true)
      const invalid = Retry.Policy.immediate().onlyWhen(missing)
      for (const policy of [invalid.union(fallback), invalid.andThen(fallback)]) {
        const schedule = yield* Retry.toSchedule(policy, { properties: () => ({ status: false }) })
        const exit = yield* Effect.exit(collect(schedule, [null]))
        expect(exit._tag).toBe("Failure")
      }
    }),
  )

  it("evaluates equality, inequality and ordering on integers", () =>
    Effect.gen(function* () {
      const pred = yield* Retry.toRawPredicate(
        Retry.Predicate.gte(Retry.Props.statusCode, 500).and(
          Retry.Predicate.neq(Retry.Props.statusCode, 501),
        ),
      )
      expect(Retry.evaluatePredicate(pred, { [Retry.Props.statusCode]: 500 })).toBe(true)
      expect(Retry.evaluatePredicate(pred, { [Retry.Props.statusCode]: 503 })).toBe(true)
      expect(Retry.evaluatePredicate(pred, { [Retry.Props.statusCode]: 501 })).toBe(false)
      expect(Retry.evaluatePredicate(pred, { [Retry.Props.statusCode]: 404 })).toBe(false)
      expect(Retry.evaluatePredicate(pred, {})).toBe(false)
    }).pipe(Effect.runSync))

  it("evaluates oneOf, exists, and string ops", () =>
    Effect.gen(function* () {
      const pred = yield* Retry.toRawPredicate(
        Retry.Predicate.oneOf(Retry.Props.verb, ["GET", "HEAD"])
          .and(Retry.Predicate.exists(Retry.Props.uriHost))
          .and(Retry.Predicate.startsWith(Retry.Props.uriPath, "/api/")),
      )
      expect(
        Retry.evaluatePredicate(pred, {
          verb: "GET",
          "uri-host": "example.com",
          "uri-path": "/api/v1/users",
        }),
      ).toBe(true)
      expect(
        Retry.evaluatePredicate(pred, {
          verb: "POST",
          "uri-host": "example.com",
          "uri-path": "/api/v1/users",
        }),
      ).toBe(false)
      expect(
        Retry.evaluatePredicate(pred, {
          verb: "GET",
          "uri-path": "/api/v1/users",
        }),
      ).toBe(false)
      expect(
        Retry.evaluatePredicate(pred, {
          verb: "GET",
          "uri-host": "example.com",
          "uri-path": "/static/asset",
        }),
      ).toBe(false)
    }).pipe(Effect.runSync))

  it("evaluates pred-true/pred-false/not", () =>
    Effect.gen(function* () {
      const t = yield* Retry.toRawPredicate(Retry.Predicate.always())
      const f = yield* Retry.toRawPredicate(Retry.Predicate.never())
      const not = yield* Retry.toRawPredicate(Retry.Predicate.always().not())
      expect(Retry.evaluatePredicate(t, {})).toBe(true)
      expect(Retry.evaluatePredicate(f, {})).toBe(false)
      expect(Retry.evaluatePredicate(not, {})).toBe(false)
    }).pipe(Effect.runSync))

  it("supports glob matching via prop-matches", () =>
    Effect.gen(function* () {
      const pred = yield* Retry.toRawPredicate(
        Retry.Predicate.matchesGlob(Retry.Props.uriPath, "/api/*/users"),
      )
      expect(Retry.evaluatePredicate(pred, { "uri-path": "/api/v1/users" })).toBe(true)
      expect(Retry.evaluatePredicate(pred, { "uri-path": "/api/v2/users" })).toBe(true)
      expect(Retry.evaluatePredicate(pred, { "uri-path": "/api/v1/posts" })).toBe(false)
    }).pipe(Effect.runSync))
})
