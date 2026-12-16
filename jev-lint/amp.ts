import { execFile } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdir, writeFile, rename } from 'node:fs/promises'
import { join } from 'node:path'
import { promisify } from 'node:util'
import type { PluginAPI } from '@ampcode/plugin'
import { review, type Bundle } from './review'

const exec = promisify(execFile)

export default function (amp: PluginAPI) {
	let busy = false
	amp.registerTool({
		name: 'jev_lint',
		description: 'Lint Git source against scoped YAML policies through the active Amp thread. YAML resolves models, custom choices, presets, evidence and budgets. Defaults to shadow mode and worktree changes. Saves bundle/report in tmp/jev-lint. Not whole-PR coverage or approval. Costs Amp usage with normal credential routing. Invoke only for explicitly authorized Jev linting; preparation and explain require no inference.',
		inputSchema: {
			type: 'object',
			properties: {
				mode: { type: 'string', enum: ['worktree', 'staged', 'range', 'pr'], description: 'Source snapshot mode. Default worktree, or range when head is supplied.' },
				pr: { type: 'string', description: 'Golem PR number or GitHub URL, with mode pr. Resolves exact head and merge base; can fetch Git objects without checkout.' },
				config: { type: 'string', description: 'Project YAML path. Default jev-lint/config.yaml. Rules/config always come from this trusted checkout.' },
				preset: { type: 'string', description: 'Named execution preset instead of the rule/project selected preset. Explicit execution fields still win.' },
				execution: { type: 'object', description: 'Partial decision, reasoning or routing settings, validated by the Rust preparer. Overrides rule settings. Cannot change run-wide budgets.' },
				base: { type: 'string', description: 'Git base revision; use the merge-base SHA for a branch review. Default HEAD.' },
				head: { type: 'string', description: 'Optional immutable Git head. Omit for staged, unstaged and untracked worktree changes.' },
				maxCalls: { type: 'integer', minimum: 1, maximum: 100, description: 'Override the YAML run-wide decision plus reasoner request ceiling.' },
			},
			additionalProperties: false,
		},
		async execute(input: { base?: string; head?: string; maxCalls?: number; mode?: string; pr?: string; config?: string; preset?: string; execution?: Record<string, unknown> }, ctx) {
			if (busy) throw new Error('A Jev lint run is already running in this plugin')
			if (!amp.system.workspaceRoot) throw new Error('Open the Golem repository first')
			busy = true
			try {
				const root = amp.helpers.filePathFromURI(amp.system.workspaceRoot)
				const args = ['run', '--quiet', '--locked', '--manifest-path', 'dev-tools/jev-lint/Cargo.toml', '--', 'prepare']
				for (const [key, value] of Object.entries(input)) {
					if (value !== undefined) args.push(key === 'maxCalls' ? '--max-calls' : `--${key}`, typeof value === 'object' ? JSON.stringify(value) : String(value))
				}
				ctx.signal.throwIfAborted()
				const { stdout } = await exec('cargo', args, { cwd: root, signal: ctx.signal, maxBuffer: 16 * 1024 * 1024 })
				const bundle = JSON.parse(stdout) as Bundle
				const bundleSHA256 = createHash('sha256').update(stdout).digest('hex')
				const directory = join(root, 'tmp', 'jev-lint')
				await mkdir(directory, { recursive: true, mode: 0o700 })
				const stem = join(directory, `${Date.now()}-${bundleSHA256.slice(0, 12)}`)
				await writeFile(stem + '.bundle.json', stdout, { flag: 'wx', mode: 0o600 })
				const save = async (report: unknown) => {
					await writeFile(stem + '.report.json.tmp', JSON.stringify({ threadID: ctx.thread.id, bundleSHA256, report }, null, 2), { mode: 0o600 })
					await rename(stem + '.report.json.tmp', stem + '.report.json')
				}
				const report = await review(bundle, amp.ai, ctx.thread.id, { signal: ctx.signal }, save)
				const { ledger, results, executions, ...summary } = report
				const counts: Record<string, number> = {}
				for (const result of results) counts[result.status] = (counts[result.status] ?? 0) + 1
				return JSON.stringify({
					reportPath: stem + '.report.json', bundlePath: stem + '.bundle.json', ...summary,
					changedFiles: ledger.length, counts,
					executionCount: executions.length,
					coverage: 'Scoped candidates only. Read the saved ledger for unavailable or unmatched source; counts are not whole-PR coverage.',
					results: results.filter(result => result.status === 'reviewed' || result.status === 'unavailable' || result.status === 'incomplete'),
				})
			} finally { busy = false }
		},
	})
}
