// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Turns failures in the DIPs middleware into gRPC error responses. Tonic needs its routed
//! service never to fail (`Error = Infallible`), so a wrapper outside the load shedding, timeout
//! and buffer answers their errors with a status, as does the per-IP limit's refusal handler.

use std::{
    convert::Infallible,
    future::Future,
    marker::PhantomData,
    pin::Pin,
    task::{Context, Poll},
};

use axum::http::{Request, Response};
use pin_project::pin_project;
use tonic::Status;
use tower::{load_shed::error::Overloaded, BoxError, Layer, Service};
use tower_governor::errors::GovernorError;

use crate::metrics::DIPS_REQUESTS_REFUSED;

#[derive(Clone, Copy, Debug, Default)]
pub struct GrpcErrorToResponseLayer;

impl<S> Layer<S> for GrpcErrorToResponseLayer {
    type Service = GrpcErrorToResponse<S>;

    fn layer(&self, inner: S) -> Self::Service {
        GrpcErrorToResponse { inner }
    }
}

#[derive(Clone, Debug)]
pub struct GrpcErrorToResponse<S> {
    inner: S,
}

impl<S, ReqBody, RespBody> Service<Request<ReqBody>> for GrpcErrorToResponse<S>
where
    S: Service<Request<ReqBody>, Response = Response<RespBody>>,
    S::Error: Into<BoxError>,
    RespBody: Default,
{
    type Response = Response<RespBody>;
    type Error = Infallible;
    type Future = GrpcErrorToResponseFuture<S::Future, RespBody>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.inner.poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            // The inner layers report errors through the response future, not readiness. If
            // readiness does fail, log it and report ready: the next `call` returns an error,
            // which is then mapped to a status.
            Poll::Ready(Err(e)) => {
                let boxed: BoxError = e.into();
                tracing::error!(
                    error = %boxed,
                    "DIPs middleware poll_ready returned an error; reporting ready and deferring to call"
                );
                Poll::Ready(Ok(()))
            }
        }
    }

    fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
        GrpcErrorToResponseFuture {
            inner: self.inner.call(req),
            _body: PhantomData,
        }
    }
}

#[pin_project]
pub struct GrpcErrorToResponseFuture<F, B> {
    #[pin]
    inner: F,
    _body: PhantomData<B>,
}

impl<F, E, B> Future for GrpcErrorToResponseFuture<F, B>
where
    F: Future<Output = Result<Response<B>, E>>,
    E: Into<BoxError>,
    B: Default,
{
    type Output = Result<Response<B>, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.inner.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(resp)) => Poll::Ready(Ok(resp)),
            Poll::Ready(Err(e)) => {
                let boxed: BoxError = e.into();
                let status = classify(&*boxed);
                if caused_by::<Overloaded>(&*boxed) {
                    // Expected under load, so counted rather than logged as a warning.
                    DIPS_REQUESTS_REFUSED.with_label_values(&["global"]).inc();
                    tracing::debug!("DIPs request refused at the global request limit");
                } else {
                    tracing::warn!(
                        error = %boxed,
                        code = ?status.code(),
                        "DIPs middleware mapped inner error to gRPC status"
                    );
                }
                Poll::Ready(Ok(status.into_http()))
            }
        }
    }
}

/// Walks the error chain for known middleware failures and maps each to the closest gRPC status
/// code. Anything else becomes `Internal`, as tonic does for unhandled service failures.
fn classify(e: &(dyn std::error::Error + 'static)) -> Status {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = current {
        if err
            .downcast_ref::<tower::timeout::error::Elapsed>()
            .is_some()
        {
            return Status::deadline_exceeded("request exceeded the DIPs handler timeout");
        }
        if err.downcast_ref::<Overloaded>().is_some() {
            return Status::resource_exhausted(
                "DIPs server is at its overall request limit, retry shortly",
            );
        }
        if err.downcast_ref::<tower::buffer::error::Closed>().is_some() {
            return Status::unavailable("DIPs handler queue closed");
        }
        current = err.source();
    }
    Status::internal("DIPs handler internal error")
}

/// Answers a request the DIPs per-IP limit refused with a gRPC status, which gRPC clients can
/// read, instead of the limiter's default plain HTTP 429.
pub(crate) fn per_ip_refusal(error: GovernorError) -> Response<axum::body::Body> {
    let status = match error {
        // The limiter's wait is in whole seconds rounded down, always 0 at the DIPs per-IP pace,
        // so it is left out rather than tell the caller to retry in 0 seconds.
        GovernorError::TooManyRequests { .. } => {
            DIPS_REQUESTS_REFUSED.with_label_values(&["per_ip"]).inc();
            tracing::debug!("DIPs request refused at its caller's per-IP limit");
            Status::resource_exhausted("per-IP rate limit exceeded, retry shortly")
        }
        GovernorError::UnableToExtractKey => {
            tracing::warn!("DIPs request refused: its caller's IP address could not be read");
            Status::internal("could not read the caller's address")
        }
        GovernorError::Other { code, msg, .. } => {
            tracing::warn!(%code, ?msg, "DIPs per-IP limit failed on a request");
            Status::internal("DIPs per-IP limit failed")
        }
    };
    status.into_http()
}

/// Whether an error of type `T` is anywhere in the error's chain of causes.
fn caused_by<T: std::error::Error + 'static>(e: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(e), |err| err.source()).any(|err| err.is::<T>())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderMap;
    use tonic::Code;

    use super::*;

    /// The limiter rounds its wait down to whole seconds, which is 0 at the DIPs per-IP pace, so
    /// the answer must not tell the caller to retry in 0 seconds.
    #[test]
    fn test_per_ip_refusal_does_not_promise_a_wait_of_0_seconds() {
        // Arrange
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", 0.into());
        let error = GovernorError::TooManyRequests {
            wait_time: 0,
            headers: Some(headers),
        };

        // Act
        let response = per_ip_refusal(error);

        // Assert
        let status = Status::from_header_map(response.headers()).expect("a gRPC status");
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert!(
            !status.message().contains("0 s"),
            "got: {}",
            status.message()
        );
        assert!(response.headers().get("retry-after").is_none());
    }
}
