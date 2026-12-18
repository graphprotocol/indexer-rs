// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Bearer struct from tower-http but exposing the `new()` function
//! to allow creation
//!
//! This code is from *tower-http*

use std::{fmt, marker::PhantomData};

use axum::http::{HeaderValue, Request, Response};
use reqwest::{header, StatusCode};
use tower_http::validate_request::ValidateRequest;

pub struct Bearer<ResBody> {
    header_value: HeaderValue,
    _ty: PhantomData<fn() -> ResBody>,
}

impl<ResBody> Bearer<ResBody> {
    pub fn new(token: &str) -> Self
    where
        ResBody: Default,
    {
        Self {
            header_value: format!("Bearer {token}")
                .parse()
                .expect("token is not a valid header value"),
            _ty: PhantomData,
        }
    }
}

impl<ResBody> Clone for Bearer<ResBody> {
    fn clone(&self) -> Self {
        Self {
            header_value: self.header_value.clone(),
            _ty: PhantomData,
        }
    }
}

impl<ResBody> fmt::Debug for Bearer<ResBody> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bearer")
            .field("header_value", &self.header_value)
            .finish()
    }
}

impl<B, ResBody> ValidateRequest<B> for Bearer<ResBody>
where
    ResBody: Default,
{
    type ResponseBody = ResBody;

    fn validate(&mut self, request: &mut Request<B>) -> Result<(), Response<Self::ResponseBody>> {
        match request.headers().get(header::AUTHORIZATION) {
            Some(actual) if actual == self.header_value => Ok(()),
            _ => {
                let mut res = Response::new(ResBody::default());
                *res.status_mut() = StatusCode::UNAUTHORIZED;
                Err(res)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use reqwest::{header, StatusCode};
    use tower_http::validate_request::ValidateRequest;

    use super::Bearer;

    const TOKEN: &str = "free-query-token";

    fn request_with_authorization(value: Option<&str>) -> Request<Body> {
        let mut request = Request::new(Body::empty());
        if let Some(value) = value {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, value.parse().unwrap());
        }
        request
    }

    #[test]
    fn debug_output_leaves_out_the_token() {
        let bearer = Bearer::<Body>::new(TOKEN);

        let debug = format!("{bearer:?}");

        assert!(!debug.contains(TOKEN), "{debug}");
    }

    #[test]
    fn accepts_the_right_token() {
        let mut bearer = Bearer::<Body>::new(TOKEN);
        let mut request = request_with_authorization(Some(&format!("Bearer {TOKEN}")));

        assert!(bearer.validate(&mut request).is_ok());
    }

    #[test]
    fn refuses_a_wrong_or_missing_token() {
        let mut bearer = Bearer::<Body>::new(TOKEN);
        let longer = format!("Bearer {TOKEN}x");
        let shorter = format!("Bearer {}", &TOKEN[1..]);

        for value in [
            None,
            Some("Bearer wrong-token"),
            Some(&longer),
            Some(&shorter),
            Some(TOKEN),
        ] {
            let mut request = request_with_authorization(value);

            let response = bearer.validate(&mut request).unwrap_err();

            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{value:?}");
        }
    }
}
