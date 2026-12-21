---
name: golem-interactive-repl-moonbit
description: "Using the Golem REPL for interactive testing and scripting of actors (agents). Use when asked to test actors interactively, run a REPL, or execute test scripts against deployed actors."
---

# Golem Interactive REPL (MoonBit)

The `golem repl` command starts an interactive REPL for testing and scripting actors. It supports both an **interactive mode** and a **script execution mode**.

**There is no MoonBit REPL language** in Golem. Use the **TypeScript REPL** (the default) to interact with your MoonBit actors — all actor types are available as TypeScript classes regardless of the actor's source language.

## Interactive Mode

```shell
golem repl
```

Starts a TypeScript REPL with all actor client classes preconfigured in the global scope — including your MoonBit actors. You can get or create actor instances, invoke methods, and see logs streamed during invocations, all with full type safety.

### Example: Invoking a MoonBit counter actor from the TypeScript REPL

```typescript
const c1 = await CounterAgent.get("c1")
await c1.increment()
await c1.increment()
const value = await c1.getValue()
```

### Built-in Commands

The REPL provides built-in commands that mirror CLI functionality. Commands accept both `.` and `:` prefixes:

- `.build` / `:build` — build the project
- `.deploy` / `:deploy` — deploy components
- `.help` / `:help` — show available commands

This lets you build, deploy, and test actors without leaving the REPL.

## Script Mode

Run a TypeScript file non-interactively:

```shell
golem repl --script-file test.ts --yes
```

The `--yes` flag auto-confirms any prompts. The script has the same global scope as the interactive REPL — all actor client classes are available, including MoonBit actors.

### Example script (`test.ts`)

```typescript
const c2 = await CounterAgent.get("c2")
await c2.increment()
await c2.increment()
```

Run it:

```shell
golem repl --script-file test.ts --yes
```

## Available REPL Languages

| Language | Flag | Interactive | Script | Notes |
|----------|------|-------------|--------|-------|
| TypeScript | (default) | ✅ | ✅ | The only REPL — works with all actor languages |

No MoonBit REPL is available yet. The TypeScript REPL is recommended for interacting with MoonBit actors.

## Prerequisites

- The Golem server must be running (`golem server run`)
- Run from the application directory — `golem repl` builds the components and deploys them automatically if they are not deployed yet
