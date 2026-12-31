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

use super::{http::*, sockets::*, time::*};
use golem_common::model::oplog::types::{
    SerializableDateTime, SerializableHttpErrorCode, SerializableIpAddress, SerializableIpAddresses,
};
use proptest::collection::vec;
use proptest::option::of;
use proptest::prelude::*;
use proptest::strategy::LazyJust;
use test_r::test;
use wasmtime_wasi::StreamError;
use wasmtime_wasi::p2::bindings::sockets::network::IpAddress;
use wasmtime_wasi_http::p2::bindings::http::types::{
    DnsErrorPayload, ErrorCode, FieldSizePayload, TlsAlertReceivedPayload,
};

#[test]
fn p2_denials_are_typed_and_generic_errors_trap() {
    use super::filesystem::{record_fs_error, replay_fs_error};
    use golem_common::model::oplog::denied;
    use golem_common::model::oplog::types::FileSystemError;
    use wasmtime_wasi::p2::SocketError;
    use wasmtime_wasi::p2::bindings::filesystem::types::ErrorCode as FsCode;
    use wasmtime_wasi::p2::bindings::sockets::network::ErrorCode as SocketCode;

    let stat = denied::filesystem::stat(&(), "denied").result.unwrap_err();
    assert_eq!(stat, record_fs_error(FsCode::NotPermitted));
    assert_eq!(
        replay_fs_error(stat).downcast().unwrap(),
        FsCode::NotPermitted
    );
    let trap = replay_fs_error(FileSystemError::Generic("trap".into()));
    assert_eq!(trap.downcast().unwrap_err().to_string(), "trap");

    let lookup = denied::sockets::resolve_name(&(), "denied")
        .result
        .unwrap_err();
    assert_eq!(
        lookup,
        record_lookup_socket_error(SocketCode::AccessDenied.into())
    );
    assert_eq!(
        replay_socket_error(lookup).downcast().unwrap(),
        SocketCode::AccessDenied
    );
    let trap = SocketError::trap(wasmtime::Error::msg("trap"));
    let replayed = replay_socket_error(record_lookup_socket_error(trap));
    assert_eq!(replayed.downcast().unwrap_err().to_string(), "trap");
    let trap = SocketError::trap(wasmtime::Error::msg("trap"));
    assert_eq!(
        record_transport_error(trap).unwrap_err().to_string(),
        "trap"
    );
}

#[test]
fn clock_boundaries_preserve_units_and_saturate_unsigned_seconds() {
    let instant = timestamp_to_instant(golem_common::model::Timestamp::from(1_234));
    assert_eq!((instant.seconds, instant.nanoseconds), (1, 234_000_000));
    let value = record_datetime(wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime {
        seconds: u64::MAX,
        nanoseconds: 42,
    });
    assert_eq!((value.seconds, value.nanoseconds), (i64::MAX, 42));
}

#[test]
fn p2_http_extension_method_preserves_spelling() {
    use golem_common::model::oplog::types::SerializableHttpMethod;
    use wasmtime_wasi_http::p2::bindings::http::types::Method;
    assert_eq!(
        record_method(Method::Other("PURGE".into())),
        SerializableHttpMethod::Other("PURGE".into())
    );
}

fn datetime_strat()
-> impl Strategy<Value = wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime> {
    (0..(u64::MAX / 1_000_000_000), 0..1_000_000_000u32).prop_map(|(seconds, nanoseconds)| {
        wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime {
            seconds,
            nanoseconds,
        }
    })
}

fn ipaddress_strat() -> impl Strategy<Value = IpAddress> {
    prop_oneof! {
        (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()).prop_map(|(a, b, c, d)| IpAddress::Ipv4((a, b, c, d))),
        (any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<u16>()).prop_map(|(a, b, c, d, e, f, g, h)| IpAddress::Ipv6((a, b, c, d, e, f, g, h))),
    }
}

proptest! {
    #[test]
    fn roundtrip_wall_clock_datetime(value in datetime_strat()) {
        let serialized: SerializableDateTime = record_datetime(value);
        let result: wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime = replay_datetime(serialized);
        prop_assert_eq!(value.seconds, result.seconds);
        prop_assert_eq!(value.nanoseconds, result.nanoseconds);
    }

    #[test]
    fn roundtrip_ipaddress(value in ipaddress_strat()) {
        let serialized: SerializableIpAddress = record_ip(value);
        let result: IpAddress = replay_ip(serialized);

        match (value, result) {
            (IpAddress::Ipv4(value), IpAddress::Ipv4(result)) => {
                prop_assert_eq!(value, result);
            },
            (IpAddress::Ipv6(value), IpAddress::Ipv6(result)) => {
                prop_assert_eq!(value, result);
            },
            _ => prop_assert!(false),
        }
    }

    #[test]
    fn roundtrip_ipaddresses(value in vec(ipaddress_strat(), 0..100)) {
        let serialized: SerializableIpAddresses = record_ips(value.clone());
        let result: Vec<IpAddress> = replay_ips(serialized);

        prop_assert_eq!(value.len(), result.len());
        for (value, result) in value.into_iter().zip(result) {
            match (value, result) {
                (IpAddress::Ipv4(value), IpAddress::Ipv4(result)) => {
                    prop_assert_eq!(value, result);
                },
                (IpAddress::Ipv6(value), IpAddress::Ipv6(result)) => {
                    prop_assert_eq!(value, result);
                },
                _ => prop_assert!(false),
            }
        }
    }
}

