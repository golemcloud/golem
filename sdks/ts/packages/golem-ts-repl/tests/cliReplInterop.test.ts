import * as repl from 'node:repl';
import { PassThrough } from 'node:stream';
import { describe, expect, it } from 'vitest';
import {
  agentIdsFromAgentListJson,
  CliReplInterop,
  collectReplCliCommands,
  parseRawArgs,
} from '../src/cli-repl-interop';
import type { CliCommandMetadata } from '../src/config';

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
          { componentName: 'app:counter', agentId: 'CounterAgent("a")' },
          { componentName: 'app:counter', agentId: 'CounterAgent("b")' },
        ],
        cursors: {},
      }),
    ).toEqual(['CounterAgent("a")', 'CounterAgent("b")']);
  });

  it('returns no agent ids for other output types', () => {
    expect(agentIdsFromAgentListJson({ $type: 'component.list', components: [] })).toEqual([]);
    expect(agentIdsFromAgentListJson(undefined)).toEqual([]);
  });
});

describe('CLI command aliases', () => {
  const command = (
    path: string[],
    hiddenAliases: string[] = [],
    subcommands: CliCommandMetadata[] = [],
  ): CliCommandMetadata => ({
    path,
    name: path[path.length - 1] ?? 'golem-cli',
    about: path.join(' '),
    hidden: false,
    visibleAliases: [],
    hiddenAliases,
    args: [],
    subcommands,
  });
  const root = command(
    [],
    [],
    [
      command(['actor'], ['agent'], [command(['actor', 'invoke'])]),
      command(['component'], [], [command(['component', 'update-actors'], ['update-agents'])]),
      command(['function'], ['tool'], [command(['function', 'list'], ['ls'])]),
    ],
  );

  it('derives a REPL command for every alias spelling of the command path', () => {
    expect(
      collectReplCliCommands(root).map((cmd) => [cmd.replCommand, cmd.aliasReplCommands]),
    ).toEqual([
      ['actor-invoke', ['agent-invoke']],
      ['component-update-actors', ['component-update-agents']],
      ['function-list', ['function-ls', 'tool-list', 'tool-ls']],
    ]);
  });

  it('dispatches alias spellings without listing them', async () => {
    const replServer = repl.start({
      input: new PassThrough(),
      output: new PassThrough(),
      terminal: false,
      prompt: '',
    });
    try {
      const interop = new CliReplInterop({
        binary: 'golem',
        appMainDir: '.',
        clientConfig: { environment: 'local' } as any,
        commandMetadata: root,
      });
      interop.defineCommands(replServer);

      expect(replServer.commands['agent-invoke']).toBe(replServer.commands['actor-invoke']);
      expect(replServer.commands['tool-ls']).toBe(replServer.commands['function-list']);
      expect(Object.keys(replServer.commands)).toContain('actor-invoke');
      expect(Object.keys(replServer.commands)).not.toContain('agent-invoke');

      const [completions] = (await interop.complete('.'))!;
      expect(completions).toContain('.actor-invoke');
      expect(completions).not.toContain('.agent-invoke');
      expect(await interop.complete('.agent-invoke --he')).toEqual([['--help'], '--he']);
    } finally {
      replServer.close();
    }
  });

  it('parses hidden flag aliases without offering them as completions', async () => {
    const deploy: CliCommandMetadata = {
      ...command(['deploy']),
      args: [
        {
          id: 'update_agents',
          valueNames: ['UPDATE_MODE'],
          valueHint: 'Unknown',
          possibleValues: [
            { name: 'automatic', hidden: false, aliases: [] },
            { name: 'manual', hidden: false, aliases: [] },
          ],
          action: 'Set',
          isPositional: false,
          isRequired: false,
          isGlobal: false,
          isHidden: false,
          long: ['update-actors'],
          hiddenLong: ['update-agents'],
          short: ['u'],
          defaultValues: [],
          takesValue: true,
        },
      ],
    };
    const interop = new CliReplInterop({
      binary: 'golem',
      appMainDir: '.',
      clientConfig: { environment: 'local' } as any,
      commandMetadata: command([], [], [deploy]),
    });

    expect(await interop.complete('.deploy --update-agents a')).toEqual([['automatic'], 'a']);
    expect(await interop.complete('.deploy --update-actors a')).toEqual([['automatic'], 'a']);
    const [flags] = (await interop.complete('.deploy --update'))!;
    expect(flags).toEqual(['--update-actors']);
  });
});
