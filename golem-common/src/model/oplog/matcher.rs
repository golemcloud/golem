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

pub use super::PublicOplogEntry;
use crate::base_model::caller::PublicCaller;
use crate::model::lucene::{CompiledQuery, LeafQuery};
use crate::model::oplog::{
    PublicAgentInvocation, PublicAttribute, PublicAttributeValue, StringAttributeValue,
};
use crate::schema::graph::SchemaGraph;
use crate::schema::schema_type::SchemaType;
use crate::schema::schema_value::{ResultValuePayload, SchemaValue};

impl PublicOplogEntry {
    pub fn matches(&self, query: &CompiledQuery) -> bool {
        match query {
            CompiledQuery::Or(queries) => queries.iter().any(|query| self.matches(query)),
            CompiledQuery::And(queries) => queries.iter().all(|query| self.matches(query)),
            CompiledQuery::Not(query) => !self.matches(query),
            CompiledQuery::Leaf { field, query } => self.matches_leaf_query(field, query),
        }
    }

    /// Matches `s` at `path` when the query names no field, or names `path` in any case.
    /// `query_path` is in lowercase.
    fn string_match(s: &str, path: &[String], query_path: &[String], query: &LeafQuery) -> bool {
        let at_path = || {
            path.len() == query_path.len()
                && path.iter().zip(query_path).all(|(segment, query_segment)| {
                    if segment.is_ascii() {
                        segment.eq_ignore_ascii_case(query_segment)
                    } else {
                        segment.to_lowercase() == *query_segment
                    }
                })
        };
        (query_path.is_empty() || at_path()) && query.matches(s)
    }

    /// Matches the kind, the issuer and the subject of both roles of a caller, under the fields
    /// `caller`, `original`, `immediate`, `caller.original` and `caller.immediate`. Claims never
    /// take part, so a search cannot reveal them.
    fn caller_match(caller: &PublicCaller, query_path: &[String], query: &LeafQuery) -> bool {
        Self::roles_match("caller", caller, query_path, query)
    }

    /// Matches the requester of an update or a control as [`Self::caller_match`] matches a
    /// caller, under the fields `requester`, `original`, `immediate`, `requester.original` and
    /// `requester.immediate`.
    fn requester_match(requester: &PublicCaller, query_path: &[String], query: &LeafQuery) -> bool {
        Self::roles_match("requester", requester, query_path, query)
    }

    /// Matches a requester that an internal effect does not have: an entry without one matches
    /// no requester query.
    fn optional_requester_match(
        requester: &Option<PublicCaller>,
        query_path: &[String],
        query: &LeafQuery,
    ) -> bool {
        requester
            .as_ref()
            .is_some_and(|requester| Self::requester_match(requester, query_path, query))
    }

    fn roles_match(
        field: &str,
        caller: &PublicCaller,
        query_path: &[String],
        query: &LeafQuery,
    ) -> bool {
        [
            ("original", &caller.original),
            ("immediate", &caller.immediate),
        ]
        .into_iter()
        .any(|(role, principal)| {
            let paths: [Vec<String>; 3] = [
                vec![field.to_string()],
                vec![role.to_string()],
                vec![field.to_string(), role.to_string()],
            ];
            let mut texts = vec![principal.kind().as_str()];
            if let Some(pair) = principal.pair() {
                texts.push(&pair.issuer);
                texts.push(&pair.subject);
            }
            paths.iter().any(|path| {
                texts
                    .iter()
                    .any(|text| Self::string_match(text, path, query_path, query))
            })
        })
    }