#[test]
fn pre_epoch_serializable_datetime_to_p2_datetime_clamps_to_epoch() {
    let value = SerializableDateTime {
        seconds: -3,
        nanoseconds: 250_000_000,
    };
    let result: wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime = replay_datetime(value);
    assert_eq!(result.seconds, 0);
    assert_eq!(result.nanoseconds, 0);
}

#[test]
fn pre_epoch_serializable_datetime_to_p3_instant_is_lossless() {
    let value = SerializableDateTime {
        seconds: -3,
        nanoseconds: 250_000_000,
    };
    let instant: wasmtime_wasi::p3::bindings::clocks::system_clock::Instant =
        replay_instant(value.clone());
    assert_eq!(instant.seconds, -3);
    assert_eq!(instant.nanoseconds, 250_000_000);

    let result: SerializableDateTime = record_instant(instant);
    assert_eq!(result, value);
}

fn field_size_payload_strat() -> impl Strategy<Value = FieldSizePayload> {
    (of(".*"), of(any::<u32>())).prop_map(|(field_name, field_size)| FieldSizePayload {
        field_name,
        field_size,
    })
}

fn error_code_strat() -> impl Strategy<Value = ErrorCode> {
    prop_oneof! {
        LazyJust::new(|| ErrorCode::DnsTimeout),
        (of(".*"), of(any::<u16>())).prop_map(|(rcode, info_code)| ErrorCode::DnsError(DnsErrorPayload { rcode, info_code } )),
        LazyJust::new(|| ErrorCode::DestinationNotFound),
        LazyJust::new(|| ErrorCode::DestinationUnavailable),
        LazyJust::new(|| ErrorCode::DestinationIpProhibited),
        LazyJust::new(|| ErrorCode::DestinationIpUnroutable),
        LazyJust::new(|| ErrorCode::ConnectionRefused),
        LazyJust::new(|| ErrorCode::ConnectionTerminated),
        LazyJust::new(|| ErrorCode::ConnectionTimeout),
        LazyJust::new(|| ErrorCode::ConnectionReadTimeout),
        LazyJust::new(|| ErrorCode::ConnectionWriteTimeout),
        LazyJust::new(|| ErrorCode::ConnectionLimitReached),
        LazyJust::new(|| ErrorCode::TlsProtocolError),
        LazyJust::new(|| ErrorCode::TlsCertificateError),
        (of(any::<u8>()), of(".*")).prop_map(|(alert_id, alert_message)| ErrorCode::TlsAlertReceived(TlsAlertReceivedPayload { alert_id, alert_message })),
        LazyJust::new(|| ErrorCode::HttpRequestDenied),
        LazyJust::new(|| ErrorCode::HttpRequestLengthRequired),
        of(any::<u64>()).prop_map(ErrorCode::HttpRequestBodySize),
        LazyJust::new(|| ErrorCode::HttpRequestMethodInvalid),
        LazyJust::new(|| ErrorCode::HttpRequestUriInvalid),
        LazyJust::new(|| ErrorCode::HttpRequestUriTooLong),
        of(any::<u32>()).prop_map(ErrorCode::HttpRequestHeaderSectionSize),
        of(field_size_payload_strat()).prop_map(ErrorCode::HttpRequestHeaderSize),
        of(any::<u32>()).prop_map(ErrorCode::HttpRequestTrailerSectionSize),
        field_size_payload_strat().prop_map(ErrorCode::HttpRequestTrailerSize),
        LazyJust::new(|| ErrorCode::HttpResponseIncomplete),
        of(any::<u32>()).prop_map(ErrorCode::HttpResponseHeaderSectionSize),
        field_size_payload_strat().prop_map(ErrorCode::HttpResponseHeaderSize),
        of(any::<u64>()).prop_map(ErrorCode::HttpResponseBodySize),
        of(any::<u32>()).prop_map(ErrorCode::HttpResponseTrailerSectionSize),
        field_size_payload_strat().prop_map(ErrorCode::HttpResponseTrailerSize),
        of(".*").prop_map(ErrorCode::HttpResponseTransferCoding),
        of(".*").prop_map(ErrorCode::HttpResponseContentCoding),
        LazyJust::new(|| ErrorCode::HttpResponseTimeout),
        LazyJust::new(|| ErrorCode::HttpUpgradeFailed),
        LazyJust::new(|| ErrorCode::HttpProtocolError),
        LazyJust::new(|| ErrorCode::LoopDetected),
        LazyJust::new(|| ErrorCode::ConfigurationError),
        of(".*").prop_map(ErrorCode::InternalError),
    }
}

