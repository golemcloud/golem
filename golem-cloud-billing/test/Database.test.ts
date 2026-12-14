import { Redacted } from "effect"
import { describe, expect, it } from "vitest"
import type { PostgresConfig } from "../src/BillingConfig.ts"
import { connectionOptions } from "../src/Database.ts"

describe("PostgreSQL connections", () => {
  const config: PostgresConfig = {
    host: "db.example.com",
    port: 5432,
    database: "golem",
    username: "golem_cloud_billing_web",
    password: Redacted.make("test-password"),
    maxConnections: 4,
    schema: "golem_cloud_billing",
    registrySchema: "public",
    tls: "verify-full"
  }

  // `ssl: true` makes node-postgres verify the certificate chain and the host name of the server.
  it.each([
    ["verify-full", true],
    ["require", { rejectUnauthorized: false }],
    ["disable", false]
  ] as const)("connects with tls %s as node-postgres ssl %j", (tls, ssl) => {
    expect(connectionOptions({ ...config, tls }).ssl).toEqual(ssl)
  })
})
