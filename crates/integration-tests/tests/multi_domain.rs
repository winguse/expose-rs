//! End-to-end integration tests for multi-domain HTTP routing.

use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

/// Spawn a simple HTTP/1.1 server that always replies with `200 OK` and `body`.
async fn start_http_upstream(body: &'static str) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((mut stream, _)) => {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf).await;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
                Err(_) => break,
            }
        }
    });
    addr
}

async fn send_http_request(server_addr: std::net::SocketAddr, host_header: &str) -> Option<String> {
    let mut stream = TcpStream::connect(server_addr).await.ok()?;
    let req = format!(
        "GET /hello HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        host_header
    );
    stream.write_all(req.as_bytes()).await.ok()?;

    let mut resp = Vec::new();
    match timeout(Duration::from_secs(3), stream.read_to_end(&mut resp)).await {
        Ok(Ok(n)) if n > 0 => Some(String::from_utf8_lossy(&resp).into_owned()),
        _ => None,
    }
}

async fn wait_for_http_host(
    server_addr: std::net::SocketAddr,
    host_header: &str,
    expected_body: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "Tunnel for host '{}' did not become ready within 5 s",
                host_header
            );
        }
        if let Some(resp) = send_http_request(server_addr, host_header).await {
            if resp.ends_with(expected_body) {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn test_multi_domain_routes_http_by_host() {
    let upstream_a = start_http_upstream("from-a").await;
    let upstream_b = start_http_upstream("from-b").await;
    let secret = "multi-secret".to_string();

    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig {
            multi_domain: true,
            ..Default::default()
        },
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let tok_a = expose_server::derive_domain_token(&secret, "a.example.com");
    let tok_b = expose_server::derive_domain_token(&secret, "b.example.com");

    let client_a = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com:{}/{}", server_addr.port(), tok_a),
        upstream_a.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));
    let client_b = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://b.example.com:{}/{}", server_addr.port(), tok_b),
        upstream_b.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(server_addr, "a.example.com", "from-a").await;
    wait_for_http_host(server_addr, "b.example.com", "from-b").await;

    // Port suffix and case differences should still match the same domain.
    let resp_a_port = send_http_request(server_addr, "A.Example.COM:8080")
        .await
        .expect("expected response for a.example.com");
    assert!(resp_a_port.ends_with("from-a"));

    let resp_b = send_http_request(server_addr, "b.example.com")
        .await
        .expect("expected response for b.example.com");
    assert!(resp_b.ends_with("from-b"));

    // Unregistered domain must be dropped (no response).
    let resp_c = send_http_request(server_addr, "c.example.com").await;
    assert!(
        resp_c.is_none(),
        "expected unregistered domain to be dropped, got: {:?}",
        resp_c
    );

    server_task.abort();
    client_a.abort();
    client_b.abort();
}

#[tokio::test]
async fn test_multi_domain_drops_non_http_traffic() {
    let upstream_a = start_http_upstream("from-a").await;
    let secret = "multi-non-http".to_string();

    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig {
            multi_domain: true,
            ..Default::default()
        },
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let tok_a = expose_server::derive_domain_token(&secret, "a.example.com");
    let client_a = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com/{}", tok_a),
        upstream_a.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(server_addr, "a.example.com", "from-a").await;

    // Send non-HTTP traffic (SSH banner). Server must drop the connection.
    let mut stream = TcpStream::connect(server_addr).await.unwrap();
    stream.write_all(b"SSH-2.0-OpenSSH_8.9\r\n").await.unwrap();
    let mut buf = [0u8; 64];
    let res = timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("non-HTTP connection should close promptly");
    match res {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!(
            "expected EOF or ConnectionReset for non-HTTP traffic in multi-domain mode, got: {:?}",
            other
        ),
    }

    server_task.abort();
    client_a.abort();
}

