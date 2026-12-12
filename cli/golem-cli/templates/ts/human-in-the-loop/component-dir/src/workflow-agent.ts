import { z } from 'zod';
import {
  defineAgent,
  method,
  http,
  createPromise,
  awaitPromise,
} from '@golemcloud/golem-ts-sdk';
import { HumanAgent, encodePromiseId } from './human-agent.js';

// The workflow side of the loop: it creates a promise, hands it to a human for
// approval, then PAUSES until the promise is completed — the classic
// human-in-the-loop pattern. The constructor ID identifies the approval request.
export const WorkflowAgent = defineAgent({
  name: 'WorkflowAgent',
  id: { workflowId: z.string() },
  http: http.mount('/workflows/{workflowId}'),
  methods: {
    start: method({
      input: { approver: z.string() },
      returns: z.string(),
      http: http.post('/start'),
    }),
  },
});

export const WorkflowAgentImpl = WorkflowAgent.implement({
  init: ({ id }) => ({ workflowId: id.workflowId }),
  methods: {
    async start({ approver }) {
      // 1. Create a promise that represents waiting for human input.
      const approvalPromiseId = await createPromise();

      // 2. Register the pending approval with the human over agent RPC.
      //    Normally you would surface this in a UI, email, etc.
      const human = await HumanAgent.client.upsert({ username: approver });
      await human.requestApproval({
        workflowId: this.workflowId,
        promiseId: encodePromiseId(approvalPromiseId),
      });

      // 3. Pause here until the promise is completed by the human.
      const resultBytes = await awaitPromise(approvalPromiseId);
      const decision = new TextDecoder().decode(resultBytes);

      // 4. Continue based on the human decision.
      return decision === 'approved'
        ? `Workflow ${this.workflowId} was approved`
        : `Workflow ${this.workflowId} was rejected`;
    },
  },
});
