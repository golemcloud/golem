import { describe, expect, it } from 'vitest';
import { z } from 'zod';
import * as sdk from '../src/index';
import * as middleware from '../src/middleware';
import * as reflected from '../src/reflection';
import { ToolRegistry } from '../src/internal/registry/toolRegistry';

function expectSynonyms(surface: Record<string, unknown>): void {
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

describe('actor and function public terminology', () => {
  it('re-exports the same values through the existing entrypoints and namespaces', () => {
    for (const surface of [sdk, middleware, reflected, sdk.bridge, sdk.reflection, sdk.oplog]) {
      expectSynonyms(surface);
    }
    expect(sdk.FunctionInvokeError).toBe(middleware.FunctionInvokeError);
    expect(sdk.ReflectedActorType).toBe(reflected.ActorType);
    expect(sdk.ActorTypeRegistry.getRegisteredActors()).toBe(
      sdk.AgentTypeRegistry.getRegisteredAgents(),
    );
  });

  it('mixes old and new definitions with a single registry', () => {
    const definition = sdk.defineActor({
      name: 'TerminologyCounter',
      id: { name: z.string() },
      methods: { ping: sdk.method({ input: {}, returns: z.string() }) },
    });
    definition.implement({ init: () => ({}), methods: { ping: () => 'pong' } });
    const registered = sdk.ActorTypeRegistry.getRegisteredActors().filter(
      (t) => t.typeName === 'TerminologyCounter',
    );
    expect(registered).toHaveLength(1);
    expect(sdk.AgentTypeRegistry.get(new sdk.ActorClassName('TerminologyCounter'))).toBe(
      registered[0],
    );
    const client = sdk.defineActorClient({
      name: 'TerminologyCounter',
      id: { name: z.string() },
      methods: definition.methods,
    });
    expect(client.client).toBeDefined();
    expect(sdk.ActorPrincipal).toBe(sdk.AgentPrincipal);
    expect(sdk.FunctionPrincipal).toBe(sdk.ToolPrincipal);
    const agentId = sdk.ActorId.parse('0198a5a0-0000-8000-8000-000000000001');
    const principal = new sdk.ActorPrincipal({
      pair: { issuer: 'golem', subject: 'agent' },
      agentId: sdk.AgentId.toWit(agentId),
      agentType: 'TerminologyCounter',
      environmentId: { uuid: { highBits: 0n, lowBits: 0n } },
    });
    expect(principal.actorId).toBe(principal.agentId);
    expect(Object.keys(principal)).not.toContain('actorId');
    expect({ ...principal }).not.toHaveProperty('actorId');
    const fn = sdk
      .functionDefinition('terminology-function')
      .body((body) => body.returns(z.void()));
    fn.implement({ 'terminology-function': () => sdk.ok(undefined) });
    expect(ToolRegistry.getRegistrationErrors()).toEqual([]);
    expect(ToolRegistry.get('terminology-function')).toBeDefined();
  });

  it('preserves error constructor identity, discriminants, and forwarding members', () => {
    const error = sdk.FunctionInvokeError.function('failure');
    expect(error).toBeInstanceOf(sdk.ToolInvokeError);
    expect(error).toBeInstanceOf(sdk.FunctionInvokeError);
    expect(error.name).toBe('ToolInvokeError');
    expect(error.cause).toEqual({ tag: 'tool', error: 'failure' });
    expect(error.mapFunction((value) => value.length).cause).toEqual({ tag: 'tool', error: 7 });
    expect(sdk.Props.targetActorType).toBe(sdk.Props.targetAgentType);
    expect(sdk.http.actorType).toBe(sdk.http.agentType);
    expect(sdk.http.actorVersion()).toEqual({ tag: 'system-variable', val: 'agent-version' });
  });
});