#[tokio::test]
async fn test_multi_domain_reconnect_is_isolated_per_domain() {
    let upstream_a1 = start_http_upstream("from-a1").await;
    let upstream_a2 = start_http_upstream("from-a2").await;
    let upstream_b = start_http_upstream("from-b").await;
    let secret = "multi-reconnect".to_string();

    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig {
            multi_domain: true,
            ..Default::default()
        },
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let tok_a = expose_server::derive_domain_token(&secret, "a.example.com");
    let tok_b = expose_server::derive_domain_token(&secret, "b.example.com");

    let client_a1 = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com/{}", tok_a),
        upstream_a1.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));
    let client_b = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://b.example.com/{}", tok_b),
        upstream_b.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(server_addr, "a.example.com", "from-a1").await;
    wait_for_http_host(server_addr, "b.example.com", "from-b").await;

    // Replace a.example.com with a new client pointing to upstream_a2.
    let client_a2 = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com/{}", tok_a),
        upstream_a2.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(server_addr, "a.example.com", "from-a2").await;

    // b.example.com must remain completely unaffected.
    let resp_b = send_http_request(server_addr, "b.example.com")
        .await
        .expect("b.example.com should still be served");
    assert!(resp_b.ends_with("from-b"));

    server_task.abort();
    client_a1.abort();
    client_a2.abort();
    client_b.abort();
}

#[tokio::test]
async fn test_multi_domain_default_off_routes_any_traffic() {
    let upstream = start_http_upstream("from-single").await;
    let secret = "single-default".to_string();

    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    // ServerConfig::default() has multi_domain = false.
    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig::default(),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let client = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com/{}", secret),
        upstream.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(server_addr, "other.example.com", "from-single").await;

    server_task.abort();
    client.abort();
}

#[tokio::test]
async fn test_multi_domain_rejects_master_secret_and_cross_domain_token() {
    let upstream = start_http_upstream("should-not-serve").await;
    let secret = "master-secret".to_string();

    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig {
            multi_domain: true,
            ..Default::default()
        },
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 1. Connecting with raw master secret must NOT register a.example.com.
    let raw_client = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com/{}", secret),
        upstream.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(send_http_request(server_addr, "a.example.com")
        .await
        .is_none());

    // 2. Connecting with b.example.com's token for Host: a.example.com must NOT register a.example.com.
    let tok_b = expose_server::derive_domain_token(&secret, "b.example.com");
    let cross_client = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com/{}", tok_b),
        upstream.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(send_http_request(server_addr, "a.example.com")
        .await
        .is_none());

    server_task.abort();
    raw_client.abort();
    cross_client.abort();
}

#[tokio::test]
async fn test_multi_domain_explicit_expose_domain_in_path() {
    let upstream = start_http_upstream("from-explicit-domain").await;
    let secret = "explicit-secret".to_string();

    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig {
            multi_domain: true,
            ..Default::default()
        },
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Client connects using connect-domain.example.com in Host, but specifies
    // expose-domain.example.com in the WebSocket URL path.
    let tok = expose_server::derive_domain_token(&secret, "expose-domain.example.com");
    let client = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!(
            "ws://connect-domain.example.com:{}/{}/expose-domain.example.com",
            server_addr.port(),
            tok
        ),
        upstream.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(
        server_addr,
        "expose-domain.example.com",
        "from-explicit-domain",
    )
    .await;

    // Requests to connect-domain.example.com must NOT be served by this tunnel.
    assert!(send_http_request(server_addr, "connect-domain.example.com")
        .await
        .is_none());

    server_task.abort();
    client.abort();
}

#[tokio::test]
async fn test_multi_domain_forces_connection_close_for_http_keep_alive() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let saw_close = req.contains("connection: close");
                let body = if saw_close { "saw-close" } else { "no-close" };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let secret = "keepalive-secret".to_string();
    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig {
            multi_domain: true,
            ..Default::default()
        },
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let tok = expose_server::derive_domain_token(&secret, "a.example.com");
    let client = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://a.example.com:{}/{}", server_addr.port(), tok),
        upstream_addr.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(server_addr, "a.example.com", "saw-close").await;

    // Send a request explicitly asking for Connection: keep-alive.
    let mut stream = TcpStream::connect(server_addr).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: a.example.com\r\nConnection: keep-alive\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    timeout(Duration::from_secs(3), stream.read_to_end(&mut resp))
        .await
        .expect("read timed out")
        .expect("read failed");
    let resp_str = String::from_utf8_lossy(&resp).to_ascii_lowercase();
    assert!(resp_str.contains("connection: close"), "got: {resp_str}");
    assert!(resp_str.ends_with("saw-close"), "got: {resp_str}");

    server_task.abort();
    client.abort();
}