proptest! {
    #[test]
    fn test_error_code_roundtrip(error_code in error_code_strat()) {
        let serialized: SerializableHttpErrorCode = record_http_error(&error_code);
        let deserialized: ErrorCode = replay_http_error(serialized);
        match (error_code, deserialized) {
            (ErrorCode::DnsTimeout, ErrorCode::DnsTimeout) => {}
            (ErrorCode::DnsError(a) , ErrorCode::DnsError(b) ) => {
                prop_assert_eq!(a.rcode, b.rcode);
                prop_assert_eq!(a.info_code, b.info_code);
            }
            (ErrorCode::DestinationNotFound, ErrorCode::DestinationNotFound) => {}
            (ErrorCode::DestinationUnavailable, ErrorCode::DestinationUnavailable) => {}
            (ErrorCode::DestinationIpProhibited, ErrorCode::DestinationIpProhibited) => {}
            (ErrorCode::DestinationIpUnroutable, ErrorCode::DestinationIpUnroutable) => {}
            (ErrorCode::ConnectionRefused, ErrorCode::ConnectionRefused) => {}
            (ErrorCode::ConnectionTerminated, ErrorCode::ConnectionTerminated) => {}
            (ErrorCode::ConnectionTimeout, ErrorCode::ConnectionTimeout) => {}
            (ErrorCode::ConnectionReadTimeout, ErrorCode::ConnectionReadTimeout) => {}
            (ErrorCode::ConnectionWriteTimeout, ErrorCode::ConnectionWriteTimeout) => {}
            (ErrorCode::ConnectionLimitReached, ErrorCode::ConnectionLimitReached) => {}
            (ErrorCode::TlsProtocolError, ErrorCode::TlsProtocolError) => {}
            (ErrorCode::TlsCertificateError, ErrorCode::TlsCertificateError) => {}
            (ErrorCode::TlsAlertReceived(a), ErrorCode::TlsAlertReceived(b)) => {
                prop_assert_eq!(a.alert_id, b.alert_id);
                prop_assert_eq!(a.alert_message, b.alert_message);
            }
            (ErrorCode::HttpRequestDenied, ErrorCode::HttpRequestDenied) => {}
            (ErrorCode::HttpRequestLengthRequired, ErrorCode::HttpRequestLengthRequired) => {}
            (ErrorCode::HttpRequestBodySize(a), ErrorCode::HttpRequestBodySize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpRequestMethodInvalid, ErrorCode::HttpRequestMethodInvalid) => {}
            (ErrorCode::HttpRequestUriInvalid, ErrorCode::HttpRequestUriInvalid) => {}
            (ErrorCode::HttpRequestUriTooLong, ErrorCode::HttpRequestUriTooLong) => {}
            (ErrorCode::HttpRequestHeaderSectionSize(a), ErrorCode::HttpRequestHeaderSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpRequestHeaderSize(a), ErrorCode::HttpRequestHeaderSize(b)) => {
                match (a, b) {
                    (Some(a), Some(b)) => {
                        prop_assert_eq!(a.field_name, b.field_name);
                        prop_assert_eq!(a.field_size, b.field_size);
                    }
                    (None, None) => {}
                    _ => prop_assert!(false)
                }
            }
            (ErrorCode::HttpRequestTrailerSectionSize(a), ErrorCode::HttpRequestTrailerSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpRequestTrailerSize(a), ErrorCode::HttpRequestTrailerSize(b)) => {
                prop_assert_eq!(a.field_name, b.field_name);
                prop_assert_eq!(a.field_size, b.field_size);
            }
            (ErrorCode::HttpResponseIncomplete, ErrorCode::HttpResponseIncomplete) => {}
            (ErrorCode::HttpResponseHeaderSectionSize(a), ErrorCode::HttpResponseHeaderSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseHeaderSize(a), ErrorCode::HttpResponseHeaderSize(b)) => {
                prop_assert_eq!(a.field_name, b.field_name);
                prop_assert_eq!(a.field_size, b.field_size);
            }
            (ErrorCode::HttpResponseBodySize(a), ErrorCode::HttpResponseBodySize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseTrailerSectionSize(a), ErrorCode::HttpResponseTrailerSectionSize(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseTrailerSize(a), ErrorCode::HttpResponseTrailerSize(b)) => {
                prop_assert_eq!(a.field_name, b.field_name);
                prop_assert_eq!(a.field_size, b.field_size);
            }
            (ErrorCode::HttpResponseTransferCoding(a), ErrorCode::HttpResponseTransferCoding(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseContentCoding(a), ErrorCode::HttpResponseContentCoding(b)) => {
                prop_assert_eq!(a, b);
            }
            (ErrorCode::HttpResponseTimeout, ErrorCode::HttpResponseTimeout) => {}
            (ErrorCode::HttpUpgradeFailed, ErrorCode::HttpUpgradeFailed) => {}
            (ErrorCode::HttpProtocolError, ErrorCode::HttpProtocolError) => {}
            (ErrorCode::LoopDetected, ErrorCode::LoopDetected) => {}
            (ErrorCode::ConfigurationError, ErrorCode::ConfigurationError) => {}
            (ErrorCode::InternalError(a), ErrorCode::InternalError(b)) => {
                prop_assert_eq!(a, b);
            }
            _ => prop_assert!(false)
        }
    }

}

#[test]
fn p2_tcp_stream_error_keeps_its_errno_and_kind_through_the_oplog() {
    use golem_common::model::oplog::types::SerializableTcpStreamError;

    fn replayed(error: StreamError) -> std::io::Error {
        let recorded = record_stream_error(error).unwrap();
        let bytes = desert_rust::serialize_to_byte_vec(&recorded).unwrap();
        let decoded: SerializableTcpStreamError = desert_rust::deserialize(&bytes).unwrap();
        assert_eq!(decoded, recorded);
        match replay_stream_error(decoded) {
            StreamError::LastOperationFailed(error) => error.downcast::<std::io::Error>().unwrap(),
            other => panic!("expected last-operation-failed, got {other:?}"),
        }
    }

    let os = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        std::io::Error::from_raw_os_error(32),
    )));
    assert_eq!(os.raw_os_error(), Some(32));
    assert_eq!(os.kind(), std::io::ErrorKind::BrokenPipe);

    let kind = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        std::io::Error::from(std::io::ErrorKind::ConnectionReset),
    )));
    assert_eq!(kind.raw_os_error(), None);
    assert_eq!(kind.kind(), std::io::ErrorKind::ConnectionReset);

    // The native P2 TCP streams fail with a socket error code, not with an I/O error.
    let native = wasmtime_wasi::p2::bindings::sockets::network::ErrorCode::ConnectionAborted;
    let code = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        native,
    )));
    assert_eq!(code.raw_os_error(), None);
    assert_eq!(code.kind(), std::io::ErrorKind::ConnectionAborted);
    assert_eq!(code.to_string(), native.to_string(), "the message is kept");

    // The reader fails with the Wasmtime sockets error code instead of the P2 one.
    let read = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
        wasmtime_wasi::sockets::ErrorCode::ConnectionReset,
    )));
    assert_eq!(
        wasmtime_wasi::p2::bindings::sockets::network::ErrorCode::from(&read),
        wasmtime_wasi::p2::bindings::sockets::network::ErrorCode::ConnectionReset
    );

    // Every code that a native stream can fail with comes back as the guest's
    // `network-error-code`, which Wasmtime derives from the I/O error.
    {
        use wasmtime_wasi::p2::bindings::sockets::network::ErrorCode;
        for code in [
            ErrorCode::AccessDenied,
            ErrorCode::NotSupported,
            ErrorCode::InvalidArgument,
            ErrorCode::OutOfMemory,
            ErrorCode::Timeout,
            ErrorCode::ConcurrencyConflict,
            ErrorCode::InvalidState,
            ErrorCode::NewSocketLimit,
            ErrorCode::AddressNotBindable,
            ErrorCode::AddressInUse,
            ErrorCode::RemoteUnreachable,
            ErrorCode::ConnectionRefused,
            ErrorCode::ConnectionReset,
            ErrorCode::ConnectionAborted,
            ErrorCode::DatagramTooLarge,
        ] {
            let error = replayed(StreamError::LastOperationFailed(wasmtime::Error::from(
                code,
            )));
            assert_eq!(ErrorCode::from(&error), code, "{code:?} through the oplog");
        }
    }

    let closed = record_stream_error(StreamError::Closed).unwrap();
    assert!(matches!(replay_stream_error(closed), StreamError::Closed));
    assert!(record_stream_error(StreamError::trap("trap")).is_err());
}
