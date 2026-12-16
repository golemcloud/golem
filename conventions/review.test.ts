import { describe, expect, test } from 'bun:test'
import { canSkip, review, validReasoner, type Bundle, type Check } from './review'

const check: Check = {
	id: 'packet', incomplete: [], state: {
		rule: { id: 'private-state', policy: 'Keep owned state private', exceptions: [], context: [] },
		candidate: { id: 'candidate', path: 'cli/context.rs', startLine: 10, endLine: 12, text: 'pub struct Context {\n    value: u32,\n}' }, context: [],
	},
}
const compliant = () => ({ model: 'jev-1.14.0', answers: { fit: { type: 'choice', choice: 'compliant', probabilities: { compliant: 0.8, violation: 0.1, insufficient_context: 0.1 } } } })
const reason = () => ({ decision: 'compliant', explanation: 'private-state: the stored value is private in candidate lines 1–3.', candidateEvidenceID: 'candidate', candidateStart: 1, candidateEnd: 3, evidenceIDs: ['candidate'] })
const bundle = (...checks: Check[]): Bundle => ({ base: 'base', head: 'head', checks, ledger: [] })
const signal = () => new AbortController().signal

describe('advisory convention review', () => {
	test('shadow mode reasons even high-confidence compliant inputs', async () => {
		const report = await review(bundle(check), { decide: async () => compliant(), generate: async () => reason() } as any, 'T-test', { maxCalls: 2, skipCompliant: false, signal: signal() }, async () => {})
		expect(report.results[0].status).toBe('reviewed')
		expect(report.results[0].reasoner).toEqual(reason())
		expect(report.calls).toBe(2)
	})
	test('only explicit, complete checks on the evaluated version can skip', async () => {
		const report = await review(bundle(check, { ...check, id: 'missing', incomplete: ['Missing owner'] }), { decide: async () => compliant(), generate: async () => { throw Error('No reasoner should be needed') } } as any, 'T-test', { maxCalls: 3, skipCompliant: true, signal: signal() }, async () => {})
		expect(report.results.map(r => r.status)).toEqual(['skipped', 'incomplete'])
		expect(report.calls).toBe(1)
		const changedModel = compliant(); changedModel.model = 'jev-new'
		expect(canSkip(changedModel)).toBe(false)
		const malformed = compliant(); malformed.answers.fit.probabilities.violation = NaN
		expect(canSkip(malformed)).toBe(false)
		const boundary = compliant(); boundary.answers.fit.probabilities = { compliant: 0.70, violation: 0.2, insufficient_context: 0.1 }
		expect(canSkip(boundary)).toBe(true)
		boundary.answers.fit.probabilities = { compliant: 0.69, violation: 0.21, insufficient_context: 0.1 }
		expect(canSkip(boundary)).toBe(false)
	})
	test('a failed Jev call falls back and a one-call budget reserves reasoning', async () => {
		const ai = { decide: async () => { throw Error('Jev unavailable') }, generate: async () => reason() } as any
		const failed = await review(bundle(check), ai, 'T-test', { maxCalls: 2, skipCompliant: true, signal: signal() }, async () => {})
		expect(failed.results[0].status).toBe('reviewed')
		expect(failed.results[0].jevError).toContain('Jev unavailable')
		const limited = await review(bundle(check, { ...check, id: 'second' }), ai, 'T-test', { maxCalls: 1, skipCompliant: false, signal: signal() }, async () => {})
		expect(limited.results.map(r => r.status)).toEqual(['reviewed', 'budget-exhausted'])
		expect(limited.calls).toBe(1)
	})
	test('invalid citations and model failures never become reviewed results', async () => {
		for (const invalid of [
			{ ...reason(), evidenceIDs: ['invented'] }, { ...reason(), candidateStart: 0 },
			{ ...reason(), candidateEnd: 4 }, { ...reason(), candidateEvidenceID: 'other' },
			{ ...reason(), explanation: '' }, { ...reason(), decision: 'pass' },
		]) expect(validReasoner(invalid, check)).toBe(false)
		const result = await review(bundle(check), { generate: async () => ({ ...reason(), evidenceIDs: ['invented'] }) } as any, 'T-test', { maxCalls: 1, skipCompliant: false, signal: signal() }, async () => {})
		expect(result.results[0].status).toBe('unavailable')
		expect(result.results[0].error).toContain('citations')
	})
	test('cancellation and oversized evidence make no model requests', async () => {
		const controller = new AbortController(); controller.abort()
		const result = await review(bundle(check), {} as any, 'T-test', { maxCalls: 2, skipCompliant: false, signal: controller.signal }, async () => {})
		expect(result.calls).toBe(0)
		expect(result.results[0].status).toBe('cancelled')
		const oversized = structuredClone(check); oversized.state.candidate.text = 'é'.repeat(25_000)
		const large = await review(bundle(oversized), {} as any, 'T-test', { maxCalls: 2, skipCompliant: true, signal: signal() }, async () => {})
		expect(large.results[0].status).toBe('incomplete')
		expect(large.calls).toBe(0)
	})
})
