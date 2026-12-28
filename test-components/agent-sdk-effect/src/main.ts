import { Effect, Schema } from "effect";
import { defineAgent, defineConfig, method, Secrets } from "@golemcloud/effect-golem";

class MacVerifierConfig extends defineConfig("MacVerifierAgent.Config", {
  secret: Schema.Redacted(Schema.String),
}) {}

defineAgent({
  name: "MacVerifierAgent",
  id: { name: Schema.String },
  config: MacVerifierConfig,
  methods: {
    // Checks the hexadecimal HMAC-SHA256 signature of `message` with the configured key.
    verify: method({
      input: { message: Schema.String, signature: Schema.String },
      success: Schema.Boolean,
    }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    verify: ({ message, signature }) =>
      Effect.gen(function* () {
        const config = yield* MacVerifierConfig;
        const key = yield* config.secret.borrow;
        return yield* Secrets.verifyMac(key, {
          algorithm: "hmac-sha256",
          message,
          signature,
          encoding: "hex",
        });
      }).pipe(Effect.orDie),
  }),
});
