import { describe, expect, it } from 'vitest';
import * as normal from '@golemcloud/golem-ts-sdk';
import * as normalMiddleware from '@golemcloud/golem-ts-sdk/middleware';
import * as normalReflection from '@golemcloud/golem-ts-sdk/reflection';
import * as component from '../dist/runtime/index.mjs';
import * as componentMiddleware from '../dist/runtime/middleware.mjs';
import * as componentReflection from '../dist/runtime/reflection.mjs';

describe.each([
  ['normal', normal, normalMiddleware, normalReflection],
  ['component', component, componentMiddleware, componentReflection],
])('%s package terminology', (_name, sdk, middleware, reflection) => {
  it('exports aliases without replacing original constructors or registries', () => {
    for (const surface of [sdk, middleware, reflection, sdk.bridge, sdk.oplog]) {
      for (const [name, value] of Object.entries(surface)) {
        if (!/Agent|Tool|agent|tool/.test(name) || /^(golem|tool$|toolMiddlewareGuest$)/.test(name))
          continue;
        if (/Actor|Function|actor|function/.test(name)) continue;
        const alias = name
          .replaceAll('Agent', 'Actor')
          .replaceAll('agent', 'actor')
          .replaceAll('Tool', 'Function')
          .replaceAll('tool', 'function');
        expect(surface[alias], alias).toBe(value);
      }
    }
    const error = new sdk.FunctionInvokeError({ tag: 'cancelled' });
    expect(error).toBeInstanceOf(sdk.ToolInvokeError);
    expect(sdk.ActorTypeRegistry.getRegisteredActors()).toBe(
      sdk.AgentTypeRegistry.getRegisteredAgents(),
    );
  });
});
