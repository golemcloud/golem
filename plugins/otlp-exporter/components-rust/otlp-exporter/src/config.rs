use golem_rust::ConfigSchema;
use golem_rust::agentic::Config;

#[derive(ConfigSchema)]
pub(crate) struct InstallationConfig {
    endpoint: Option<String>,
    headers: Option<String>,
    #[config_schema(rename = "service-name-mode")]
    service_name_mode: Option<String>,
    signals: Option<String>,
}

pub(crate) struct ExporterConfig {
    pub(crate) endpoint: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) service_name_mode: ServiceNameMode,
    pub(crate) signals: SignalConfig,
}

pub(crate) struct SignalConfig {
    pub(crate) traces: bool,
    pub(crate) logs: bool,
    pub(crate) metrics: bool,
}

pub(crate) enum ServiceNameMode {
    AgentId,
    AgentType,
}

impl ExporterConfig {
    pub(crate) fn load() -> Result<Option<Self>, String> {
        let config = Config::<InstallationConfig>::new()
            .get()
            .map_err(|error| format!("could not read installation config: {error:?}"))?;
        let endpoint = match config.endpoint {
            Some(v) if v.is_empty() => {
                return Err("'endpoint' is configured but empty".to_string());
            }
            Some(v) => v,
            None => return Ok(None),
        };

        if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
            return Err(format!(
                "'endpoint' must start with http:// or https://, got: '{endpoint}'"
            ));
        }

        let headers = match config.headers {
            Some(v) => {
                let mut parsed = Vec::new();
                for pair in v.split(',') {
                    let mut parts = pair.splitn(2, '=');
                    let key = parts.next().unwrap().trim().to_string();
                    match parts.next() {
                        Some(val) => parsed.push((key, val.trim().to_string())),
                        None => {
                            return Err(format!(
                                "malformed header entry: '{}', expected 'key=value' format",
                                pair
                            ));
                        }
                    }
                }
                parsed
            }
            None => Vec::new(),
        };

        let service_name_mode = match config.service_name_mode.as_deref() {
            Some("agent-id") => ServiceNameMode::AgentId,
            Some("agent-type") => ServiceNameMode::AgentType,
            Some(v) => {
                return Err(format!(
                    "invalid 'service-name-mode' value: '{}', expected 'agent-id' or 'agent-type'",
                    v
                ));
            }
            None => ServiceNameMode::AgentId,
        };

        let signals = match config.signals {
            Some(v) if v.is_empty() => {
                return Err("'signals' is configured but empty".to_string());
            }
            Some(v) => {
                let mut traces = false;
                let mut logs = false;
                let mut metrics = false;
                for signal in v.split(',') {
                    match signal.trim() {
                        "traces" => traces = true,
                        "logs" => logs = true,
                        "metrics" => metrics = true,
                        other => {
                            return Err(format!(
                                "unknown signal '{}', expected 'traces', 'logs', or 'metrics'",
                                other
                            ));
                        }
                    }
                }
                SignalConfig {
                    traces,
                    logs,
                    metrics,
                }
            }
            None => SignalConfig {
                traces: true,
                logs: false,
                metrics: false,
            },
        };

        Ok(Some(ExporterConfig {
            endpoint,
            headers,
            service_name_mode,
            signals,
        }))
    }
}
