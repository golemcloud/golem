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

///|
/// Error raised by the generated bridge client and its runtime on a wire-shape
/// mismatch, a failed HTTP request, or a protocol decoding failure.
/// `Unreachable` is a streaming call that could not reach the server within
/// its reconnect window: `endpoint` is the WebSocket URL, or the server base
/// URL while the environment ID is not resolved, `window_ms` the window, and
/// `last_cause` the last failure, such as a failed environment lookup, the
/// HTTP status of a refused upgrade, a retryable rejection, or a connection
/// error.
/// `InvocationFailed` is a streaming call that the server reports as a failure
/// of the agent, in a rejection or in the outcome of the finished invocation:
/// `code` is `invocation-failed` or `previous-invocation-failed`, `message` the
/// agent's error text, and `stderr` what the agent wrote to stderr, if anything.
/// `NotFound` is a failed lookup: an environment missing from the account of
/// the token, an unknown agent ID, an ID of an agent of another type, or an
/// invocation whose agent is missing or is another incarnation. `Conflict` is
/// a keyed create of a key that has a current agent. `StreamFailed` retains
/// the producer's typed failure. `ConsumerCancelled` carries the optional
/// diagnostic from a consumer terminal.
#derive(Debug, Eq)
pub(all) suberror BridgeError {
  BridgeError(String)
  Unreachable(endpoint~ : String, window_ms~ : Int32, last_cause~ : String)
  InvocationFailed(code~ : String, message~ : String, stderr~ : String?)
  NotFound(String)
  Conflict(String)
  StreamFailed(StreamFailure)
  ConsumerCancelled(String?)
}

///|
/// The producer's terminal failure. Failed retains the complete typed value,
/// including its schema graph, so callers can inspect application errors.
#derive(Debug, Eq)
pub(all) enum StreamFailure {
  Failed(graph~ : Json, value~ : Json)
  Trapped(String)
  Cancelled
  Abandoned
  Interrupted(String)
  ResourceExhausted(String)
}

///|
pub impl Show for BridgeError with fn output(self, logger) {
  match self {
    BridgeError(message) => logger.write_string(message)
    Unreachable(endpoint~, window_ms~, last_cause~) =>
      logger.write_string(
        "Unreachable \{endpoint} after \{window_ms} ms: \{last_cause}",
      )
    InvocationFailed(code~, message~, ..) =>
      logger.write_string("\{code}: \{message}")
    NotFound(message) => logger.write_string("not-found: \{message}")
    Conflict(message) => logger.write_string("conflict: \{message}")
    StreamFailed(failure) =>
      logger.write_string("Stream failed: \{@debug.to_string(failure)}")
    ConsumerCancelled(details) => {
      logger.write_string("Stream consumer cancelled")
      match details {
        Some(details) => logger.write_string(": \{details}")
        None => ()
      }
    }
  }
}

///|
pub extend BridgeError with Debug::{to_repr}

///|
pub extend BridgeError with Eq::{equal, not_equal}

///|
pub extend BridgeError with Show::{to_string, output}

///|
pub extend StreamFailure with Debug::{to_repr}

///|
pub extend StreamFailure with Eq::{equal, not_equal}
