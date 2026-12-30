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

use golem_rust::quota::QuotaToken;
use golem_rust::{FromSchema, IntoSchema, agent_definition, agent_implementation};
use serde::{Deserialize, Serialize};

/// The amount that was actually reserved (always equal to the requested amount
/// on the happy path) and the amount committed back to the pool.
#[derive(
    Clone,
    Debug,
    IntoSchema,
    FromSchema,
    golem_rust::IntoWire,
    golem_rust::FromWire,
    golem_rust::WireSchema,
    Serialize,
    Deserialize,
)]
pub struct ReserveCommitResult {
    pub reserved: u64,
    pub committed: u64,
}

/// Result of a split-then-reserve pair.
#[derive(
    Clone,
    Debug,
    IntoSchema,
    FromSchema,
    golem_rust::IntoWire,
    golem_rust::FromWire,
    golem_rust::WireSchema,
    Serialize,
    Deserialize,
)]
pub struct SplitResult {
    /// How many units were reserved from the parent half.
    pub parent_reserved: u64,
    /// How many units were reserved from the child half.
    pub child_reserved: u64,
}

#[agent_definition(serial = true)]
pub trait QuotaApi {
    fn new(name: String) -> Self;

    /// Acquire a token, reserve `amount`, commit `commit_amount` (≤ amount),
    /// and return both values.  Tests the basic reserve/commit round-trip.
    async fn reserve_and_commit(
        &self,
        resource_name: String,
        expected_use: u64,
        amount: u64,
        commit_amount: u64,
    ) -> ReserveCommitResult;

    /// Reserve and fully commit each amount with one token. Return zero for a
    /// refused reservation.
    async fn try_reserve_and_commit_sequence(
        &self,
        resource_name: String,
        expected_use: u64,
        amounts: Vec<u64>,
    ) -> Vec<u64>;

    /// Acquire a token, reserve `amount`, then drop the reservation without
    /// committing (implicit commit of 0).  Returns the reserved amount.
    async fn reserve_and_drop(&self, resource_name: String, expected_use: u64, amount: u64) -> u64;

    /// Acquire a token and attempt to reserve `amount`.  Returns `true` when
    /// the reservation succeeded, `false` when a `FailedReservation` was
    /// returned.
    async fn try_reserve(&self, resource_name: String, expected_use: u64, amount: u64) -> bool;

    /// Acquire a token with `expected_use`, split off a child with
    /// `child_expected_use`, reserve `amount` from each, and return both
    /// reserved amounts.  Tests that split tokens are independently functional.
    async fn split_and_reserve(
        &self,
        resource_name: String,
        expected_use: u64,
        child_expected_use: u64,
        amount: u64,
    ) -> SplitResult;

    /// Acquire two tokens for the same resource, merge the second into the
    /// first, then reserve `amount` from the merged token.  Returns the
    /// reserved amount.  Tests that merging combines capacity correctly.
    async fn merge_and_reserve(
        &self,
        resource_name: String,
        expected_use_a: u64,
        expected_use_b: u64,
        amount: u64,
    ) -> u64;

    /// Acquire a token and drop it immediately — used to verify the lease
    /// reference count decrements without a panic.
    fn acquire_and_drop(&self, resource_name: String, expected_use: u64);

    /// Acquire a token and loop up to `max_iterations` times, reserving 1 unit
    /// per iteration and making a GET request to `http://{host}:{port}/call`
    /// on each successful reservation.  Stops early if the reservation is
    /// rejected (enforcement = reject) or `max_iterations` is reached.
    ///
    /// Returns the number of HTTP calls successfully made.  This is the
    /// primary driver for rate-limit tests: the test counts incoming requests
    /// at the server side and compares to the expected quota limit.
    async fn reserve_in_loop(
        &self,
        resource_name: String,
        expected_use: u64,
        host: String,
        port: u16,
        max_iterations: u64,
    ) -> u64;

    /// Try to reserve `amount` units in a single call.  Returns the number of
    /// units actually reserved (the full amount on success, 0 on rejection).
    /// Commits the full amount on success.  Used to test shared-quota
    /// enforcement across multiple agents: each agent calls this once and the
    /// test verifies the sum of returned values does not exceed the capacity.
    async fn try_reserve_and_commit(
        &self,
        resource_name: String,
        expected_use: u64,
        amount: u64,
    ) -> u64;
}

