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

//! The A2A renderer of denials (5.3 Rule 21, 4.3 Rule 7).
//!
//! A denied context answers as an unknown `contextId`, and a denied task, invocation or
//! promise as `TaskNotFoundError`. The real "not found" answers of contexts and tasks come from
//! [`A2aDenials::unknown`] too, so a hidden and a missing target give the same bytes. Only a
//! type-level create, which names no context, may answer `403`.

use golem_a2a::a2a::A2AError;
use golem_common::model::authority::{Denial, DesignatedKind, GrantText};
use golem_common::model::security_scheme::SecuritySchemeId;
use golem_service_base::model::auth::denial::{DenialRenderer, SELF_TARGET_MESSAGE, UnknownId};

/// The fixed message of an unknown, deleted or inaccessible `contextId`.
pub const UNKNOWN_CONTEXT_MESSAGE: &str = "unknown contextId";

/// Why an A2A operation has no result, before a binding encodes it.
#[derive(Debug, Clone)]
pub enum A2aFailure {
    /// An A2A error, which a binding answers with its JSON-RPC code or HTTP status (§5.4).
    Protocol(A2AError),
    /// `401` with a `WWW-Authenticate` challenge.
    SignInRequired(Option<SecuritySchemeId>),
    /// `403` with no task detail.
    Forbidden,
    /// `503` with `Retry-After`: the decision allowed the request, but its audit record could
    /// not be written.
    Unavailable { retry_after: std::time::Duration },
}

impl From<A2AError> for A2aFailure {
    fn from(error: A2AError) -> Self {
        Self::Protocol(error)
    }
}

impl A2aFailure {
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Protocol(A2AError::internal(message))
    }
}

/// The renderer of the A2A surface.
pub struct A2aDenials;

impl A2aDenials {
    /// Renders `denial` of a request that names a context or a task. Such a denial always looks
    /// like an unknown ID, so a `Forbidden` answers as the first ID in `designated`, which is the
    /// ID that the request names.
    pub fn render_on_named(&self, denial: &Denial, designated: &[UnknownId]) -> A2aFailure {
        match (denial, designated.first()) {
            (Denial::Forbidden { .. }, Some(named)) => self.unknown(named),
            _ => self.render(denial, designated),
        }
    }
}

impl DenialRenderer for A2aDenials {
    type Response = A2aFailure;

    fn unknown(&self, id: &UnknownId) -> A2aFailure {
        match id.kind() {
            DesignatedKind::Agent => {
                A2aFailure::Protocol(A2AError::invalid_params(UNKNOWN_CONTEXT_MESSAGE))
            }
            DesignatedKind::Task
            | DesignatedKind::Invocation
            | DesignatedKind::Promise
            | DesignatedKind::Stream
            | DesignatedKind::Webhook
            | DesignatedKind::Artifact => A2aFailure::Protocol(A2AError::task_not_found(id.id())),
        }
    }

    fn forbidden(&self, _missing_grant: Option<&GrantText>) -> A2aFailure {
        A2aFailure::Forbidden
    }

    fn sign_in_required(&self, scheme: Option<&SecuritySchemeId>) -> A2aFailure {
        A2aFailure::SignInRequired(scheme.cloned())
    }

    fn self_target(&self) -> A2aFailure {
        A2aFailure::Protocol(A2AError::invalid_request(SELF_TARGET_MESSAGE))
    }
}
