/**
 * @since 2.0.0
 */
import type { TaskUpdate as InternalTaskUpdate } from "./internal/schema-model/multimodalShape.js"
import type { StandardMultimodal } from "./Multimodal.js"
import { TaskUpdate as WitTaskUpdate } from "./WitTypes.js"

/**
 * A progress or artifact update that an A2A handler streams.
 *
 * @since 2.0.0
 * @category models
 */
export type TaskUpdate = InternalTaskUpdate

/**
 * The schema of a task update. An A2A handler that reports progress returns
 * `AgentStream(TaskUpdate.schema)`.
 *
 * @since 2.0.0
 * @category schemas
 */
export const schema: typeof WitTaskUpdate = WitTaskUpdate

/**
 * A progress update.
 *
 * @since 2.0.0
 * @category constructors
 */
export const progress = (parts: StandardMultimodal): TaskUpdate => ({ _tag: "progress", parts })

/**
 * An update of the artifact `id`. `append` and `last` default to `false`.
 *
 * @since 2.0.0
 * @category constructors
 */
export const artifact = (
  id: string,
  parts: StandardMultimodal,
  options?: { readonly append?: boolean; readonly last?: boolean },
): TaskUpdate => ({
  _tag: "artifact",
  id,
  parts,
  append: options?.append ?? false,
  last: options?.last ?? false,
})
