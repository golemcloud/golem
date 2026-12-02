import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const requireDocs = createRequire(new URL('../docs/package.json', import.meta.url));
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const outcomes = ['pass', 'fail', 'skip', 'timeout', 'blocked', 'not-run'];
const roles = ['release-baseline', 'restored-lts'];
const profiles = ['api', 'installed', 'bundled'];
const loadingModes = ['preinitialized', 'restored'];
const consumers = ['typescript', 'effect', 'scala', 'node-tool'];
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const canonical = value => Array.isArray(value) ? value.map(canonical) : value && typeof value === 'object'
  ? Object.fromEntries(Object.keys(value).sort().map(key => [key, canonical(value[key])])) : value;
const json = value => JSON.stringify(canonical(value), null, 2) + '\n';
const read = file => JSON.parse(fs.readFileSync(file, 'utf8'));
const text = value => {
  assert(typeof value === 'string' && value.trim(), 'missing text');
  return value;
};
const digest = value => assert.match(value, /^[a-f0-9]{64}$/, 'invalid SHA-256');
const unique = values => assert.equal(new Set(values).size, values.length, 'duplicate identity');
const escape = value => text(value).replace(/[&<>|{}\r\n]/g, c => `&#${c.charCodeAt(0)};`);

function physicalPath(file) {
  // Preserve symlink/.. traversal until the filesystem resolves existing ancestors.
  const drive = path.parse(file).root;
  let ancestor = path.isAbsolute(file) ? file : `${path.resolve(drive || '.')}${path.sep}${file.slice(drive.length)}`;
  const missing = [];
  for (;;) {
    try {
      return path.join(fs.realpathSync.native(ancestor), ...missing.reverse());
    } catch (error) {
      if (error.code !== 'ENOENT' || path.dirname(ancestor) === ancestor) throw error;
      assert(!fs.lstatSync(ancestor, { throwIfNoEntry: false })?.isSymbolicLink(), 'unsupported dangling publication alias');
      assert.notEqual(path.basename(ancestor), '..', 'unsupported unresolved parent traversal');
      missing.push(path.basename(ancestor));
      ancestor = path.dirname(ancestor);
    }
  }
}

function fileWithin(directory, relative) {
  text(relative);
  assert(!path.isAbsolute(relative) && !relative.split(/[\\/]/).includes('..'), 'evidence path escapes bundle');
  const base = fs.realpathSync(directory);
  const file = fs.realpathSync(path.resolve(base, relative));
  assert(file.startsWith(`${base}${path.sep}`), 'evidence path escapes bundle');
  assert(fs.statSync(file).isFile(), 'evidence is not a file');
  return file;
}

function checkedFile(directory, reference) {
  digest(reference.sha256);
  const file = fileWithin(directory, reference.path);
  assert.equal(hash(fs.readFileSync(file)), reference.sha256, `digest mismatch: ${reference.path}`);
  return file;
}

function totals(cases) {
  const result = Object.fromEntries(outcomes.map(outcome => [outcome, cases.filter(c => c.outcome === outcome).length]));
  result.selected = cases.length;
  result.flakyPasses = cases.filter(c => c.outcome === 'pass' && c.flaky).length;
  result.nonFlakyPasses = result.pass - result.flakyPasses;
  result.properlyImplemented = cases.filter(c => c.qualified).length;
  result.properlyImplementedPercent = cases.length ? Number((100 * result.properlyImplemented / cases.length).toFixed(2)) : 0;
  result.attempts = cases.reduce((sum, c) => sum + c.attempts.length, 0);
  return result;
}

