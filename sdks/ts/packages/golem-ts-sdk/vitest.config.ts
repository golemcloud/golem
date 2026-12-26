import { defineConfig } from 'vitest/config';
import path from 'path';

export default defineConfig({
  test: {
    globals: true,
    environment: 'node',
    setupFiles: ['./tests/testSetup.ts'],
  },
  resolve: {
    alias: {
      'golem:core/types@1.5.0': path.resolve(__dirname, 'types/golem_core_1_5_0_types.d.ts'),
      'golem:api/host@1.5.0': path.resolve(__dirname, 'types/golem_api_1_5_0_host.d.ts'),
      'golem:api/oplog@1.5.0': path.resolve(__dirname, 'types/golem_api_1_5_0_oplog.d.ts'),
      'golem:durability/durability@1.6.0': path.resolve(
        __dirname,
        'types/golem_durability_1_6_0_durability.d.ts',
      ),
      'golem:api/retry@1.5.0': path.resolve(__dirname, 'types/golem_api_1_5_0_retry.d.ts'),
      'golem:api/retry-scope@1.5.0': path.resolve(
        __dirname,
        'types/golem_api_1_5_0_retry_scope.d.ts',
      ),
      'wasm-rquickjs:custom-invocation-context': path.resolve(
        __dirname,
        'types/wasm-rquickjs-custom-invocation-context.d.ts',
      ),
      'wasm-rquickjs:import-abort': path.resolve(__dirname, 'tests/mocks/importAbort.ts'),
      'golem:agent/common@1.5.0': path.resolve(__dirname, 'types/golem_agent_1_5_0_common.d.ts'),
      'golem:agent/host@1.5.0': path.resolve(__dirname, 'types/golem_agent_1_5_0_host.d.ts'),
      'golem:core/types@2.0.0': path.resolve(__dirname, 'types/golem_core_2_0_0_types.d.ts'),
      'golem:agent/common@2.0.0': path.resolve(__dirname, 'types/golem_agent_2_0_0_common.d.ts'),
      'golem:agent/host@2.0.0': path.resolve(__dirname, 'types/golem_agent_2_0_0_host.d.ts'),
      'golem:agent/invocation-context@2.0.0': path.resolve(
        __dirname,
        'types/golem_agent_2_0_0_invocation_context.d.ts',
      ),
      'golem:agent/durable-streams@2.0.0': path.resolve(
        __dirname,
        'types/golem_agent_2_0_0_durable_streams.d.ts',
      ),
      'golem:tool/host@0.1.0': path.resolve(__dirname, 'types/golem_tool_0_1_0_host.d.ts'),
      'golem:quota/types@1.5.0': path.resolve(__dirname, 'types/golem_quota_1_5_0_types.d.ts'),
      'golem:secrets/types@0.1.0': path.resolve(__dirname, 'types/golem_secrets_0_1_0_types.d.ts'),
      'golem:secrets/reveal@0.1.0': path.resolve(
        __dirname,
        'types/golem_secrets_0_1_0_reveal.d.ts',
      ),
      'golem:secrets/verify-mac@0.1.0': path.resolve(
        __dirname,
        'types/golem_secrets_0_1_0_verify_mac.d.ts',
      ),
      'golem:permissions/types@0.1.0': path.resolve(
        __dirname,
        'types/golem_permissions_0_1_0_types.d.ts',
      ),
      'golem:permissions/inspect@0.1.0': path.resolve(
        __dirname,
        'types/golem_permissions_0_1_0_inspect.d.ts',
      ),
      'golem:permissions/derive@0.1.0': path.resolve(
        __dirname,
        'types/golem_permissions_0_1_0_derive.d.ts',
      ),
      'golem:permissions/revoke@0.1.0': path.resolve(
        __dirname,
        'types/golem_permissions_0_1_0_revoke.d.ts',
      ),
      'golem:permissions/wallet@0.1.0': path.resolve(
        __dirname,
        'types/golem_permissions_0_1_0_wallet.d.ts',
      ),
      'golem:permissions/kernel-introspection@0.1.0': path.resolve(
        __dirname,
        'types/golem_permissions_0_1_0_kernel_introspection.d.ts',
      ),
      // Host bindings used by the typed surfaces. Type-only at test time —
      // the surfaces only call them inside functions, so importing the package
      // barrel resolves without the live WASM host. (io.test.ts vi.mocks
      // these with in-memory fakes for its runtime tests.)
      'wasi:keyvalue/eventual@0.1.0': path.resolve(
        __dirname,
        'types/wasi_keyvalue_0_1_0_eventual.d.ts',
      ),
      'wasi:keyvalue/eventual-batch@0.1.0': path.resolve(
        __dirname,
        'types/wasi_keyvalue_0_1_0_eventual_batch.d.ts',
      ),
      'wasi:keyvalue/types@0.1.0': path.resolve(__dirname, 'types/wasi_keyvalue_0_1_0_types.d.ts'),
      'wasi:blobstore/blobstore': path.resolve(__dirname, 'tests/mocks/blobstore.ts'),
      'wasi:blobstore/container': path.resolve(__dirname, 'tests/mocks/blobstore.ts'),
      'wasi:blobstore/types': path.resolve(__dirname, 'tests/mocks/blobstore.ts'),
      'golem:websocket/client@1.5.0': path.resolve(
        __dirname,
        'types/golem_websocket_1_5_0_client.d.ts',
      ),
      'golem:rdbms/postgres@1.5.0': path.resolve(
        __dirname,
        'types/golem_rdbms_1_5_0_postgres.d.ts',
      ),
      'golem:rdbms/mysql@1.5.0': path.resolve(__dirname, 'types/golem_rdbms_1_5_0_mysql.d.ts'),
      'golem:rdbms/ignite2@1.5.0': path.resolve(__dirname, 'types/golem_rdbms_1_5_0_ignite2.d.ts'),
      'golem:rdbms/types@1.5.0': path.resolve(__dirname, 'types/golem_rdbms_1_5_0_types.d.ts'),
    },
  },
});
