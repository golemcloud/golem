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

use wasmtime_wasi::p2::SocketError;
use wasmtime_wasi::p2::bindings::sockets::ip_name_lookup::IpAddress;
use wasmtime_wasi::p2::bindings::sockets::network::{
    ErrorCode as SocketErrorCode, IpSocketAddress,
};
use wasmtime_wasi::p3::bindings::sockets::{
    ip_name_lookup as p3_ip_name_lookup, types as p3_socket_types,
};

use golem_common::model::oplog::types::{
    SerializableIpAddress, SerializableIpAddresses, SerializableP3IpNameLookupError,
    SerializableP3IpSocketAddress, SerializableP3SocketErrorCode, SerializableSocketError,
    SerializableSocketErrorCode, SerializableTcpStreamError, SerializableTcpStreamFailure,
};
use wasmtime_wasi::StreamError;

/// Splits a native socket error into its recorded error code; anything else traps.
pub(crate) fn record_transport_error(
    error: SocketError,
) -> wasmtime::Result<SerializableSocketError> {
    Ok(SerializableSocketError::ErrorCode(record_socket_code(
        error.downcast()?,
    )))
}

pub(crate) fn record_lookup_socket_error(value: SocketError) -> SerializableSocketError {
    match value.downcast() {
        Ok(code) => SerializableSocketError::ErrorCode(record_socket_code(code)),
        Err(err) => SerializableSocketError::Generic(err.to_string()),
    }
}

pub(crate) fn replay_socket_error(value: SerializableSocketError) -> SocketError {
    match value {
        SerializableSocketError::ErrorCode(error_code) => replay_socket_code(error_code).into(),
        SerializableSocketError::Generic(error) => SocketError::trap(wasmtime::Error::msg(error)),
    }
}

/// The recorded form of a P2 TCP stream error. A trap is never recorded, so it is returned.
/// The native P2 TCP streams fail with a socket error code instead of an I/O error: the
/// writer with the P2 `network` error code, the reader with the Wasmtime sockets error code.
/// The code is recorded, so the guest's `network-error-code` gives it live and on replay.
pub(crate) fn record_stream_error(
    error: StreamError,
) -> Result<SerializableTcpStreamError, wasmtime::Error> {
    match error {
        StreamError::Closed => Ok(SerializableTcpStreamError::Closed),
        StreamError::LastOperationFailed(error) => Ok(
            SerializableTcpStreamError::LastOperationFailed(record_stream_failure(&error)),
        ),
        StreamError::Trap(error) => Err(error),
    }
}

pub(crate) fn replay_stream_error(value: SerializableTcpStreamError) -> StreamError {
    match value {
        SerializableTcpStreamError::Closed => StreamError::Closed,
        SerializableTcpStreamError::LastOperationFailed(failure) => {
            StreamError::LastOperationFailed(replay_stream_failure(failure))
        }
    }
}

/// The recorded form of the error of a failed P2 TCP stream operation.
pub(crate) fn record_stream_failure(error: &wasmtime::Error) -> SerializableTcpStreamFailure {
    let io = error.downcast_ref::<std::io::Error>();
    let os_error = io.and_then(std::io::Error::raw_os_error);
    let code = match io {
        Some(_) if os_error.is_some() => None,
        Some(io) => Some(SocketErrorCode::from(io)),
        None => error
            .downcast_ref::<SocketErrorCode>()
            .copied()
            .or_else(|| {
                error
                    .downcast_ref::<wasmtime_wasi::sockets::ErrorCode>()
                    .map(|code| SocketErrorCode::from(*code))
            }),
    };
    SerializableTcpStreamFailure {
        os_error,
        code: code.map(record_socket_code),
        message: error.to_string(),
    }
}

/// The error that a failed P2 TCP stream operation fails with when it is replayed.
pub(crate) fn replay_stream_failure(failure: SerializableTcpStreamFailure) -> wasmtime::Error {
    match (failure.os_error, failure.code) {
        (Some(errno), _) => wasmtime::Error::from(std::io::Error::from_raw_os_error(errno)),
        (None, Some(code)) => {
            wasmtime::Error::from(io_error(replay_socket_code(code), failure.message))
        }
        (None, None) => wasmtime::Error::msg(failure.message),
    }
}