function report(directory, reference, artifact, frozenInputs) {
  const file = checkedFile(directory, reference);
  const bundle = path.dirname(file);
  const checksums = read(checkedFile(directory, reference.checksums));
  assert.equal(checksums['report.json'], reference.sha256, 'report not sealed');
  for (const [relative, sha256] of Object.entries(checksums)) checkedFile(bundle, { path: relative, sha256 });
  const report = read(file);
  assert.equal(report.schemaVersion, 1);
  assert.equal(report.complete, true, 'incomplete report');
  assert(Array.isArray(report.executions) && report.executions.length, 'missing executions');
  unique(report.executions.map(e => e.id));
  const selected = report.executions.filter(e => e.selected);
  assert(selected.length, 'missing selected executions');
  assert(checksums['plan.json'] && checksums['selection.json'], 'missing frozen inventory or selection');
  const plan = read(fileWithin(bundle, 'plan.json'));
  const selection = read(fileWithin(bundle, 'selection.json'));
  assert.equal(plan.schemaVersion, 1);
  unique(plan.executions.map(e => e.id));
  unique(selection);
  assert.deepEqual([...selection].sort(), selected.map(e => e.id).sort(), 'selection mismatch');
  const keys = [];
  const inputs = new Map();
  for (const entry of selected) {
    const planned = plan.executions.find(e => e.id === entry.id);
    assert(planned, 'execution absent from inventory');
    assert.equal(entry.identity, hash(json(planned)), 'execution identity mismatch');
    for (const field of ['profile', 'artifactRole', 'consumer', 'source', 'runner', 'toolchain', 'inputs', 'lane']) assert.deepEqual(entry[field], planned[field], 'execution input mismatch');
    assert.equal(entry.lane, artifact.loading, 'loading mode mismatch');
    for (const [relative, sha256] of Object.entries(entry.inputs)) {
      assert.equal(checksums[`executions/${entry.id}/${relative}`], sha256, 'unsealed execution input');
      if (inputs.has(relative)) assert.equal(inputs.get(relative), sha256, 'contradictory execution inputs');
      inputs.set(relative, sha256);
    }
    assert.deepEqual(entry.cases.map(c => [c.id, c.fixture, c.classification]), planned.cases.map(c => [c.id, c.fixture, c.classification]), 'case inventory mismatch');
    assert.deepEqual(entry.behaviorCases, planned.behaviorCases, 'behavior declaration mismatch');
    assert.equal(entry.complete, true, 'incomplete execution');
    assert.equal(entry.artifactRole, artifact.role, 'artifact role mismatch');
    assert.equal(entry.consumer, artifact.consumer, 'consumer mismatch');
    assert(profiles.includes(entry.profile), 'unknown loading profile');
    const component = artifact.components.find(c => c.execution === entry.id);
    assert(component, 'missing execution component');
    assert.equal(entry.component?.digest, component.digest, 'component mismatch');
    assert.equal(entry.component?.algorithm, component.algorithm, 'component algorithm mismatch');
    const componentPath = `executions/${entry.id}/component.json`;
    assert(checksums[componentPath], 'unsealed component evidence');
    const retained = read(fileWithin(bundle, componentPath));
    assert.deepEqual(retained, entry.component, 'component evidence mismatch');
    assert.equal(retained.identity, entry.identity, 'component evidence identity mismatch');
    assert.equal(retained.features, entry.runner?.component, 'component feature mismatch');
    assert(artifact.features.includes(retained.features), 'artifact component feature mismatch');
    const wasmPath = `executions/${entry.id}/component.wasm`;
    if (fs.existsSync(path.join(bundle, wasmPath))) {
      assert(checksums[wasmPath], 'unsealed component bytes');
      if (retained.algorithm === 'sha256') assert.equal(retained.digest, hash(fs.readFileSync(fileWithin(bundle, wasmPath))), 'component bytes mismatch');
    }
    assert.equal(entry.source?.revision, artifact.runtimeRevision, 'runtime source mismatch');
    assert(Array.isArray(entry.cases) && entry.cases.length, 'empty inventory');
    for (const c of entry.cases) {
      text(c.id); text(c.fixture); text(c.classification);
      assert(outcomes.includes(c.outcome) && c.outcome !== 'not-run', 'unknown or missing outcome');
      assert(['behavior', 'import', 'unclassified'].includes(c.coverage), 'unclassified coverage');
      assert(Array.isArray(c.attempts), 'missing attempts');
      unique(c.attempts.map(a => a.ordinal));
      assert(c.attempts.every(a => outcomes.includes(a.outcome) && a.outcome !== 'not-run'), 'incomplete attempt');
      for (const [index, attempt] of c.attempts.entries()) {
        assert.equal(attempt.ordinal, index + 1, 'non-contiguous attempt');
        assert.equal(attempt.caseId, c.id, 'attempt case mismatch');
        assert.equal(attempt.identity, entry.identity, 'stale attempt');
        assert(checksums[attempt.evidence], 'unsealed attempt');
        const start = read(fileWithin(bundle, attempt.evidence));
        assert.equal(start.identity, attempt.identity, 'attempt evidence identity mismatch');
        assert.equal(start.caseId, c.id, 'attempt evidence case mismatch');
        assert.equal(start.ordinal, attempt.ordinal, 'attempt evidence ordinal mismatch');
        const finishPath = path.posix.join(path.posix.dirname(attempt.evidence), 'finish.json');
        assert(checksums[finishPath], 'unsealed attempt finish');
        const finish = read(fileWithin(bundle, finishPath));
        for (const field of ['identity', 'caseId', 'ordinal', 'outcome']) assert.equal(finish[field], attempt[field], 'contradictory raw attempt');
      }
      if (c.attempts.length) assert.equal(c.outcome, c.attempts.at(-1).outcome, 'contradictory attempts');
      else assert(['skip', 'blocked'].includes(c.outcome), 'missing attempt');
      assert.equal(c.flaky, c.outcome === 'pass' && c.attempts.some(a => a.outcome !== 'pass'), 'flaky mismatch');
      assert.equal(c.qualified, c.outcome === 'pass' && !c.flaky && c.coverage === 'behavior' && entry.behaviorCases.includes(c.id), 'qualification mismatch');
      if (c.outcome !== 'pass') text(c.reason);
      keys.push(JSON.stringify([entry.profile, c.id]));
    }
    assert.deepEqual(entry.totals, totals(entry.cases), 'execution totals mismatch');
  }
  unique(keys);
  for (const files of Object.values(frozenInputs)) for (const [relative, sha256] of Object.entries(files)) {
    assert.equal(inputs.get(relative), sha256, `frozen input mismatch: ${relative}`);
  }
  assert.deepEqual(report.totals, totals(selected.flatMap(e => e.cases)), 'report totals mismatch');
  return selected;
}

