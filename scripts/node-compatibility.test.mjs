import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { createHash } from 'node:crypto';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { loadCampaign, renderCampaign, admitCampaign, checkEmittedLinks, main } from './node-compatibility.mjs';

const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const canonical = value => Array.isArray(value) ? value.map(canonical) : value && typeof value === 'object'
  ? Object.fromEntries(Object.keys(value).sort().map(key => [key, canonical(value[key])])) : value;
const read = file => JSON.parse(fs.readFileSync(file, 'utf8'));
const put = (file, value) => {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify(value, null, 2) + '\n');
  return { path: file, sha256: hash(fs.readFileSync(file)) };
};
const pin = hash('contract fixture, not a measured campaign');
const frozenContent = { suite: 'suite bytes', inventory: 'inventory bytes', workflow: 'workflow bytes', locks: 'lockfile bytes' };
const frozenInputs = Object.fromEntries(Object.entries(frozenContent).map(([kind, bytes]) => [kind, { [`inputs/frozen/${kind}`]: hash(bytes) }]));
const pins = Object.fromEntries(Object.entries(frozenInputs).map(([kind, files]) => [`${kind}Sha256`, hash(JSON.stringify(canonical(files), null, 2) + '\n')]));

// These synthetic inputs exercise the consumer contract, never a runtime campaign.
function fixture(t, { splitBundled = false, alterLocks = false } = {}) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'node-consumer-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const reference = (relative, value) => {
    const saved = put(path.join(directory, relative), value);
    return { ...saved, path: relative };
  };
  const qualify = artifact => {
    const { report, qualification, ...identity } = artifact;
    const raw = reference(`${artifact.id}/qualification-log.json`, { note: 'Synthetic contract evidence; no runtime execution.' });
    artifact.qualification = reference(`${artifact.id}/qualification.json`, { schemaVersion: 1, status: 'passed', artifact: identity,
      checks: ['metadata', 'invocation', 'snapshot-rpc', 'full-replay'].map(kind => {
        const record = reference(`${artifact.id}/${kind}.json`, { schemaVersion: 1, kind, outcome: 'pass', artifact: identity,
          rawEvidence: [{ path: 'qualification-log.json', sha256: raw.sha256 }] });
        return { kind, outcome: 'pass', evidence: [{ ...record, path: `${kind}.json` }] };
      }) });
  };
  const campaign = { schemaVersion: 1, status: 'contract-fixture', id: 'consumer-contract', frozenAt: '2026-12-01T00:00:00Z', docsVersion: 'next', ...pins, artifacts: [], apis: [] };
  campaign.frozenInputs = reference('frozen-inputs.json', frozenInputs);
  for (const consumer of ['typescript', 'effect', 'scala', 'node-tool']) {
    for (const loading of consumer === 'node-tool' ? ['preinitialized'] : ['preinitialized', 'restored']) {
      for (const role of ['release-baseline', 'restored-lts']) {
        const id = `${consumer}-${loading}-${role}`;
        const artifact = { id, consumer, loading, role, golemVersion: 'fixture', golemRevision: 'a'.repeat(40),
          runtimeVersion: 'fixture', runtimeRevision: 'b'.repeat(40), sdkVersion: 'fixture', nodeVersion: '26.13.1', hostVersion: 'fixture',
          templateSha256: hash(id), hostSha256: pin, features: ['full-p3'], ...pins,
          components: ['api', 'installed', 'bundled', ...(splitBundled ? ['bundled-more'] : [])].map(execution => ({ execution, algorithm: 'sha256', digest: hash(`${id}/${execution}`) })) };
        const plans = [];
        const executions = artifact.components.map(component => {
          const extra = component.execution === 'bundled-more';
          const profile = extra ? 'bundled' : component.execution;
          const caseIds = extra ? ['extra'] : ['works', 'flaky', 'missing-api', 'import'];
          const behaviorCases = caseIds.filter(id => id !== 'import');
          const inputs = {};
          for (const [kind, bytes] of Object.entries(frozenContent)) {
            const relative = `inputs/frozen/${kind}`;
            const content = alterLocks && role === 'restored-lts' && kind === 'locks' ? 'changed lockfile bytes' : bytes;
            const file = path.join(directory, id, 'executions', component.execution, relative);
            fs.mkdirSync(path.dirname(file), { recursive: true }); fs.writeFileSync(file, content);
            inputs[relative] = hash(content);
          }
          const planned = { id: component.execution, profile, artifactRole: role, consumer, source: { revision: artifact.runtimeRevision },
            lane: loading, inputs, runner: { component: 'full-p3' }, behaviorCases, cases: caseIds.map(id => ({ id, fixture: `fixture/${id}`, classification: 'runnable' })) };
          plans.push(planned);
          const executionIdentity = hash(JSON.stringify(canonical(planned), null, 2) + '\n');
          const rawComponent = { identity: executionIdentity, algorithm: component.algorithm, digest: component.digest, features: planned.runner.component };
          reference(`${id}/executions/${component.execution}/component.json`, rawComponent);
          fs.writeFileSync(path.join(directory, id, 'executions', component.execution, 'component.wasm'), `${id}/${component.execution}`);
          const cases = caseIds.map(caseId => {
            const history = caseId === 'flaky' ? ['fail', 'pass'] : caseId === 'missing-api' ? ['skip'] : extra && role === 'restored-lts' ? ['fail'] : ['pass'];
            const attempts = history.filter(outcome => outcome !== 'skip').map((outcome, index) => {
              const evidence = `executions/${component.execution}/attempts/${caseId}/${index + 1}/start.json`;
              const attempt = { identity: executionIdentity, ordinal: index + 1, caseId, outcome, evidence };
              reference(`${id}/${evidence}`, { identity: executionIdentity, ordinal: index + 1, caseId });
              reference(`${id}/${path.dirname(evidence)}/finish.json`, attempt);
              return attempt;
            });
            return { id: caseId, fixture: `fixture/${caseId}`, classification: 'runnable', coverage: caseId === 'import' ? 'import' : 'behavior',
              outcome: history.at(-1), flaky: caseId === 'flaky', qualified: caseId === 'works' || extra && role === 'release-baseline', attempts,
              reason: caseId === 'missing-api' ? 'unsupported fixture API' : history.at(-1) === 'fail' ? 'synthetic failure' : '' };
          });
          // Independent expected values: 4 cases, 3 passes, 1 skip, 4 attempts; only "works" qualifies.
          const totals = { pass: 3, fail: 0, skip: 1, timeout: 0, blocked: 0, 'not-run': 0, selected: 4,
            flakyPasses: 1, nonFlakyPasses: 2, properlyImplemented: 1, properlyImplementedPercent: 25, attempts: 4 };
          return { id: component.execution, profile, artifactRole: role, consumer, identity: executionIdentity, selected: true, complete: true,
            lane: loading, inputs, runner: planned.runner, component: rawComponent, source: { revision: artifact.runtimeRevision }, behaviorCases, cases,
            totals: extra ? { pass: role === 'release-baseline' ? 1 : 0, fail: role === 'restored-lts' ? 1 : 0, skip: 0, timeout: 0, blocked: 0, 'not-run': 0,
              selected: 1, flakyPasses: 0, nonFlakyPasses: role === 'release-baseline' ? 1 : 0, properlyImplemented: role === 'release-baseline' ? 1 : 0,
              properlyImplementedPercent: role === 'release-baseline' ? 100 : 0, attempts: 1 } : totals };
        });
        const report = { schemaVersion: 1, complete: true, executions, totals: { pass: 9, fail: 0, skip: 3, timeout: 0, blocked: 0,
          'not-run': 0, selected: 12, flakyPasses: 3, nonFlakyPasses: 6, properlyImplemented: 3, properlyImplementedPercent: 25, attempts: 12 } };
        if (splitBundled) Object.assign(report.totals, { pass: role === 'release-baseline' ? 10 : 9, fail: role === 'restored-lts' ? 1 : 0,
          selected: 13, nonFlakyPasses: role === 'release-baseline' ? 7 : 6, properlyImplemented: role === 'release-baseline' ? 4 : 3,
          properlyImplementedPercent: role === 'release-baseline' ? 30.77 : 23.08, attempts: 13 });
        const reportRef = reference(`${id}/report.json`, report);
        reference(`${id}/plan.json`, { schemaVersion: 1, executions: plans });
        reference(`${id}/selection.json`, executions.map(e => e.id));
        const checksums = {};
        const walk = relative => {
          for (const entry of fs.readdirSync(path.join(directory, id, relative), { withFileTypes: true })) {
            const file = path.posix.join(relative, entry.name);
            if (entry.isDirectory()) walk(file);
            else checksums[file] = hash(fs.readFileSync(path.join(directory, id, file)));
          }
        };
        walk('');
        const checksumRef = reference(`${id}/checksums.json`, checksums);
        artifact.report = { ...reportRef, checksums: checksumRef };
        qualify(artifact);
        campaign.artifacts.push(artifact);
      }
    }
  }
  const cases = [{ artifact: campaign.artifacts[0].id, profile: 'api', id: 'works' }];
  campaign.apis = [
    { id: 'worker-threads', status: 'Partial', reason: 'SharedArrayBuffer raises DataCloneError; private heap loss; S8 fallback.', alternative: 'Invocation-owned work', cases },
    { id: 'pino-record-flush', status: 'Supported', reason: 'Synthetic contract only', alternative: 'Explicit record flush', cases },
    { id: 'pino-worker-transport', status: 'Unavailable', reason: 'Worker transports unsupported', alternative: 'Ordinary logging', cases },
  ];
  campaign.apiInventory = reference('api-inventory.json', campaign.apis.map(api => api.id));
  const manifest = path.join(directory, 'campaign.json');
  const save = () => put(manifest, campaign);
  save();
  return { directory, campaign, manifest, save, reference, qualify };
}

