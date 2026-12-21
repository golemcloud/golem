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

use crate::model::RetryConfig;
use rand::{Rng, rng};
use std::time::Duration;

/// Returns the delay to be waited before the next retry attempt.
/// To be called after a failed attempt, with the number of attempts so far.
/// Returns None if the maximum number of attempts has been reached.
pub fn get_delay(config: &RetryConfig, attempts: u32) -> Option<Duration> {
    // Exponential backoff algorithm inspired by fred::pool::ReconnectPolicy::Exponential
    // Unlike fred, max jitter is not a static value, rather proportional to the current calculated delay
    if attempts >= config.max_attempts {
        return None;
    }

    let delay_with_opt_jitter = {
        let base_delay = (config.multiplier as u64)
            .saturating_pow(attempts.saturating_sub(1))
            .saturating_mul(config.min_delay.as_millis() as u64);

        match config.max_jitter_factor {
            // `random_range` panics on an empty range, so a factor that is not positive, or
            // not finite, means no jitter.
            Some(max_jitter_factor) if max_jitter_factor > 0.0 && max_jitter_factor.is_finite() => {
                let jitter_factor = rng().random_range(0.0f64..max_jitter_factor);
                base_delay.saturating_add((base_delay as f64 * jitter_factor) as u64)
            }
            _ => base_delay,
        }
    };

    let delay = Duration::from_millis(std::cmp::min(
        config.max_delay.as_millis() as u64,
        delay_with_opt_jitter,
    ));
    Some(delay)
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use crate::model::RetryConfig;
    use std::time::Duration;

    #[test]
    pub fn get_delay_example_without_jitter() {
        for max_jitter_factor in [
            None,
            Some(0.0),
            Some(-0.1),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            let config = RetryConfig {
                max_attempts: 5,
                min_delay: Duration::from_millis(100),
                max_delay: Duration::from_secs(2),
                multiplier: 2.0,
                max_jitter_factor,
            };

            let mut delays: Vec<Duration> = Vec::new();
            let mut attempts = 0;

            capture_delays(&config, &mut attempts, &mut delays);

            assert_eq!(attempts, 5);
            assert_eq!(
                delays,
                vec![
                    Duration::from_millis(100), // after 1st attempt
                    Duration::from_millis(200), // after 2nd attempt
                    Duration::from_millis(400), // after 3rd attempt
                    Duration::from_millis(800), // after 4th attempt
                ],
                "{max_jitter_factor:?}"
            )
        }
    }

    #[test]
    pub fn get_delay_example_with_jitter() {
        let config = RetryConfig {
            max_attempts: 5,
            min_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
            multiplier: 2.0,
            max_jitter_factor: Some(0.1),
        };

        let mut delays: Vec<Duration> = Vec::new();
        let mut attempts = 0;

        capture_delays(&config, &mut attempts, &mut delays);
        assert_eq!(attempts, 5);

        let expected_base_delays = vec![
            Duration::from_millis(100), // after 1st attempt
            Duration::from_millis(200), // after 2nd attempt
            Duration::from_millis(400), // after 3rd attempt
            Duration::from_millis(800), // after 4th attempt
        ];
        assert_eq!(delays.len(), expected_base_delays.len());

        for (expected_base_delay, actual_delay) in expected_base_delays.into_iter().zip(delays) {
            assert!(
                expected_base_delay <= actual_delay,
                "{expected_base_delay:?} <= {actual_delay:?}"
            );
            let upper_bound_delay = expected_base_delay
                + Duration::from_millis((expected_base_delay.as_millis() as f64 * 0.15) as u64);
            assert!(
                actual_delay <= upper_bound_delay,
                "{actual_delay:?} <= {upper_bound_delay:?}"
            );
        }
    }

    fn capture_delays(config: &RetryConfig, attempts: &mut u32, delays: &mut Vec<Duration>) {
        loop {
            *attempts += 1;
            let delay = super::get_delay(config, *attempts);
            if let Some(delay) = delay {
                delays.push(delay);
            } else {
                break;
            }
        }
    }
}