function identity(artifact) {
  for (const field of ['id', 'role', 'consumer', 'loading', 'golemVersion', 'golemRevision', 'runtimeVersion', 'runtimeRevision', 'sdkVersion', 'nodeVersion', 'hostVersion']) text(artifact[field]);
  assert(roles.includes(artifact.role), 'unknown artifact role');
  assert(consumers.includes(artifact.consumer), 'unknown consumer');
  assert(loadingModes.includes(artifact.loading), 'unknown loading mode');
  digest(artifact.templateSha256); digest(artifact.hostSha256);
  assert(Array.isArray(artifact.components) && artifact.components.length, 'missing execution components');
  unique(artifact.components.map(c => c.execution));
  for (const component of artifact.components) {
    text(component.execution); digest(component.digest);
    assert(['sha256', 'blake3'].includes(component.algorithm), 'unknown component digest algorithm');
  }
  assert(Array.isArray(artifact.features) && artifact.features.length, 'missing features');
  unique(artifact.features);
  return Object.fromEntries(Object.entries(artifact).filter(([key]) => !['report', 'qualification'].includes(key)));
}

function qualify(directory, artifact) {
  const file = checkedFile(directory, artifact.qualification);
  const qualification = read(file);
  assert.equal(qualification.schemaVersion, 1);
  assert.equal(qualification.status, 'passed', 'missing successful qualification');
  assert.deepEqual(qualification.artifact, identity(artifact), 'qualification identity mismatch');
  const required = artifact.consumer === 'node-tool' ? ['metadata', 'invocation'] : ['metadata', 'invocation', 'snapshot-rpc', 'full-replay'];
  assert(Array.isArray(qualification.checks), 'missing qualification checks');
  unique(qualification.checks.map(check => check.kind));
  for (const kind of required) {
    const check = qualification.checks.find(check => check.kind === kind);
    assert.equal(check?.outcome, 'pass', `missing qualification: ${kind}`);
    assert(Array.isArray(check.evidence) && check.evidence.length, 'missing qualification evidence');
    for (const reference of check.evidence) {
      const recordFile = checkedFile(path.dirname(file), reference);
      const record = read(recordFile);
      assert.equal(record.schemaVersion, 1);
      assert.equal(record.kind, kind, 'qualification evidence kind mismatch');
      assert.equal(record.outcome, 'pass', 'qualification evidence failed');
      assert.deepEqual(record.artifact, identity(artifact), 'qualification evidence artifact mismatch');
      assert(Array.isArray(record.rawEvidence) && record.rawEvidence.length, 'missing raw qualification evidence');
      for (const raw of record.rawEvidence) checkedFile(path.dirname(recordFile), raw);
    }
  }
}

