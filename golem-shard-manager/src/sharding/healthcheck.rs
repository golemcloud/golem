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

use super::error::HealthCheckError;
use super::model::{ExecutorAddr, ExecutorId};
use super::worker_executor::WorkerExecutorService;
use async_trait::async_trait;
use golem_common::model::{Pod, RetryConfig};
use golem_service_support::retriable_error::IsRetriableError;
use golem_service_support::retries::with_retries_customized;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

#[async_trait]
pub trait HealthCheck: Send + Sync {
    async fn health_check(&self, pod: Pod, pod_name: Option<String>) -> bool;
}

/// Executes healthcheck on all the given worker executors, and returns the set of unhealthy ones
pub async fn get_unhealthy_executors(
    health_check: &Arc<dyn HealthCheck>,
    executors: &[(ExecutorId, ExecutorAddr, Option<String>)],
) -> HashSet<ExecutorId> {
    get_unhealthy_executors_within(health_check, executors, None)
        .await
        .unhealthy
}

/// What a health check of several executors found by the time it ended.
pub struct HealthCheckOutcome {
    /// The executors that answered that they are unhealthy.
    pub unhealthy: HashSet<ExecutorId>,
    /// How many executors had not answered when the time ran out.
    pub unfinished: usize,
}

/// Like [`get_unhealthy_executors`], but stops waiting after `limit` and keeps what it found by
/// then: an executor that answered "unhealthy" is reported as such, and only the ones that had not
/// answered are left out of the set (and counted).
pub async fn get_unhealthy_executors_within(
    health_check: &Arc<dyn HealthCheck>,
    executors: &[(ExecutorId, ExecutorAddr, Option<String>)],
    limit: Option<std::time::Duration>,
) -> HealthCheckOutcome {
    let mut pending: futures::stream::FuturesUnordered<_> = executors
        .iter()
        .map(|(executor_id, addr, pod_name)| {
            let health_check = health_check.clone();
            Box::pin(async move {
                match health_check
                    .health_check(Pod::from(*addr), pod_name.clone())
                    .await
                {
                    true => None,
                    false => Some(*executor_id),
                }
            })
        })
        .collect();
    let mut unhealthy = HashSet::new();
    let deadline = async {
        match limit {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    let mut deadline = std::pin::pin!(deadline);
    loop {
        tokio::select! {
            biased;
            answered = futures::StreamExt::next(&mut pending) => match answered {
                Some(Some(executor_id)) => {
                    unhealthy.insert(executor_id);
                }
                Some(None) => {}
                None => break,
            },
            () = &mut deadline => break,
        }
    }
    HealthCheckOutcome {
        unhealthy,
        unfinished: pending.len(),
    }
}

async fn health_check_with_retries<F>(
    target: &'static str,
    implementation: F,
    retry_config: &RetryConfig,
    pod: Pod,
    pod_name: Option<String>,
    silent: bool,
) -> bool
where
    F: for<'a> Fn(
        &'a (Pod, Option<String>),
    ) -> Pin<Box<dyn Future<Output = Result<(), HealthCheckError>> + 'a + Send>>,
{
    with_retries_customized(
        target,
        "healtcheck",
        Some(format!("{pod}")),
        retry_config,
        &(pod, pod_name),
        implementation,
        IsRetriableError::is_retriable,
        IsRetriableError::as_loggable,
        silent,
    )
    .await
    .is_ok()
}

#[derive(Clone)]
pub struct GrpcHealthCheck {
    worker_executors: Arc<dyn WorkerExecutorService + Send + Sync>,
    retry_config: RetryConfig,
    silent: bool,
}

impl GrpcHealthCheck {
    pub fn new(
        worker_executors: Arc<dyn WorkerExecutorService + Send + Sync>,
        retry_config: RetryConfig,
        silent: bool,
    ) -> Self {
        GrpcHealthCheck {
            worker_executors,
            retry_config,
            silent,
        }
    }
}

#[async_trait]
impl HealthCheck for GrpcHealthCheck {
    async fn health_check(&self, pod: Pod, pod_name: Option<String>) -> bool {
        health_check_with_retries(
            "worker_executor_grpc",
            |(pod, _)| {
                let worker_executors = self.worker_executors.clone();
                Box::pin(async move { worker_executors.health_check(pod).await })
            },
            &self.retry_config,
            pod,
            pod_name,
            self.silent,
        )
        .await
    }
}

#[cfg(feature = "kubernetes")]
pub mod kubernetes {
    use super::{HealthCheck, HealthCheckError, health_check_with_retries};
    use async_trait::async_trait;
    use golem_common::model::RetryConfig;
    use k8s_openapi::api::core::v1::{Pod, PodStatus};
    use kube::{Api, Client};

    #[derive(Clone)]
    pub struct KubernetesHealthCheck {
        client: Client,
        namespace: String,
        retry_config: RetryConfig,
        silent: bool,
    }

    impl KubernetesHealthCheck {
        pub async fn new(
            namespace: String,
            retry_config: RetryConfig,
            silent: bool,
        ) -> Result<Self, kube::Error> {
            let client = Client::try_default().await?;
            Ok(KubernetesHealthCheck {
                client,
                namespace,
                retry_config,
                silent,
            })
        }

        async fn health_check_impl(
            &self,
            pod_name: Option<&String>,
        ) -> Result<(), HealthCheckError> {
            let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);

            match pod_name {
                Some(pod_name) => match pods.get_opt(pod_name).await {
                    Ok(Some(k8s_pod)) => Self::check_pod(k8s_pod),
                    Ok(None) => Err(HealthCheckError::K8sPodNotFound),
                    Err(err) => Err(HealthCheckError::K8sConnectError(err)),
                },
                None => Err(HealthCheckError::K8sNoPodName),
            }
        }

        fn check_pod(pod: Pod) -> Result<(), HealthCheckError> {
            let status = pod.status.ok_or(HealthCheckError::K8sNoPodStatus)?;
            match status.phase.as_deref() {
                Some("Failed" | "Succeeded") => Err(HealthCheckError::K8sPodTerminated),
                _ => Self::is_pod_ready(status)
                    .then_some(())
                    .ok_or(HealthCheckError::K8sPodNotReady),
            }
        }

        fn is_pod_ready(pod_status: PodStatus) -> bool {
            pod_status
                .conditions
                .unwrap_or_default()
                .iter()
                .any(|c| c.type_ == "Ready" && c.status == "True")
        }
    }

    #[async_trait]
    impl HealthCheck for KubernetesHealthCheck {
        async fn health_check(
            &self,
            pod: golem_common::model::Pod,
            pod_name: Option<String>,
        ) -> bool {
            health_check_with_retries(
                "worker_executor_k8s",
                |(_, pod_name)| {
                    let health_check = self.clone();
                    Box::pin(async move { health_check.health_check_impl(pod_name.as_ref()).await })
                },
                &self.retry_config,
                pod,
                pod_name,
                self.silent,
            )
            .await
        }
    }

    #[cfg(test)]
    mod tests {
        use super::KubernetesHealthCheck;
        use crate::sharding::error::HealthCheckError;
        use k8s_openapi::api::core::v1::{Pod, PodCondition, PodStatus};
        use test_r::test;

        fn pod(status: Option<PodStatus>) -> Pod {
            Pod {
                status,
                ..Default::default()
            }
        }

        fn pod_status(phase: &str, ready: bool) -> PodStatus {
            PodStatus {
                phase: Some(phase.to_string()),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".to_string(),
                    status: if ready { "True" } else { "False" }.to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            }
        }

        #[test]
        fn failed_and_succeeded_pods_are_terminal() {
            assert!(matches!(
                KubernetesHealthCheck::check_pod(pod(Some(pod_status("Failed", false)))),
                Err(HealthCheckError::K8sPodTerminated)
            ));
            assert!(matches!(
                KubernetesHealthCheck::check_pod(pod(Some(pod_status("Succeeded", false)))),
                Err(HealthCheckError::K8sPodTerminated)
            ));
        }

        #[test]
        fn running_not_ready_pod_is_transient() {
            assert!(matches!(
                KubernetesHealthCheck::check_pod(pod(Some(pod_status("Running", false)))),
                Err(HealthCheckError::K8sPodNotReady)
            ));
        }
    }
}
