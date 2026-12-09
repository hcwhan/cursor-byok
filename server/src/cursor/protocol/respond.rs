//! Builds bare Cursor unary responses without changing their framing or declared length.

use axum::{
    body::{to_bytes, Body},
    http::{header, HeaderValue, Request, Response},
};
use prost::Message;

use crate::{Error, Result};

pub(crate) async fn consume_body(request: Request<Body>) -> Result<()> {
    to_bytes(request.into_body(), usize::MAX)
        .await
        .map_err(|error| Error::Protocol(format!("cannot read request body: {error}")))?;
    Ok(())
}

pub(crate) fn proto(message: impl Message) -> Result<Response<Body>> {
    Ok(response("application/proto", message.encode_to_vec(), true))
}

pub(crate) fn json(value: serde_json::Value) -> Result<Response<Body>> {
    Ok(response(
        "application/json",
        serde_json::to_vec(&value)?,
        true,
    ))
}

// Catalog callers already own the encoded bytes and historically omit the length header.
pub(crate) fn catalog(body: Vec<u8>) -> Response<Body> {
    response("application/proto", body, false)
}

fn response(content_type: &'static str, body: Vec<u8>, sized: bool) -> Response<Body> {
    let length = body.len();
    let mut response = Response::new(Body::from(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if sized {
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, length.into());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bare_unary_bodies_keep_the_endpoint_specific_headers() {
        let message = crate::cursor::protocol::proto::agent::v1::BidiRequestId {
            request_id: "x".into(),
        };
        let encoded = vec![10, 1, b'x'];
        for (reply, bytes, ty, length) in [
            (
                proto(message).unwrap(),
                encoded.clone(),
                "application/proto",
                Some("3"),
            ),
            (catalog(encoded.clone()), encoded, "application/proto", None),
            (
                json(serde_json::json!({"n":1})).unwrap(),
                br#"{"n":1}"#.to_vec(),
                "application/json",
                Some("7"),
            ),
        ] {
            assert_eq!(reply.status(), 200);
            assert_eq!(reply.headers()[header::CONTENT_TYPE], ty);
            assert_eq!(
                reply
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .map(|v| v.to_str().unwrap()),
                length
            );
            assert_eq!(
                to_bytes(reply.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .as_ref(),
                bytes
            );
        }
    }
}