/// An I/O error that gives `code` back as the guest's `network-error-code`. Wasmtime maps an
/// errno before the error kind, and some codes have only an errno that maps to them.
fn io_error(code: SocketErrorCode, message: String) -> std::io::Error {
    use rustix::io::Errno;
    let errno = match code {
        SocketErrorCode::RemoteUnreachable => Some(Errno::HOSTUNREACH),
        SocketErrorCode::NewSocketLimit => Some(Errno::MFILE),
        SocketErrorCode::ConcurrencyConflict => Some(Errno::ALREADY),
        SocketErrorCode::DatagramTooLarge => Some(Errno::MSGSIZE),
        _ => None,
    };
    match errno {
        Some(errno) => std::io::Error::from_raw_os_error(errno.raw_os_error()),
        None => std::io::Error::new(io_error_kind(code), message),
    }
}

/// The I/O error kind that gives `code` back as the guest's `network-error-code`.
fn io_error_kind(code: SocketErrorCode) -> std::io::ErrorKind {
    use std::io::ErrorKind;
    match code {
        SocketErrorCode::AddressInUse => ErrorKind::AddrInUse,
        SocketErrorCode::AddressNotBindable => ErrorKind::AddrNotAvailable,
        SocketErrorCode::ConnectionAborted => ErrorKind::ConnectionAborted,
        SocketErrorCode::ConnectionRefused => ErrorKind::ConnectionRefused,
        SocketErrorCode::ConnectionReset => ErrorKind::ConnectionReset,
        SocketErrorCode::InvalidArgument => ErrorKind::InvalidInput,
        SocketErrorCode::InvalidState => ErrorKind::NotConnected,
        SocketErrorCode::OutOfMemory => ErrorKind::OutOfMemory,
        SocketErrorCode::AccessDenied => ErrorKind::PermissionDenied,
        SocketErrorCode::Timeout => ErrorKind::TimedOut,
        SocketErrorCode::NotSupported => ErrorKind::Unsupported,
        SocketErrorCode::WouldBlock => ErrorKind::WouldBlock,
        _ => ErrorKind::Other,
    }
}

pub(crate) fn record_ip(value: IpAddress) -> SerializableIpAddress {
    match value {
        IpAddress::Ipv4(address) => SerializableIpAddress::IPv4 {
            address: [address.0, address.1, address.2, address.3],
        },
        IpAddress::Ipv6(address) => SerializableIpAddress::IPv6 {
            address: [
                address.0, address.1, address.2, address.3, address.4, address.5, address.6,
                address.7,
            ],
        },
    }
}

#[cfg(test)]
pub(crate) fn replay_ip(value: SerializableIpAddress) -> IpAddress {
    match value {
        SerializableIpAddress::IPv4 { address } => {
            IpAddress::Ipv4((address[0], address[1], address[2], address[3]))
        }
        SerializableIpAddress::IPv6 { address } => IpAddress::Ipv6((
            address[0], address[1], address[2], address[3], address[4], address[5], address[6],
            address[7],
        )),
    }
}

fn record_p3_ip(value: p3_socket_types::IpAddress) -> SerializableIpAddress {
    match value {
        p3_socket_types::IpAddress::Ipv4(address) => SerializableIpAddress::IPv4 {
            address: [address.0, address.1, address.2, address.3],
        },
        p3_socket_types::IpAddress::Ipv6(address) => SerializableIpAddress::IPv6 {
            address: [
                address.0, address.1, address.2, address.3, address.4, address.5, address.6,
                address.7,
            ],
        },
    }
}

fn replay_p3_ip(value: SerializableIpAddress) -> p3_socket_types::IpAddress {
    match value {
        SerializableIpAddress::IPv4 { address } => {
            p3_socket_types::IpAddress::Ipv4((address[0], address[1], address[2], address[3]))
        }
        SerializableIpAddress::IPv6 { address } => p3_socket_types::IpAddress::Ipv6((
            address[0], address[1], address[2], address[3], address[4], address[5], address[6],
            address[7],
        )),
    }
}

pub(crate) fn record_ips(value: Vec<IpAddress>) -> SerializableIpAddresses {
    SerializableIpAddresses(value.into_iter().map(record_ip).collect())
}

#[cfg(test)]
pub(crate) fn replay_ips(value: SerializableIpAddresses) -> Vec<IpAddress> {
    value.0.into_iter().map(replay_ip).collect()
}