test('fixture render retains flaky/import denominators and is not release-admissible', t => {
  const f = fixture(t);
  const campaign = loadCampaign(f.manifest);
  assert.equal(campaign.rows.length, 42);
  assert.deepEqual(campaign.rows[0].totals, { pass: 3, fail: 0, skip: 1, timeout: 0, blocked: 0, 'not-run': 0,
    selected: 4, flakyPasses: 1, nonFlakyPasses: 2, properlyImplemented: 1, properlyImplementedPercent: 25, attempts: 4 });
  const page = renderCampaign(campaign);
  assert.match(page, /Contract fixture — not a measured campaign/);
  assert.match(page, /## effect \/ preinitialized \/ api/);
  assert.match(page, /\| release-baseline \| 4 \| 2 \| 1 \| 1\/4 \| 0 \/ 1 \/ 0 \/ 0 \/ 0 \|/);
  assert.match(page, /## worker-threads/);
  assert.doesNotMatch(page, /<span id=/);
  assert.throws(() => admitCampaign(f.manifest, 'unused'), /requires a measured/);
  const output = path.join(f.directory, 'page.mdx');
  main(['generate', f.manifest, output]); main(['check', f.manifest, output]);
  assert.throws(() => main(['generate', f.manifest]), /contract fixtures cannot be published/);
  fs.appendFileSync(output, 'stale');
  assert.throws(() => main(['check', f.manifest, output]), /page drift/);
  const left = path.join(f.directory, 'left');
  const right = path.join(f.directory, 'right');
  main(['export', f.manifest, left]);
  f.campaign.artifacts.reverse(); f.campaign.apis.reverse(); f.save();
  main(['export', f.manifest, right]);
  for (const file of ['report.json', 'report.md', 'report.mdx']) assert.deepEqual(fs.readFileSync(path.join(left, file)), fs.readFileSync(path.join(right, file)));
  const published = fileURLToPath(new URL(`../docs/src/content/${path.basename(f.directory)}`, import.meta.url));
  assert(!fs.existsSync(published));
  t.after(() => fs.rmSync(published, { recursive: true, force: true }));
  assert.throws(() => main(['export', f.manifest, published]), /contract fixtures cannot be published/);
  assert(!fs.existsSync(published));
  const contentAlias = path.join(f.directory, 'content-alias');
  fs.symlinkSync(path.dirname(published), contentAlias, 'dir');
  const aliasedOutput = path.join(contentAlias, path.basename(published));
  for (const operation of ['export', 'generate', 'check']) {
    assert.throws(() => main([operation, f.manifest, aliasedOutput]), /contract fixtures cannot be published/);
    assert(!fs.existsSync(published));
  }
  const external = path.join(f.directory, 'content-other');
  fs.mkdirSync(external);
  const externalAlias = path.join(f.directory, 'external-alias');
  fs.symlinkSync(external, externalAlias, 'dir');
  main(['export', f.manifest, path.join(externalAlias, 'new/nested')]);
  assert.equal(fs.readFileSync(path.join(external, 'new/nested/report.mdx'), 'utf8'), renderCampaign(loadCampaign(f.manifest)));
});

test('POSIX fixture publication checks every written file and rejects unresolved aliases before writes', { skip: process.platform === 'win32' }, async t => {
  const f = fixture(t);
  const project = path.join(f.directory, 'project');
  const script = path.join(project, 'scripts/node-compatibility.mjs');
  const content = path.join(project, 'docs/src/content');
  const existingPage = path.join(content, 'next/develop/nodejs-compatibility.mdx');
  fs.mkdirSync(path.dirname(script), { recursive: true });
  fs.mkdirSync(path.dirname(existingPage), { recursive: true });
  fs.copyFileSync(fileURLToPath(new URL('./node-compatibility.mjs', import.meta.url)), script);
  put(path.join(project, 'docs/package.json'), {});
  fs.symlinkSync(fileURLToPath(new URL('../docs/node_modules', import.meta.url)), path.join(project, 'docs/node_modules'), 'dir');
  const { main: isolatedMain } = await import(pathToFileURL(script));
  const originalPage = 'Existing isolated page, not a measured campaign.\n';
  fs.writeFileSync(existingPage, originalPage);
  const external = path.join(f.directory, 'export');
  fs.mkdirSync(external);
  fs.symlinkSync(existingPage, path.join(external, 'report.mdx'));
  const missingPage = path.join(content, `${path.basename(f.directory)}.mdx`);
  assert(!fs.existsSync(missingPage));
  const dangling = path.join(f.directory, 'dangling.mdx');
  fs.symlinkSync(missingPage, dangling);
  const directoryAlias = path.join(f.directory, 'next-alias');
  fs.symlinkSync(path.join(content, 'next'), directoryAlias, 'dir');
  const parentOutput = `${directoryAlias}/../${path.basename(missingPage)}`;
  for (const [operation, output, error] of [
    ['export', external, /contract fixtures cannot be published/],
    ['generate', dangling, /unsupported dangling publication alias/],
    ['generate', parentOutput, /contract fixtures cannot be published/],
    ['check', parentOutput, /contract fixtures cannot be published/],
  ]) {
    assert.throws(() => isolatedMain([operation, f.manifest, output]), error);
    assert.equal(fs.readFileSync(existingPage, 'utf8'), originalPage);
    assert(!fs.existsSync(missingPage));
    assert(!fs.existsSync(path.join(external, 'report.json')));
    assert(!fs.existsSync(path.join(external, 'report.md')));
  }
  const missing = path.join(f.directory, 'missing');
  const nestedOutput = `${missing}/../${path.basename(directoryAlias)}/../unwritten`;
  assert.throws(() => isolatedMain(['export', f.manifest, nestedOutput]), /unsupported unresolved parent traversal/);
  assert(!fs.existsSync(missing));
  assert(!fs.existsSync(path.join(content, 'unwritten')));
});

test('Windows drive-relative paths reject fixture publication and allow external output', { skip: process.platform !== 'win32' }, t => {
  const f = fixture(t);
  const driveRelative = file => {
    const drive = path.parse(file).root.slice(0, 2);
    return `${drive}${path.relative(path.resolve(drive), file)}`;
  };
  const protectedPage = fileURLToPath(new URL('../docs/src/content/next/develop/nodejs-compatibility.mdx', import.meta.url));
  assert.throws(() => main(['check', f.manifest, driveRelative(protectedPage)]), /contract fixtures cannot be published/);
  const output = path.join(f.directory, 'drive-relative.mdx');
  main(['generate', f.manifest, driveRelative(output)]);
  main(['check', f.manifest, driveRelative(output)]);
  const rendered = renderCampaign(loadCampaign(f.manifest));
  assert.equal(fs.readFileSync(output, 'utf8'), rendered);
  const destination = path.join(f.directory, 'drive-relative-export');
  main(['export', f.manifest, driveRelative(destination)]);
  assert.equal(fs.readFileSync(path.join(destination, 'report.mdx'), 'utf8'), rendered);
});

test('API anchors cannot take another generated section heading', t => {
  const f = fixture(t);
  f.campaign.apis.push({ ...f.campaign.apis[0], id: 'typescript--preinitialized--api-extra' });
  const save = () => {
    f.campaign.apiInventory = f.reference('api-inventory.json', f.campaign.apis.map(api => api.id));
    f.save();
  };
  save();
  assert.doesNotThrow(() => loadCampaign(f.manifest));
  for (const id of ['typescript--preinitialized--api', 'limits-and-evidence']) {
    f.campaign.apis.at(-1).id = id; save();
    assert.throws(() => loadCampaign(f.manifest), /reserved chart anchor/);
  }
  const artifact = f.campaign.artifacts[0];
  const oldId = artifact.id;
  artifact.id = 'ts&x';
  f.qualify(artifact);
  for (const api of f.campaign.apis) for (const reference of api.cases) {
    if (reference.artifact === oldId) reference.artifact = artifact.id;
  }
  f.campaign.apis.at(-1).id = 'tsx'; save();
  assert.throws(() => loadCampaign(f.manifest), /reserved chart anchor/);
  f.campaign.apis.at(-1).id = 'tsx-extra'; save();
  assert.doesNotThrow(() => loadCampaign(f.manifest));
});

test('missing pair, qualification, classifications and mismatched raw digests fail closed', t => {
  const f = fixture(t);
  const original = structuredClone(f.campaign);
  for (const mutate of [
    c => c.artifacts.pop(),
    c => c.apis[0].status = 'Unknown',
    c => c.apis.push(c.apis[0]),
    c => c.apis.pop(),
    c => c.artifacts[0].qualification.sha256 = '0'.repeat(64),
    c => c.artifacts[0].report.sha256 = '0'.repeat(64),
  ]) {
    Object.assign(f.campaign, structuredClone(original)); mutate(f.campaign); f.save();
    assert.throws(() => loadCampaign(f.manifest));
  }
  Object.assign(f.campaign, structuredClone(original));
  const artifact = f.campaign.artifacts[0];
  const qualification = read(path.join(f.directory, artifact.qualification.path));
  qualification.checks = qualification.checks.filter(c => c.kind !== 'snapshot-rpc');
  artifact.qualification = f.reference(artifact.qualification.path, qualification); f.save();
  assert.throws(() => loadCampaign(f.manifest), /missing qualification: snapshot-rpc/);
});

test('preinitialized measurements cannot supply restored rows', t => {
  const f = fixture(t);
  const restored = f.campaign.artifacts.find(a => a.consumer === 'typescript' && a.loading === 'restored' && a.role === 'release-baseline');
  const preinitialized = f.campaign.artifacts.find(a => a.consumer === 'typescript' && a.loading === 'preinitialized' && a.role === restored.role);
  restored.report = structuredClone(preinitialized.report);
  restored.components = structuredClone(preinitialized.components);
  f.qualify(restored); f.save();
  assert.throws(() => loadCampaign(f.manifest), /loading mode mismatch/);
});

test('matching case paths cannot conceal different frozen lockfile bytes', t => {
  const f = fixture(t, { alterLocks: true });
  assert.throws(() => loadCampaign(f.manifest), /frozen input mismatch/);
});

test('qualification needs artifact-bound records for each check kind', t => {
  const f = fixture(t);
  const artifact = f.campaign.artifacts[0];
  const qualification = read(path.join(f.directory, artifact.qualification.path));
  const invocation = qualification.checks.find(check => check.kind === 'invocation');
  invocation.evidence = structuredClone(qualification.checks.find(check => check.kind === 'metadata').evidence);
  artifact.qualification = f.reference(artifact.qualification.path, qualification); f.save();
  assert.throws(() => loadCampaign(f.manifest), /qualification evidence kind mismatch/);
  f.qualify(artifact);
  const refreshed = read(path.join(f.directory, artifact.qualification.path));
  const metadata = refreshed.checks.find(check => check.kind === 'metadata');
  const recordPath = `${artifact.id}/${metadata.evidence[0].path}`;
  const record = read(path.join(f.directory, recordPath));
  record.artifact.hostSha256 = '0'.repeat(64);
  metadata.evidence[0].sha256 = f.reference(recordPath, record).sha256;
  artifact.qualification = f.reference(artifact.qualification.path, refreshed); f.save();
  assert.throws(() => loadCampaign(f.manifest), /qualification evidence artifact mismatch/);
});

test('resealed reports cannot hide contradictory raw attempts or frozen inventory drift', t => {
  const f = fixture(t);
  const artifact = f.campaign.artifacts[0];
  const reportPath = path.join(f.directory, artifact.report.path);
  const original = read(reportPath);
  const seal = report => {
    artifact.report.sha256 = put(reportPath, report).sha256;
    const checksums = read(path.join(f.directory, artifact.report.checksums.path));
    checksums['report.json'] = artifact.report.sha256;
    artifact.report.checksums = f.reference(artifact.report.checksums.path, checksums); f.save();
  };
  const contradicted = structuredClone(original);
  contradicted.executions[0].cases[0].attempts[0].outcome = 'fail';
  seal(contradicted);
  assert.throws(() => loadCampaign(f.manifest), /contradictory raw attempt/);
  const missing = structuredClone(original);
  missing.executions[0].cases.pop(); seal(missing);
  assert.throws(() => loadCampaign(f.manifest), /case inventory mismatch/);
  const stale = structuredClone(original);
  stale.executions[0].cases[0].attempts[0].identity = '0'.repeat(64); seal(stale);
  assert.throws(() => loadCampaign(f.manifest), /stale attempt/);
  const substituted = structuredClone(original);
  substituted.executions[0].component.digest = '0'.repeat(64);
  artifact.components[0].digest = '0'.repeat(64);
  f.qualify(artifact);
  seal(substituted);
  assert.throws(() => loadCampaign(f.manifest), /component evidence mismatch/);
  const componentPath = `executions/${substituted.executions[0].id}/component.json`;
  const retained = f.reference(`${artifact.id}/${componentPath}`, substituted.executions[0].component);
  const checksums = read(path.join(f.directory, artifact.report.checksums.path));
  checksums[componentPath] = retained.sha256;
  artifact.report.checksums = f.reference(artifact.report.checksums.path, checksums); f.save();
  assert.throws(() => loadCampaign(f.manifest), /component bytes mismatch/);
});

test('split executions produce one paired profile total with execution traceability', t => {
  const f = fixture(t, { splitBundled: true });
  const campaign = loadCampaign(f.manifest);
  assert.equal(campaign.rows.length, 42);
  const rows = campaign.rows.filter(row => row.consumer === 'typescript' && row.loading === 'restored' && row.profile === 'bundled');
  assert.equal(rows.length, 2);
  assert.deepEqual(rows[0].executions, ['bundled', 'bundled-more']);
  assert.equal(rows[0].totals.selected, 5);
  assert.equal(rows[0].totals.properlyImplemented, 2);
  assert.equal(rows[1].totals.selected, 5);
  assert.equal(rows[1].totals.properlyImplemented, 1);
  assert.equal(rows[1].totals.fail, 1);
  const page = renderCampaign(campaign);
  assert.match(page, /\| release-baseline \| 5 \| 3 \| 1 \| 2\/5 \| 0 \/ 1 \/ 0 \/ 0 \/ 0 \|/);
  assert.match(page, /\| restored-lts \| 5 \| 2 \| 1 \| 1\/5 \| 1 \/ 1 \/ 0 \/ 0 \/ 0 \|/);
});

test('release identity requires exact campaign digest, docs version and artifact identities', t => {
  const f = fixture(t);
  f.campaign.status = 'measured'; f.save();
  const release = { schemaVersion: 1, campaignSha256: hash(fs.readFileSync(f.manifest)), docsVersion: 'next',
    artifacts: f.campaign.artifacts.map(({ report, qualification, ...identity }) => identity),
    runtimeLinks: f.campaign.artifacts.map(artifact => {
      const url = 'https://learn.golem.cloud/next/develop/nodejs-compatibility#worker-threads';
      const evidence = f.reference(`${artifact.id}/stdout.json`, { syntheticRuntimeMessage: url });
      const htmlPath = `${artifact.id}/page.html`;
      fs.writeFileSync(path.join(f.directory, htmlPath), '<span id="worker-threads" />');
      return { artifact: artifact.id, emitted: f.reference(`${artifact.id}/links.json`, {
        schemaVersion: 1, artifact: artifact.id, templateSha256: artifact.templateSha256, urls: [url], evidence: { ...evidence, path: 'stdout.json' },
      }), html: { path: htmlPath, sha256: hash(fs.readFileSync(path.join(f.directory, htmlPath))) } };
    }) };
  const file = path.join(f.directory, 'release.json');
  put(file, release); admitCampaign(f.manifest, file);
  release.artifacts[0].hostSha256 = '0'.repeat(64); put(file, release);
  assert.throws(() => admitCampaign(f.manifest, file), /release artifact identity/);
  release.artifacts[0].hostSha256 = pin; release.docsVersion = 'v1.6'; put(file, release);
  assert.throws(() => admitCampaign(f.manifest, file), /docs version/);
  release.docsVersion = 'next'; release.campaignSha256 = '0'.repeat(64); put(file, release);
  assert.throws(() => admitCampaign(f.manifest, file), /stale campaign/);
});

test('runtime link consumer rejects stale versions, absent output and missing rendered anchors', t => {
  const f = fixture(t);
  const campaign = loadCampaign(f.manifest);
  const artifact = campaign.artifacts[0];
  const output = path.join(f.directory, 'stdout.txt');
  const html = path.join(f.directory, 'page.html');
  const url = 'https://learn.golem.cloud/next/develop/nodejs-compatibility#worker-threads';
  fs.writeFileSync(output, `Synthetic error: ${url}`);
  fs.writeFileSync(html, '<span id="worker-threads"></span>');
  const emitted = { schemaVersion: 1, artifact: artifact.id, templateSha256: artifact.templateSha256, urls: [url],
    evidence: { path: 'stdout.txt', sha256: hash(fs.readFileSync(output)) } };
  const file = path.join(f.directory, 'emitted.json');
  put(file, emitted); checkEmittedLinks(campaign, file, html);
  for (const misleading of [
    '<div data-id="worker-threads"></div>',
    '<!-- <span id="worker-threads"></span> -->',
    '<script>const example = \'<span id="worker-threads"></span>\';</script>',
  ]) {
    fs.writeFileSync(html, misleading);
    assert.throws(() => checkEmittedLinks(campaign, file, html), /anchor absent/);
  }
  fs.writeFileSync(html, '<span id="worker-threads"></span><span id="worker-threads"></span>');
  assert.throws(() => checkEmittedLinks(campaign, file, html), /ambiguous chart anchor/);
  fs.writeFileSync(html, '<span id="different"></span>');
  assert.throws(() => checkEmittedLinks(campaign, file, html), /anchor absent/);
  fs.writeFileSync(html, '<span id="worker-threads"></span>');
  emitted.urls = [url.replace('/next/', '/v1.6/')];
  fs.writeFileSync(output, emitted.urls[0]); emitted.evidence.sha256 = hash(fs.readFileSync(output)); put(file, emitted);
  assert.throws(() => checkEmittedLinks(campaign, file, html), /wrong artifact page/);
  emitted.urls = [url]; put(file, emitted);
  assert.throws(() => checkEmittedLinks(campaign, file, html), /absent from runtime output/);
  fs.writeFileSync(output, `Synthetic error: ${url}-obsolete`);
  emitted.evidence.sha256 = hash(fs.readFileSync(output)); put(file, emitted);
  assert.throws(() => checkEmittedLinks(campaign, file, html), /absent from runtime output/);
});

test('pending page has no chart totals and cannot enter release admission', async t => {
  const f = fixture(t);
  put(f.manifest, { schemaVersion: 1, status: 'pending', docsVersion: 'next', reason: 'Host qualification blocked.' });
  assert.doesNotMatch(renderCampaign(loadCampaign(f.manifest)), /\| Cases|\| Artifact/);
  assert.throws(() => admitCampaign(f.manifest, 'unused'), /requires a measured/);
  const standalone = path.join(f.directory, 'standalone/scripts/node-compatibility.mjs');
  fs.mkdirSync(path.dirname(standalone), { recursive: true });
  fs.copyFileSync(fileURLToPath(new URL('./node-compatibility.mjs', import.meta.url)), standalone);
  const { main: standaloneMain } = await import(pathToFileURL(standalone));
  const output = path.join(f.directory, 'pending.mdx');
  standaloneMain(['generate', f.manifest, output]);
  standaloneMain(['check', f.manifest, output]);
  assert.match(fs.readFileSync(output, 'utf8'), /## Qualification pending/);
});
