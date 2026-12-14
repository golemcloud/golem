import { Schema } from "effect"

// What GitHub returns once when the app is created from its manifest. The store keeps it.
export const AppCredentials = Schema.Struct({
  id: Schema.Int,
  slug: Schema.String,
  clientId: Schema.String,
  clientSecret: Schema.String,
  webhookSecret: Schema.String,
  pem: Schema.String
})
export type AppCredentials = typeof AppCredentials.Type
