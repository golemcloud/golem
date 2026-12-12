import { z } from "zod";
import {
  defineAgent,
  method,
  s,
  createPromise,
  awaitPromise,
  fork,
  completePromise,
  Uuid,
} from "@golemcloud/golem-ts-sdk";
import type { PromiseId } from "golem:api/host@1.5.0";

// A `PromiseId` is a nested host record carrying a UUID and bigints; declare it as an
// explicit Standard Schema so it can be returned / accepted by a method.
const PromiseIdSchema = z.object({
  agentId: z.object({
    uuid: s.uuid(),
  }),
  fingerprint: s.uuid(),
  oplogIdx: s.u64(),
});

export const PromiseAgent = defineAgent({
  name: "PromiseAgent",
  id: { name: z.string() },
  methods: {
    getPromise: method({ input: {}, returns: PromiseIdSchema }),
    awaitPromise: method({
      input: { id: PromiseIdSchema },
      returns: z.string(),
    }),
    awaitPromiseVoid: method({
      input: { id: PromiseIdSchema },
      returns: z.void(),
    }),
    forkAndSyncWithPromise: method({ input: {}, returns: z.string() }),
  },
});

export const PromiseAgentImpl = PromiseAgent.implement({
  init: ({ id }) => ({ name: id.name }),
  methods: {
    async getPromise() {
      const promiseId = await createPromise();
      return {
        ...promiseId,
        agentId: {
          ...promiseId.agentId,
          uuid: Uuid.from(promiseId.agentId.uuid),
        },
        fingerprint: Uuid.from(promiseId.fingerprint),
      };
    },
    async awaitPromise({ id }) {
      const resultBytes = await awaitPromise(id as unknown as PromiseId);
      return new TextDecoder().decode(resultBytes);
    },
    async awaitPromiseVoid({ id }): Promise<void> {
      await awaitPromise(id as unknown as PromiseId);
    },
    async forkAndSyncWithPromise() {
      const promiseId = await createPromise();
      const forkResult = await fork();
      switch (forkResult.tag) {
        case "original": {
          const result = await awaitPromise(promiseId);
          const string = new TextDecoder().decode(result);
          return string;
        }
        case "forked":
          await completePromise(
            promiseId,
            new TextEncoder().encode("Hello from forked agent!"),
          );
          return "forked result";
      }
    },
  },
});
