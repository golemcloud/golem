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

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::{Rule, sha256};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Decision {
    pub model: String,
    pub question: String,
    pub choices: BTreeMap<String, String>,
    pub outcomes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Reasoning {
    pub model: String,
    pub effort: String,
    pub max_tokens: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Routing {
    pub skip_compliant: bool,
    pub threshold: f64,
    pub evaluated_model_version: Option<String>,
    pub evaluated_rule_hash: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Execution {
    pub decision: Decision,
    pub reasoning: Reasoning,
    pub routing: Routing,
}

impl Default for Execution {
    fn default() -> Self {
        Self {
            decision: Decision {
                model: "typesafe/jev".into(),
                question: "Does the candidate follow the supplied policy and exceptions?".into(),
                choices: BTreeMap::from([
                    (
                        "compliant".into(),
                        "The evidence establishes compliance or a stated exception.".into(),
                    ),
                    (
                        "violation".into(),
                        "The evidence establishes an unjustified departure.".into(),
                    ),
                    (
                        "insufficient_context".into(),
                        "Missing or conflicting evidence prevents a judgment.".into(),
                    ),
                ]),
                outcomes: BTreeMap::from([
                    ("compliant".into(), "compliant".into()),
                    ("violation".into(), "violation".into()),
                    ("insufficient_context".into(), "insufficient_context".into()),
                ]),
            },
            reasoning: Reasoning {
                model: "openai/gpt-6.1-sol".into(),
                effort: "high".into(),
                max_tokens: 4096,
            },
            routing: Routing {
                skip_compliant: false,
                threshold: 0.70,
                evaluated_model_version: None,
                evaluated_rule_hash: None,
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Preparation {
    pub max_checks: usize,
    pub max_packet_bytes: usize,
    pub max_source_bytes: usize,
    pub max_context_files: usize,
}

impl Default for Preparation {
    fn default() -> Self {
        Self {
            max_checks: 64,
            max_packet_bytes: 48_000,
            max_source_bytes: 1_000_000,
            max_context_files: 32,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Run {
    pub max_calls: usize,
}
impl Default for Run {
    fn default() -> Self {
        Self { max_calls: 20 }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    pub rule_dirs: Vec<String>,
    pub default_preset: Option<String>,
    pub defaults: Option<Value>,
    pub presets: BTreeMap<String, Value>,
    pub context_presets: BTreeMap<String, Value>,
    pub run: Run,
    pub preparation: Preparation,
}

// Choice maps are complete definitions; merging them would retain answers from another question.
pub fn merge(base: &mut Value, patch: &Value) {
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            if key == "choices" || key == "outcomes" {
                base.insert(key.clone(), value.clone());
            } else if let Some(old) = base.get_mut(key) {
                merge(old, value);
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    } else {
        *base = patch.clone();
    }
}

pub fn validate_execution(value: &Execution) -> Result<()> {
    ensure!(
        [
            "typesafe/jev",
            "openai/gpt-6-luna",
            "google-vertex/gemini-decision-1"
        ]
        .contains(&value.decision.model.as_str()),
        "Unsupported decision model"
    );
    ensure!(
        value
            .reasoning
            .model
            .split_once('/')
            .is_some_and(|(provider, model)| !model.trim().is_empty()
                && [
                    "alibaba",
                    "amazon",
                    "amp",
                    "anthropic",
                    "baseten",
                    "boundless",
                    "deepseek",
                    "fireworks-ai",
                    "google-vertex",
                    "meta",
                    "minimax",
                    "moonshotai",
                    "nvidia",
                    "ollama-cloud",
                    "openai",
                    "thinkingmachines",
                    "xai",
                    "zhipuai"
                ]
                .contains(&provider)),
        "Unsupported reasoning provider or missing model name"
    );
    ensure!(
        ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
            .contains(&value.reasoning.effort.as_str()),
        "Unsupported reasoning effort"
    );
    ensure!(
        (1..=32_768).contains(&value.reasoning.max_tokens),
        "maxTokens must be 1–32768"
    );
    let question = &value.decision;
    ensure!(
        !question.question.trim().is_empty() && question.question.chars().count() <= 9_000,
        "Question must contain 1–9000 characters"
    );
    ensure!(
        (2..=20).contains(&question.choices.len()),
        "A choice question needs 2–20 answers"
    );
    ensure!(
        question.choices.keys().eq(question.outcomes.keys()),
        "Every choice needs exactly one outcome mapping"
    );
    for (key, description) in &question.choices {
        ensure!(
            !key.is_empty()
                && key.len() <= 100
                && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "Invalid answer name"
        );
        ensure!(
            !description.trim().is_empty() && description.chars().count() <= 10_000,
            "Invalid choice description"
        );
    }
    ensure!(
        question
            .outcomes
            .values()
            .all(|v| ["compliant", "violation", "insufficient_context"].contains(&v.as_str())),
        "Invalid outcome mapping"
    );
    ensure!(
        question
            .outcomes
            .values()
            .any(|v| v == "insufficient_context"),
        "A question needs an insufficient_context answer so models can abstain"
    );
    ensure!(
        value.routing.threshold.is_finite() && (0.0..=1.0).contains(&value.routing.threshold),
        "Threshold must be 0–1"
    );
    if value.routing.skip_compliant {
        ensure!(
            value
                .routing
                .evaluated_model_version
                .as_ref()
                .is_some_and(|s| !s.is_empty())
                && value
                    .routing
                    .evaluated_rule_hash
                    .as_ref()
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "Skipping requires an evaluated model version and rule hash"
        );
    }
    Ok(())
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=100).contains(&self.run.max_calls),
            "maxCalls must be 1–100"
        );
        let p = &self.preparation;
        ensure!(
            (1..=10_000).contains(&p.max_checks)
                && (1..=48_000).contains(&p.max_packet_bytes)
                && (1..=10_000_000).contains(&p.max_source_bytes)
                && (1..=1024).contains(&p.max_context_files),
            "Preparation limit outside supported bounds"
        );
        self.resolve(None, &json!({}), &json!({}))?;
        for name in self.presets.keys() {
            self.resolve(Some(name), &json!({}), &json!({}))?;
        }
        Ok(())
    }

    pub fn resolve(
        &self,
        preset: Option<&str>,
        rule: &Value,
        overrides: &Value,
    ) -> Result<Execution> {
        let mut value = serde_json::to_value(Execution::default())?;
        for patch in self
            .defaults
            .iter()
            .chain(self.presets.values())
            .chain([rule, overrides])
        {
            ensure!(patch.is_object(), "Execution settings must be objects");
            let mut shape = serde_json::to_value(Execution::default())?;
            merge(&mut shape, patch);
            serde_json::from_value::<Execution>(shape)?;
        }
        if let Some(defaults) = &self.defaults {
            ensure!(defaults.is_object(), "defaults must be an object");
            merge(&mut value, defaults);
        }
        if let Some(name) = preset.or(self.default_preset.as_deref()) {
            let Some(preset) = self.presets.get(name) else {
                bail!("Unknown execution preset {name}");
            };
            ensure!(preset.is_object(), "Preset must be an object");
            merge(&mut value, preset);
        }
        ensure!(
            rule.is_object() && overrides.is_object(),
            "Execution overrides must be objects"
        );
        merge(&mut value, rule);
        merge(&mut value, overrides);
        let execution: Execution = serde_json::from_value(value)?;
        validate_execution(&execution)?;
        Ok(execution)
    }
}

pub fn calibration_hash(rule: &Rule, execution: &Execution) -> Result<String> {
    let mut policy = serde_json::to_value(rule)?;
    policy.as_object_mut().unwrap().remove("execution");
    Ok(sha256(serde_json::to_vec(
        &json!({"rule":policy,"decision":execution.decision,"reasoning":execution.reasoning,"threshold":execution.routing.threshold}),
    )?))
}
