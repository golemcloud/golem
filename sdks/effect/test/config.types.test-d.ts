import { Context, Effect, Redacted, Schema, SchemaGetter, Scope } from "effect"
import { expectTypeOf } from "vitest"
import { defineAgent, defineAgentClient } from "../src/index.js"
import type { CreateOptions } from "../src/Client.js"
import {
  compileConfig,
  defineConfig,
  encodeOverrides,
  static as staticField,
  type CompiledConfig,
  type ConfigError,
  type NonSecretOverride,
} from "../src/Config.js"
import type { Secret } from "../src/Capability.js"
import { SecretsClient } from "../src/host/SecretsClient.js"
import { RpcClient } from "../src/host/RpcClient.js"
import * as Secrets from "../src/Secrets.js"
import type { UnsupportedSchemaError } from "../src/WitCodec.js"

const OptionalNestedConfig = defineConfig("OptionalNestedConfig", {
  database: Schema.optional(
    Schema.Struct({
      host: Schema.String,
      credentials: Schema.Struct({
        password: Schema.Redacted(Schema.String),
      }),
    }),
  ),
  token: Schema.optional(Schema.Redacted(Schema.String)),
})

const validOverride: NonSecretOverride<typeof OptionalNestedConfig.__fields> = {
  database: { host: "localhost", credentials: {} },
}
void validOverride

const nestedSecretOverride: NonSecretOverride<typeof OptionalNestedConfig.__fields> = {
  database: {
    host: "localhost",
    credentials: {
      // @ts-expect-error secret leaves are not caller-overridable
      password: "leak",
    },
  },
}
void nestedSecretOverride

const optionalSecretOverride: NonSecretOverride<typeof OptionalNestedConfig.__fields> = {
  // @ts-expect-error optional secret fields are not caller-overridable
  token: "leak",
}
void optionalSecretOverride

Effect.gen(function* () {
  const cfg = yield* OptionalNestedConfig
  const host: Effect.Effect<string | undefined, ConfigError> = cfg.database.host
  const password: Effect.Effect<Redacted.Redacted<string | undefined>, ConfigError> = cfg.database
    .credentials.password.get
  void host
  void password
})

const StaticConfig = defineConfig("StaticConfig", {
  settings: staticField(Schema.Struct({ label: Schema.String, count: Schema.Number })),
  key: Schema.Redacted(Schema.String),
})
const wholeStatic: NonSecretOverride<typeof StaticConfig.__fields> = {
  settings: { label: "whole", count: 7 },
}
void wholeStatic
const partialStatic: NonSecretOverride<typeof StaticConfig.__fields> = {
  // @ts-expect-error a static record is one whole value
  settings: { label: "partial" },
}
void partialStatic
const staticSecret: NonSecretOverride<typeof StaticConfig.__fields> = {
  // @ts-expect-error secret fields are not caller-overridable
  key: "leak",
}
void staticSecret
Effect.gen(function* () {
  const config = yield* StaticConfig
  const settings: Effect.Effect<{ readonly label: string; readonly count: number }, ConfigError> =
    config.settings
  void settings
})

class Decoder extends Context.Service<Decoder, string>()("test/ConfigDecoder") {}
class Encoder extends Context.Service<Encoder, string>()("test/ConfigEncoder") {}
const serviceful = Schema.String.pipe(
  Schema.decodeTo(Schema.String, {
    decode: SchemaGetter.transformEffect((value) =>
      Effect.map(Decoder, (prefix) => `${prefix}:${value}`),
    ),
    encode: SchemaGetter.transformEffect((value) =>
      Effect.map(Encoder, (prefix) => `${prefix}:${value}`),
    ),
  }),
)
const ServicefulConfig = defineConfig("ServicefulConfigTypes", {
  label: serviceful,
  optional: Schema.optional(serviceful),
  nested: Schema.optional(Schema.Struct({ label: serviceful })),
  token: Schema.Redacted(serviceful),
  optionalToken: Schema.optional(Schema.Redacted(serviceful)),
  staticLabel: staticField(serviceful),
})

