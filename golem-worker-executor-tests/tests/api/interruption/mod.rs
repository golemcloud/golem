use super::*;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, spin_until, within};
use golem_worker_executor::durable_host::tool::ToolOwnerFailureMetadata;
use periodic_limits::PeriodicResourceLimits as ResourceLimitsGrpc;
use support::*;

mod host;
mod lifecycle;
mod metering;
pub(super) mod periodic_limits;
mod selection;
mod support;

test_r::tag_suite!(selection, group5);

pub(super) async fn applied_refresh(
    limits: &Arc<ResourceLimitsGrpc>,
    registry: &MutableResourceLimitsRegistry,
    account: AccountId,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let revision = registry.current_limits().monthly_policy_revision;
    let refresh = {
        let limits = limits.clone();
        tokio::spawn(async move { limits.release_registry_reply().await })
    };
    let running = &refresh;
    within(SETTLE_TIMEOUT, "the applied policy refresh", async {
        spin_until(
            SETTLE_TIMEOUT,
            "the initialized policy revision",
            move || async move {
                let initialized = limits.initialized_policy_revision_for_test(account).await;
                Ok(if initialized == Some(revision) {
                    Ok(())
                } else {
                    Err(format!("initialized revision {initialized:?}"))
                })
            },
        )
        .await?;
        spin_until(SETTLE_TIMEOUT, "the finished refresh", move || async move {
            Ok(if running.is_finished() {
                Ok(())
            } else {
                Err("refresh running".to_string())
            })
        })
        .await
    })
    .await??;
    Ok(refresh)
}
