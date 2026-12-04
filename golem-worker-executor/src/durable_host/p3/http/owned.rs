// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::*;
use bytes::Bytes;
use http::uri::{Authority, PathAndQuery, Scheme};
use http::{HeaderMap, HeaderValue, Method};
use http_body_util::{BodyExt, combinators::UnsyncBoxBody};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use wasmtime_wasi_http::{FieldMap, RequestOptions, WasiHttpHooks};

pub(super) type TransportHttpRequest = (
    http::Request<UnsyncBoxBody<Bytes, ErrorCode>>,
    Option<RequestOptions>,
);

/// A host-owned request, before conversion into either a guest resource or a transport request.
pub(super) struct OwnedHttpRequest {
    pub(super) method: Method,
    pub(super) scheme: Option<Scheme>,
    pub(super) authority: Option<Authority>,
    pub(super) path_with_query: Option<PathAndQuery>,
    pub(super) headers: FieldMap,
    pub(super) options: Option<Arc<RequestOptions>>,
    pub(super) body: UnsyncBoxBody<Bytes, ErrorCode>,
}

impl OwnedHttpRequest {
    pub(super) fn into_wasi(self) -> wasmtime_wasi_http::p3::Request {
        let (request, _) = wasmtime_wasi_http::p3::Request::new(
            self.method,
            self.scheme,
            self.authority,
            self.path_with_query,
            self.headers,
            self.options,
            self.body,
        );
        request
    }

    pub(super) fn into_http(
        self,
        hooks: &mut dyn WasiHttpHooks,
        field_size_limit: usize,
    ) -> HttpResult<TransportHttpRequest> {
        let Self {
            method,
            scheme,
            authority,
            path_with_query,
            mut headers,
            options,
            body,
        } = self;
        let body = checked_body(body, &headers, hooks, ErrorCode::HttpRequestBodySize)?;
        headers.set_mutable(field_size_limit);
        if hooks.set_host_header() {
            let host =
                HeaderValue::try_from(authority.as_ref().map(Authority::as_str).unwrap_or(""))
                    .map_err(|error| ErrorCode::InternalError(Some(error.to_string())))?;
            headers
                .append_raw(http::header::HOST, host)
                .map_err(HttpError::trap)?;
        }
        let scheme = match scheme {
            None => hooks.default_scheme().ok_or(ErrorCode::HttpProtocolError)?,
            Some(scheme) if hooks.is_supported_scheme(&scheme) => scheme,
            Some(_) => return Err(ErrorCode::HttpProtocolError.into()),
        };
        let mut uri = http::Uri::builder().scheme(scheme);
        if let Some(authority) = authority {
            uri = uri.authority(authority);
        }
        if let Some(path) = path_with_query {
            uri = uri.path_and_query(path);
        }
        let uri = uri.build().map_err(|_| ErrorCode::HttpRequestUriInvalid)?;
        let mut request = http::Request::builder().method(method).uri(uri);
        *request.headers_mut().unwrap() = headers.into();
        let request = request
            .body(body)
            .map_err(|error| ErrorCode::InternalError(Some(error.to_string())))?;
        Ok((request, options.as_deref().copied()))
    }
}

/// The host-body half of WASI HTTP conversion, without a Store or guest stream wiring.
pub(super) fn checked_body(
    body: UnsyncBoxBody<Bytes, ErrorCode>,
    headers: &HeaderMap,
    hooks: &mut dyn WasiHttpHooks,
    size_error: fn(Option<u64>) -> ErrorCode,
) -> HttpResult<UnsyncBoxBody<Bytes, ErrorCode>> {
    let mut values = headers.get_all(http::header::CONTENT_LENGTH).iter();
    let limit = match values.next() {
        None => None,
        Some(value) => {
            let value = value
                .to_str()
                .map_err(|error| ErrorCode::InternalError(Some(error.to_string())))?;
            if values.next().is_some()
                || value.is_empty()
                || !value.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(ErrorCode::InternalError(Some(
                    "invalid content-length header".to_string(),
                ))
                .into());
            }
            Some(value.parse().map_err(|_| {
                ErrorCode::InternalError(Some("invalid content-length header".to_string()))
            })?)
        }
    };
    Ok(CheckedHttpBody {
        body,
        limit,
        sent: 0,
        size_error,
        forbidden: hooks.forbidden_header_filter(),
    }
    .boxed_unsync())
}

