//! Process-level end-to-end tests for expose-rs.
//!
//! Unlike `e2e.rs` (which drives the library entry points in-process), these
//! tests spawn the real `expose-server` and `expose-client` **binaries** as
//! separate OS processes and verify that the full tunnel works end to end —
//! the closest thing to how the tools are actually deployed and used.
//!
//! Each test spins up:
//!  1. A simple TCP echo server (the "upstream" / downstream service).
//!  2. The `expose-server` binary on an OS-assigned port.
//!  3. The `expose-client` binary pointing the server at the echo upstream.
//!
//! Then it connects raw TCP to the server and verifies data flows through the
//! tunnel.

use std::{
    net::{SocketAddr, TcpListener as StdTcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const SECRET: &str = "process-e2e-secret";

// ── Binary discovery ─────────────────────────────────────────────────────────

/// Absolute path of the workspace root (parent of `crates/integration-tests`).
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/ dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Locate a built binary.  Prefers `CARGO_BIN_EXE_<name>` (set when running the
/// tests of the package that owns the binary), then the standard build output
/// directory.
fn binary_path(name: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(format!("CARGO_BIN_EXE_{name}")) {
        return PathBuf::from(path);
    }
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"));
    target_dir.join("debug").join(name)
}

/// Ensure both binaries exist, building them if they don't (e.g. when the test
/// is run without a prior `cargo build`).
fn ensure_binaries() -> (PathBuf, PathBuf) {
    let server = binary_path("expose-server");
    let client = binary_path("expose-client");
    if server.is_file() && client.is_file() {
        return (server, client);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .current_dir(workspace_root())
        .args(["build", "--workspace", "--bins"])
        .status()
        .expect("failed to invoke cargo build");
    assert!(status.success(), "cargo build --workspace --bins failed");
    assert!(server.is_file(), "expose-server not found at {server:?}");
    assert!(client.is_file(), "expose-client not found at {client:?}");
    (server, client)
}

// ── Process management ────────────────────────────────────────────────────────

/// A spawned binary that is killed when the handle is dropped.
struct Process {
    child: Child,
}

impl Process {
    fn spawn(bin: &Path, args: &[&str]) -> Self {
        let child = Command::new(bin)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {}: {e}", bin.display()));
        Process { child }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Reserve an OS-assigned port (then release it) for the server process to bind.
fn free_port() -> u16 {
    let listener = StdTcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.local_addr().unwrap().port()
}

/// Spawn a simple TCP echo server.  Returns its bound address.
async fn start_echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(async move {
                        let (mut rx, mut tx) = stream.into_split();
                        tokio::io::copy(&mut rx, &mut tx).await.ok();
                    });
                }
                Err(_) => break,
            }
        }
    });
    addr
}

