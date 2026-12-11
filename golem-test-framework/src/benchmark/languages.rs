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

#[derive(Debug, Clone, Copy)]
pub struct BenchmarkLanguage {
    pub fixture: &'static str,
    pub component: &'static str,
    pub agent_type: &'static str,
    pub rpc_agent_type: &'static str,
    pub series_prefix: &'static str,
    pub http_path_prefix: &'static str,
    pub large_input_method: &'static str,
    pub cpu_intensive_method: &'static str,
}

impl BenchmarkLanguage {
    pub fn method_name<'a>(&self, method: &'a str) -> &'a str {
        match method {
            "large_input" => self.large_input_method,
            "cpu_intensive" => self.cpu_intensive_method,
            "oplog_heavy" if matches!(self.agent_type, "BenchmarkAgent") => "oplogHeavyWithCommit",
            "oplog_heavy"
                if matches!(
                    self.agent_type,
                    "EffectBenchmarkAgent" | "ScalaBenchmarkAgent"
                ) =>
            {
                "oplogHeavy"
            }
            _ => method,
        }
    }

    pub fn ephemeral_agent_type(&self) -> &'static str {
        match self.agent_type {
            "RustBenchmarkAgent" => "RustEphemeralBenchmarkAgent",
            "BenchmarkAgent" => "EphemeralBenchmarkAgent",
            "EffectBenchmarkAgent" => "EffectEphemeralBenchmarkAgent",
            "ScalaBenchmarkAgent" => "ScalaEphemeralBenchmarkAgent",
            "MoonBitBenchmarkAgent" => "MoonBitEphemeralBenchmarkAgent",
            "GoBenchmarkAgent" => "GoEphemeralBenchmarkAgent",
            _ => unreachable!("unknown benchmark language"),
        }
    }
}

pub const RUST: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_rust_release",
    component: "benchmark:agent-rust",
    agent_type: "RustBenchmarkAgent",
    rpc_agent_type: "RustRpcBenchmarkAgent",
    series_prefix: "rust-agent-",
    http_path_prefix: "/rust",
    large_input_method: "large_input",
    cpu_intensive_method: "cpu_intensive",
};

pub const TYPESCRIPT: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_ts",
    component: "benchmark:agent-ts",
    agent_type: "BenchmarkAgent",
    rpc_agent_type: "RpcBenchmarkAgent",
    series_prefix: "ts-agent-",
    http_path_prefix: "",
    large_input_method: "largeInput",
    cpu_intensive_method: "cpuIntensive",
};

pub const BENCHMARK_LANGUAGES: &[BenchmarkLanguage] = &[RUST, TYPESCRIPT];

pub const TYPESCRIPT_WORKLOADS: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_ts_workloads",
    component: "benchmark:agent-ts-workloads",
    ..TYPESCRIPT
};

pub const EFFECT: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_effect",
    component: "benchmark:agent-effect",
    agent_type: "EffectBenchmarkAgent",
    rpc_agent_type: "EffectRpcBenchmarkAgent",
    series_prefix: "effect-agent-",
    http_path_prefix: "/effect",
    large_input_method: "largeInput",
    cpu_intensive_method: "cpuIntensive",
};
pub const EFFECT_WORKLOADS: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_effect_workloads",
    component: "benchmark:agent-effect-workloads",
    ..EFFECT
};
pub const SCALA: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_scala",
    component: "benchmark:agent-scala",
    agent_type: "ScalaBenchmarkAgent",
    rpc_agent_type: "ScalaRpcBenchmarkAgent",
    series_prefix: "scala-agent-",
    http_path_prefix: "/scala",
    large_input_method: "largeInput",
    cpu_intensive_method: "cpuIntensive",
};
pub const MOONBIT: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_moonbit",
    component: "benchmark:agent-moonbit",
    agent_type: "MoonBitBenchmarkAgent",
    rpc_agent_type: "MoonBitRpcBenchmarkAgent",
    series_prefix: "moonbit-agent-",
    http_path_prefix: "/moonbit",
    large_input_method: "large_input",
    cpu_intensive_method: "cpu_intensive",
};
pub const GO: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_go",
    component: "benchmark:agent-go",
    agent_type: "GoBenchmarkAgent",
    rpc_agent_type: "GoRpcBenchmarkAgent",
    series_prefix: "go-agent-",
    http_path_prefix: "/go",
    large_input_method: "large_input",
    cpu_intensive_method: "cpu_intensive",
};

