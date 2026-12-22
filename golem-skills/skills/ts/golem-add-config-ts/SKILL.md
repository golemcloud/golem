---
name: golem-add-config-ts
description: "Adding typed configuration to a TypeScript Golem actor (agent). Use when the user asks to add config, settings, or parameters to a TypeScript actor that can be set via golem.yaml or CLI."
---

# Adding Typed Configuration to a TypeScript Actor

## Overview

TypeScript actors declare typed configuration with the `config` option on `defineAgent(...)`. It is a single record of named fields, each a Standard Schema value (Zod / Valibot / ArkType / Effect Schema). At runtime the config is read through `this.config` inside a handler — one property per declared field, freshly read on each access, and fully typed from the schema.

## Steps

1. **Declare a `config` record** on `defineAgent(...)` — one schema per field
2. **Read config via `this.config.<field>`** in handlers (each access reads the live value)
3. **Set config in `golem.yaml` or via CLI**

## Example

### Actor with Config

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

export const MyAgent = defineAgent({
    name: 'MyAgent',
    id: { name: z.string() },
    // Static nested objects are configured as complete record values.
    config: {
        foo: z.number(),
        bar: z.string(),
        nested: z.object({
            a: z.boolean(),
            b: z.array(z.number()),
        }),
    },
    methods: {
        getFoo: method({ input: {}, returns: z.number() }),
        describe: method({ input: {}, returns: z.string() }),
    },
});

export const MyAgentImpl = MyAgent.implement({
    init: () => ({}),
    methods: {
        getFoo() {
            // `this.config` is statically typed from the config record — no casts,
            // and `this.config.<typo>` is a compile error.
            return this.config.foo;
        },
        describe() {
            const n = this.config.nested;
            return `${this.config.bar}:${n.a}:${n.b.join(',')}`;
        },
    },
});
```

`this.config` is also available during `init` via the `InitContext` argument (`init: (ctx) => ({ ... ctx.config.foo ... })`).

### Setting Config in `golem.yaml`

```yaml
agents:
  MyAgent:
    config:
      foo: 42
      bar: "hello"
      nested:
        a: true
        b: [1, 2, 3]
```

### Setting Config via CLI

```shell
golem actor create --keyed 'MyAgent("agent-1")' \
  --config foo=42 \
  --config bar=hello \
  --config 'nested={"a":true,"b":[1,2,3]}'
```

## Config Cascade

Config values are resolved in order of increasing precedence:

`componentTemplates` → `components` → `agents`, with presets resolved within each template,
component, and actor layer, not as one final global layer.

Values set closer to the actor override those set at broader scopes.

## Key Constraints

- `config` is a single record on `defineAgent(...)`; each field is a Standard Schema value (not a class or interface with methods)
- Read config through `this.config.<field>` — each access reads the current value, so config changes between invocations are observed
- Static objects, unions, arrays, tuples, maps, and primitives are read whole. Only objects containing managed fields, such as `s.secret(...)`, form namespaces with separate leaf declarations
- Optional fields use the schema's own optionality (e.g. `z.number().optional()`). An absent optional static record is `undefined`, even if all of its fields are optional; it is not an empty object
- Config paths, record fields and Enum/Variant case names use the host's lowerCamelCase normalization. Native TypeScript names stay unchanged; empty projected names and collisions are rejected. Catalog selectors, discriminator literal values, arbitrary map keys and string data stay exact. Schema examples follow the config projection at root and nested nodes; ordinary method schemas keep their original names and examples
- Use `s.default(schema, canonicalJsonValue)` for code defaults on static values. The host applies these only when no deployment or creation value is present; the accessor has no local fallback
- Zod discriminated object sums, Valibot `variant` and detected ArkType string-discriminated object unions infer Enum when every case is payloadless; otherwise they infer named Variant with record payloads that contain the non-discriminator fields. Plain Zod and Valibot object `union` schemas also require a detectable string-literal discriminator; they do not produce positional Variant cases. Use `s.union([{ tag, schema, discriminator }, ...])` to author canonical Union explicitly across vendors
- Native TypeScript values and canonical config JSON/YAML intentionally differ. Native `{ delivery_kind: 'SendMail', mail_address: 'team@example.com' }` becomes `{ sendMail: { mailAddress: 'team@example.com' } }` in config JSON and `s.default`; a payloadless native `{ delivery_kind: 'NoDelivery' }` becomes `"noDelivery"`. Canonical Union retains its selected branch's canonical value without a Variant case wrapper
- Native optional/nullable wrappers that normalize to one option are supported, including `z.string().nullable().optional()`. A nullable-only leaf below an optional managed group would need a second option and is rejected. Declared graphs with nested options are rejected because canonical JSON cannot distinguish their absence and explicit-null states
- Config values are provisioned per environment (via `golem.yaml` / CLI); a caller may ALSO set non-secret config values when it creates a remote actor via `await Def.client.create(id, { config: overrides })`, adding `keyed: true` to create the keyed actor (config-on-RPC — secret overrides are rejected; `upsert` takes no overrides)
- If the config includes secret fields, mark them with `s.secret(...)` and see `golem-add-secret-ts` for secret-specific declaration and CLI guidance
