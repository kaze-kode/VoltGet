// SPDX-License-Identifier: AGPL-3.0-only
//! The mock provider, served over a real socket.
//!
//! The Core's own tests use it that way, so it has to work as HTTP and not
//! only as a transport. This checks the wire, not the provider: one hand-made
//! request, one hand-read answer.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_debrid::testing::MockProvider;

/// Everything after the blank line, having read `content-length` bytes.
async fn request(addr: std::net::SocketAddr, head: &str, body: &[u8]) -> (u16, String) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.flush().await.unwrap();

    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let mut chunk = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await.unwrap().unwrap();
        assert!(n > 0, "the server closed before answering");
        buffer.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let length: usize = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
        .map(|v| v.parse().unwrap())
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        let mut chunk = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await.unwrap().unwrap();
        assert!(n > 0, "the body ended early");
        buffer.extend_from_slice(&chunk[..n]);
    }
    (status, String::from_utf8_lossy(&buffer[head_end..head_end + length]).to_string())
}

#[tokio::test]
async fn the_mock_answers_real_http_and_checks_the_token() {
    let mock = MockProvider::new();
    let server = mock.serve().await.unwrap();
    let path = server.base.split_once("://").unwrap().1.split_once('/').unwrap().1;

    let (status, body) = request(
        server.addr,
        &format!(
            "GET /{path}/user HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {}\r\n\r\n",
            server.addr,
            MockProvider::TOKEN
        ),
        b"",
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.contains("\"username\":\"tester\""), "{body}");

    let (status, body) =
        request(server.addr, &format!("GET /{path}/user HTTP/1.1\r\nhost: {}\r\n\r\n", server.addr), b"").await;
    assert_eq!(status, 401, "{body}");
}

#[tokio::test]
async fn a_form_post_reaches_the_mock_with_its_body() {
    let mock = MockProvider::new();
    let server = mock.serve().await.unwrap();
    let path = server.base.split_once("://").unwrap().1.split_once('/').unwrap().1;
    let body = b"link=https%3A%2F%2Fhoster.example%2Ff%2Fabc";
    let (status, answer) = request(
        server.addr,
        &format!(
            "POST /{path}/unrestrict/link HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {}\r\ncontent-type: application/x-www-form-urlencoded\r\ncontent-length: {}\r\n\r\n",
            server.addr,
            MockProvider::TOKEN,
            body.len()
        ),
        body,
    )
    .await;
    assert_eq!(status, 200, "{answer}");
    assert!(answer.contains("payload.bin"), "{answer}");
    assert!(answer.contains("/dl/payload.bin"), "{answer}");
}
