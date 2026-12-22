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

use golem_common::model::oplog::types::SerializableDateTime;
use wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime;
use wasmtime_wasi::p3::bindings::clocks::system_clock::Instant;

pub(crate) fn record_instant(value: Instant) -> SerializableDateTime {
    SerializableDateTime {
        seconds: value.seconds,
        nanoseconds: value.nanoseconds,
    }
}

pub(crate) fn replay_instant(value: SerializableDateTime) -> Instant {
    Instant {
        seconds: value.seconds,
        nanoseconds: value.nanoseconds,
    }
}

pub(crate) fn record_datetime(value: Datetime) -> SerializableDateTime {
    // The P2 `datetime` seconds field is unsigned; values beyond `i64::MAX`
    // (hundreds of billions of years from now) saturate instead of wrapping.
    SerializableDateTime {
        seconds: i64::try_from(value.seconds).unwrap_or(i64::MAX),
        nanoseconds: value.nanoseconds,
    }
}

pub(crate) fn replay_datetime(value: SerializableDateTime) -> Datetime {
    // The P2 `wall-clock` `datetime` type has unsigned seconds and cannot
    // represent pre-epoch instants, so those clamp to the epoch itself
    // (zeroing the nanoseconds too, otherwise the result would be *after*
    // the epoch and thus further from the original value).
    if value.seconds < 0 {
        Datetime {
            seconds: 0,
            nanoseconds: 0,
        }
    } else {
        Datetime {
            seconds: value.seconds as u64,
            nanoseconds: value.nanoseconds,
        }
    }
}

pub(crate) fn timestamp_to_instant(value: golem_common::model::Timestamp) -> Instant {
    let ms = value.to_millis();
    Instant {
        seconds: (ms / 1000) as i64,
        nanoseconds: ((ms % 1000) * 1_000_000) as u32,
    }
}
