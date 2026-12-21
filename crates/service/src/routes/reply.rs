// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Reads a reply from graph-node or a subgraph endpoint, refusing one over a size limit before
//! it is held in memory whole.

#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    #[error("Reply is larger than the {0} bytes allowed by service.max_response_body_size")]
    TooLarge(usize),
    #[error("Failed to read reply: {0}")]
    Read(#[from] reqwest::Error),
}

pub async fn read_reply(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ReplyError> {
    let expected_length = response.content_length().unwrap_or(0);
    if expected_length > limit as u64 {
        return Err(ReplyError::TooLarge(limit));
    }
    let mut body = Vec::with_capacity(expected_length as usize);
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(ReplyError::TooLarge(limit));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub async fn read_reply_text(
    response: reqwest::Response,
    limit: usize,
) -> Result<String, ReplyError> {
    let body = read_reply(response, limit).await?;
    // Invalid UTF-8 is replaced rather than refused, as reqwest's `text()` does.
    Ok(String::from_utf8(body)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}