pub(crate) fn record_p3_ips(value: Vec<p3_socket_types::IpAddress>) -> SerializableIpAddresses {
    SerializableIpAddresses(value.into_iter().map(record_p3_ip).collect())
}

pub(crate) fn replay_p3_ips(value: SerializableIpAddresses) -> Vec<p3_socket_types::IpAddress> {
    value.0.into_iter().map(replay_p3_ip).collect()
}

pub(crate) fn record_p3_address(
    value: p3_socket_types::IpSocketAddress,
) -> SerializableP3IpSocketAddress {
    match value {
        p3_socket_types::IpSocketAddress::Ipv4(address) => SerializableP3IpSocketAddress {
            address: record_p3_ip(p3_socket_types::IpAddress::Ipv4(address.address)),
            port: address.port,
            flow_info: None,
            scope_id: None,
        },
        p3_socket_types::IpSocketAddress::Ipv6(address) => SerializableP3IpSocketAddress {
            address: record_p3_ip(p3_socket_types::IpAddress::Ipv6(address.address)),
            port: address.port,
            flow_info: Some(address.flow_info),
            scope_id: Some(address.scope_id),
        },
    }
}

pub(crate) fn record_address(value: IpSocketAddress) -> SerializableP3IpSocketAddress {
    record_p3_address(p3_socket_types::IpSocketAddress::from(
        std::net::SocketAddr::from(value),
    ))
}

pub(crate) fn replay_address(value: SerializableP3IpSocketAddress) -> IpSocketAddress {
    std::net::SocketAddr::from(replay_p3_address(value)).into()
}

pub(crate) fn replay_p3_address(
    value: SerializableP3IpSocketAddress,
) -> p3_socket_types::IpSocketAddress {
    match replay_p3_ip(value.address) {
        p3_socket_types::IpAddress::Ipv4(address) => {
            p3_socket_types::IpSocketAddress::Ipv4(p3_socket_types::Ipv4SocketAddress {
                port: value.port,
                address,
            })
        }
        p3_socket_types::IpAddress::Ipv6(address) => {
            p3_socket_types::IpSocketAddress::Ipv6(p3_socket_types::Ipv6SocketAddress {
                port: value.port,
                flow_info: value.flow_info.unwrap_or_default(),
                address,
                scope_id: value.scope_id.unwrap_or_default(),
            })
        }
    }
}

pub(crate) fn record_lookup_error(
    value: p3_ip_name_lookup::ErrorCode,
) -> SerializableP3IpNameLookupError {
    match value {
        p3_ip_name_lookup::ErrorCode::AccessDenied => SerializableP3IpNameLookupError::AccessDenied,
        p3_ip_name_lookup::ErrorCode::InvalidArgument => {
            SerializableP3IpNameLookupError::InvalidArgument
        }
        p3_ip_name_lookup::ErrorCode::NameUnresolvable => {
            SerializableP3IpNameLookupError::NameUnresolvable
        }
        p3_ip_name_lookup::ErrorCode::TemporaryResolverFailure => {
            SerializableP3IpNameLookupError::TemporaryResolverFailure
        }
        p3_ip_name_lookup::ErrorCode::PermanentResolverFailure => {
            SerializableP3IpNameLookupError::PermanentResolverFailure
        }
        p3_ip_name_lookup::ErrorCode::Other(error) => SerializableP3IpNameLookupError::Other(error),
    }
}

pub(crate) fn replay_lookup_error(
    value: SerializableP3IpNameLookupError,
) -> p3_ip_name_lookup::ErrorCode {
    match value {
        SerializableP3IpNameLookupError::AccessDenied => p3_ip_name_lookup::ErrorCode::AccessDenied,
        SerializableP3IpNameLookupError::InvalidArgument => {
            p3_ip_name_lookup::ErrorCode::InvalidArgument
        }
        SerializableP3IpNameLookupError::NameUnresolvable => {
            p3_ip_name_lookup::ErrorCode::NameUnresolvable
        }
        SerializableP3IpNameLookupError::TemporaryResolverFailure => {
            p3_ip_name_lookup::ErrorCode::TemporaryResolverFailure
        }
        SerializableP3IpNameLookupError::PermanentResolverFailure => {
            p3_ip_name_lookup::ErrorCode::PermanentResolverFailure
        }
        SerializableP3IpNameLookupError::Other(error) => p3_ip_name_lookup::ErrorCode::Other(error),
    }
}

