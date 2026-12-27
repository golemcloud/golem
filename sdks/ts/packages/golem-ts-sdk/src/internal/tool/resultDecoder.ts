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

import {
  ToolResultDecoder as HostToolResultDecoder,
  type Invocation as HostInvocation,
} from 'golem:agent/host@2.0.0';
import { withSignal } from 'wasm-rquickjs:import-abort';
import type { SchemaGraph as WireSchemaGraph, TypedSchemaValue } from 'golem:core/types@2.0.0';
import { schemaGraphToWit, type SchemaGraph } from '../schema-model';

/**
 * The result that a client expects of one tool command. All handles of the command share it, so
 * its schema crosses the component boundary once, when a handle first awaits a result.
 */
export class ToolResultDecoder {
  #host?: { readonly decoder: HostToolResultDecoder; readonly graph?: WireSchemaGraph };

  /** `expected` returns the declared result, or `undefined` for a command that declares none. */
  constructor(private readonly expected: () => SchemaGraph | undefined) {}

  /**
   * Awaits the invocation. The host refuses a result of another declared type, so the value gets
   * the expected schema back.
   */
  async await(
    raw: HostInvocation,
    signal: AbortSignal | undefined,
  ): Promise<TypedSchemaValue | undefined> {
    if (!this.#host) {
      const expected = this.expected();
      const graph = expected && schemaGraphToWit(expected);
      this.#host = { decoder: new HostToolResultDecoder(graph), graph };
    }
    const { decoder, graph } = this.#host;
    const value = await withSignal(signal, () => raw.awaitTool(decoder));
    if (value === undefined) return undefined;
    if (!graph) throw new Error('A command without a declared result returned a value');
    return { graph, value };
  }
}