/// Index zero retains the original combined Rust/TypeScript throughput entries.
pub const LANGUAGE_GROUPS: &[&[BenchmarkLanguage]] = &[
    BENCHMARK_LANGUAGES,
    &[EFFECT_WORKLOADS],
    &[SCALA],
    &[MOONBIT],
    &[GO],
];

pub const ALL_LANGUAGES: &[BenchmarkLanguage] = &[
    RUST,
    TYPESCRIPT_WORKLOADS,
    EFFECT_WORKLOADS,
    SCALA,
    MOONBIT,
    GO,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sdk {
    Rust,
    #[serde(rename = "typescript")]
    TypeScript,
    Effect,
    Scala,
    #[serde(rename = "moonbit")]
    MoonBit,
    Go,
}

impl Sdk {
    pub const ALL: [Self; 6] = [
        Self::Rust,
        Self::TypeScript,
        Self::Effect,
        Self::Scala,
        Self::MoonBit,
        Self::Go,
    ];
    pub const ROTATION: [Self; 4] = [Self::Effect, Self::Scala, Self::MoonBit, Self::Go];

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "ts",
            Self::Effect => "effect",
            Self::Scala => "scala",
            Self::MoonBit => "moonbit",
            Self::Go => "go",
        }
    }

    pub fn language(self) -> &'static BenchmarkLanguage {
        match self {
            Self::Rust => &RUST,
            Self::TypeScript => &TYPESCRIPT_WORKLOADS,
            Self::Effect => &EFFECT_WORKLOADS,
            Self::Scala => &SCALA,
            Self::MoonBit => &MOONBIT,
            Self::Go => &GO,
        }
    }

    pub fn streaming_fixture(self) -> (&'static str, &'static str) {
        if self == Self::Rust {
            ("golem_it_agent_rpc_rust_release", "golem-it:agent-rpc-rust")
        } else {
            (self.language().fixture, self.language().component)
        }
    }

    pub fn recovery_fixture(self) -> (&'static str, &'static str) {
        match self {
            Self::Rust => ("benchmark_recovery_rust_release", "benchmark:recovery-rust"),
            Self::TypeScript => ("benchmark_recovery_ts", "benchmark:recovery-ts"),
            Self::Effect => ("benchmark_recovery_effect", "benchmark:recovery-effect"),
            Self::Scala => ("benchmark_recovery_scala", "benchmark:recovery-scala"),
            Self::MoonBit => ("benchmark_recovery_moonbit", "benchmark:recovery-moonbit"),
            Self::Go => ("benchmark_recovery_go", "benchmark:recovery-go"),
        }
    }

    pub fn streaming_name(self, family: usize) -> &'static str {
        const NAMES: [[&str; 6]; 8] = [
            [
                "streaming-tool",
                "streaming-tool-ts",
                "streaming-tool-effect",
                "streaming-tool-scala",
                "streaming-tool-moonbit",
                "streaming-tool-go",
            ],
            [
                "streaming-rpc",
                "streaming-rpc-ts",
                "streaming-rpc-effect",
                "streaming-rpc-scala",
                "streaming-rpc-moonbit",
                "streaming-rpc-go",
            ],
            [
                "streaming-rpc-history",
                "streaming-rpc-history-ts",
                "streaming-rpc-history-effect",
                "streaming-rpc-history-scala",
                "streaming-rpc-history-moonbit",
                "streaming-rpc-history-go",
            ],
            [
                "streaming-rpc-cold-indexed",
                "streaming-rpc-cold-indexed-ts",
                "streaming-rpc-cold-indexed-effect",
                "streaming-rpc-cold-indexed-scala",
                "streaming-rpc-cold-indexed-moonbit",
                "streaming-rpc-cold-indexed-go",
            ],
            [
                "streaming-rpc-reconnect",
                "streaming-rpc-reconnect-ts",
                "streaming-rpc-reconnect-effect",
                "streaming-rpc-reconnect-scala",
                "streaming-rpc-reconnect-moonbit",
                "streaming-rpc-reconnect-go",
            ],
            [
                "streaming-rpc-recovery",
                "streaming-rpc-recovery-ts",
                "streaming-rpc-recovery-effect",
                "streaming-rpc-recovery-scala",
                "streaming-rpc-recovery-moonbit",
                "streaming-rpc-recovery-go",
            ],
            [
                "streaming-rpc-recovery-siblings",
                "streaming-rpc-recovery-siblings-ts",
                "streaming-rpc-recovery-siblings-effect",
                "streaming-rpc-recovery-siblings-scala",
                "streaming-rpc-recovery-siblings-moonbit",
                "streaming-rpc-recovery-siblings-go",
            ],
            [
                "streaming-rpc-recovery-nested",
                "streaming-rpc-recovery-nested-ts",
                "streaming-rpc-recovery-nested-effect",
                "streaming-rpc-recovery-nested-scala",
                "streaming-rpc-recovery-nested-moonbit",
                "streaming-rpc-recovery-nested-go",
            ],
        ];
        NAMES[family][self as usize]
    }

    pub fn for_entry(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|sdk| name.ends_with(&format!("-{}", sdk.suffix())))
    }
}