pub(crate) fn record_p3_socket_code(
    value: p3_socket_types::ErrorCode,
) -> SerializableP3SocketErrorCode {
    match value {
        p3_socket_types::ErrorCode::AccessDenied => SerializableP3SocketErrorCode::AccessDenied,
        p3_socket_types::ErrorCode::NotSupported => SerializableP3SocketErrorCode::NotSupported,
        p3_socket_types::ErrorCode::InvalidArgument => {
            SerializableP3SocketErrorCode::InvalidArgument
        }
        p3_socket_types::ErrorCode::OutOfMemory => SerializableP3SocketErrorCode::OutOfMemory,
        p3_socket_types::ErrorCode::Timeout => SerializableP3SocketErrorCode::Timeout,
        p3_socket_types::ErrorCode::InvalidState => SerializableP3SocketErrorCode::InvalidState,
        p3_socket_types::ErrorCode::AddressNotBindable => {
            SerializableP3SocketErrorCode::AddressNotBindable
        }
        p3_socket_types::ErrorCode::AddressInUse => SerializableP3SocketErrorCode::AddressInUse,
        p3_socket_types::ErrorCode::RemoteUnreachable => {
            SerializableP3SocketErrorCode::RemoteUnreachable
        }
        p3_socket_types::ErrorCode::ConnectionRefused => {
            SerializableP3SocketErrorCode::ConnectionRefused
        }
        p3_socket_types::ErrorCode::ConnectionBroken => {
            SerializableP3SocketErrorCode::ConnectionBroken
        }
        p3_socket_types::ErrorCode::ConnectionReset => {
            SerializableP3SocketErrorCode::ConnectionReset
        }
        p3_socket_types::ErrorCode::ConnectionAborted => {
            SerializableP3SocketErrorCode::ConnectionAborted
        }
        p3_socket_types::ErrorCode::DatagramTooLarge => {
            SerializableP3SocketErrorCode::DatagramTooLarge
        }
        p3_socket_types::ErrorCode::Other(error) => SerializableP3SocketErrorCode::Other(error),
    }
}

