// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// An agent whose custom snapshot load does not reproduce its live state: `approx` is a running
// sum of the added string lengths while live, but `save` leaves it out and `load` derives it from
// the length of the saved items' JSON. A replay that starts from a snapshot of this agent returns
// a different `add` result than the one recorded, and diverges.

import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

type MismatchState = { items: string[]; approx: number };

const init = (): MismatchState => ({ items: [], approx: 0 });

function add(state: MismatchState, s: string): number {
  state.items.push(s);
  state.approx += s.length;
  return state.approx;
}

const save = (state: MismatchState): Uint8Array =>
  new TextEncoder().encode(JSON.stringify(state.items));

function load(bytes: Uint8Array): MismatchState {
  const json = new TextDecoder().decode(bytes);
  const items = JSON.parse(json) as string[];
  return { items, approx: json.length };
}

export const SnapshotMismatchAgent = defineAgent({
  name: 'SnapshotMismatchAgent',
  id: { name: z.string() },
  snapshotting: { everyNInvocations: 2 },
  methods: {
    add: method({ input: { s: z.string() }, returns: z.number() }),
  },
});

export const SnapshotMismatchAgentImpl = SnapshotMismatchAgent.implement({
  init,
  methods: {
    add({ s }) {
      return add(this, s);
    },
  },
  snapshot: {
    save() {
      return save(this);
    },
    load(bytes, _context) {
      return load(bytes);
    },
  },
});

// The same agent with runtime image periodic snapshots. Its `approx` after a restart shows
// whether the restore ran the custom load or `init`.
export const ImageSnapshotMismatchAgent = defineAgent({
  name: 'ImageSnapshotMismatchAgent',
  id: { name: z.string() },
  snapshotting: { policy: { everyNInvocations: 2 }, kind: 'runtime-image' },
  methods: {
    add: method({ input: { s: z.string() }, returns: z.number() }),
  },
});

export const ImageSnapshotMismatchAgentImpl = ImageSnapshotMismatchAgent.implement({
  init,
  methods: {
    add({ s }) {
      return add(this, s);
    },
  },
  snapshot: {
    save() {
      return save(this);
    },
    load(bytes, _context) {
      return load(bytes);
    },
  },
});