/// Rotation metadata is evidence, not part of series identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SdkSelection {
    pub date: jiff::civil::Date,
    pub full_matrix: bool,
    pub selected: Vec<Sdk>,
    pub rotation: Vec<Sdk>,
}

impl SdkSelection {
    pub fn new(date: jiff::civil::Date, full_matrix: bool) -> Self {
        let days = date
            .since(jiff::civil::date(1970, 1, 1))
            .unwrap()
            .get_days();
        let selected = if full_matrix {
            Sdk::ALL.to_vec()
        } else {
            vec![
                Sdk::Rust,
                Sdk::TypeScript,
                Sdk::ROTATION[days.rem_euclid(4) as usize],
            ]
        };
        Self {
            date,
            full_matrix,
            selected,
            rotation: Sdk::ROTATION.to_vec(),
        }
    }

    pub fn includes_entry(&self, name: &str) -> bool {
        Sdk::for_entry(name).is_none_or(|sdk| self.selected.contains(&sdk))
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self == &Self::new(self.date, self.full_matrix),
            "invalid SDK selection or rotation"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn rotation_uses_whole_utc_days_across_calendar_boundaries() {
        for first in ["2024-01-29", "2024-02-26", "2025-02-26"] {
            let first: jiff::civil::Date = first.parse().unwrap();
            let initial = SdkSelection::new(first, false);
            let mut counts = [0; 4];
            for offset in 0..8i64 {
                let date = first.checked_add(jiff::Span::new().days(offset)).unwrap();
                let selection = SdkSelection::new(date, false);
                assert_eq!(selection, SdkSelection::new(date, false));
                assert_eq!(&selection.selected[..2], &[Sdk::Rust, Sdk::TypeScript]);
                let index = Sdk::ROTATION
                    .iter()
                    .position(|sdk| *sdk == selection.selected[2])
                    .unwrap();
                let start = Sdk::ROTATION
                    .iter()
                    .position(|sdk| *sdk == initial.selected[2])
                    .unwrap();
                assert_eq!(index, (start + offset as usize) % 4);
                counts[index] += 1;
            }
            assert_eq!(counts, [2; 4]);
            assert_eq!(SdkSelection::new(first, true).selected, Sdk::ALL);
        }
    }
}