export function loadCampaign(manifestPath) {
  const campaign = read(manifestPath);
  assert.equal(campaign.schemaVersion, 1);
  assert.match(campaign.docsVersion, /^(next|v\d+\.\d+)$/);
  if (campaign.status === 'pending') {
    text(campaign.reason);
    assert(!campaign.artifacts && !campaign.apis, 'pending campaign cannot contain results');
    return campaign;
  }
  assert(['measured', 'contract-fixture'].includes(campaign.status), 'unknown campaign status');
  text(campaign.id); text(campaign.frozenAt);
  assert(Number.isFinite(Date.parse(campaign.frozenAt)), 'invalid freeze date');
  for (const field of ['suiteSha256', 'inventorySha256', 'workflowSha256', 'locksSha256']) digest(campaign[field]);
  assert(Array.isArray(campaign.artifacts) && campaign.artifacts.length, 'missing artifacts');
  campaign.artifacts.sort((a, b) => a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
  unique(campaign.artifacts.map(a => a.id));
  unique(campaign.artifacts.map(a => JSON.stringify([a.role, a.consumer, a.loading])));
  const directory = path.dirname(path.resolve(manifestPath));
  const frozenInputs = read(checkedFile(directory, campaign.frozenInputs));
  assert.deepEqual(Object.keys(frozenInputs).sort(), ['suite', 'inventory', 'workflow', 'locks'].sort(), 'missing frozen input categories');
  for (const [kind, files] of Object.entries(frozenInputs)) {
    assert(files && typeof files === 'object' && !Array.isArray(files) && Object.keys(files).length, 'empty frozen input category');
    for (const sha256 of Object.values(files)) digest(sha256);
    assert.equal(hash(json(files)), campaign[`${kind}Sha256`], 'frozen input manifest mismatch');
  }
  const apiInventory = read(checkedFile(directory, campaign.apiInventory));
  assert(Array.isArray(apiInventory) && apiInventory.length, 'missing API inventory');
  unique(apiInventory);
  const rows = [];
  for (const artifact of campaign.artifacts) {
    identity(artifact); qualify(directory, artifact);
    for (const execution of report(directory, artifact.report, artifact, frozenInputs)) {
      for (const field of ['suiteSha256', 'inventorySha256', 'workflowSha256', 'locksSha256']) {
        assert.equal(artifact[field], campaign[field], `campaign ${field} mismatch`);
      }
      let row = rows.find(r => r.artifact === artifact.id && r.profile === execution.profile);
      if (!row) {
        row = { artifact: artifact.id, role: artifact.role, consumer: artifact.consumer, loading: artifact.loading,
          profile: execution.profile, executions: [], cases: [] };
        rows.push(row);
      }
      row.executions.push(execution.id);
      row.cases.push(...execution.cases);
      row.totals = totals(row.cases);
    }
  }
  for (const consumer of consumers) for (const loading of [...new Set(campaign.artifacts.filter(a => a.consumer === consumer).map(a => a.loading))]) {
    const pair = campaign.artifacts.filter(a => a.consumer === consumer && a.loading === loading);
    assert.deepEqual(pair.map(a => a.role).sort(), [...roles].sort(), `missing artifact pair: ${consumer}/${loading}`);
    const inventories = pair.map(a => rows.filter(r => r.artifact === a.id).flatMap(r => r.cases.map(c => [r.profile, c.id, c.fixture])).sort());
    assert.deepEqual(inventories[0], inventories[1], 'paired inventory mismatch');
    assert.deepEqual([...new Set(rows.filter(r => r.artifact === pair[0].id).map(r => r.profile))].sort(), [...profiles].sort(), 'missing execution profile');
  }
  for (const consumer of consumers) assert(campaign.artifacts.some(a => a.consumer === consumer), `missing consumer: ${consumer}`);
  for (const loading of loadingModes) assert(campaign.artifacts.some(a => a.loading === loading), `missing loading mode: ${loading}`);
  assert(Array.isArray(campaign.apis) && campaign.apis.length, 'missing API classifications');
  campaign.apis.sort((a, b) => a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
  unique(campaign.apis.map(api => api.id));
  assert.deepEqual(campaign.apis.map(api => api.id).sort(), [...apiInventory].sort(), 'API inventory mismatch');
  for (const api of campaign.apis) {
    assert.match(api.id, /^[a-z][a-z0-9-]*$/);
    assert(['Supported', 'Partial', 'Adapted', 'Unavailable'].includes(api.status), 'unclassified API');
    text(api.reason); text(api.alternative);
    assert(Array.isArray(api.cases) && api.cases.length, 'missing API evidence references');
    for (const reference of api.cases) assert(rows.some(r => r.artifact === reference.artifact && r.profile === reference.profile && r.cases.some(c => c.id === reference.id)), 'unknown API evidence');
  }
  const Slugger = requireDocs('github-slugger').default;
  const { unified } = requireDocs('unified');
  const remarkParse = requireDocs('remark-parse').default;
  const remarkMdx = requireDocs('remark-mdx').default;
  const { toString } = requireDocs('mdast-util-to-string');
  const { visit } = requireDocs('unist-util-visit');
  const slugger = new Slugger();
  const tree = unified().use(remarkParse).use(remarkMdx).parse(renderCampaign({ ...campaign, rows, apis: [] }));
  visit(tree, 'heading', node => {
    if (node.depth !== 1) slugger.slug(toString(node));
  });
  for (const api of campaign.apis) assert.equal(slugger.slug(api.id), api.id, 'reserved chart anchor');
  const worker = campaign.apis.find(api => api.id === 'worker-threads');
  assert.equal(worker?.status, 'Partial', 'Workers must remain Partial');
  for (const limit of ['SharedArrayBuffer', 'DataCloneError', 'private heap', 'S8']) assert(worker.reason.includes(limit), 'missing Worker limitation');
  for (const id of ['pino-record-flush', 'pino-worker-transport']) assert(campaign.apis.some(api => api.id === id), `missing profile: ${id}`);
  assert.equal(campaign.apis.find(api => api.id === 'pino-worker-transport').status, 'Unavailable');
  return { ...campaign, rows };
}

export function renderCampaign(campaign) {
  const lines = ['# Node.js compatibility', ''];
  if (campaign.status === 'pending') {
    lines.push('## Qualification pending', '', escape(campaign.reason), '',
      'No paired measured campaign is admitted. Build success, successful imports and historical classifications are not behavioral results.', '');
  } else {
    if (campaign.status === 'contract-fixture') lines.push('**Contract fixture — not a measured campaign.**', '');
    lines.push(`Campaign: ${escape(campaign.id)}. Frozen: ${escape(campaign.frozenAt)}.`, '',
      'Other outcomes are shown in this order: fail / skip / timeout / blocked / not-run. All remain in the denominator.', '');
    const groups = new Map();
    for (const row of campaign.rows) {
      const key = `${row.consumer} / ${row.loading} / ${row.profile}`;
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(row);
    }
    for (const [group, rows] of groups) {
      lines.push(`## ${group}`, '', '| Artifact role | Cases | Stable pass | Flaky pass | Implemented | Other outcomes |',
        '| --- | ---: | ---: | ---: | ---: | --- |');
      for (const row of rows) {
        const t = row.totals;
        lines.push(`| ${row.role} | ${t.selected} | ${t.nonFlakyPasses} | ${t.flakyPasses} | ${t.properlyImplemented}/${t.selected} | ${t.fail} / ${t.skip} / ${t.timeout} / ${t.blocked} / ${t['not-run']} |`);
      }
      lines.push('');
    }
    lines.push('', 'All selected cases stay in the denominator. Flaky and import-only passes do not count as implemented. Support classifications are separate from outcomes.', '');
    for (const api of campaign.apis) lines.push(`## ${escape(api.id)}`, '',
      `**${api.status}.** ${escape(api.reason)}`, '', `Alternative: ${escape(api.alternative)}`, '');
    lines.push('## Artifact identities', '');
    for (const artifact of campaign.artifacts) lines.push(`### ${escape(artifact.id)}`, '',
      `Golem ${escape(artifact.golemVersion)}; runtime ${escape(artifact.runtimeVersion)}; SDK/tool ${escape(artifact.sdkVersion)}; Node ${escape(artifact.nodeVersion)}.`, '',
      `Template SHA-256: \`${artifact.templateSha256}\`. Host SHA-256: \`${artifact.hostSha256}\`.`, '');
  }
  lines.push('## Limits and evidence', '',
    'Workers are Partial. SharedArrayBuffer posting raises DataCloneError. Private heap state is lost at a snapshot cut; the application recreates the Worker during a later invocation. Applicable S8 busy fallback limits remain: no automatic snapshots, full-oplog recovery, admission pauses, manual-update drain timeouts and no idleTtl expiry until idle observation is qualified.', '',
    'Ordinary Pino record delivery and pre-return flush are separate from unsupported pino.transport()/thread-stream Worker transports. Imports alone establish neither behavior nor recovery.', '',
    'Installed packages, bundled packages, preinitialized components and restored components are separate profiles. Temporary CI retention is not permanent evidence publication. No performance result or numerical release target is inferred here.', '');
  return lines.join('\n');
}

export function admitCampaign(manifestPath, releasePath) {
  const campaign = loadCampaign(manifestPath);
  assert.equal(campaign.status, 'measured', 'release requires a measured, qualified pair');
  const release = read(releasePath);
  assert.equal(release.schemaVersion, 1);
  assert.equal(release.campaignSha256, hash(fs.readFileSync(manifestPath)), 'stale campaign digest');
  assert.equal(release.docsVersion, campaign.docsVersion, 'release docs version mismatch');
  assert(Array.isArray(release.artifacts));
  assert.deepEqual([...release.artifacts].sort((a, b) => a.id < b.id ? -1 : a.id > b.id ? 1 : 0), campaign.artifacts.map(identity), 'release artifact identity mismatch');
  assert(Array.isArray(release.runtimeLinks) && release.runtimeLinks.length, 'missing runtime link evidence');
  unique(release.runtimeLinks.map(item => item.artifact));
  assert.deepEqual(release.runtimeLinks.map(item => item.artifact).sort(), campaign.artifacts.map(a => a.id).sort(), 'missing artifact runtime links');
  for (const links of release.runtimeLinks) {
    const emittedFile = checkedFile(path.dirname(releasePath), links.emitted);
    assert.equal(read(emittedFile).artifact, links.artifact, 'runtime link artifact mismatch');
    const htmlFile = checkedFile(path.dirname(releasePath), links.html);
    checkEmittedLinks(campaign, emittedFile, htmlFile);
  }
  return campaign;
}

export function checkEmittedLinks(campaign, emittedPath, htmlPath) {
  assert.notEqual(campaign.status, 'pending', 'no qualified artifact page');
  const emitted = read(emittedPath);
  assert.equal(emitted.schemaVersion, 1);
  const artifact = campaign.artifacts.find(a => a.id === emitted.artifact);
  assert(artifact, 'unknown emitting artifact');
  assert.equal(emitted.templateSha256, artifact.templateSha256, 'emitting artifact mismatch');
  const evidence = fs.readFileSync(checkedFile(path.dirname(emittedPath), emitted.evidence), 'utf8');
  const html = fs.readFileSync(htmlPath, 'utf8');
  const anchors = [];
  const visit = node => {
    for (const attribute of node.attrs ?? []) if (attribute.name === 'id') anchors.push(attribute.value);
    for (const child of node.childNodes ?? []) visit(child);
  };
  const { parse } = requireDocs('parse5');
  visit(parse(html));
  assert(Array.isArray(emitted.urls) && emitted.urls.length, 'missing emitted URLs');
  const captured = new Set(evidence.match(/https?:\/\/[^\s<>"'`\\]+/g) ?? []);
  for (const value of emitted.urls) {
    assert(captured.has(value), 'URL absent from runtime output');
    const url = new URL(value);
    assert.equal(url.origin, 'https://learn.golem.cloud', 'unexpected chart origin');
    assert.equal(url.pathname, `/${campaign.docsVersion}/develop/nodejs-compatibility`, 'wrong artifact page version');
    assert(url.hash, 'missing chart anchor');
    const anchor = decodeURIComponent(url.hash.slice(1));
    assert(campaign.apis.some(api => api.id === anchor), 'unknown chart API');
    const matches = anchors.filter(value => value === anchor).length;
    assert(matches, 'anchor absent from rendered HTML');
    assert.equal(matches, 1, 'ambiguous chart anchor');
  }
}

export function main(args) {
  const [operation, manifest = path.join(root, 'docs/compatibility/campaign.json'), target] = args;
  if (operation === 'admit') {
    assert(target, 'release identity file required'); admitCampaign(manifest, target); return;
  }
  if (operation === 'links') {
    assert(target && args[3], 'emitted URL evidence and rendered HTML required');
    checkEmittedLinks(loadCampaign(manifest), target, args[3]); return;
  }
  assert(['generate', 'check', 'export'].includes(operation), 'Usage: node-compatibility.mjs generate|check [campaign.json] [page.mdx] | export <campaign.json> <directory> | admit <campaign.json> <release.json> | links <campaign.json> <emitted.json> <rendered.html>');
  const campaign = loadCampaign(manifest);
  if (operation === 'export') assert(target, 'export directory required');
  const output = target ?? path.join(root, `docs/src/content/${campaign.docsVersion}/develop/nodejs-compatibility.mdx`);
  const outputs = operation === 'export' ? [output, ...['report.json', 'report.md', 'report.mdx'].map(file => path.join(output, file))] : [output];
  const content = physicalPath(path.join(root, 'docs/src/content'));
  const destinations = outputs.map(physicalPath);
  if (physicalPath(manifest) === physicalPath(path.join(root, 'docs/compatibility/campaign.json')) || destinations.some(destination => destination === content || destination.startsWith(`${content}${path.sep}`))) {
    assert.notEqual(campaign.status, 'contract-fixture', 'contract fixtures cannot be published');
  }
  if (operation === 'export') {
    fs.mkdirSync(target, { recursive: true });
    fs.writeFileSync(path.join(target, 'report.json'), json(campaign));
    fs.writeFileSync(path.join(target, 'report.md'), renderCampaign(campaign));
    fs.writeFileSync(path.join(target, 'report.mdx'), renderCampaign(campaign));
    return;
  }
  const rendered = renderCampaign(campaign);
  if (operation === 'check') assert.equal(fs.readFileSync(output, 'utf8'), rendered, 'compatibility page drift; run generate');
  else fs.writeFileSync(output, rendered);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { main(process.argv.slice(2)); } catch (error) { console.error(error.message); process.exitCode = 1; }
}
