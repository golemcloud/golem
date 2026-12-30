import { PassThrough } from 'node:stream';
import * as repl from 'node:repl';
import { describe, expect, it } from 'vitest';
import {
  CliReplInterop,
  agentIdsFromAgentListJson,
  collectReplCliCommands,
  parseRawArgs,
} from '../src/cli-repl-interop';
import type { CliCommandMetadata } from '../src/config';

function metadata(
  path: string[],
  hiddenAliases: string[],
  subcommands: CliCommandMetadata[] = [],
): CliCommandMetadata {
  return {
    path,
    name: path[path.length - 1] ?? 'golem',
    about: path.join(' '),
    hidden: false,
    visibleAliases: [],
    hiddenAliases,
    args: [],
    subcommands,
  };
}

const ROOT = metadata(
  [],
  [],
  [
    metadata(['actor'], ['agent'], [metadata(['actor', 'list'], [])]),
    metadata(['function'], ['tool'], [metadata(['function', 'list'], ['ls'])]),
    metadata(['deploy'], []),
  ],
);

describe('CLI alias dot-commands', () => {
  it('collects every alias spelling of a command path', () => {
    const commands = collectReplCliCommands(ROOT);
    expect(
      commands.map((command) => [command.replCommand, command.aliasReplCommands.sort()]),
    ).toEqual([
      ['actor-list', ['agent-list']],
      ['deploy', []],
      ['function-list', ['function-ls', 'tool-list', 'tool-ls']],
    ]);
  });

  it('dispatches alias spellings to the canonical command without listing them', () => {
    const replServer = repl.start({
      input: new PassThrough(),
      output: new PassThrough(),
      terminal: false,
    });
    try {
      new CliReplInterop({
        binary: 'golem',
        appMainDir: '.',
        clientConfig: {} as never,
        commandMetadata: ROOT,
      }).defineCommands(replServer);
      expect(replServer.commands['agent-list']).toBe(replServer.commands['actor-list']);
      expect(replServer.commands['tool-ls']).toBe(replServer.commands['function-list']);
      expect(Object.keys(replServer.commands)).toContain('actor-list');
      expect(Object.keys(replServer.commands)).not.toContain('agent-list');
      expect(Object.keys(replServer.commands)).not.toContain('tool-ls');
    } finally {
      replServer.close();
    }
  });

  it('completes the arguments of an alias spelling', async () => {
    const interop = new CliReplInterop({
      binary: 'golem',
      appMainDir: '.',
      clientConfig: {} as never,
      commandMetadata: ROOT,
    });
    expect(await interop.complete('.agent-list --he')).toEqual([['--help'], '--he']);
    expect(await interop.complete('.agent')).toBeUndefined();
  });
});

describe('parseRawArgs', () => {
  it('keeps agent ids with quoted params as a single token', () => {
    expect(parseRawArgs('CounterAgent("??")')).toEqual(['CounterAgent("??")']);
  });

  it('keeps spaces inside quoted params for agent ids', () => {
    expect(parseRawArgs('CounterAgent("a b") --help')).toEqual(['CounterAgent("a b")', '--help']);
  });
});

describe('agentIdsFromAgentListJson', () => {
  it('returns the agent ids of the agent list output', () => {
    expect(
      agentIdsFromAgentListJson({
        $type: 'agent.list',
        agents: [
          { componentName: 'app:counter', agentId: '00000007-0000-8000-8000-00000000000a' },
          { componentName: 'app:counter', agentId: '00000007-0000-8000-8000-00000000000b' },
        ],
        cursors: {},
      }),
    ).toEqual(['00000007-0000-8000-8000-00000000000a', '00000007-0000-8000-8000-00000000000b']);
  });

  it('returns no agent ids for other output types', () => {
    expect(agentIdsFromAgentListJson({ $type: 'component.list', components: [] })).toEqual([]);
    expect(agentIdsFromAgentListJson(undefined)).toEqual([]);
  });
});
