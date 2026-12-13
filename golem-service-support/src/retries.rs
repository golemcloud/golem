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

use crate::metrics::external_calls::{
    record_external_call_failure, record_external_call_retry, record_external_call_success,
};
use crate::retriable_error::IsRetriableError;
use golem_common::model::RetryConfig;
use golem_common::retries::get_delay;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;
use tracing::{Level, error, info, warn};

/// Lower level support for performing the same retry logic configured by `RetryConfig`
/// as `with_retries`, but without being a higher order function and without doing any
/// logging and metrics.
///
/// Before attempting to perform the retriable action, call `start_attempt`. If it fails,
/// call `failed_attempt` and if that returns true, start a new attempt immediately.
pub struct RetryState<'a> {
    attempts: u32,
    retry_config: &'a RetryConfig,
}

impl<'a> RetryState<'a> {
    /// Initializes the retry state.
    pub fn new(retry_config: &'a RetryConfig) -> Self {
        Self {
            attempts: 0,
            retry_config,
        }
    }

    /// Indicates a new attempt has started
    pub fn start_attempt(&mut self) {
        self.attempts += 1;
    }

    /// Indicates that the started attempt has failed. If there are still retries possible,
    /// this function will sleep for the calculated delay and then return true. If there
    /// are no more retry attempts, it returns false
    pub async fn failed_attempt(&self) -> bool {
        if let Some(delay) = get_delay(self.retry_config, self.attempts) {
            tokio::time::sleep(delay).await;
            true
        } else {
            false
        }
    }
}

pub async fn with_retries<In, F, G, R, E>(
    target_label: &'static str,
    op_label: &'static str,
    op_id: Option<String>,
    config: &RetryConfig,
    i: &In,
    action: F,
    is_retriable: G,
) -> Result<R, E>
where
    E: std::error::Error,
    F: for<'a> Fn(&'a In) -> Pin<Box<dyn Future<Output = Result<R, E>> + 'a + Send>>,
    G: Fn(&E) -> bool,
{
    with_retries_customized(
        target_label,
        op_label,
        op_id,
        config,
        i,
        action,
        is_retriable,
        |error| Some(error.to_string()),
        false,
    )
    .await
}

pub async fn with_retries_customized<In, F, R, E>(
    target_label: &'static str,
    op_label: &'static str,
    op_id: Option<String>,
    config: &RetryConfig,
    i: &In,
    action: F,
    is_retriable: impl Fn(&E) -> bool,
    as_loggable: impl Fn(&E) -> Option<String>,
    silent: bool,
) -> Result<R, E>
where
    F: for<'a> Fn(&'a In) -> Pin<Box<dyn Future<Output = Result<R, E>> + 'a + Send>>,
{
    let mut attempts = 0;
    loop {
        attempts += 1;

        let start = Instant::now();
        let r = action(i).await;
        let end = Instant::now();
        let duration = end.duration_since(start);

        let span = tracing::span!(target: "golem_common::retries",
            Level::INFO,
            "retry",
            target = target_label,
            op = op_label,
            op_id,
            attempt = attempts
        );
        let enter = span.enter();

        let delay = match r {
            Ok(result) => {
                if !silent {
                    info!(target: "golem_common::retries",
                        duration_ms = duration.as_millis(),
                        target_label, op_label, op_id, "op success"
                    );
                }
                record_external_call_success(target_label, op_label, duration);
                return Ok(result);
            }
            Err(error) if is_retriable(&error) => {
                if let Some(delay) = get_delay(config, attempts) {
                    if let Some(error_string) = as_loggable(&error) {
                        if !silent {
                            warn!(target: "golem_common::retries",
                                delay_ms = delay.as_millis(),
                                target_label,
                                op_label,
                                op_id,
                                error = error_string,
                                "op failure - retrying"
                            );
                        }
                        record_external_call_retry(target_label, op_label);
                    }
                    delay
                } else {
                    if let Some(error_string) = as_loggable(&error) {
                        if !silent {
                            error!(target: "golem_common::retries",
                                error = error_string,
                                target_label, op_label, op_id, "op failure - no more retries"
                            );
                        }
                        record_external_call_failure(target_label, op_label);
                    }
                    return Err(error);
                }
            }
            Err(error) => {
                if let Some(error_string) = as_loggable(&error) {
                    error!(target: "golem_common::retries",
                        error = error_string,
                        target_label, op_label, op_id, "op failure - non-retriable"
                    );
                    record_external_call_failure(target_label, op_label);
                }
                return Err(error);
            }
        };

        drop(enter);

        tokio::time::sleep(delay).await;
    }
}

pub async fn with_retriable_errors<In, F, R, E>(
    target_label: &'static str,
    op_label: &'static str,
    op_id: Option<String>,
    config: &RetryConfig,
    i: &In,
    action: F,
) -> Result<R, E>
where
    E: std::error::Error + IsRetriableError,
    F: for<'a> Fn(&'a In) -> Pin<Box<dyn Future<Output = Result<R, E>> + 'a + Send>>,
{
    with_retries_customized(
        target_label,
        op_label,
        op_id,
        config,
        i,
        action,
        IsRetriableError::is_retriable,
        IsRetriableError::as_loggable,
        false,
    )
    .await
}
