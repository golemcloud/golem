import { SqliteClient, SqliteMigrator } from "@effect/sql-sqlite-node"
import { Config, Context, Effect, Layer, Schema } from "effect"
import { SqlClient, type SqlError } from "effect/sql"
import { join } from "node:path"
import { AppCredentials } from "../domain/AppCredentials.ts"
import { Dashboard } from "../domain/Dashboard.ts"
import { LinearIssue, PrSource, Schedule } from "../domain/Inputs.ts"
import {
  type JobKind,
  type StoredNotes,
  SummaryOutput,
  ThreadsOutput,
  TicketsOutput
} from "../domain/Notes.ts"
import { Settings, type SettingsChange } from "../domain/Settings.ts"

export class StoreError
  extends Schema.TaggedError<StoreError, { readonly brand: unique symbol }>()("StoreError", {
    reason: Schema.String
  })
{}

// One stored pull request: the API responses it came from, and the GitHub values that tell the
// poller whether it changed.
export interface StoredPr {
  readonly key: string
  readonly updatedAt: string
  readonly headOid: string
  readonly source: PrSource
}

const PrJson = Schema.fromJsonString(PrSource)
const LinearJson = Schema.fromJsonString(Schema.Record(Schema.String, LinearIssue))
const ScheduleJson = Schema.fromJsonString(Schedule)
const DashboardJson = Schema.fromJsonString(Dashboard)
const AppCredentialsJson = Schema.fromJsonString(AppCredentials)
const SettingsJson = Schema.fromJsonString(Settings)
const SummaryJson = Schema.fromJsonString(Schema.Array(Schema.String))

// A signed-in person. The session ID is the cookie value; checkedAt is the last org membership check.
export interface Session {
  readonly id: string
  readonly login: string
  readonly checkedAt: string
  readonly expiresAt: string
}

const Migrations = SqliteMigrator.layer({
  loader: SqliteMigrator.fromRecord({
    "0001_create_tables": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE pull_request (key TEXT PRIMARY KEY, updated_at TEXT NOT NULL, head_oid TEXT NOT NULL, source TEXT NOT NULL, fetched_at TEXT NOT NULL)`
      // One row per source: "linear", "planning", the computed "dashboard" and the "github-app" credentials.
      yield* sql`CREATE TABLE snapshot (name TEXT PRIMARY KEY, body TEXT NOT NULL, fetched_at TEXT NOT NULL)`
      yield* sql`CREATE TABLE sync (name TEXT PRIMARY KEY, at TEXT NOT NULL)`
    }),
    "0002_create_sessions": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE session (id TEXT PRIMARY KEY, login TEXT NOT NULL, checked_at TEXT NOT NULL, expires_at TEXT NOT NULL)`
    }),
    // One row per Slack message sent, so a restart or refetch never sends the same message twice.
    "0003_create_notifications": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE notification (pr_key TEXT NOT NULL, head_oid TEXT NOT NULL, sent_at TEXT NOT NULL, PRIMARY KEY (pr_key, head_oid))`
    }),
    // API tokens for the MCP endpoint. Only the SHA-256 hash of a token is kept.
    "0004_create_tokens": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE api_token (id TEXT PRIMARY KEY, hash TEXT NOT NULL UNIQUE, login TEXT NOT NULL, name TEXT NOT NULL, created_at TEXT NOT NULL, last_used_at TEXT, checked_at TEXT NOT NULL)`
    }),
    // Inference jobs, one row per job key, and the ticket links people accepted. The computed
    // dashboard gains the notes, so the stored one no longer decodes and is computed again.
    "0005_create_enrichment": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE enrich_job (key TEXT PRIMARY KEY, pr_key TEXT NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL, result TEXT, thread_id TEXT, error TEXT, started_at TEXT NOT NULL, finished_at TEXT)`
      yield* sql`CREATE TABLE ticket_link (pr_key TEXT NOT NULL, ticket TEXT NOT NULL, accepted_by TEXT NOT NULL, accepted_at TEXT NOT NULL, PRIMARY KEY (pr_key, ticket))`
      yield* sql`DELETE FROM snapshot WHERE name = 'dashboard'`
    }),
    // The settings the team edits on the settings page, one row per saved version. The latest row
    // is the current settings; with none, config.json gives them.
    "0006_create_settings": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE settings_change (version INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT NOT NULL, changed_by TEXT NOT NULL, changed_at TEXT NOT NULL, summary TEXT NOT NULL)`
    })
  })
})

const fail = (cause: SqlError.SqlError | Schema.SchemaError) =>
  new StoreError({ reason: cause.message })

