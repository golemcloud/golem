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

use super::*;
use golem_common::model::quota::ResourceCapacityLimit;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;
use test_r::test;

#[test]
fn quota_ttl_uses_send_time_for_both_reply_variants() {
    let received_at = Instant::now();
    let sent_at = received_at - Duration::from_secs(2);
    let pod = Pod {
        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: 9093,
    };
    let bounded = GrpcQuotaLease {
        kind: Some(quota_lease::Kind::Bounded(quota_lease::Bounded {
            resource_definition_id: Some(ResourceDefinitionId::new().into()),
            pod: Some(pod.into()),
            epoch: 7,
            allocation: 11,
            resource_limit: Some(
                ResourceLimit::Capacity(ResourceCapacityLimit { value: 29 }).into(),
            ),
            enforcement_action: golem_api_grpc::proto::golem::common::EnforcementAction::Reject
                .into(),
            total_available_amount: 29,
            lease_ttl: Some(prost_types::Duration {
                seconds: 3,
                nanos: 250_000_000,
            }),
        })),
    };
    let unlimited = GrpcQuotaLease {
        kind: Some(quota_lease::Kind::Unlimited(quota_lease::Unlimited {
            pod: Some(pod.into()),
            lease_ttl: Some(prost_types::Duration {
                seconds: 1,
                nanos: 500_000_000,
            }),
        })),
    };

    let QuotaLease::Bounded {
        expires_at,
        epoch,
        allocation,
        ..
    } = QuotaLease::from_wire(bounded, sent_at).unwrap()
    else {
        panic!("expected a bounded lease");
    };
    assert_eq!(expires_at, received_at + Duration::from_millis(1250));
    assert_eq!(epoch, LeaseEpoch(7));
    assert_eq!(allocation, 11);
    assert_eq!(
        QuotaLease::from_wire(unlimited, sent_at),
        Ok(QuotaLease::Unlimited {
            pod,
            expires_at: received_at - Duration::from_millis(500),
        }),
    );
}
