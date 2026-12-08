// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// Per-vendor schema-walker registry. Standard Schema standardises validation +
// type inference but exposes NO structure, so recovering the WIT type + value
// codec is library-specific: each vendor registers a `SchemaWalker` keyed on
// `~standard.vendor`. `compileSchema` is the recursive entry point the walkers
// use for child schemas.
//
// Walkers MUST introspect the passed schema OBJECT (duck-typing its runtime
// structure) and must NOT statically `import` the schema library, so no schema
// library is baked into the SDK / WASM — it lives only in the component bundle.

import { SchemaCodec, freezeSchemaCodec, withDirectCodec } from './codec';
import { getSchemaWalker, registeredVendors } from './registry';
import { isStandardSchema, type StandardSchemaV1 } from './standardSchema';
import { containsMarker, isMarkerSchema, isSecretMarker, WIT_MARKER } from './markers';
import { RecursionRegistry } from './recursion';
import { collectConfigDefault } from './configDefault';
import {
  validateSchemaGraph,
  type SchemaValidationError,
} from '../internal/schema-model/validation';
import {
  isolateCapabilityRoot,
  withCapabilityAdoptionTransaction,
} from '../internal/schema-model/capabilityTransaction';

export { registerSchemaWalker, registeredVendors } from './registry';

export class SchemaCompilationError extends TypeError {
  constructor(readonly errors: readonly SchemaValidationError[]) {
    super(errors.map((error) => `${error.code}: ${error.message}`).join('; '));
  }
}

/**
 * Compile a Standard Schema value into a {@link SchemaCodec} via its vendor
 * walker. Seeds a fresh {@link RecursionRegistry} so self- and mutually-recursive
 * schemas (e.g. a `Tree`) close to a named `ref` def instead of infinite-looping;
 * the registry is threaded through the recursive walk (see {@link compileSchemaWith}).
 */
export function compileSchema(
  schema: unknown,
  options?: { readonly config?: boolean },
): SchemaCodec {
  return finishSchemaCompilation(
    compileSchemaWith(schema, new RecursionRegistry(options?.config), options),
  );
}

function finishSchemaCompilation(codec: SchemaCodec): SchemaCodec {
  const errors = validateSchemaGraph(codec.graph);
  if (errors.length) throw new SchemaCompilationError(errors);
  return freezeSchemaCodec(
    withDirectCodec({ ...codec, toValue: isolateCapabilityRoot(codec.toValue) }),
  );
}

let markersCompiled = 0;
let objectsKeepingUnknownKeysCompiled = 0;

/**
 * Walkers call this for an object schema that keeps unknown keys (a loose,
 * passthrough or catchall object). Its codec holds only the declared keys.
 */
export function noteObjectKeepingUnknownKeys(): void {
  objectsKeepingUnknownKeysCompiled++;
}

/**
 * Compile `schema` when it contains an SDK marker at any depth, else `undefined`.
 * A vendor validator cannot run a nested marker, so such a schema needs the codec.
 * A schema without a marker that the walkers cannot compile also yields
 * `undefined`. A schema with a marker must compile, and must not hold an object
 * that keeps unknown keys, because the codec would drop those keys.
 */
export function compileSchemaWithMarkers(schema: unknown): SchemaCodec | undefined {
  const markersBefore = markersCompiled;
  const objectsBefore = objectsKeepingUnknownKeysCompiled;
  let codec: SchemaCodec;
  try {
    codec = compileSchema(schema);
  } catch (error) {
    if (containsMarker(schema)) throw error;
    return undefined;
  }
  if (markersCompiled === markersBefore) return undefined;
  if (objectsKeepingUnknownKeysCompiled > objectsBefore) {
    throw new Error(
      'A snapshot state schema that contains an SDK marker holds an object that keeps unknown ' +
        'keys (a loose, passthrough or catchall object). The snapshot cannot save those keys; ' +
        'declare every key of the object.',
    );
  }
  return codec;
}

/**
 * The cycle-aware recursive entry point walkers call for child schemas: it
 * carries the shared {@link RecursionRegistry} so a recursive back-reference
 * (which resolves to the same schema OBJECT) is detected by identity.
 */
function compileSchemaWith(
  schema: unknown,
  registry: RecursionRegistry,
  options?: { readonly config?: boolean },
  secretPayload = false,
): SchemaCodec {
  const children: SchemaCodec[] = [];
  const recurse = (child: unknown): SchemaCodec => {
    const codec = compileSchemaWith(child, registry, options, secretPayload);
    children.push(codec);
    return codec;
  };
  const finish = (codec: SchemaCodec): SchemaCodec => {
    if (secretPayload && codec.configDefault !== undefined)
      throw new TypeError('Secret config cannot have a code default');
    return options?.config ? collectConfigDefault(codec, children) : codec;
  };

  // Markers carry a hidden `WIT_MARKER` brand (a `SchemaCodec`-builder) so users
  // can express WIT kinds Standard Schema can't. Intercept them BEFORE the
  // vendor dispatch; non-markers fall through to the per-vendor walker path.
  if (isMarkerSchema(schema)) {
    markersCompiled++;
    if (options?.config && isSecretMarker(schema)) {
      return withSourceSchema(
        schema[WIT_MARKER]((inner) =>
          finishSchemaCompilation(
            compileSchemaWith(inner, new RecursionRegistry(), undefined, true),
          ),
        ),
        schema,
      );
    }
    return withSourceSchema(finish(schema[WIT_MARKER](recurse, options)), schema);
  }
  if (!isStandardSchema(schema)) {
    throw new Error(
      'Expected a Standard Schema value (a schema with a `~standard` property, e.g. from Zod / Valibot / ArkType / Effect Schema)',
    );
  }
  const vendor = schema['~standard'].vendor;
  const walker = getSchemaWalker(vendor);
  if (!walker) {
    const known = registeredVendors();
    throw new Error(
      `No schema walker registered for vendor '${vendor}'. ` +
        (known.length ? `Registered vendors: ${known.join(', ')}.` : 'No walkers registered.') +
        ` Import the matching adapter (e.g. '@golemcloud/golem-ts-sdk' registers Zod).`,
    );
  }
  // Route through the registry keyed on the schema object identity: a recursive
  // re-entry short-circuits to a `ref`, and only genuinely recursive schemas are
  // promoted to a named def (non-recursive ones pass through inline).
  return withSourceSchema(
    registry.compile(schema as object, () => finish(walker(schema, recurse, options))),
    schema,
  );
}

function withSourceSchema(codec: SchemaCodec, schema: StandardSchemaV1): SchemaCodec {
  return {
    ...codec,
    sourceSchema: schema,
    toValue: (value) => withCapabilityAdoptionTransaction(() => codec.toValue(value)),
  };
}