// Reads and writes of the snapshot table, one JSON document per name.
const snapshotQueries = (sql: SqlClient.SqlClient) => {
  const readSnapshot = <A>(name: string, codec: Schema.Codec<A, string>) =>
    sql<{ body: string }>`SELECT body FROM snapshot WHERE name = ${name}`.pipe(
      Effect.flatMap((rows) =>
        rows[0] === undefined ? Effect.succeed(null) : Schema.decodeEffect(codec)(rows[0].body)
      ),
      Effect.mapError(fail)
    )
  const writeSnapshot = <A>(
    name: string,
    codec: Schema.Codec<A, string>,
    value: A,
    at: string
  ) =>
    Schema.encodeEffect(codec)(value).pipe(
      Effect.flatMap((
        body
      ) => sql`INSERT INTO snapshot (name, body, fetched_at) VALUES (${name}, ${body}, ${at})
          ON CONFLICT (name) DO UPDATE SET body = excluded.body, fetched_at = excluded.fetched_at`),
      Effect.asVoid,
      Effect.mapError(fail)
    )
  return { readSnapshot, writeSnapshot }
}

// Reads and writes of the notification table.
const notificationQueries = (sql: SqlClient.SqlClient) => ({
  notified: sql<{ pr_key: string; head_oid: string }>`SELECT pr_key, head_oid FROM notification`
    .pipe(
      Effect.map((rows): ReadonlySet<string> =>
        new Set(rows.map((r) => `${r.pr_key}@${r.head_oid}`))
      ),
      Effect.mapError(fail)
    ),
  markNotified: (prKey: string, headOid: string, at: string) =>
    sql`INSERT INTO notification (pr_key, head_oid, sent_at) VALUES (${prKey}, ${headOid}, ${at}) ON CONFLICT DO NOTHING`
      .pipe(Effect.asVoid, Effect.mapError(fail))
})

// An API token of a signed-in person. checkedAt is the last org membership check of its owner.
export interface ApiToken {
  readonly id: string
  readonly login: string
  readonly name: string
  readonly createdAt: string
  readonly lastUsedAt: string | null
  readonly checkedAt: string
}

interface TokenRow {
  id: string
  login: string
  name: string
  created_at: string
  last_used_at: string | null
  checked_at: string
}

const toToken = (row: TokenRow): ApiToken => ({
  id: row.id,
  login: row.login,
  name: row.name,
  createdAt: row.created_at,
  lastUsedAt: row.last_used_at,
  checkedAt: row.checked_at
})

// Reads and writes of the api_token table.
const tokenQueries = (sql: SqlClient.SqlClient) => ({
  tokens: (login: string) =>
    sql<TokenRow>`SELECT id, login, name, created_at, last_used_at, checked_at FROM api_token
        WHERE login = ${login} ORDER BY created_at`.pipe(
      Effect.map((rows) => rows.map(toToken)),
      Effect.mapError(fail)
    ),
  tokenByHash: (hash: string) =>
    sql<TokenRow>`SELECT id, login, name, created_at, last_used_at, checked_at FROM api_token
        WHERE hash = ${hash}`.pipe(
      Effect.map((rows) => (rows[0] === undefined ? null : toToken(rows[0]))),
      Effect.mapError(fail)
    ),
  putToken: (token: ApiToken, hash: string) =>
    sql`INSERT INTO api_token (id, hash, login, name, created_at, last_used_at, checked_at)
        VALUES (${token.id}, ${hash}, ${token.login}, ${token.name}, ${token.createdAt}, ${token.lastUsedAt}, ${token.checkedAt})`
      .pipe(Effect.asVoid, Effect.mapError(fail)),
  touchToken: (id: string, usedAt: string, checkedAt: string) =>
    sql`UPDATE api_token SET last_used_at = ${usedAt}, checked_at = ${checkedAt} WHERE id = ${id}`
      .pipe(Effect.asVoid, Effect.mapError(fail)),
  deleteToken: (login: string, id: string) =>
    sql`DELETE FROM api_token WHERE id = ${id} AND login = ${login}`.pipe(
      Effect.asVoid,
      Effect.mapError(fail)
    ),
  deleteTokensOf: (login: string) =>
    sql`DELETE FROM api_token WHERE login = ${login}`.pipe(Effect.asVoid, Effect.mapError(fail))
})

// A finished or failed inference job.
export interface JobRecord {
  readonly key: string
  readonly prKey: string
  readonly kind: JobKind
  readonly status: "done" | "failed"
  // The model's answer as JSON when done, the reason when failed.
  readonly result: string
  readonly threadId: string | null
  readonly startedAt: string
  readonly finishedAt: string
}