const clientDefinition = {
  name: "ServicefulConfigClient",
  id: {},
  methods: {},
  config: ServicefulConfig,
}
const callerClient = defineAgentClient(clientDefinition).client
const agentClient = defineAgent(clientDefinition).client
const callerCreate = callerClient.create({}, { config: { label: "value" } })
expectTypeOf<Effect.Services<typeof callerCreate>>().toEqualTypeOf<
  RpcClient | Scope.Scope | Encoder
>()
void callerCreate
const agentCreate = agentClient.create({}, { config: { label: "value" } })
expectTypeOf<Effect.Services<typeof agentCreate>>().toEqualTypeOf<
  RpcClient | Scope.Scope | Encoder
>()
void agentCreate
const callerUpsert = callerClient.upsert({})
expectTypeOf<Effect.Services<typeof callerUpsert>>().toEqualTypeOf<RpcClient | Scope.Scope>()
void callerUpsert

for (const client of [callerClient, agentClient]) {
  const plainCreate = client.create({})
  expectTypeOf<Effect.Services<typeof plainCreate>>().toEqualTypeOf<RpcClient | Scope.Scope>()
  void plainCreate
  const envCreate = client.create({}, { keyed: true, env: { KEY: "value" } })
  expectTypeOf<Effect.Services<typeof envCreate>>().toEqualTypeOf<RpcClient | Scope.Scope>()
  void envCreate
  const createWithOptions = (options?: CreateOptions<typeof ServicefulConfig.__fields>) =>
    client.create({}, options)
  expectTypeOf<Effect.Services<ReturnType<typeof createWithOptions>>>().toEqualTypeOf<
    RpcClient | Scope.Scope | Encoder
  >()
  void createWithOptions
}

Effect.gen(function* () {
  const compiled = yield* ServicefulConfig.__compile()
  const erased: CompiledConfig = compiled
  void erased
  const shape = yield* compiled.buildShape()
  expectTypeOf(shape.label).toEqualTypeOf<Effect.Effect<string, ConfigError, Decoder>>()
  expectTypeOf(shape.optional).toEqualTypeOf<
    Effect.Effect<string | undefined, ConfigError, Decoder>
  >()
  expectTypeOf(shape.nested.label).toEqualTypeOf<
    Effect.Effect<string | undefined, ConfigError, Decoder>
  >()
  expectTypeOf(shape.staticLabel).toEqualTypeOf<Effect.Effect<string, ConfigError, Decoder>>()
  expectTypeOf(shape.token.get).toEqualTypeOf<
    Effect.Effect<Redacted.Redacted<string>, ConfigError, Decoder>
  >()
  expectTypeOf(shape.optionalToken.get).toEqualTypeOf<
    Effect.Effect<Redacted.Redacted<string | undefined>, ConfigError, Decoder>
  >()
  expectTypeOf<Effect.Services<typeof shape.token.borrow>>().toEqualTypeOf<never>()
  expectTypeOf<
    Effect.Services<ReturnType<(typeof compiled.leaves)[0]["codec"]["decode"]>>
  >().toEqualTypeOf<Decoder>()
  const overrides = encodeOverrides(compiled, { label: "value" })
  expectTypeOf<Effect.Services<typeof overrides>>().toEqualTypeOf<Encoder>()
  void overrides
})

Effect.gen(function* () {
  const compiled = yield* compileConfig({ nested: Schema.Struct({ label: serviceful }) }, "types")
  const overrides = encodeOverrides(compiled, { nested: { label: "value" } })
  expectTypeOf<Effect.Services<typeof overrides>>().toEqualTypeOf<Encoder>()
  void overrides
})

const checkReveal = (secret: Secret) => {
  const reveal = Secrets.reveal(secret, serviceful)
  expectTypeOf(reveal).toEqualTypeOf<
    Effect.Effect<
      string,
      Secrets.SecretsHostError | Schema.SchemaError | UnsupportedSchemaError,
      SecretsClient | Decoder
    >
  >()
}
void checkReveal
