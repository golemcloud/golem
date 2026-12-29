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

// Agents whose invocations wait for timers with state in local variables, for the tests of
// runtime images that are taken while invocations run.

import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

/** Waits `count` times and adds the number of each step to a running sum. */
async function steps(name: string, millis: number, count: number, log: string[]): Promise<void> {
  let sum = 0;
  for (let step = 1; step <= count; step++) {
    await new Promise<void>((resolve) => setTimeout(resolve, millis));
    sum += step;
    log.push(`${name}-${step}:${sum}`);
  }
}

/** Two workers at once, whose timers have different lengths. */
async function walk(tag: string, finished: string[]): Promise<string> {
  const log: string[] = [];
  await Promise.all([steps(`${tag}-slow`, 1000, 3, log), steps(`${tag}-quick`, 700, 4, log)]);
  const result = log.join(' ');
  finished.push(result);
  return result;
}

const methods = {
  walk: method({ input: { tag: z.string() }, returns: z.string() }),
  finished: method({ input: {}, returns: z.array(z.string()) }),
};

export const InFlightWalker = defineAgent({
  name: 'InFlightWalker',
  id: { name: z.string() },
  snapshotting: { policy: 'default', kind: 'runtime-image' },
  methods,
});

export const InFlightWalkerImpl = InFlightWalker.implement({
  init: () => ({ finished: [] as string[] }),
  methods: {
    walk({ tag }) {
      return walk(tag, this.finished);
    },
    finished() {
      return this.finished;
    },
  },
});

/** The same agent with overlapping invocations. */
export const OverlappingInFlightWalker = defineAgent({
  name: 'OverlappingInFlightWalker',
  id: { name: z.string() },
  serial: false,
  snapshotting: { policy: 'default', kind: 'runtime-image' },
  methods,
});

export const OverlappingInFlightWalkerImpl = OverlappingInFlightWalker.implement({
  init: () => ({ finished: [] as string[] }),
  methods: {
    walk({ tag }) {
      return walk(tag, this.finished);
    },
    finished() {
      return this.finished;
    },
  },
});
