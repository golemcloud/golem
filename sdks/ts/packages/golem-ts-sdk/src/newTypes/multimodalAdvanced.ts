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

import { UnstructuredText } from './textInput';
import { UnstructuredBinary } from './binaryInput';
import type { JsonValue } from '../schema/ref';

/**
 * Multimodal type represents a value that holds multiple types of inputs.
 *
 * Example:
 *
 * ```ts
 *
 * import { Multimodal } from '@golemcloud/golem-ts-sdk';
 *
 * type Text = string;
 * type Image = Uint8Array;
 *
 * type Input = Multimodal<Text | Image>;
 *
 * function processInput(input: Input) { }
 *
 * processInput(["text", new Uint8Array([137, 80, 78, 71])]);
 *
 * It is recommended to use tagged unions to distinguish between different types of inputs.
 * This will also ensure the internals of golem can name these inputs based on the value of the `tag` property.
 *
 * Example:
 *
 * ```ts
 * type TaggedInput = Multimodal<{ tag: 'text'; val: string } | { tag: 'image'; val: Uint8Array }>;
 *
 * processInput([{ tag: 'text', val: "hello" }, { tag: 'image', val: new Uint8Array([137, 80, 78, 71]) }]);
 *
 * ```
 */
export type MultimodalAdvanced<T> = T[];

/** Optional fields every standard part carries. */
export interface PartAnnotations {
  mediaType?: string;
  filename?: string;
  metadata?: Record<string, JsonValue>;
}

/** The content of a binary part: inline bytes or a URL reference. */
export type BinaryPartContent = { tag: 'inline'; val: Uint8Array } | { tag: 'url'; val: string };

/** One part of the standard multimodal value. */
export type StandardPart =
  | ({ tag: 'text'; text: string } & PartAnnotations)
  | ({ tag: 'binary'; content: BinaryPartContent } & PartAnnotations)
  | ({ tag: 'data'; data: JsonValue } & PartAnnotations);

/**
 * The standard multimodal value: text, binary and JSON data parts. It is the
 * value that A2A, MCP and the other Golem protocols share, and the only input
 * an A2A handler accepts. Declare it with `s.multimodal()`.
 *
 * ```ts
 * const reply: Multimodal = [Multimodal.text('done'), Multimodal.data({ pages: 3 })];
 * ```
 */
export type Multimodal = StandardPart[];

export const Multimodal = {
  text: (text: string, annotations?: PartAnnotations): StandardPart => ({
    tag: 'text',
    text,
    ...annotations,
  }),
  binary: (bytes: Uint8Array, mediaType: string, annotations?: PartAnnotations): StandardPart => ({
    tag: 'binary',
    content: { tag: 'inline', val: bytes },
    mediaType,
    ...annotations,
  }),
  url: (url: string, annotations?: PartAnnotations): StandardPart => ({
    tag: 'binary',
    content: { tag: 'url', val: url },
    ...annotations,
  }),
  data: (data: JsonValue, annotations?: PartAnnotations): StandardPart => ({
    tag: 'data',
    data,
    ...annotations,
  }),
};

/** A part of a {@link Multimodal} value. */
export type BasicModality = StandardPart;

/** A progress or artifact update that an A2A handler streams. Declare it with `s.taskUpdate()`. */
export type TaskUpdate =
  | { tag: 'progress'; parts: Multimodal }
  | { tag: 'artifact'; id: string; parts: Multimodal; append: boolean; last: boolean };

export const TaskUpdate = {
  progress: (parts: Multimodal): TaskUpdate => ({ tag: 'progress', parts }),
  /** An artifact update; `append` and `last` default to `false`. */
  artifact: (
    id: string,
    parts: Multimodal,
    options?: { append?: boolean; last?: boolean },
  ): TaskUpdate => ({
    tag: 'artifact',
    id,
    parts,
    append: options?.append ?? false,
    last: options?.last ?? false,
  }),
};

export type MultimodalCustom<T> = MultimodalAdvanced<CustomModality<T>>;

export type CustomModality<T> =
  | { tag: 'text'; val: UnstructuredText }
  | { tag: 'binary'; val: UnstructuredBinary }
  | { tag: 'custom'; val: T };