struct CheckedHttpBody {
    body: UnsyncBoxBody<Bytes, ErrorCode>,
    limit: Option<u64>,
    sent: u64,
    size_error: fn(Option<u64>) -> ErrorCode,
    forbidden: wasmtime_wasi_http::ForbiddenHeaderFilter,
}

impl http_body::Body for CheckedHttpBody {
    type Data = Bytes;
    type Error = ErrorCode;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, ErrorCode>>> {
        let frame = match std::task::ready!(Pin::new(&mut self.body).poll_frame(cx)) {
            Some(Ok(frame)) => frame,
            Some(Err(error)) => return Poll::Ready(Some(Err(error))),
            None => {
                return Poll::Ready(
                    self.limit
                        .filter(|limit| *limit != self.sent)
                        .map(|_| Err((self.size_error)(Some(self.sent)))),
                );
            }
        };
        match frame.into_data() {
            Ok(bytes) => {
                if let Some(limit) = self.limit {
                    let sent = u64::try_from(bytes.len())
                        .ok()
                        .and_then(|size| self.sent.checked_add(size));
                    let Some(sent) = sent else {
                        return Poll::Ready(Some(Err((self.size_error)(None))));
                    };
                    if sent > limit {
                        return Poll::Ready(Some(Err((self.size_error)(Some(sent)))));
                    }
                    self.sent = sent;
                }
                Poll::Ready(Some(Ok(http_body::Frame::data(bytes))))
            }
            Err(frame) => {
                let mut trailers = match frame.into_trailers() {
                    Ok(trailers) => trailers,
                    Err(frame) => return Poll::Ready(Some(Ok(frame))),
                };
                let names: Vec<_> = trailers
                    .keys()
                    .filter(|name| (self.forbidden)(name))
                    .cloned()
                    .collect();
                for name in names {
                    trailers.remove(name);
                }
                Poll::Ready(Some(Ok(http_body::Frame::trailers(trailers))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.limit.is_none_or(|limit| self.sent == limit) && self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match self.limit {
            Some(limit) => http_body::SizeHint::with_exact(limit.saturating_sub(self.sent)),
            None => self.body.size_hint(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body::{Body, Frame};
    use http_body_util::StreamBody;
    use test_r::test;

    #[test]
    async fn request_body_checks_actual_length_and_preserves_filtered_trailers() {
        for (declared, expected) in [(3, Some(5)), (5, None), (8, Some(5))] {
            let frames = vec![
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Ok(Frame::data(Bytes::from_static(b"de"))),
                Ok(Frame::trailers(HeaderMap::from_iter([
                    (
                        http::header::CONNECTION,
                        HeaderValue::from_static("forbidden"),
                    ),
                    (
                        http::HeaderName::from_static("x-result"),
                        HeaderValue::from_static("tail-17"),
                    ),
                ]))),
            ];
            let headers = HeaderMap::from_iter([(
                http::header::CONTENT_LENGTH,
                HeaderValue::from_str(&declared.to_string()).unwrap(),
            )]);
            let mut body = checked_body(
                StreamBody::new(futures::stream::iter(frames)).boxed_unsync(),
                &headers,
                &mut [],
                ErrorCode::HttpRequestBodySize,
            )
            .unwrap();
            assert_eq!(body.size_hint().exact(), Some(declared));
            assert!(!body.is_end_stream());
            let mut error = None;
            let mut trailers = None;
            while let Some(frame) = body.frame().await {
                match frame {
                    Ok(frame) => {
                        if let Ok(value) = frame.into_trailers() {
                            trailers = Some(value);
                        }
                    }
                    Err(value) => {
                        error = Some(value);
                        break;
                    }
                }
            }
            let actual = error.map(|error| match error {
                ErrorCode::HttpRequestBodySize(Some(count)) => count,
                error => panic!("unexpected body error: {error:?}"),
            });
            assert_eq!(actual, expected);
            if declared >= 5 {
                let trailers = trailers.unwrap();
                assert_eq!(trailers["x-result"], "tail-17");
                assert!(!trailers.contains_key(http::header::CONNECTION));
            }
            if expected.is_none() {
                assert_eq!(body.size_hint().exact(), Some(0));
            }
        }
    }
}
