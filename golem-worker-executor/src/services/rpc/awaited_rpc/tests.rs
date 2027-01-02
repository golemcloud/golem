use super::*;
use crate::services::shard::{ShardService, ShardServiceDefault};
use crate::services::shard_manager::{RenewalDelay, ShardManagerService};
use golem_common::model::caller::Caller;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{AwaitedRpcSource, HostRequestGolemRpcInvoke};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, IdempotencyKey, InvocationRequestKey, OwnedAgentId,
    ShardAssignment, ShardEpoch,
};
use golem_common::schema::SchemaValue;
use golem_service_base::clients::shard_manager::{ExecutorEndpoint, ShardManagerError};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use test_r::{test, timeout};

struct Epochs(Mutex<VecDeque<Option<ShardEpoch>>>);

#[async_trait::async_trait]
impl ShardManagerService for Epochs {
    async fn get_live_shard_epoch(
        &self,
        _: ShardId,
    ) -> Result<Option<ShardEpoch>, ShardManagerError> {
        Ok(self.0.lock().unwrap().pop_front().expect("epoch read"))
    }

    async fn register(
        &self,
        _: ExecutorEndpoint,
        _: Option<String>,
    ) -> Result<ShardAssignment, ShardManagerError> {
        unreachable!()
    }

    async fn renew_shard_lease(&self) -> RenewalDelay {
        unreachable!()
    }

    async fn deregister(&self) {}
}

struct Services {
    shard: Arc<dyn ShardService>,
    epochs: Arc<Epochs>,
}

impl HasShardService for Services {
    fn shard_service(&self) -> Arc<dyn ShardService> {
        self.shard.clone()
    }
}

impl HasShardManagerService for Services {
    fn shard_manager_service(&self) -> Arc<dyn ShardManagerService> {
        self.epochs.clone()
    }
}

impl Services {
    fn new() -> Self {
        let shard = Arc::new(ShardServiceDefault::new());
        shard.install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(0))]));
        Self {
            shard,
            epochs: Arc::new(Epochs(Mutex::new(VecDeque::new()))),
        }
    }

    fn will_read(&self, epochs: impl IntoIterator<Item = Option<ShardEpoch>>) {
        self.epochs.0.lock().unwrap().extend(epochs);
    }

    fn unread_epochs(&self) -> usize {
        self.epochs.0.lock().unwrap().len()
    }
}

/// A binding and the `Start` request it was made from.
fn binding_and_request(streaming: bool) -> (Box<AwaitedRpcBinding>, HostRequest) {
    let environment = EnvironmentId::new();
    let owner = OwnedAgentId::new(environment, &AgentId::from_parts(72, 3));
    let fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
    let origin = streaming.then(|| StreamInvocationId {
        callee_environment_id: environment,
        callee: owner.agent_id,
        callee_fingerprint: fingerprint,
        idempotency_key: golem_common::model::InvocationId(uuid::Uuid::new_v4()),
    });
    let target = OwnedAgentId::new(environment, &AgentId::from_parts(71, 9));
    let target_fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
    let key = InvocationRequestKey::Internal(IdempotencyKey::fresh());
    let input = SchemaValue::Tuple {
        elements: vec![SchemaValue::U32(17)],
    };
    let request = HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
        remote_agent_id: target.agent_id,
        request_key: key.clone(),
        method_name: "read".into(),
        input: input.clone(),
        logical_streaming_origin: origin.clone(),
        remote_agent_type: None,
        remote_agent_parameters: None,
        scope_card: None,
        ancestors: Default::default(),
    });
    let invocation = AgentInvocation::AgentMethod {
        idempotency_key: key
            .finalize(target.agent_id, target_fingerprint, "read")
            .id(),
        method_name: "read".into(),
        input: input.try_into().unwrap(),
        allow_streams: streaming,
        invocation_context: InvocationContextStack::fresh_rounded(),
        caller: Caller::anonymous(),
        scope_card: None,
        ancestors: Default::default(),
        authority: None,
        parent_invocation: None,
    };
    let binding = Box::new(AwaitedRpcBinding {
        source: AwaitedRpcSource {
            owner,
            fingerprint,
            start_index: OplogIndex::from_u64(5),
        },
        target,
        target_fingerprint,
        request_key: key,
        method_name: "read".into(),
        payload: invocation.into_parts().1.into_stored().1,
        source_request_digest: AwaitedRpcBinding::request_digest(&request).unwrap(),
        logical_streaming_origin: origin,
    });
    (binding, request)
}

