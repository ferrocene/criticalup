// SPDX-FileCopyrightText: The Ferrocene Developers
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::str::FromStr;

use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum_extra::headers::{ETag, IfNoneMatch};
use axum_extra::TypedHeader;
use http_body_util::BodyExt;
use md5::{Digest, Md5};

pub(crate) async fn process_if_none_match(
    if_none_match: Option<TypedHeader<IfNoneMatch>>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return next.run(request).await;
    }

    let raw_response = next.run(request).await;
    if raw_response.status() != StatusCode::OK {
        return raw_response;
    }

    let Some(if_none_match) = if_none_match else {
        return raw_response;
    };

    let (parts, body) = raw_response.into_parts();

    let current_data = body.collect().await.unwrap().to_bytes();
    let current_md5 = Md5::digest(&current_data)
        .iter()
        .map(|v| format!("{:02x}", v))
        .collect::<String>();
    let etag = ETag::from_str(&format!(r#""{current_md5}""#)).unwrap();

    // `IfNoneMatch::precondition_passes` does not behave how you might think.
    // ```
    // let aaa_etag = headers::ETag::from_str(r#""aaa""#).unwrap();
    // let bbb_etag = headers::ETag::from_str(r#""bbb""#).unwrap();
    // let aaa_if_none_match = IfNoneMatch::from(aaa_etag.clone());
    // println!("{aaa_if_none_match:?}");
    // println!("{aaa_etag:?}");
    // println!("{bbb_etag:?}");
    // assert!(aaa_if_none_match.precondition_passes(&bbb_etag));
    // assert!(!aaa_if_none_match.precondition_passes(&aaa_etag));
    // ```
    if !if_none_match.precondition_passes(&etag) {
        axum::http::StatusCode::NOT_MODIFIED.into_response()
    } else {
        Response::from_parts(parts, current_data.into())
    }
}
