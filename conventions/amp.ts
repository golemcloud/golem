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
		name: 'check_conventions',
		description: 'Prepare scoped convention checks from local Git source, then use Amp Jev and reasoning. Opt-in advisory review only, not a complete PR review. Defaults to shadow mode (reason every complete input), 20 model calls and HEAD versus the working tree. Saves a source bundle and report under tmp/conventions. Costs Amp usage for Jev; reasoning uses normal model routing. Only invoke when the user requests convention checking or authorizes it as part of a review.',
		inputSchema: {
			type: 'object',
			properties: {
				base: { type: 'string', description: 'Git base revision; use the merge-base SHA for a branch review. Default HEAD.' },
				head: { type: 'string', description: 'Optional immutable Git head. Omit for staged, unstaged and untracked worktree changes.' },
				maxCalls: { type: 'integer', minimum: 1, maximum: 100, description: 'Total Jev plus reasoner request ceiling. Default 20.' },
				skipCompliant: { type: 'boolean', description: 'Explicit experimental opt-in to skip reasoning at 0.70 compliance for the evaluated Jev version. Default false.' },
			},
			additionalProperties: false,
		},
		async execute(input: { base?: string; head?: string; maxCalls?: number; skipCompliant?: boolean }, ctx) {
			if (busy) throw new Error('A convention check is already running in this plugin')
			if (!amp.system.workspaceRoot) throw new Error('Open the Golem repository first')
			busy = true
			try {
				const root = amp.helpers.filePathFromURI(amp.system.workspaceRoot)
				const args = ['run', '--quiet', '--locked', '--manifest-path', 'dev-tools/convention-check/Cargo.toml', '--', 'prepare', '--base', input.base ?? 'HEAD']
				if (input.head !== undefined) args.push('--head', input.head)
				ctx.signal.throwIfAborted()
				const { stdout } = await exec('cargo', args, { cwd: root, signal: ctx.signal, maxBuffer: 16 * 1024 * 1024 })
				const bundle = JSON.parse(stdout) as Bundle
				const bundleSHA256 = createHash('sha256').update(stdout).digest('hex')
				const directory = join(root, 'tmp', 'conventions')
				await mkdir(directory, { recursive: true, mode: 0o700 })
				const stem = join(directory, `${Date.now()}-${bundleSHA256.slice(0, 12)}`)
				await writeFile(stem + '.bundle.json', stdout, { flag: 'wx', mode: 0o600 })
				const save = async (report: unknown) => {
					await writeFile(stem + '.report.json.tmp', JSON.stringify({ threadID: ctx.thread.id, bundleSHA256, report }, null, 2), { mode: 0o600 })
					await rename(stem + '.report.json.tmp', stem + '.report.json')
				}
				const report = await review(bundle, amp.ai, ctx.thread.id, { maxCalls: input.maxCalls ?? 20, skipCompliant: input.skipCompliant ?? false, signal: ctx.signal }, save)
				const { ledger, results, ...summary } = report
				const counts: Record<string, number> = {}
				for (const result of results) counts[result.status] = (counts[result.status] ?? 0) + 1
				return JSON.stringify({
					reportPath: stem + '.report.json', bundlePath: stem + '.bundle.json', ...summary,
					changedFiles: ledger.length, counts,
					coverage: 'Scoped candidates only. Read the saved ledger for unavailable or unmatched source; counts are not whole-PR coverage.',
					results: results.filter(result => result.status === 'reviewed' || result.status === 'unavailable' || result.status === 'incomplete'),
				})
			} finally { busy = false }
		},
	})
}
