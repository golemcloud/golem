// Structured errors for the recursive schema model and its WIT codecs.
//
// These never silently drop information: every failure path raises one of these
// with a descriptive message so callers can surface a precise diagnostic.

///|
/// Raised by the schema model, its builder, and its WIT codecs.
#derive(Debug, Eq)
pub suberror SchemaModelError {
  /// Encoding an in-memory schema/value into its flat WIT carrier failed.
  EncodeError(String)
  /// Decoding a flat WIT carrier into the in-memory model failed.
  DecodeError(String)
  /// Merging per-root graphs found two definitions sharing a `type-id` but with
  /// structurally different bodies. Carries the conflicting `type-id`.
  MergeConflict(String)
  /// A `SchemaBuilder` reservation was never committed before `finish`.
  BuilderError(String)
}

///|
pub extend SchemaModelError with Debug::{to_repr}

///|
pub extend SchemaModelError with Eq::{equal, not_equal}

///|
/// Failures while acquiring or reading a retained schema-value stream.
#derive(Debug, Eq)
#doc(hidden)
pub suberror SchemaValueStreamReadError {
  /// The affine readable endpoint is no longer owned by this handle.
  Ownership(String)
  /// The component-model endpoint could not be unwrapped or read.
  Transport(String)
  /// The producer's terminal outcome, observed after its accepted items.
  Outcome(@types.StreamError)
}

///|
pub extend SchemaValueStreamReadError with Debug::{to_repr}

///|
pub extend SchemaValueStreamReadError with Eq::{equal, not_equal}
