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
use futures::stream;
use http_body::Frame;
use http_body_util::StreamBody;
use test_r::test;

fn body(frames: &[&'static str]) -> UnsyncBoxBody<Bytes, ErrorCode> {
    let frames = frames
        .iter()
        .map(|data| Ok(Frame::data(Bytes::from_static(data.as_bytes()))))
        .collect::<Vec<_>>();
    StreamBody::new(stream::iter(frames)).boxed_unsync()
}

fn received(chunks: &[&str]) -> DeliveredBody {
    let mut delivered = DeliveredBody::default();
    for chunk in chunks {
        delivered.add(chunk.as_bytes());
    }
    delivered
}

/// A body that delivered "abc", continued from an image and delivered "de".
fn continued_from_image() -> DeliveredBody {
    let mut delivered = DeliveredBody::restored(received(&["a", "bc"]).segments());
    delivered.add(b"de");
    delivered
}

#[test]
fn a_restored_body_counts_the_bytes_before_and_after_its_image() {
    let delivered = continued_from_image();
    assert_eq!(delivered.bytes(), 5);
    assert_eq!(
        delivered.segments(),
        [
            BodySegment {
                bytes: 3,
                digest: blake3::hash(b"abc"),
            },
            BodySegment {
                bytes: 2,
                digest: blake3::hash(b"de"),
            },
        ]
    );
}

#[test]
async fn a_full_response_continues_after_the_bytes_before_and_after_an_image() {
    // The first frame ends in the second segment, and the second frame after the prefix.
    let mut full = body(&["abcd", "efg", "h"]);
    let Ok(leftover) = skip_body_prefix(&mut full, &continued_from_image()).await else {
        panic!("the prefix is the delivered bytes");
    };
    assert_eq!(leftover.as_deref(), Some(&b"fg"[..]));
    assert!(matches!(
        read_http_body_frame(&mut full).await,
        HttpBodyFrame::Data(data) if data == "h"
    ));
}

#[test]
async fn a_full_response_that_differs_on_either_side_of_an_image_is_refused() {
    for frames in [["Xbc", "defg"], ["abc", "dXfg"]] {
        assert!(
            matches!(
                skip_body_prefix(&mut body(&frames), &continued_from_image()).await,
                Err(SkipBodyPrefixError::Mismatch)
            ),
            "{frames:?}"
        );
    }
}

#[test]
async fn a_full_response_that_ends_in_the_bytes_after_an_image_is_too_short() {
    assert!(matches!(
        skip_body_prefix(&mut body(&["abc", "d"]), &continued_from_image()).await,
        Err(SkipBodyPrefixError::BodyTooShort)
    ));
}