    fn span_attribute_match(
        attributes: &Vec<PublicAttribute>,
        path_stack: &[String],
        query_path: &[String],
        query: &LeafQuery,
    ) -> bool {
        for attr in attributes {
            let key = &attr.key;
            let value = &attr.value;
            let mut new_path: Vec<String> = path_stack.to_vec();
            new_path.push(key.clone());

            match value {
                PublicAttributeValue::String(StringAttributeValue { value }) => {
                    if Self::string_match(value, &new_path, query_path, query) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn matches_leaf_query(&self, query_path: &[String], query: &LeafQuery) -> bool {
        // These fields match the metadata of the entry and nothing else, so that a payload field
        // or a span attribute with the same name cannot match.
        match query_path {
            [field] if field == "entry-type" => return query.matches(self.entry_type()),
            [field] if field == "function-name" => {
                return matches!(self, PublicOplogEntry::Start(params) if query.matches(&params.function_name));
            }
            _ => {}
        }
        match self {
            PublicOplogEntry::Create(_params) => {
                Self::string_match("create", &[], query_path, query)
            }
            PublicOplogEntry::Start(params) => {
                Self::string_match("Start", &[], query_path, query)
                    || Self::string_match("start", &[], query_path, query)
                    || Self::string_match("imported-function", &[], query_path, query)
                    || Self::string_match(&params.function_name, &[], query_path, query)
                    || params
                        .request
                        .as_ref()
                        .map(|req| {
                            Self::match_typed_schema_value(
                                req,
                                &["request".to_string()],
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
                    || params
                        .span_started
                        .as_ref()
                        .map(|span| {
                            Self::string_match(
                                &span.span_id.to_string(),
                                &["span-started".into(), "span-id".into()],
                                query_path,
                                query,
                            ) || Self::string_match(
                                &span.trace_id.to_string(),
                                &["span-started".into(), "trace-id".into()],
                                query_path,
                                query,
                            ) || span.trace_states.iter().any(|trace_state| {
                                Self::string_match(
                                    trace_state,
                                    &["span-started".into(), "trace-states".into()],
                                    query_path,
                                    query,
                                )
                            }) || span.parent_span_id.as_ref().is_some_and(|parent_span_id| {
                                Self::string_match(
                                    &parent_span_id.to_string(),
                                    &["span-started".into(), "parent-span-id".into()],
                                    query_path,
                                    query,
                                )
                            }) || span.links.iter().any(|link| {
                                let link_path: [String; 2] =
                                    ["span-started".into(), "links".into()];
                                Self::string_match(
                                    &link.trace_id.to_string(),
                                    &[
                                        link_path[0].clone(),
                                        link_path[1].clone(),
                                        "trace-id".into(),
                                    ],
                                    query_path,
                                    query,
                                ) || Self::string_match(
                                    &link.span_id.to_string(),
                                    &[link_path[0].clone(), link_path[1].clone(), "span-id".into()],
                                    query_path,
                                    query,
                                ) || link.trace_states.iter().any(|trace_state| {
                                    Self::string_match(
                                        trace_state,
                                        &[
                                            link_path[0].clone(),
                                            link_path[1].clone(),
                                            "trace-states".into(),
                                        ],
                                        query_path,
                                        query,
                                    )
                                })
                            }) || Self::span_attribute_match(
                                &span.attributes,
                                &["span-started".into(), "attributes".into()],
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
                    || params.denial.as_ref().is_some_and(|denial| {
                        Self::string_match(denial, &["denial".into()], query_path, query)
                    })
            }
            PublicOplogEntry::End(params) => {
                Self::string_match("End", &[], query_path, query)
                    || Self::string_match("end", &[], query_path, query)
                    || params
                        .response
                        .as_ref()
                        .map(|resp| {
                            Self::match_typed_schema_value(
                                resp,
                                &["response".to_string()],
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
                    || params
                        .span_finished
                        .as_ref()
                        .map(|span| {
                            Self::string_match(
                                &span.span_id.to_string(),
                                &["span-finished".into(), "span-id".into()],
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
                    || params
                        .span_attributes
                        .as_ref()
                        .map(|span| {
                            Self::string_match(
                                &span.span_id.to_string(),
                                &["span-attributes".into(), "span-id".into()],
                                query_path,
                                query,
                            ) || Self::span_attribute_match(
                                &span.attributes,
                                &["span-attributes".into(), "attributes".into()],
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
            }
            PublicOplogEntry::AwaitedRpc(params) => {
                Self::string_match("awaited-rpc", &[], query_path, query)
                    || Self::string_match(
                        &params.record_kind,
                        &["record-kind".into()],
                        query_path,
                        query,
                    )
                    || Self::string_match(
                        &params.invocation_id.to_string(),
                        &["invocation-id".into()],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::Cancelled(params) => {
                Self::string_match("Cancelled", &[], query_path, query)
                    || Self::string_match("cancelled", &[], query_path, query)
                    || params
                        .partial
                        .as_ref()
                        .map(|partial| {
                            Self::match_typed_schema_value(
                                partial,
                                &["partial".to_string()],
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
                    || params
                        .span_finished
                        .as_ref()
                        .map(|span| {
                            Self::string_match(
                                &span.span_id.to_string(),
                                &["span-finished".into(), "span-id".into()],
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
            }
            PublicOplogEntry::CompletionDiscarded(_) => {
                Self::string_match("CompletionDiscarded", &[], query_path, query)
                    || Self::string_match("completion-discarded", &[], query_path, query)
            }
            PublicOplogEntry::CompletionDelivered(_) => {
                Self::string_match("CompletionDelivered", &[], query_path, query)
                    || Self::string_match("completion-delivered", &[], query_path, query)
            }
            PublicOplogEntry::FilesystemOrderingPoint(_) => {
                Self::string_match("FilesystemOrderingPoint", &[], query_path, query)
                    || Self::string_match("filesystem-ordering-point", &[], query_path, query)
            }
            PublicOplogEntry::AgentInvocationStarted(params) => {
                Self::string_match("agentinvocationstarted", &[], query_path, query)
                    || Self::string_match("invoke", &[], query_path, query)
                    || Self::string_match("agent-invocation-started", &[], query_path, query)
                    || match &params.invocation {
                        PublicAgentInvocation::AgentInitialization(inv_params) => {
                            Self::string_match("agent-initialization", &[], query_path, query)
                                || Self::string_match(
                                    &inv_params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::AgentMethodInvocation(inv_params) => {
                            Self::string_match("agent-method-invocation", &[], query_path, query)
                                || Self::string_match(
                                    &inv_params.method_name,
                                    &[],
                                    query_path,
                                    query,
                                )
                                || Self::string_match(
                                    &inv_params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::ExternalTool(inv_params) => {
                            Self::string_match("external-tool", &[], query_path, query)
                                || Self::string_match(&inv_params.tool_name, &[], query_path, query)
                                || Self::string_match(
                                    &inv_params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::SaveSnapshot(_) => {
                            Self::string_match("save-snapshot", &[], query_path, query)
                        }
                        PublicAgentInvocation::LoadSnapshot(_) => {
                            Self::string_match("load-snapshot", &[], query_path, query)
                        }
                        PublicAgentInvocation::ProcessOplogEntries(inv_params) => {
                            Self::string_match("process-oplog-entries", &[], query_path, query)
                                || Self::string_match(
                                    &inv_params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::WebhookDelivery(inv_params) => {
                            Self::string_match("webhook-delivery", &[], query_path, query)
                                || Self::string_match(
                                    &inv_params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::ManualUpdate(inv_params) => {
                            Self::string_match(
                                &inv_params.target_revision.to_string(),
                                &[],
                                query_path,
                                query,
                            ) || Self::requester_match(&inv_params.requester, query_path, query)
                        }
                    }
                    || params
                        .invocation
                        .caller()
                        .is_some_and(|caller| Self::caller_match(caller, query_path, query))
            }
            PublicOplogEntry::AgentInvocationReturned(params) => {
                Self::string_match("agentinvocationreturned", &[], query_path, query)
                    || Self::string_match("agent-invocation-returned", &[], query_path, query)
                    || Self::string_match(&params.invocation_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::AgentInvocationFinished(params) => {
                Self::string_match("agentinvocationfinished", &[], query_path, query)
                    || Self::string_match("invoke", &[], query_path, query)
                    || Self::string_match("agent-invocation-finished", &[], query_path, query)
                    || Self::string_match(&params.consumed_fuel.to_string(), &[], query_path, query)
                    || Self::string_match(&params.invocation_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::AgentInvocationFailed(params) => {
                Self::string_match("agentinvocationfailed", &[], query_path, query)
                    || Self::string_match("agent-invocation-failed", &[], query_path, query)
                    || Self::string_match(
                        &params.invocation_id.to_string(),
                        &["invocation-id".into()],
                        query_path,
                        query,
                    )
                    || Self::string_match(
                        &params.start_index.to_string(),
                        &["start-index".into()],
                        query_path,
                        query,
                    )
                    || Self::string_match(&params.error, &["error".into()], query_path, query)
            }
            PublicOplogEntry::AgentInvocationSettled(params) => {
                Self::string_match("agentinvocationsettled", &[], query_path, query)
                    || Self::string_match("agent-invocation-settled", &[], query_path, query)
                    || Self::string_match(
                        &params.invocation_id.to_string(),
                        &["invocation-id".into()],
                        query_path,
                        query,
                    )
                    || Self::string_match(
                        &params.consumed_fuel.to_string(),
                        &["consumed-fuel".into()],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::Suspend(_params) => {
                Self::string_match("suspend", &[], query_path, query)
            }
            PublicOplogEntry::Error(params) => {
                Self::string_match("error", &[], query_path, query)
                    || Self::string_match(&params.error, &[], query_path, query)
                    || params.invocation_id.as_ref().is_some_and(|invocation_id| {
                        Self::string_match(&invocation_id.to_string(), &[], query_path, query)
                    })
            }
            PublicOplogEntry::RecoverySucceeded(_params) => {
                Self::string_match("recoverysucceeded", &[], query_path, query)
                    || Self::string_match("recovery-succeeded", &[], query_path, query)
            }
            PublicOplogEntry::Interrupted(_params) => {
                Self::string_match("interrupted", &[], query_path, query)
            }
            PublicOplogEntry::Exited(_params) => {
                Self::string_match("exited", &[], query_path, query)
            }
            PublicOplogEntry::PendingAgentInvocation(params) => {
                Self::string_match("pendingagentinvocation", &[], query_path, query)
                    || Self::string_match("invoke", &[], query_path, query)
                    || Self::string_match("pending-agent-invocation", &[], query_path, query)
                    || match &params.invocation {
                        PublicAgentInvocation::AgentInitialization(params) => {
                            Self::string_match("agent-initialization", &[], query_path, query)
                                || Self::string_match(
                                    &params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::AgentMethodInvocation(params) => {
                            Self::string_match("agent-method-invocation", &[], query_path, query)
                                || Self::string_match(&params.method_name, &[], query_path, query)
                                || Self::string_match(
                                    &params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::ExternalTool(params) => {
                            Self::string_match("external-tool", &[], query_path, query)
                                || Self::string_match(&params.tool_name, &[], query_path, query)
                                || Self::string_match(
                                    &params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::SaveSnapshot(_) => {
                            Self::string_match("save-snapshot", &[], query_path, query)
                        }
                        PublicAgentInvocation::LoadSnapshot(_) => {
                            Self::string_match("load-snapshot", &[], query_path, query)
                        }
                        PublicAgentInvocation::ProcessOplogEntries(params) => {
                            Self::string_match("process-oplog-entries", &[], query_path, query)
                                || Self::string_match(
                                    &params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::WebhookDelivery(params) => {
                            Self::string_match("webhook-delivery", &[], query_path, query)
                                || Self::string_match(
                                    &params.invocation_id.to_string(),
                                    &[],
                                    query_path,
                                    query,
                                )
                        }
                        PublicAgentInvocation::ManualUpdate(params) => {
                            Self::string_match(
                                &params.target_revision.to_string(),
                                &[],
                                query_path,
                                query,
                            ) || Self::requester_match(&params.requester, query_path, query)
                        }
                    }
                    || params
                        .invocation
                        .caller()
                        .is_some_and(|caller| Self::caller_match(caller, query_path, query))
            }
            PublicOplogEntry::PendingUpdate(params) => {
                Self::string_match("pendingupdate", &[], query_path, query)
                    || Self::string_match("pending-update", &[], query_path, query)
                    || Self::string_match("update", &[], query_path, query)
                    || Self::string_match(
                        &params.target_revision.to_string(),
                        &[],
                        query_path,
                        query,
                    )
                    || Self::requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::SuccessfulUpdate(params) => {
                Self::string_match("successfulupdate", &[], query_path, query)
                    || Self::string_match("successful-update", &[], query_path, query)
                    || Self::string_match("update", &[], query_path, query)
                    || Self::string_match(
                        &params.target_revision.to_string(),
                        &[],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::FailedUpdate(params) => {
                Self::string_match("failedupdate", &[], query_path, query)
                    || Self::string_match("failed-update", &[], query_path, query)
                    || Self::string_match("update", &[], query_path, query)
                    || Self::string_match(
                        &params.target_revision.to_string(),
                        &[],
                        query_path,
                        query,
                    )
                    || params
                        .details
                        .as_ref()
                        .map(|details| Self::string_match(details, &[], query_path, query))
                        .unwrap_or(false)
            }
            PublicOplogEntry::GrowMemory(_params) => {
                Self::string_match("growmemory", &[], query_path, query)
                    || Self::string_match("grow-memory", &[], query_path, query)
            }
            PublicOplogEntry::MemorySizeReconciled(_) => {
                Self::string_match("memorysizereconciled", &[], query_path, query)
                    || Self::string_match("memory-size-reconciled", &[], query_path, query)
            }
            PublicOplogEntry::CreateResource(_params) => {
                Self::string_match("createresource", &[], query_path, query)
                    || Self::string_match("create-resource", &[], query_path, query)
            }
            PublicOplogEntry::DropResource(_params) => {
                Self::string_match("dropresource", &[], query_path, query)
                    || Self::string_match("drop-resource", &[], query_path, query)
            }
            PublicOplogEntry::Log(params) => {
                Self::string_match("log", &[], query_path, query)
                    || Self::string_match(&params.context, &[], query_path, query)
                    || Self::string_match(&params.message, &[], query_path, query)
                    || params.invocation_id.as_ref().is_some_and(|invocation_id| {
                        Self::string_match(&invocation_id.to_string(), &[], query_path, query)
                    })
            }
            PublicOplogEntry::Restart(_params) => {
                Self::string_match("restart", &[], query_path, query)
            }
            PublicOplogEntry::Resumed(params) => {
                Self::string_match("resumed", &[], query_path, query)
                    || Self::optional_requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::ActivatePlugin(params) => {
                Self::string_match("activateplugin", &[], query_path, query)
                    || Self::string_match("activate-plugin", &[], query_path, query)
                    || Self::requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::DeactivatePlugin(params) => {
                Self::string_match("deactivateplugin", &[], query_path, query)
                    || Self::string_match("deactivate-plugin", &[], query_path, query)
                    || Self::requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::Revert(params) => {
                Self::string_match("revert", &[], query_path, query)
                    || Self::requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::SimulatedCrash(params) => {
                Self::string_match("simulatedcrash", &[], query_path, query)
                    || Self::string_match("simulated-crash", &[], query_path, query)
                    || Self::requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::ResumeRequested(params) => {
                Self::string_match("resumerequested", &[], query_path, query)
                    || Self::string_match("resume-requested", &[], query_path, query)
                    || Self::requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::UpdateDrainStarted(_params) => {
                Self::string_match("updatedrainstarted", &[], query_path, query)
                    || Self::string_match("update-drain-started", &[], query_path, query)
            }
            PublicOplogEntry::CancelPendingInvocation(params) => {
                Self::string_match("cancel", &[], query_path, query)
                    || Self::string_match("cancel-invocation", &[], query_path, query)
                    || Self::string_match(&params.invocation_id.to_string(), &[], query_path, query)
                    || Self::optional_requester_match(&params.requester, query_path, query)
            }
            PublicOplogEntry::InvocationCancelRequested(params) => {
                Self::string_match("cancel", &[], query_path, query)
                    || Self::string_match("InvocationCancelRequested", &[], query_path, query)
                    || Self::string_match("invocation-cancel-requested", &[], query_path, query)
                    || Self::string_match(&params.invocation_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::InvocationCancelDelivered(params) => {
                Self::string_match("InvocationCancelDelivered", &[], query_path, query)
                    || Self::string_match("invocation-cancel-delivered", &[], query_path, query)
                    || Self::string_match(&params.invocation_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::BeginRemoteTransaction(_params) => {
                Self::string_match("beginremotetransaction", &[], query_path, query)
                    || Self::string_match("begin-remote-transaction", &[], query_path, query)
            }
            PublicOplogEntry::PreCommitRemoteTransaction(_params) => {
                Self::string_match("precommitremotetransaction", &[], query_path, query)
                    || Self::string_match("pre-commit-remote-transaction", &[], query_path, query)
            }
            PublicOplogEntry::PreRollbackRemoteTransaction(_params) => {
                Self::string_match("prerollbackremotetransaction", &[], query_path, query)
                    || Self::string_match("pre-rollback-remote-transaction", &[], query_path, query)
            }
            PublicOplogEntry::CommittedRemoteTransaction(_params) => {
                Self::string_match("committedremotetransaction", &[], query_path, query)
                    || Self::string_match("committed-remote-transaction", &[], query_path, query)
            }
            PublicOplogEntry::RolledBackRemoteTransaction(_params) => {
                Self::string_match("rolledbackremotetransaction", &[], query_path, query)
                    || Self::string_match("rolled-back-remote-transaction", &[], query_path, query)
            }
            PublicOplogEntry::Snapshot(_params) => {
                Self::string_match("snapshot", &[], query_path, query)
            }
            PublicOplogEntry::SnapshotConfirmed(_params) => {
                Self::string_match("snapshotconfirmed", &[], query_path, query)
                    || Self::string_match("snapshot-confirmed", &[], query_path, query)
            }
            PublicOplogEntry::PeriodicSnapshotRejections(_) => {
                Self::string_match("periodicsnapshotrejections", &[], query_path, query)
                    || Self::string_match("periodic-snapshot-rejections", &[], query_path, query)
            }
            PublicOplogEntry::SpanClosed(_params) => {
                Self::string_match("spanclosed", &[], query_path, query)
                    || Self::string_match("span-closed", &[], query_path, query)
            }
            PublicOplogEntry::SecretStandInCreated(params) => {
                Self::string_match("secret-stand-in-created", &[], query_path, query)
                    || Self::string_match("secretstandincreated", &[], query_path, query)
                    || Self::string_match(
                        &params.secret,
                        &["secret".to_string()],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::RpcWaiterRegistered(params) => {
                Self::string_match("rpcwaiterregistered", &[], query_path, query)
                    || Self::string_match("rpc-waiter-registered", &[], query_path, query)
                    || Self::string_match(&params.invocation_id.to_string(), &[], query_path, query)
                    || Self::string_match(
                        &params.waiter_agent_id.to_string(),
                        &[],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::RpcWaitersWoken(params) => {
                Self::string_match("rpcwaiterswoken", &[], query_path, query)
                    || Self::string_match("rpc-waiters-woken", &[], query_path, query)
                    || Self::string_match(&params.invocation_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::WebhookCreated(params) => {
                Self::string_match("webhookcreated", &[], query_path, query)
                    || Self::string_match("webhook-created", &[], query_path, query)
                    || Self::string_match(&params.number.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::PromiseCreated(params) => {
                Self::string_match("promisecreated", &[], query_path, query)
                    || Self::string_match("promise-created", &[], query_path, query)
                    || Self::string_match(&params.number.to_string(), &[], query_path, query)
                    || Self::string_match(
                        &params.creating_invocation_id.to_string(),
                        &[],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::ToolResultContract(_) => {
                Self::string_match("toolresultcontract", &[], query_path, query)
                    || Self::string_match("tool-result-contract", &[], query_path, query)
            }
            PublicOplogEntry::WebhookClosed(params) => {
                Self::string_match("webhookclosed", &[], query_path, query)
                    || Self::string_match("webhook-closed", &[], query_path, query)
                    || Self::string_match(&params.number.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::PromiseCompleted(params) => {
                Self::string_match("promisecompleted", &[], query_path, query)
                    || Self::string_match("promise-completed", &[], query_path, query)
                    || Self::string_match(&params.number.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::WebhookGate(params) => {
                Self::string_match("webhookgate", &[], query_path, query)
                    || Self::string_match("webhook-gate", &[], query_path, query)
                    || Self::string_match(&params.number.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::OplogProcessorCheckpoint(_params) => {
                Self::string_match("oplogprocessorcheckpoint", &[], query_path, query)
                    || Self::string_match("oplog-processor-checkpoint", &[], query_path, query)
            }
            PublicOplogEntry::SetRetryPolicy(_params) => {
                Self::string_match("setretrypolicy", &[], query_path, query)
                    || Self::string_match("set-retry-policy", &[], query_path, query)
            }
            PublicOplogEntry::RemoveRetryPolicy(_params) => {
                Self::string_match("removeretrypolicy", &[], query_path, query)
                    || Self::string_match("remove-retry-policy", &[], query_path, query)
            }
            PublicOplogEntry::CardRevoked(params) => {
                Self::string_match("cardrevoked", &[], query_path, query)
                    || Self::string_match("card-revoked", &[], query_path, query)
                    || Self::string_match(&params.card_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::CardEventQueued(params) => {
                Self::string_match("cardeventqueued", &[], query_path, query)
                    || Self::string_match("card-event-queued", &[], query_path, query)
                    || Self::string_match(
                        &params.event.card_id().to_string(),
                        &[],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::CardInstalled(params) => {
                Self::string_match("cardinstalled", &[], query_path, query)
                    || Self::string_match("card-installed", &[], query_path, query)
                    || Self::string_match(&params.card_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::CardInstallFailed(params) => {
                Self::string_match("cardinstallfailed", &[], query_path, query)
                    || Self::string_match("card-install-failed", &[], query_path, query)
                    || Self::string_match(&params.card_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::CardDerived(params) => {
                Self::string_match("cardderived", &[], query_path, query)
                    || Self::string_match("card-derived", &[], query_path, query)
                    || Self::string_match(&params.card_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::CardTransferStarted(params) => {
                Self::string_match("cardtransferstarted", &[], query_path, query)
                    || Self::string_match("card-transfer-started", &[], query_path, query)
                    || Self::string_match(&params.transfer_id.to_string(), &[], query_path, query)
                    || Self::string_match(&params.card_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::CardTransferred(params) => {
                Self::string_match("cardtransferred", &[], query_path, query)
                    || Self::string_match("card-transferred", &[], query_path, query)
                    || Self::string_match(&params.transfer_id.to_string(), &[], query_path, query)
                    || Self::string_match(
                        &params.source_card_id.to_string(),
                        &[],
                        query_path,
                        query,
                    )
                    || Self::string_match(
                        &params.installed_card_id.to_string(),
                        &[],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::CardRevokedCascade(params) => {
                Self::string_match("cardrevokedcascade", &[], query_path, query)
                    || Self::string_match("card-revoked-cascade", &[], query_path, query)
                    || params.revoked_card_ids.iter().any(|card_id| {
                        Self::string_match(&card_id.to_string(), &[], query_path, query)
                    })
            }
            PublicOplogEntry::CardTransferConfirmed(params) => {
                Self::string_match("cardtransferconfirmed", &[], query_path, query)
                    || Self::string_match("card-transfer-confirmed", &[], query_path, query)
                    || Self::string_match(&params.transfer_id.to_string(), &[], query_path, query)
                    || Self::string_match(
                        &params.source_card_id.to_string(),
                        &[],
                        query_path,
                        query,
                    )
                    || Self::string_match(
                        &params.installed_card_id.to_string(),
                        &[],
                        query_path,
                        query,
                    )
            }
            PublicOplogEntry::CardExpired(params) => {
                Self::string_match("cardexpired", &[], query_path, query)
                    || Self::string_match("card-expired", &[], query_path, query)
                    || Self::string_match(&params.card_id.to_string(), &[], query_path, query)
            }
            PublicOplogEntry::HostStreamFrame(params) => {
                Self::string_match("hoststreamframe", &[], query_path, query)
                    || Self::string_match("host-stream-frame", &[], query_path, query)
                    || Self::match_typed_schema_value(&params.payload, &[], query_path, query)
            }
            PublicOplogEntry::ToolAttachmentRead(params) => {
                Self::string_match("toolattachmentread", &[], query_path, query)
                    || Self::string_match("tool-attachment-read", &[], query_path, query)
                    || Self::match_typed_schema_value(&params.observation, &[], query_path, query)
            }
            PublicOplogEntry::ToolAttachmentControl(params) => {
                Self::string_match("toolattachmentcontrol", &[], query_path, query)
                    || Self::string_match("tool-attachment-control", &[], query_path, query)
                    || Self::match_typed_schema_value(&params.attachment, &[], query_path, query)
                    || Self::match_typed_schema_value(&params.transition, &[], query_path, query)
            }
            PublicOplogEntry::StreamRegistered(params) => {
                Self::string_match("streamregistered", &[], query_path, query)
                    || Self::string_match("stream-registered", &[], query_path, query)
                    || Self::match_typed_schema_value(&params.record, &[], query_path, query)
            }
            PublicOplogEntry::StreamItems(params) => {
                Self::string_match("streamitems", &[], query_path, query)
                    || Self::string_match("stream-items", &[], query_path, query)
                    || Self::match_typed_schema_value(&params.record, &[], query_path, query)
            }
            PublicOplogEntry::StreamTerminal(params) => {
                Self::string_match("streamterminal", &[], query_path, query)
                    || Self::string_match("stream-terminal", &[], query_path, query)
                    || Self::match_typed_schema_value(&params.record, &[], query_path, query)
            }
            PublicOplogEntry::StreamSession(params) => {
                Self::string_match("streamsession", &[], query_path, query)
                    || Self::string_match("stream-session", &[], query_path, query)
                    || Self::match_typed_schema_value(&params.record, &[], query_path, query)
            }
        }
    }

    /// Walks a schema-native [`TypedSchemaValue`] for the public-oplog text
    /// matcher, recursing over the paired `(SchemaGraph, SchemaType,
    /// SchemaValue)` directly. Names (record fields, variant/enum/flags cases,
    /// union tags) come from the schema; the value tree carries only payloads.
    fn match_typed_schema_value(
        value: &crate::schema::TypedSchemaValue,
        path_stack: &[String],
        query_path: &[String],
        query: &LeafQuery,
    ) -> bool {
        Self::match_schema_value(
            value.graph(),
            value.root_type(),
            value.value(),
            path_stack,
            query_path,
            query,
        )
    }

    /// Follows [`SchemaType::Ref`] chains to the underlying definition body so
    /// composites behind named refs match. Bounded to avoid looping on a
    /// malformed graph.
    fn resolve_type<'a>(graph: &'a SchemaGraph, mut ty: &'a SchemaType) -> &'a SchemaType {
        let mut guard = 0;
        while let SchemaType::Ref { id, .. } = ty {
            match graph.lookup(id) {
                Some(def) => {
                    ty = &def.body;
                    guard += 1;
                    if guard > 1024 {
                        break;
                    }
                }
                None => break,
            }
        }
        ty
    }

    fn match_schema_value(
        graph: &SchemaGraph,
        ty: &SchemaType,
        value: &SchemaValue,
        path_stack: &[String],
        query_path: &[String],
        query: &LeafQuery,
    ) -> bool {
        let ty = Self::resolve_type(graph, ty);
        match value {
            SchemaValue::Bool(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::S8(v) => Self::string_match(&v.to_string(), path_stack, query_path, query),
            SchemaValue::S16(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::S32(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::S64(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::U8(v) => Self::string_match(&v.to_string(), path_stack, query_path, query),
            SchemaValue::U16(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::U32(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::U64(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::F32(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::F64(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::Char(v) => {
                Self::string_match(&v.to_string(), path_stack, query_path, query)
            }
            SchemaValue::String(v) | SchemaValue::Json(v) => {
                Self::string_match(v, path_stack, query_path, query)
            }
            SchemaValue::Record { fields } => {
                if let SchemaType::Record {
                    fields: field_types,
                    ..
                } = ty
                {
                    fields.len() == field_types.len()
                        && fields.iter().zip(field_types.iter()).any(|(v, f)| {
                            let mut new_path: Vec<String> = path_stack.to_vec();
                            new_path.push(f.name.clone());
                            Self::match_schema_value(
                                graph, &f.body, v, &new_path, query_path, query,
                            )
                        })
                } else {
                    false
                }
            }
            SchemaValue::Tuple { elements } => {
                if let SchemaType::Tuple {
                    elements: elem_types,
                    ..
                } = ty
                {
                    elements.len() == elem_types.len()
                        && elements.iter().zip(elem_types.iter()).enumerate().any(
                            |(idx, (v, t))| {
                                let mut new_path: Vec<String> = path_stack.to_vec();
                                new_path.push(idx.to_string());
                                Self::match_schema_value(graph, t, v, &new_path, query_path, query)
                            },
                        )
                } else {
                    false
                }
            }
            SchemaValue::List { elements } => {
                if let SchemaType::List { element, .. } = ty {
                    elements.iter().any(|v| {
                        Self::match_schema_value(graph, element, v, path_stack, query_path, query)
                    })
                } else {
                    false
                }
            }
            SchemaValue::FixedList { elements } => {
                if let SchemaType::FixedList { element, .. } = ty {
                    elements.iter().any(|v| {
                        Self::match_schema_value(graph, element, v, path_stack, query_path, query)
                    })
                } else {
                    false
                }
            }
            SchemaValue::Map { entries } => {
                if let SchemaType::Map {
                    key, value: val_ty, ..
                } = ty
                {
                    entries.iter().any(|(k, v)| {
                        Self::match_schema_value(graph, key, k, path_stack, query_path, query)
                            || Self::match_schema_value(
                                graph, val_ty, v, path_stack, query_path, query,
                            )
                    })
                } else {
                    false
                }
            }
            SchemaValue::Option { inner } => match (inner, ty) {
                (
                    Some(v),
                    SchemaType::Option {
                        inner: inner_ty, ..
                    },
                ) => Self::match_schema_value(graph, inner_ty, v, path_stack, query_path, query),
                _ => false,
            },
            SchemaValue::Result(payload) => {
                if let SchemaType::Result { spec, .. } = ty {
                    match payload {
                        ResultValuePayload::Ok { value: Some(v) } => spec
                            .ok
                            .as_ref()
                            .map(|ok_ty| {
                                let mut new_path: Vec<String> = path_stack.to_vec();
                                new_path.push("ok".to_string());
                                Self::match_schema_value(
                                    graph, ok_ty, v, &new_path, query_path, query,
                                )
                            })
                            .unwrap_or(false),
                        ResultValuePayload::Err { value: Some(v) } => spec
                            .err
                            .as_ref()
                            .map(|err_ty| {
                                let mut new_path: Vec<String> = path_stack.to_vec();
                                new_path.push("err".to_string());
                                Self::match_schema_value(
                                    graph, err_ty, v, &new_path, query_path, query,
                                )
                            })
                            .unwrap_or(false),
                        _ => false,
                    }
                } else {
                    false
                }
            }
            SchemaValue::Variant(payload) => {
                if let SchemaType::Variant { cases, .. } = ty {
                    match cases.get(payload.case as usize) {
                        Some(case) => {
                            let case_name_matches =
                                Self::string_match(&case.name, path_stack, query_path, query);
                            let payload_matches = match (&payload.payload, &case.payload) {
                                (Some(v), Some(case_ty)) => {
                                    let mut new_path: Vec<String> = path_stack.to_vec();
                                    new_path.push(case.name.clone());
                                    Self::match_schema_value(
                                        graph, case_ty, v, &new_path, query_path, query,
                                    )
                                }
                                _ => false,
                            };
                            case_name_matches || payload_matches
                        }
                        None => false,
                    }
                } else {
                    false
                }
            }
            SchemaValue::Enum { case } => {
                if let SchemaType::Enum { cases, .. } = ty {
                    match cases.get(*case as usize) {
                        Some(name) => Self::string_match(name, path_stack, query_path, query),
                        None => false,
                    }
                } else {
                    false
                }
            }
            SchemaValue::Flags { bits } => {
                if let SchemaType::Flags { flags, .. } = ty {
                    bits.iter()
                        .enumerate()
                        .filter_map(|(idx, set)| if *set { flags.get(idx) } else { None })
                        .any(|name| Self::string_match(name, path_stack, query_path, query))
                } else {
                    false
                }
            }
            SchemaValue::Union(payload) => {
                let body_matches = if let SchemaType::Union { spec, .. } = ty {
                    spec.branches
                        .iter()
                        .find(|b| b.tag == payload.tag)
                        .map(|b| {
                            let mut new_path: Vec<String> = path_stack.to_vec();
                            new_path.push(payload.tag.clone());
                            Self::match_schema_value(
                                graph,
                                &b.body,
                                &payload.body,
                                &new_path,
                                query_path,
                                query,
                            )
                        })
                        .unwrap_or(false)
                } else {
                    false
                };
                Self::string_match(&payload.tag, path_stack, query_path, query) || body_matches
            }
            SchemaValue::Text(payload) => {
                Self::string_match(&payload.text, path_stack, query_path, query)
                    || payload
                        .language
                        .as_ref()
                        .map(|l| Self::string_match(l, path_stack, query_path, query))
                        .unwrap_or(false)
            }
            SchemaValue::Binary(payload) => payload
                .mime_type
                .as_ref()
                .map(|m| Self::string_match(m, path_stack, query_path, query))
                .unwrap_or(false),
            SchemaValue::Path { path } => Self::string_match(path, path_stack, query_path, query),
            SchemaValue::Url { url } => Self::string_match(url, path_stack, query_path, query),
            SchemaValue::Uuid(value) => {
                Self::string_match(&value.to_string(), path_stack, query_path, query)
            }
            SchemaValue::Datetime { value } => {
                Self::string_match(&value.to_string(), path_stack, query_path, query)
            }
            SchemaValue::Duration(payload) => Self::string_match(
                &payload.nanoseconds.to_string(),
                path_stack,
                query_path,
                query,
            ),
            SchemaValue::Quantity(quantity) => {
                Self::string_match(&quantity.unit, path_stack, query_path, query)
                    || Self::string_match(
                        &quantity.mantissa.to_string(),
                        path_stack,
                        query_path,
                        query,
                    )
            }
            SchemaValue::Secret(payload) => {
                Self::string_match(
                    &payload.secret_id.to_string(),
                    path_stack,
                    query_path,
                    query,
                ) || payload
                    .config_key
                    .as_ref()
                    .map(|segments| {
                        segments.iter().any(|segment| {
                            Self::string_match(segment, path_stack, query_path, query)
                        })
                    })
                    .unwrap_or(false)
            }
            SchemaValue::QuotaToken(payload) => {
                Self::string_match(&payload.resource_name, path_stack, query_path, query)
            }
            SchemaValue::Stream(_) => false,
            SchemaValue::PermissionCard(payload) => {
                Self::string_match(&payload.card_id.to_string(), path_stack, query_path, query)
                    || payload.parent_ids.iter().any(|parent_id| {
                        Self::string_match(&parent_id.to_string(), path_stack, query_path, query)
                    })
            }
        }
    }
}