#[test]
#[timeout("60s")]
async fn dispatch_proof_carries_its_binding_and_requires_the_live_source_epoch() {
    for streaming in [false, true] {
        let services = Services::new();
        let (binding, _) = binding_and_request(streaming);
        let origin = binding.logical_streaming_origin.clone();
        let proof = AwaitedRpcProof {
            binding: binding.clone(),
            binding_index: OplogIndex::from_u64(6),
            source_epoch: ShardEpoch(3),
        };

        services.will_read([Some(ShardEpoch(3))]);
        let verified = validate_dispatch(&services, &proof, origin.as_ref())
            .await
            .unwrap();
        assert_eq!(verified.binding, binding);
        assert_eq!(services.unread_epochs(), 0);

        // A moving source shard is retryable, unlike a proof that does not match its dispatch.
        for live in [None, Some(ShardEpoch(2)), Some(ShardEpoch(4))] {
            services.will_read([live]);
            assert!(matches!(
                validate_dispatch(&services, &proof, origin.as_ref()).await,
                Err(WorkerExecutorError::ShardingNotReady)
            ));
            assert_eq!(services.unread_epochs(), 0);
        }

        let substituted_origin = StreamInvocationId {
            callee_environment_id: binding.source.owner.environment_id,
            callee: binding.source.owner.agent_id,
            callee_fingerprint: binding.source.fingerprint,
            idempotency_key: golem_common::model::InvocationId(uuid::Uuid::new_v4()),
        };
        let other_origin = if streaming {
            None
        } else {
            Some(&substituted_origin)
        };
        for origin in [Some(&substituted_origin), other_origin] {
            if origin == binding.logical_streaming_origin.as_ref() {
                continue;
            }
            assert!(matches!(
                validate_dispatch(&services, &proof, origin).await,
                Err(WorkerExecutorError::InvalidRequest { .. })
            ));
        }

        let mut cross_environment = proof.clone();
        cross_environment.binding.target = OwnedAgentId::new(
            EnvironmentId::new(),
            &cross_environment.binding.target.agent_id,
        );
        assert!(matches!(
            validate_dispatch(&services, &cross_environment, origin.as_ref()).await,
            Err(WorkerExecutorError::InvalidRequest { .. })
        ));
        assert_eq!(services.unread_epochs(), 0);
    }
}

#[test]
fn a_binding_must_match_the_start_request_of_its_call() {
    let (binding, request) = binding_and_request(true);
    check_binding_request(&binding, &request).unwrap();

    let mutations: [fn(&mut AwaitedRpcBinding); 6] = [
        |binding| {
            binding.target =
                OwnedAgentId::new(binding.target.environment_id, &AgentId::from_parts(70, 1))
        },
        |binding| {
            binding.target = OwnedAgentId::new(EnvironmentId::new(), &binding.target.agent_id)
        },
        |binding| binding.method_name = "write".into(),
        |binding| binding.request_key = InvocationRequestKey::Internal(IdempotencyKey::fresh()),
        |binding| binding.logical_streaming_origin = None,
        |binding| binding.source_request_digest[0] ^= 1,
    ];
    for mutate in mutations {
        let mut changed = binding.clone();
        mutate(&mut changed);
        assert!(check_binding_request(&changed, &request).is_err());
    }

    let HostRequest::GolemRpcInvoke(mut requested) = request.clone() else {
        unreachable!()
    };
    requested.input = SchemaValue::Tuple {
        elements: vec![SchemaValue::U32(18)],
    };
    assert!(
        check_binding_request(&binding, &HostRequest::GolemRpcInvoke(requested)).is_err(),
        "the request digest covers the input"
    );
}