pub struct QuotaApiImpl {
    _name: String,
}

#[agent_implementation]
impl QuotaApi for QuotaApiImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn reserve_and_commit(
        &self,
        resource_name: String,
        expected_use: u64,
        amount: u64,
        commit_amount: u64,
    ) -> ReserveCommitResult {
        let token = QuotaToken::new(&resource_name, expected_use);
        let reservation = token
            .reserve(amount)
            .await
            .expect("reservation should succeed");
        reservation.commit(commit_amount).await;
        ReserveCommitResult {
            reserved: amount,
            committed: commit_amount,
        }
    }

    async fn try_reserve_and_commit_sequence(
        &self,
        resource_name: String,
        expected_use: u64,
        amounts: Vec<u64>,
    ) -> Vec<u64> {
        let token = QuotaToken::new(&resource_name, expected_use);
        let mut results = Vec::new();
        for amount in amounts {
            results.push(match token.reserve(amount).await {
                Ok(reservation) => {
                    reservation.commit(amount).await;
                    amount
                }
                Err(_) => 0,
            });
        }
        results
    }

    async fn reserve_and_drop(&self, resource_name: String, expected_use: u64, amount: u64) -> u64 {
        let token = QuotaToken::new(&resource_name, expected_use);
        let _ = token
            .reserve(amount)
            .await
            .expect("reservation should succeed");
        amount
    }

    async fn try_reserve(&self, resource_name: String, expected_use: u64, amount: u64) -> bool {
        let token = QuotaToken::new(&resource_name, expected_use);
        token.reserve(amount).await.is_ok()
    }

    async fn split_and_reserve(
        &self,
        resource_name: String,
        expected_use: u64,
        child_expected_use: u64,
        amount: u64,
    ) -> SplitResult {
        let mut token = QuotaToken::new(&resource_name, expected_use);
        let child = token.split(child_expected_use);

        let parent_reservation = token
            .reserve(amount)
            .await
            .expect("parent reservation should succeed");
        let child_reservation = child
            .reserve(amount)
            .await
            .expect("child reservation should succeed");

        parent_reservation.commit(amount).await;
        child_reservation.commit(amount).await;

        SplitResult {
            parent_reserved: amount,
            child_reserved: amount,
        }
    }

    async fn merge_and_reserve(
        &self,
        resource_name: String,
        expected_use_a: u64,
        expected_use_b: u64,
        amount: u64,
    ) -> u64 {
        let mut token_a = QuotaToken::new(&resource_name, expected_use_a);
        let token_b = QuotaToken::new(&resource_name, expected_use_b);
        token_a.merge(token_b);
        let reservation = token_a
            .reserve(amount)
            .await
            .expect("merged reservation should succeed");
        reservation.commit(amount).await;
        amount
    }

    fn acquire_and_drop(&self, resource_name: String, expected_use: u64) {
        let _token = QuotaToken::new(&resource_name, expected_use);
        // _token is dropped here; lease reference count decrements
    }

    async fn reserve_in_loop(
        &self,
        resource_name: String,
        expected_use: u64,
        host: String,
        port: u16,
        max_iterations: u64,
    ) -> u64 {
        let token = QuotaToken::new(&resource_name, expected_use);
        let mut calls_made = 0u64;

        for _ in 0..max_iterations {
            match token.reserve(1).await {
                Err(_) => break,
                Ok(reservation) => {
                    wasi_fetch::Client::new()
                        .get(&format!("http://{host}:{port}/call"))
                        .redirect_limit(0)
                        .send()
                        .await
                        .unwrap();
                    reservation.commit(1).await;
                    calls_made += 1;
                }
            }
        }

        calls_made
    }

    async fn try_reserve_and_commit(
        &self,
        resource_name: String,
        expected_use: u64,
        amount: u64,
    ) -> u64 {
        let token = QuotaToken::new(&resource_name, expected_use);
        match token.reserve(amount).await {
            Err(_) => 0,
            Ok(reservation) => {
                reservation.commit(amount).await;
                amount
            }
        }
    }
}