const OUTPUT = {
  summary: Schema.fromJsonString(SummaryOutput),
  threads: Schema.fromJsonString(ThreadsOutput),
  tickets: Schema.fromJsonString(TicketsOutput)
}

interface NoteRow {
  pr_key: string
  kind: JobKind
  result: string
  thread_id: string | null
}

// Adds one finished job's answer to its PR's notes; a later job of the same kind replaces it.
const addNote = (notes: Record<string, StoredNotes>, row: NoteRow) => {
  const thread = row.thread_id ?? ""
  const decoded = Schema.decodeOption(OUTPUT[row.kind])(row.result)
  if (decoded._tag === "None") return
  notes[row.pr_key] = { ...notes[row.pr_key], [row.kind]: { ...decoded.value, thread } }
}

// Reads and writes of the enrich_job and ticket_link tables.
const enrichQueries = (sql: SqlClient.SqlClient) => ({
  jobKeys: sql<{ key: string }>`SELECT key FROM enrich_job`.pipe(
    Effect.map((rows): ReadonlySet<string> => new Set(rows.map((r) => r.key))),
    Effect.mapError(fail)
  ),
  jobsStartedSince: (at: string) =>
    sql<{ n: number }>`SELECT count(*) AS n FROM enrich_job WHERE started_at >= ${at}`.pipe(
      Effect.map((rows) => rows[0]?.n ?? 0),
      Effect.mapError(fail)
    ),
  putJob: (j: JobRecord) =>
    sql`INSERT INTO enrich_job (key, pr_key, kind, status, result, thread_id, error, started_at, finished_at)
        VALUES (${j.key}, ${j.prKey}, ${j.kind}, ${j.status}, ${
          j.status === "done" ? j.result : null
        },
          ${j.threadId}, ${
            j.status === "failed" ? j.result : null
          }, ${j.startedAt}, ${j.finishedAt})
        ON CONFLICT (key) DO NOTHING`.pipe(Effect.asVoid, Effect.mapError(fail)),
  notes: sql<NoteRow>`SELECT pr_key, kind, result, thread_id FROM enrich_job
      WHERE status = 'done' ORDER BY finished_at, key`.pipe(
    Effect.map((rows) => {
      const notes: Record<string, StoredNotes> = {}
      for (const row of rows) addNote(notes, row)
      return notes
    }),
    Effect.mapError(fail)
  ),
  links: sql<{ pr_key: string; ticket: string }>`SELECT pr_key, ticket FROM ticket_link
      ORDER BY pr_key, ticket`.pipe(
    Effect.map((rows) => {
      const links: Record<string, Array<string>> = {}
      for (const r of rows) links[r.pr_key] = [...(links[r.pr_key] ?? []), r.ticket]
      return links
    }),
    Effect.mapError(fail)
  ),
  putLink: (prKey: string, ticket: string, by: string, at: string) =>
    sql`INSERT INTO ticket_link (pr_key, ticket, accepted_by, accepted_at)
        VALUES (${prKey}, ${ticket}, ${by}, ${at}) ON CONFLICT DO NOTHING`
      .pipe(Effect.asVoid, Effect.mapError(fail)),
  deleteLink: (prKey: string, ticket: string) =>
    sql`DELETE FROM ticket_link WHERE pr_key = ${prKey} AND ticket = ${ticket}`.pipe(
      Effect.asVoid,
      Effect.mapError(fail)
    )
})

// The latest saved settings.
export interface SavedSettings {
  readonly version: number
  readonly settings: Settings
}

// Reads and writes of the settings_change table.
const settingsQueries = (sql: SqlClient.SqlClient) => ({
  settings: sql<{ version: number; body: string }>`SELECT version, body FROM settings_change
      ORDER BY version DESC LIMIT 1`.pipe(
    Effect.flatMap((rows) => {
      const row = rows[0]
      if (row === undefined) return Effect.succeed(null)
      return Schema.decodeEffect(SettingsJson)(row.body).pipe(
        Effect.map((settings): SavedSettings => ({ version: row.version, settings }))
      )
    }),
    Effect.mapError(fail)
  ),
  // Adds a version only when the latest one is still `base`, in one transaction, so two people
  // who edited the same version can't overwrite each other. Answers the new version, or null.
  putSettings: (
    base: number | null,
    settings: Settings,
    by: string,
    at: string,
    summary: ReadonlyArray<string>
  ) =>
    Effect.gen(function*() {
      const rows = yield* sql<{ version: number }>`SELECT max(version) AS version
          FROM settings_change`
      if ((rows[0]?.version ?? null) !== base) return null
      const body = yield* Schema.encodeEffect(SettingsJson)(settings)
      const text = yield* Schema.encodeEffect(SummaryJson)(summary)
      const added = yield* sql<{ version: number }>`INSERT INTO settings_change
          (body, changed_by, changed_at, summary) VALUES (${body}, ${by}, ${at}, ${text})
          RETURNING version`
      return added[0]?.version ?? null
    }).pipe(sql.withTransaction, Effect.mapError(fail)),
  settingsHistory: (limit: number) =>
    sql<{ version: number; changed_by: string; changed_at: string; summary: string }>`
      SELECT version, changed_by, changed_at, summary FROM settings_change
      ORDER BY version DESC LIMIT ${limit}`.pipe(
      Effect.flatMap((rows) =>
        Effect.forEach(rows, (r) =>
          Schema.decodeEffect(SummaryJson)(r.summary).pipe(
            Effect.map((summary): SettingsChange => ({
              version: r.version,
              by: r.changed_by,
              at: r.changed_at,
              summary
            }))
          ))
      ),
      Effect.mapError(fail)
    )
})

