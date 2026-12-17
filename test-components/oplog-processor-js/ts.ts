import { defineOplogProcessor, s } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod';
import { callbackBody } from './callback.js';

export const oplogProcessor = defineOplogProcessor({
  config: {
    callbackUrl: z.string().optional(),
    settings: s.default(z.object({ batchLimit: s.u32(), labels: z.array(z.string()) }), {
      batchLimit: 17,
      labels: ['sdk-default'],
    }),
  },
  async process(batch, config) {
    const url = config.callbackUrl;
    if (url === undefined) return;
    const response = await fetch(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: callbackBody(batch, config.settings),
    });
    await response.arrayBuffer();
    if (!response.ok) throw new Error(`Processor callback failed: HTTP ${response.status}`);
  },
});
