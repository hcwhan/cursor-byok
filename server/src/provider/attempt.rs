//! Sends one Provider HTTP attempt without applying retry policy.

use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

use super::CallRecorder;

#[derive(Debug)]
pub(crate) enum Attempt {
    Response(reqwest::Response),
    Cancelled,
}

pub(crate) async fn send_once<F>(
    label: &str,
    build: F,
    cancellation: &CancellationToken,
    recorder: Option<&CallRecorder>,
) -> Result<Attempt>
where
    F: FnOnce() -> reqwest::RequestBuilder,
{
    let response = tokio::select! {
        _ = cancellation.cancelled() => return Ok(Attempt::Cancelled),
        response = crate::network::send_provider_request(build()) => response,
    }?;
    if let Some(recorder) = recorder {
        recorder
            .response_headers(response.status().as_u16())
            .await?;
    }
    if response.status().is_success() {
        return Ok(Attempt::Response(response));
    }
    let status = response.status();
    let body = tokio::select! {
        _ = cancellation.cancelled() => return Ok(Attempt::Cancelled),
        body = crate::network::upstream_error_body(response) => body,
    }?;
    Err(Error::Provider(format!("{label} {status}: {}", body.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ErrorTextRedactor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn server(response: &[u8]) -> String {
        let response = response.to_vec();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await;
            socket.write_all(&response).await.unwrap();
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn non_success_status_is_one_failed_attempt() {
        let url =
            server(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\ndown").await;
        let client = reqwest::Client::new();
        let error = send_once("test", || client.get(&url), &CancellationToken::new(), None)
            .await
            .unwrap_err();
        let error =
            super::super::router::redact_provider_error(error, &ErrorTextRedactor::default());
        assert!(
            matches!(error, Error::ProviderRedacted { message, .. } if message.contains("503") && message.contains("down"))
        );
    }

    #[tokio::test]
    async fn upstream_error_is_bounded_and_never_echoes_request_credentials() {
        let body = format!(
            "request rejected nonstandard-credential header-credential Bearer unknown-token sk-unknown-key {} tail",
            "界".repeat(800)
        );
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let url = server(response.as_bytes()).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let redactor = ErrorTextRedactor::from_values(
            ["Bearer nonstandard-credential", "header-credential"]
                .into_iter()
                .map(str::to_owned),
        );
        let error = send_once(
            "test",
            || {
                client
                    .get(&url)
                    .bearer_auth("nonstandard-credential")
                    .header("x-service-token", "header-credential")
            },
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
        let Error::ProviderRedacted { message, .. } =
            super::super::router::redact_provider_error(error, &redactor)
        else {
            panic!("expected an upstream HTTP error")
        };
        let (_, body) = message.split_once(": ").unwrap();
        assert!(body.starts_with("request rejected"));
        assert!(body.len() <= 2048 && !body.ends_with('\u{fffd}'));
        for secret in [
            "nonstandard-credential",
            "header-credential",
            "unknown-token",
            "sk-unknown-key",
            "tail",
        ] {
            assert!(!body.contains(secret), "leaked {secret}");
        }
    }

    #[tokio::test]
    async fn truncated_error_body_redacts_custom_header_prefix_at_the_cutoff() {
        let secret = "boundary-custom-secret";
        let body = format!("{}{}", "x".repeat(2044), secret);
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let url = server(response.as_bytes()).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let redactor = ErrorTextRedactor::from_values([secret.to_owned()]);
        let error = send_once("test", || client.get(&url), &CancellationToken::new(), None)
            .await
            .unwrap_err();
        let Error::ProviderRedacted { message, .. } =
            super::super::router::redact_provider_error(error, &redactor)
        else {
            panic!("expected an upstream HTTP error")
        };
        let (_, body) = message.split_once(": ").unwrap();
        assert!(body.len() <= 2048);
        assert!(!body.contains("boun"), "{body}");
    }

    #[tokio::test]
    async fn short_credentials_keep_http_retry_and_compaction_policy() {
        let redactor = ErrorTextRedactor::from_values(["ollama".to_owned()]);
        for (status, body, retryable, retry_with_compaction) in [
            (
                "429 Too Many Requests",
                r#"{"error":{"code":"insufficient_quota"}}"#,
                false,
                false,
            ),
            (
                "400 Bad Request",
                r#"{"error":{"message":"context_length_exceeded"}}"#,
                false,
                true,
            ),
            (
                "400 Bad Request",
                r#"{"error":{"message":"invalid request"}}"#,
                false,
                false,
            ),
            ("503 Service Unavailable", "down", true, false),
        ] {
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let url = server(response.as_bytes()).await;
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let error = send_once("test", || client.get(&url), &CancellationToken::new(), None)
                .await
                .unwrap_err();
            let Error::ProviderRedacted {
                message,
                retryable: actual_retryable,
                retry_with_compaction: actual_compaction,
            } = super::super::router::redact_provider_error(error, &redactor)
            else {
                panic!("expected a classified provider error")
            };
            assert_eq!(message, "[redacted]", "{status}: {body}");
            assert_eq!(actual_retryable, retryable, "{status}: {body}");
            assert_eq!(actual_compaction, retry_with_compaction, "{status}: {body}");
        }
    }

    #[tokio::test]
    async fn response_body_transport_failure_is_one_failed_attempt() {
        let url =
            server(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\n\r\nshort").await;
        let client = reqwest::Client::new();
        let error = send_once("test", || client.get(&url), &CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Http(_)));
    }

    #[tokio::test]
    async fn request_transport_failure_is_one_failed_attempt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://{address}");
        // Loopback must bypass any system proxy: with one configured, reqwest
        // routes the request through it and the failure arrives as a proxy
        // response instead of a transport error.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let error = send_once("test", || client.get(&url), &CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Http(_)));
    }
}