// Reads and writes of the session table.
const sessionQueries = (sql: SqlClient.SqlClient) => {
  const session = (id: string) =>
    sql<
      { id: string; login: string; checked_at: string; expires_at: string }
    >`SELECT id, login, checked_at, expires_at FROM session WHERE id = ${id}`.pipe(
      Effect.map((rows) => {
        const row = rows[0]
        return row === undefined
          ? null
          : {
            id: row.id,
            login: row.login,
            checkedAt: row.checked_at,
            expiresAt: row.expires_at
          }
      }),
      Effect.mapError(fail)
    )
  const putSession = (s: Session) =>
    sql`INSERT INTO session (id, login, checked_at, expires_at) VALUES (${s.id}, ${s.login}, ${s.checkedAt}, ${s.expiresAt})
        ON CONFLICT (id) DO UPDATE SET checked_at = excluded.checked_at, expires_at = excluded.expires_at`
      .pipe(Effect.asVoid, Effect.mapError(fail))
  const deleteSession = (id: string) =>
    sql`DELETE FROM session WHERE id = ${id}`.pipe(Effect.asVoid, Effect.mapError(fail))
  return { session, putSession, deleteSession }
}

export class Store extends Context.Service<Store, {
  readonly prs: Effect.Effect<ReadonlyArray<StoredPr>, StoreError>
  putPr(pr: StoredPr, at: string): Effect.Effect<void, StoreError>
  deletePrs(keys: ReadonlyArray<string>): Effect.Effect<void, StoreError>
  readonly linear: Effect.Effect<Record<string, LinearIssue> | null, StoreError>
  putLinear(issues: Record<string, LinearIssue>, at: string): Effect.Effect<void, StoreError>
  readonly schedule: Effect.Effect<Schedule | null, StoreError>
  putSchedule(schedule: Schedule, at: string): Effect.Effect<void, StoreError>
  readonly dashboard: Effect.Effect<Dashboard | null, StoreError>
  putDashboard(dashboard: Dashboard): Effect.Effect<void, StoreError>
  markSynced(name: string, at: string): Effect.Effect<void, StoreError>
  readonly synced: Effect.Effect<Record<string, string>, StoreError>
  readonly appCredentials: Effect.Effect<AppCredentials | null, StoreError>
  putAppCredentials(app: AppCredentials): Effect.Effect<void, StoreError>
  session(id: string): Effect.Effect<Session | null, StoreError>
  putSession(session: Session): Effect.Effect<void, StoreError>
  deleteSession(id: string): Effect.Effect<void, StoreError>
  // Keys of the sent notifications, as "<PR key>@<head commit>".
  readonly notified: Effect.Effect<ReadonlySet<string>, StoreError>
  markNotified(prKey: string, headOid: string, at: string): Effect.Effect<void, StoreError>
  tokens(login: string): Effect.Effect<ReadonlyArray<ApiToken>, StoreError>
  tokenByHash(hash: string): Effect.Effect<ApiToken | null, StoreError>
  putToken(token: ApiToken, hash: string): Effect.Effect<void, StoreError>
  touchToken(id: string, usedAt: string, checkedAt: string): Effect.Effect<void, StoreError>
  // Deletes a token only when it belongs to the login.
  deleteToken(login: string, id: string): Effect.Effect<void, StoreError>
  deleteTokensOf(login: string): Effect.Effect<void, StoreError>
  // Keys of every recorded inference job, finished or failed.
  readonly jobKeys: Effect.Effect<ReadonlySet<string>, StoreError>
  jobsStartedSince(at: string): Effect.Effect<number, StoreError>
  putJob(job: JobRecord): Effect.Effect<void, StoreError>
  // The latest note of each kind per PR key.
  readonly notes: Effect.Effect<Record<string, StoredNotes>, StoreError>
  // Accepted ticket links per PR key.
  readonly links: Effect.Effect<Record<string, ReadonlyArray<string>>, StoreError>
  putLink(prKey: string, ticket: string, by: string, at: string): Effect.Effect<void, StoreError>
  deleteLink(prKey: string, ticket: string): Effect.Effect<void, StoreError>
  // The latest saved settings, or null while config.json gives them.
  readonly settings: Effect.Effect<SavedSettings | null, StoreError>
  putSettings(
    base: number | null,
    settings: Settings,
    by: string,
    at: string,
    summary: ReadonlyArray<string>
  ): Effect.Effect<number | null, StoreError>
  settingsHistory(limit: number): Effect.Effect<ReadonlyArray<SettingsChange>, StoreError>
}>()("pr-dashboard/store/Store") {
  static readonly layer = Layer.effect(
    Store,
    Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient

      const { readSnapshot, writeSnapshot } = snapshotQueries(sql)

      const prs = sql<
        { key: string; updated_at: string; head_oid: string; source: string }
      >`SELECT key, updated_at, head_oid, source FROM pull_request ORDER BY key`.pipe(
        Effect.flatMap((rows) =>
          Effect.forEach(rows, (row) =>
            Schema.decodeEffect(PrJson)(row.source).pipe(
              Effect.map((source): StoredPr => ({
                key: row.key,
                updatedAt: row.updated_at,
                headOid: row.head_oid,
                source
              }))
            ))
        ),
        Effect.mapError(fail)
      )
      const putPr = (pr: StoredPr, at: string) =>
        Schema.encodeEffect(PrJson)(pr.source).pipe(
          Effect.flatMap((
            source
          ) => sql`INSERT INTO pull_request (key, updated_at, head_oid, source, fetched_at) VALUES (${pr.key}, ${pr.updatedAt}, ${pr.headOid}, ${source}, ${at})
              ON CONFLICT (key) DO UPDATE SET updated_at = excluded.updated_at, head_oid = excluded.head_oid, source = excluded.source, fetched_at = excluded.fetched_at`),
          Effect.asVoid,
          Effect.mapError(fail)
        )
      const deletePrs = (keys: ReadonlyArray<string>) =>
        keys.length === 0
          ? Effect.void
          : sql`DELETE FROM pull_request WHERE ${sql.in("key", keys)}`.pipe(
            Effect.asVoid,
            Effect.mapError(fail)
          )

      const markSynced = (name: string, at: string) =>
        sql`INSERT INTO sync (name, at) VALUES (${name}, ${at}) ON CONFLICT (name) DO UPDATE SET at = excluded.at`
          .pipe(Effect.asVoid, Effect.mapError(fail))
      const synced = sql<{ name: string; at: string }>`SELECT name, at FROM sync`.pipe(
        Effect.map((rows) => Object.fromEntries(rows.map((r) => [r.name, r.at]))),
        Effect.mapError(fail)
      )

      const sessions = sessionQueries(sql)

      return Store.of({
        prs,
        putPr,
        deletePrs,
        linear: readSnapshot("linear", LinearJson),
        putLinear: (issues, at) => writeSnapshot("linear", LinearJson, issues, at),
        schedule: readSnapshot("planning", ScheduleJson),
        putSchedule: (schedule, at) => writeSnapshot("planning", ScheduleJson, schedule, at),
        dashboard: readSnapshot("dashboard", DashboardJson),
        putDashboard: (dashboard) =>
          writeSnapshot("dashboard", DashboardJson, dashboard, dashboard.computedAt),
        markSynced,
        synced,
        appCredentials: readSnapshot("github-app", AppCredentialsJson),
        putAppCredentials: (app) =>
          writeSnapshot("github-app", AppCredentialsJson, app, new Date().toISOString()),
        ...sessions,
        ...notificationQueries(sql),
        ...tokenQueries(sql),
        ...enrichQueries(sql),
        ...settingsQueries(sql)
      })
    })
  )

  // The database lives in the deployment's data directory, which survives redeploys.
  static readonly layerSqlite = Layer.unwrap(
    Effect.gen(function*() {
      const dir = yield* Config.String("AMP_DEPLOYMENT_DATA_DIRECTORY").pipe(
        Config.withDefault(".data")
      )
      return Store.layer.pipe(
        Layer.provide(Migrations),
        Layer.provideMerge(SqliteClient.layer({ filename: join(dir, "pr-dashboard.sqlite") }))
      )
    })
  )
}