/// Poll until a full echo round-trip through the tunnel succeeds, or panic
/// after a timeout.  This ensures both binaries are up and the WebSocket
/// handshake is complete before the real test starts.
async fn wait_until_tunnel_ready(server_addr: SocketAddr) {
    let probe = b"probe";
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

    loop {
        if tokio::time::Instant::now() >= deadline {
            panic!("Tunnel did not become ready within 10 s");
        }

        if let Ok(Ok(mut stream)) =
            timeout(Duration::from_millis(100), TcpStream::connect(server_addr)).await
        {
            let _ = stream.write_all(probe).await;
            let mut buf = [0u8; 5];
            if timeout(Duration::from_millis(200), stream.read_exact(&mut buf))
                .await
                .map(|r| r.is_ok())
                .unwrap_or(false)
                && &buf == probe
            {
                return;
            }
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Spawn both binaries for the given upstream.  `client_first` starts the
/// client before the server (it must retry until the server comes up).
/// Returns the server address and the two process handles (killed on drop).
async fn start_tunnel(upstream: SocketAddr, client_first: bool) -> (SocketAddr, Process, Process) {
    let (server_bin, client_bin) = tokio::task::spawn_blocking(ensure_binaries)
        .await
        .expect("binary discovery panicked");

    let server_port = free_port();
    let server_addr: SocketAddr = format!("127.0.0.1:{server_port}").parse().unwrap();

    let server_args: Vec<String> = vec![
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        server_port.to_string(),
        "--secret-token".into(),
        SECRET.into(),
        "--heartbeat-interval".into(),
        "0".into(),
    ];
    let server_args: Vec<&str> = server_args.iter().map(String::as_str).collect();

    let client_args: Vec<String> = vec![
        "--server".into(),
        format!("ws://{}/{}", server_addr, SECRET),
        "--upstream".into(),
        upstream.to_string(),
        "--heartbeat-interval".into(),
        "0".into(),
    ];
    let client_args: Vec<&str> = client_args.iter().map(String::as_str).collect();

    let (server_proc, client_proc) = if client_first {
        let client_proc = Process::spawn(&client_bin, &client_args);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let server_proc = Process::spawn(&server_bin, &server_args);
        (server_proc, client_proc)
    } else {
        let server_proc = Process::spawn(&server_bin, &server_args);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let client_proc = Process::spawn(&client_bin, &client_args);
        (server_proc, client_proc)
    };

    wait_until_tunnel_ready(server_addr).await;
    (server_addr, server_proc, client_proc)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

/// A single TCP connection sends a short message and receives the echo back
/// through the spawned server + client processes.
#[tokio::test]
async fn process_basic_echo() {
    let upstream = start_echo_server().await;
    let (server_addr, _server_proc, _client_proc) = start_tunnel(upstream, false).await;

    let mut stream = TcpStream::connect(server_addr).await.unwrap();
    let payload = b"hello from process-level test";
    stream.write_all(payload).await.unwrap();

    let mut buf = vec![0u8; payload.len()];
    timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
        .await
        .expect("read timed out")
        .expect("read failed");

    assert_eq!(buf, payload);
}

/// Several concurrent connections all flow through the same spawned tunnel.
#[tokio::test]
async fn process_concurrent_connections() {
    let upstream = start_echo_server().await;
    let (server_addr, _server_proc, _client_proc) = start_tunnel(upstream, false).await;

    const N: usize = 8;
    let mut handles = Vec::with_capacity(N);

    for i in 0..N {
        let addr = server_addr;
        handles.push(tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let payload = format!("proc-conn-{i}");
            stream.write_all(payload.as_bytes()).await.unwrap();

            let mut buf = vec![0u8; payload.len()];
            timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
                .await
                .expect("read timed out")
                .expect("read failed");

            assert_eq!(buf, payload.as_bytes());
        }));
    }

    for h in handles {
        h.await.expect("concurrent connection task panicked");
    }
}

/// Sends data larger than a single TCP segment to exercise multi-chunk
/// forwarding through the spawned processes.
#[tokio::test]
async fn process_large_data() {
    let upstream = start_echo_server().await;
    let (server_addr, _server_proc, _client_proc) = start_tunnel(upstream, false).await;

    // 512 KiB of data.  251 is prime, so the byte pattern does not repeat on
    // power-of-two boundaries — useful for catching alignment-related bugs.
    let payload: Vec<u8> = (0u32..).map(|i| (i % 251) as u8).take(512 * 1024).collect();

    let mut stream = TcpStream::connect(server_addr).await.unwrap();
    stream.write_all(&payload).await.unwrap();

    let mut received = vec![0u8; payload.len()];
    timeout(Duration::from_secs(15), stream.read_exact(&mut received))
        .await
        .expect("read timed out")
        .expect("read failed");

    assert_eq!(received, payload);
}

/// The client binary starts before the server binary exists.  The client's
/// reconnect loop must keep retrying until the server comes up, after which
/// the tunnel must work.
#[tokio::test]
async fn process_client_starts_before_server() {
    let upstream = start_echo_server().await;
    let (server_addr, _server_proc, _client_proc) = start_tunnel(upstream, true).await;

    let mut stream = TcpStream::connect(server_addr).await.unwrap();
    let payload = b"client-first";
    stream.write_all(payload).await.unwrap();

    let mut buf = vec![0u8; payload.len()];
    timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
        .await
        .expect("read timed out")
        .expect("read failed");

    assert_eq!(buf, payload);
}

/// A single `expose-client` process exposes two different upstreams to two
/// different domains via `ws://<connect>/<token>/<expose-domain>` against
/// `expose-server --multi-domain`.
#[tokio::test]
async fn process_multi_domain_multiple_upstreams() {
    async fn start_http_upstream(body: &'static str) -> SocketAddr {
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

    async fn send_http(server_addr: SocketAddr, host: &str) -> Option<String> {
        let mut stream = TcpStream::connect(server_addr).await.ok()?;
        let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut resp = Vec::new();
        match timeout(Duration::from_secs(2), stream.read_to_end(&mut resp)).await {
            Ok(Ok(n)) if n > 0 => Some(String::from_utf8_lossy(&resp).into_owned()),
            _ => None,
        }
    }

    let (server_bin, client_bin) = ensure_binaries();
    let upstream_a = start_http_upstream("upstream-a").await;
    let upstream_b = start_http_upstream("upstream-b").await;

    // Reserve a free port for expose-server.
    let port_str = {
        let l = StdTcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port().to_string()
    };
    let server_addr: SocketAddr = format!("127.0.0.1:{port_str}").parse().unwrap();

    let _server_proc = Process::spawn(
        &server_bin,
        &[
            "--host",
            "127.0.0.1",
            "--port",
            &port_str,
            "--secret-token",
            SECRET,
            "--multi-domain",
        ],
    );

    let tok_a = expose_server::derive_domain_token(SECRET, "a.example.com");
    let tok_b = expose_server::derive_domain_token(SECRET, "b.example.com");
    let ws_a = format!("ws://{server_addr}/{tok_a}/a.example.com");
    let ws_b = format!("ws://{server_addr}/{tok_b}/b.example.com");
    let up_a = upstream_a.to_string();
    let up_b = upstream_b.to_string();

    let _client_proc = Process::spawn(
        &client_bin,
        &[
            "--server",
            &ws_a,
            "--upstream",
            &up_a,
            "--server",
            &ws_b,
            "--upstream",
            &up_b,
        ],
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= deadline {
            panic!("Multi-upstream client tunnels did not become ready within 5 s");
        }
        let ok_a = send_http(server_addr, "a.example.com")
            .await
            .is_some_and(|r| r.ends_with("upstream-a"));
        let ok_b = send_http(server_addr, "b.example.com")
            .await
            .is_some_and(|r| r.ends_with("upstream-b"));
        if ok_a && ok_b {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(send_http(server_addr, "c.example.com").await.is_none());
}
