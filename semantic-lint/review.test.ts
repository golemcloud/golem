import assert from "node:assert/strict"
import { describe, test } from "node:test"
import { defaults, parseConfig, parseRule } from "./config.ts"
import type { Bundle, Check } from "./prepare.ts"
import { canSkip as allowSkip, review as runReview, validReasoner } from "./review.ts"

const check: Check = {
  id: "packet",
  change: "changed",
  incomplete: [],
  calibrationHash: "evaluated-rule",
  execution: {
    ...structuredClone(defaults),
    routing: {
      skipCompliant: false,
      threshold: 0.7,
      evaluatedModelVersion: "jev-1.14.0",
      evaluatedRuleHash: "evaluated-rule"
    }
  },
  state: {
    rule: parseRule({
      id: "private-state",
      language: "Rust",
      scope: { paths: ["cli/**/*.rs"] },
      selector: { kind: "struct_item" },
      policy: "Keep owned state private",
      exceptions: [],
      context: []
    }, parseConfig({})),
    candidate: {
      id: "candidate",
      role: "candidate",
      path: "cli/context.rs",
      startLine: 10,
      endLine: 12,
      text: "pub struct Context {\n    value: u32,\n}",
      startByte: 0,
      endByte: 39,
      sourceSha256: "source",
      snapshot: "head",
      selectionReason: "Syntax selector for candidate"
    },
    context: []
  }
}
const compliant = () => ({
  model: "jev-1.14.0",
  answers: {
    fit: {
      type: "choice",
      choice: "compliant",
      probabilities: { compliant: 0.8, violation: 0.1, insufficient_context: 0.1 }
    }
  }
})
const reason = () => ({
  answer: "compliant",
  decision: "compliant",
  explanation: "private-state: the stored value is private in candidate lines 1–3.",
  candidateEvidenceID: "candidate",
  candidateStart: 1,
  candidateEnd: 3,
  evidenceIDs: ["candidate"]
})
const bundle = (...checks: Check[]): Bundle => ({
  base: "base",
  head: "head",
  checks,
  ledger: [],
  config: parseConfig({}),
  configSHA256: "config",
  sourceMode: "range",
  pr: null,
  astGrep: "ast-grep 0.51.4",
  sources: {},
  baseSources: {},
  rulesSHA256: "rules"
})
const signal = () => new AbortController().signal

function review(input: Bundle, ai: any, options: { maxCalls: number; skipCompliant: boolean; signal?: AbortSignal }) {
  const prepared = structuredClone(input)
  prepared.config.run.maxCalls = options.maxCalls
  for (const check of prepared.checks) check.execution.routing.skipCompliant = options.skipCompliant
  return runReview(prepared, ai, "T-test", { signal: options.signal ?? signal() }, async () => {})
}
function canSkip(value: unknown) {
  const calibrated = structuredClone(check)
  calibrated.execution.routing.skipCompliant = true
  return allowSkip(value, calibrated)
}

