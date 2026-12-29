import { z } from 'zod';
import { defineAgent, method, s } from '@golemcloud/golem-ts-sdk';

export const MacVerifierAgent = defineAgent({
  name: 'MacVerifierAgent',
  id: { name: z.string() },
  config: { secret: s.secret(z.string()) },
  methods: {
    // Checks the hexadecimal HMAC-SHA256 signature of `message` with the configured key.
    verify: method({
      input: { message: z.string(), signature: z.string() },
      returns: z.boolean(),
    }),
  },
});

export const MacVerifierAgentImpl = MacVerifierAgent.implement({
  init: () => ({}),
  methods: {
    verify({ message, signature }) {
      return this.config.secret.verifyMac({
        algorithm: 'hmac-sha256',
        message,
        signature,
        encoding: 'hex',
      });
    },
  },
});