/// Binary non-UTF-8 body in the same TCP packet as the HTTP headers (and
/// simulated WAV/multipart upload) must be routed by Host and forwarded losslessly.
#[tokio::test]
async fn test_multi_domain_binary_body_in_single_packet() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;

                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr_str =
                                String::from_utf8_lossy(&req_buf[..end]).to_ascii_lowercase();
                            for line in hdr_str.lines() {
                                if let Some(v) = line.strip_prefix("content-length:") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if req_buf.len() >= end + content_len {
                            break;
                        }
                    }
                }

                let body = header_end
                    .map(|end| req_buf[end..req_buf.len().min(end + content_len)].to_vec())
                    .unwrap_or_default();
                let resp_hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp_hdr.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let secret = "binary-body-secret".to_string();
    let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();

    let server_task = tokio::spawn(expose_server::run_server_with_config(
        server_listener,
        secret.clone(),
        expose_server::ServerConfig {
            multi_domain: true,
            ..Default::default()
        },
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;

    let tok = expose_server::derive_domain_token(&secret, "test.example.com");
    let client = tokio::spawn(expose_client::run_client_once_over_tcp(
        server_addr,
        format!("ws://test.example.com:{}/{}", server_addr.port(), tok),
        upstream_addr.to_string(),
        expose_client::CapacityConfig::default(),
        expose_client::HeartbeatConfig::default(),
    ));

    wait_for_http_host(server_addr, "test.example.com", "").await;

    // Case 1: Minimal reproduction payload (non-UTF-8 bytes in the same packet).
    let binary_body: Vec<u8> = b"\xff\xfe\x80\x81".to_vec();
    let mut payload = format!(
        "POST /health HTTP/1.1\r\nHost: test.example.com\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        binary_body.len()
    )
    .into_bytes();
    payload.extend_from_slice(&binary_body);

    let mut stream = TcpStream::connect(server_addr).await.unwrap();
    stream.write_all(&payload).await.unwrap();
    let mut resp = Vec::new();
    timeout(Duration::from_secs(3), stream.read_to_end(&mut resp))
        .await
        .expect("read timed out")
        .expect("read failed");
    let hdr_end = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert_eq!(&resp[hdr_end..], binary_body.as_slice());

    // Case 2: Simulated multipart/form-data WAV upload with arbitrary non-UTF-8 bytes.
    let mut wav_multipart = Vec::new();
    wav_multipart.extend_from_slice(
        b"--boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\x24\x00\x00\x00WAVEfmt \xff\xfe\x00\x80\x81\x99\r\n--boundary--\r\n",
    );
    let mut mp_payload = format!(
        "POST /upload HTTP/1.1\r\nhost: TEST.EXAMPLE.COM:8080\r\nContent-Length: {}\r\n\r\n",
        wav_multipart.len()
    )
    .into_bytes();
    mp_payload.extend_from_slice(&wav_multipart);

    let mut stream2 = TcpStream::connect(server_addr).await.unwrap();
    stream2.write_all(&mp_payload).await.unwrap();
    let mut resp2 = Vec::new();
    timeout(Duration::from_secs(3), stream2.read_to_end(&mut resp2))
        .await
        .expect("read timed out")
        .expect("read failed");
    let hdr_end2 = resp2.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert_eq!(&resp2[hdr_end2..], wav_multipart.as_slice());

    // Case 3: Split header chunks including splitting `\r\n\r\n` across writes.
    let mut stream3 = TcpStream::connect(server_addr).await.unwrap();
    stream3
        .write_all(b"POST /split HTTP/1.1\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    stream3
        .write_all(b"HOST: test.example.com\r\nContent-Length: 4\r\n\r")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    stream3.write_all(b"\n\xff\xfe\x80\x81").await.unwrap();
    let mut resp3 = Vec::new();
    timeout(Duration::from_secs(3), stream3.read_to_end(&mut resp3))
        .await
        .expect("read timed out")
        .expect("read failed");
    let hdr_end3 = resp3.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert_eq!(&resp3[hdr_end3..], b"\xff\xfe\x80\x81");

    // Case 4: Empty connection closing immediately is safely dropped.
    let empty_stream = TcpStream::connect(server_addr).await.unwrap();
    drop(empty_stream);

    server_task.abort();
    client.abort();
}