describe("advisory semantic linting", () => {
  test("custom choices aggregate compliance and preserve configured requests", async () => {
    const custom = structuredClone(check)
    custom.execution.decision = {
      model: "openai/gpt-6-luna",
      question: "Which output route?",
      choices: { helper: "CLI helper", raw: "Raw protocol", direct: "Direct printing", unknown: "Missing evidence" },
      outcomes: { helper: "compliant", raw: "compliant", direct: "violation", unknown: "insufficient_context" }
    }
    custom.execution.reasoning = { model: "anthropic/claude-sonnet-5-5", effort: "medium", maxTokens: 2048 }
    custom.execution.routing = {
      skipCompliant: true,
      threshold: 0.8,
      evaluatedModelVersion: "evaluated-luna",
      evaluatedRuleHash: custom.calibrationHash
    }
    const answer = {
      model: "evaluated-luna",
      answers: {
        fit: {
          type: "choice",
          choice: "helper",
          probabilities: { helper: 0.45, raw: 0.36, direct: 0.15, unknown: 0.04 }
        }
      }
    }
    const input = bundle(custom)
    input.config.run.maxCalls = 2
    const ai = {
      decide: async (request: any) => {
        assert.equal(request.model, "openai/gpt-6-luna")
        assert.deepEqual(request.questions.fit.criteria, custom.execution.decision.choices)
        return answer
      },
      generate: async (request: any) => {
        assert.equal(request.model, "anthropic/claude-sonnet-5-5")
        assert.equal(request.reasoningEffort, "medium")
        assert.equal(request.maxTokens, 2048)
        assert.match(request.prompt, /Which output route\?/)
        return { ...reason(), answer: "helper" }
      }
    } as any
    assert.equal(
      (await runReview(input, ai, "T-test", { signal: signal() }, async () => {})).results[0]!.status,
      "skipped"
    )
    custom.execution.routing.threshold = 0.82
    assert.equal(
      (await runReview(input, ai, "T-test", { signal: signal() }, async () => {})).results[0]!.status,
      "reviewed"
    )
    custom.execution.routing.threshold = 0.8
    custom.calibrationHash = "changed-policy"
    assert.equal(allowSkip(answer, custom), false)
  })
  test("shadow mode reasons even high-confidence compliant inputs", async () => {
    const report = await review(bundle(check), { decide: async () => compliant(), generate: async () => reason() }, {
      maxCalls: 2,
      skipCompliant: false
    })
    assert.equal(report.results[0]!.status, "reviewed")
    assert.deepEqual(report.results[0]!.reasoner, reason())
    assert.equal(report.calls, 2)
  })
  test("only explicit complete checks on the evaluated version can skip", async () => {
    const report = await review(bundle(check, { ...check, id: "missing", incomplete: ["Missing owner"] }), {
      decide: async () => compliant(),
      generate: async () => {
        throw Error("No reasoner should be needed")
      }
    }, { maxCalls: 3, skipCompliant: true })
    assert.deepEqual(report.results.map((r) => r.status), ["skipped", "incomplete"])
    assert.equal(report.calls, 1)
    const changedModel = compliant()
    changedModel.model = "jev-new"
    assert.equal(canSkip(changedModel), false)
    const malformed = compliant()
    malformed.answers.fit.probabilities.violation = NaN
    assert.equal(canSkip(malformed), false)
    const boundary = compliant()
    boundary.answers.fit.probabilities = { compliant: 0.7, violation: 0.2, insufficient_context: 0.1 }
    assert.equal(canSkip(boundary), true)
    boundary.answers.fit.probabilities = { compliant: 0.69, violation: 0.21, insufficient_context: 0.1 }
    assert.equal(canSkip(boundary), false)
  })
  test("failed Jev calls fall back and a one-call budget reserves reasoning", async () => {
    const ai = {
      decide: async () => {
        throw Error("Jev unavailable")
      },
      generate: async () => reason()
    }
    const failed = await review(bundle(check), ai, { maxCalls: 2, skipCompliant: true })
    assert.equal(failed.results[0]!.status, "reviewed")
    assert.match(failed.results[0]!.jevError!, /Jev unavailable/)
    const limited = await review(bundle(check, { ...check, id: "second" }), ai, { maxCalls: 1, skipCompliant: false })
    assert.deepEqual(limited.results.map((r) => r.status), ["reviewed", "budget-exhausted"])
    assert.equal(limited.calls, 1)
  })
  test("invalid citations and model failures never become reviewed results", async () => {
    for (
      const invalid of [
        { ...reason(), evidenceIDs: ["invented"] },
        { ...reason(), candidateStart: 0 },
        { ...reason(), candidateEnd: 4 },
        { ...reason(), candidateEvidenceID: "other" },
        { ...reason(), explanation: "" },
        { ...reason(), decision: "pass" }
      ]
    ) assert.equal(validReasoner(invalid, check), false)
    const result = await review(bundle(check), { generate: async () => ({ ...reason(), evidenceIDs: ["invented"] }) }, {
      maxCalls: 1,
      skipCompliant: false
    })
    assert.equal(result.results[0]!.status, "unavailable")
    assert.match(result.results[0]!.error!, /citations/)
  })
  test("cancellation and oversized evidence make no model requests", async () => {
    const controller = new AbortController()
    controller.abort()
    const result = await review(bundle(check), {}, { maxCalls: 2, skipCompliant: false, signal: controller.signal })
    assert.equal(result.calls, 0)
    assert.equal(result.results[0]!.status, "cancelled")
    const oversized = structuredClone(check)
    oversized.state.candidate.text = "é".repeat(25000)
    const large = await review(bundle(oversized), {}, { maxCalls: 2, skipCompliant: true })
    assert.equal(large.results[0]!.status, "incomplete")
    assert.equal(large.calls, 0)
  })
})