pub(crate) fn replay_p3_socket_code(
    value: SerializableP3SocketErrorCode,
) -> p3_socket_types::ErrorCode {
    match value {
        SerializableP3SocketErrorCode::AccessDenied => p3_socket_types::ErrorCode::AccessDenied,
        SerializableP3SocketErrorCode::NotSupported => p3_socket_types::ErrorCode::NotSupported,
        SerializableP3SocketErrorCode::InvalidArgument => {
            p3_socket_types::ErrorCode::InvalidArgument
        }
        SerializableP3SocketErrorCode::OutOfMemory => p3_socket_types::ErrorCode::OutOfMemory,
        SerializableP3SocketErrorCode::Timeout => p3_socket_types::ErrorCode::Timeout,
        SerializableP3SocketErrorCode::InvalidState => p3_socket_types::ErrorCode::InvalidState,
        SerializableP3SocketErrorCode::AddressNotBindable => {
            p3_socket_types::ErrorCode::AddressNotBindable
        }
        SerializableP3SocketErrorCode::AddressInUse => p3_socket_types::ErrorCode::AddressInUse,
        SerializableP3SocketErrorCode::RemoteUnreachable => {
            p3_socket_types::ErrorCode::RemoteUnreachable
        }
        SerializableP3SocketErrorCode::ConnectionRefused => {
            p3_socket_types::ErrorCode::ConnectionRefused
        }
        SerializableP3SocketErrorCode::ConnectionBroken => {
            p3_socket_types::ErrorCode::ConnectionBroken
        }
        SerializableP3SocketErrorCode::ConnectionReset => {
            p3_socket_types::ErrorCode::ConnectionReset
        }
        SerializableP3SocketErrorCode::ConnectionAborted => {
            p3_socket_types::ErrorCode::ConnectionAborted
        }
        SerializableP3SocketErrorCode::DatagramTooLarge => {
            p3_socket_types::ErrorCode::DatagramTooLarge
        }
        SerializableP3SocketErrorCode::Other(error) => p3_socket_types::ErrorCode::Other(error),
    }
}
pub(crate) fn record_socket_code(code: SocketErrorCode) -> SerializableSocketErrorCode {
    match code {
        SocketErrorCode::Unknown => SerializableSocketErrorCode::Unknown,
        SocketErrorCode::AccessDenied => SerializableSocketErrorCode::AccessDenied,
        SocketErrorCode::NotSupported => SerializableSocketErrorCode::NotSupported,
        SocketErrorCode::InvalidArgument => SerializableSocketErrorCode::InvalidArgument,
        SocketErrorCode::OutOfMemory => SerializableSocketErrorCode::OutOfMemory,
        SocketErrorCode::Timeout => SerializableSocketErrorCode::Timeout,
        SocketErrorCode::ConcurrencyConflict => SerializableSocketErrorCode::ConcurrencyConflict,
        SocketErrorCode::NotInProgress => SerializableSocketErrorCode::NotInProgress,
        SocketErrorCode::WouldBlock => SerializableSocketErrorCode::WouldBlock,
        SocketErrorCode::InvalidState => SerializableSocketErrorCode::InvalidState,
        SocketErrorCode::NewSocketLimit => SerializableSocketErrorCode::NewSocketLimit,
        SocketErrorCode::AddressNotBindable => SerializableSocketErrorCode::AddressNotBindable,
        SocketErrorCode::AddressInUse => SerializableSocketErrorCode::AddressInUse,
        SocketErrorCode::RemoteUnreachable => SerializableSocketErrorCode::RemoteUnreachable,
        SocketErrorCode::ConnectionRefused => SerializableSocketErrorCode::ConnectionRefused,
        SocketErrorCode::ConnectionReset => SerializableSocketErrorCode::ConnectionReset,
        SocketErrorCode::ConnectionAborted => SerializableSocketErrorCode::ConnectionAborted,
        SocketErrorCode::DatagramTooLarge => SerializableSocketErrorCode::DatagramTooLarge,
        SocketErrorCode::NameUnresolvable => SerializableSocketErrorCode::NameUnresolvable,
        SocketErrorCode::TemporaryResolverFailure => {
            SerializableSocketErrorCode::TemporaryResolverFailure
        }
        SocketErrorCode::PermanentResolverFailure => {
            SerializableSocketErrorCode::PermanentResolverFailure
        }
    }
}
pub(crate) fn replay_socket_code(code: SerializableSocketErrorCode) -> SocketErrorCode {
    match code {
        SerializableSocketErrorCode::Unknown => SocketErrorCode::Unknown,
        SerializableSocketErrorCode::AccessDenied => SocketErrorCode::AccessDenied,
        SerializableSocketErrorCode::NotSupported => SocketErrorCode::NotSupported,
        SerializableSocketErrorCode::InvalidArgument => SocketErrorCode::InvalidArgument,
        SerializableSocketErrorCode::OutOfMemory => SocketErrorCode::OutOfMemory,
        SerializableSocketErrorCode::Timeout => SocketErrorCode::Timeout,
        SerializableSocketErrorCode::ConcurrencyConflict => SocketErrorCode::ConcurrencyConflict,
        SerializableSocketErrorCode::NotInProgress => SocketErrorCode::NotInProgress,
        SerializableSocketErrorCode::WouldBlock => SocketErrorCode::WouldBlock,
        SerializableSocketErrorCode::InvalidState => SocketErrorCode::InvalidState,
        SerializableSocketErrorCode::NewSocketLimit => SocketErrorCode::NewSocketLimit,
        SerializableSocketErrorCode::AddressNotBindable => SocketErrorCode::AddressNotBindable,
        SerializableSocketErrorCode::AddressInUse => SocketErrorCode::AddressInUse,
        SerializableSocketErrorCode::RemoteUnreachable => SocketErrorCode::RemoteUnreachable,
        SerializableSocketErrorCode::ConnectionRefused => SocketErrorCode::ConnectionRefused,
        SerializableSocketErrorCode::ConnectionReset => SocketErrorCode::ConnectionReset,
        SerializableSocketErrorCode::ConnectionAborted => SocketErrorCode::ConnectionAborted,
        SerializableSocketErrorCode::DatagramTooLarge => SocketErrorCode::DatagramTooLarge,
        SerializableSocketErrorCode::NameUnresolvable => SocketErrorCode::NameUnresolvable,
        SerializableSocketErrorCode::TemporaryResolverFailure => {
            SocketErrorCode::TemporaryResolverFailure
        }
        SerializableSocketErrorCode::PermanentResolverFailure => {
            SocketErrorCode::PermanentResolverFailure
        }
    }
}
