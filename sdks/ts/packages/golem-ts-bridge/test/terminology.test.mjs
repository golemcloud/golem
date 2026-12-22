import assert from 'node:assert/strict';
import { test } from 'node:test';
import * as bridge from '../dist/index.mjs';

test('actor bridge synonyms retain the original callable identities', () => {
  assert.equal(bridge.createActor, bridge.createAgent);
  assert.equal(bridge.invokeActor, bridge.invokeAgent);
  assert.equal(bridge.actorStream, bridge.agentStream);
});
