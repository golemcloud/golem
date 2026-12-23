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

import type {
  InvocationResult,
  Tool,
  ToolError,
  ToolMiddleware,
  TypedSchemaValue,
} from 'golem:tool/common@0.1.0';
import type { UnderlyingTool } from 'golem:tool/underlying@0.1.0';
import type { ByteStreamItem, ToolOutputWriter } from 'golem:tool/streams@0.1.0';
import type { toolMiddlewareGuest as ToolMiddlewareGuest } from 'agent-guest';
import { currentInvocationContext } from '../../caller';
import { isInvocationCancellation } from '../pollableUtils';
import {
  middlewareRegistrationError,
  ToolMiddlewareRegistry,
} from '../registry/toolMiddlewareRegistry';
import { decodeByteStream } from './middlewareRuntime';

function discoverToolMiddlewares(): ToolMiddleware[] {
  throwRegistrationError();
  return ToolMiddlewareRegistry.getRegisteredMiddlewares();
}

function getToolMiddleware(name: string): ToolMiddleware {
  throwRegistrationError();
  const entry = ToolMiddlewareRegistry.get(name);
  if (!entry) throw invalidToolName(name);
  return entry.encoded;
}

async function invokeToolMiddleware(
  middlewareName: string,
  toolName: string,
  toolMetadata: Tool,
  parameters: TypedSchemaValue,
  commandPath: string[],
  input: TypedSchemaValue,
  stdin: AsyncIterable<ByteStreamItem> | undefined,
  stdout: ToolOutputWriter | undefined,
  stderr: ToolOutputWriter | undefined,
  wrapped: Pick<UnderlyingTool, 'invoke'>,
): Promise<InvocationResult> {
  throwRegistrationError();
  const entry = ToolMiddlewareRegistry.get(middlewareName);
  if (!entry) throw invalidToolName(middlewareName);
  const invoke = entry.invoke;
  const { caller, signal } = currentInvocationContext();
  try {
    return await invoke({
      toolName,
      toolMetadata,
      parameters,
      commandPath,
      input,
      stdin: stdin === undefined ? undefined : decodeByteStream(stdin),
      stdout,
      stderr,
      caller,
      signal,
      wrapped,
    });
  } catch (error) {
    if (isInvocationCancellation(error, signal)) {
      throw { tag: 'cancelled' } satisfies ToolError;
    }
    throw error;
  }
}

function throwRegistrationError(): void {
  const error = middlewareRegistrationError();
  if (error) throw error;
}

function invalidToolName(name: string): ToolError {
  return { tag: 'invalid-tool-name', val: name };
}

export const golemTool010ToolMiddlewareGuest: typeof ToolMiddlewareGuest = {
  discoverToolMiddlewares,
  getToolMiddleware,
  invokeToolMiddleware,
};

export const toolMiddlewareGuest = golemTool010ToolMiddlewareGuest;
