use data_encoding::HEXLOWER;
use expose_common::{
    acquire_permit, apply_flow_ack, semaphore_for_limit, Frame, ACK_BATCH_SIZE, FRAME_ACK,
    FRAME_CLOSE, FRAME_DATA, FRAME_WRITE_ERROR,
};
pub use expose_common::{
    CapacityConfig, HeartbeatConfig, DEFAULT_HEARTBEAT_INTERVAL_SECS, DEFAULT_HEARTBEAT_MAX_MISSED,
    DEFAULT_MAX_PENDING_MESSAGES_PER_CONNECTION,
};
use futures_util::{SinkExt, StreamExt};
use ring::hmac;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch, Mutex},
};
use tokio_tungstenite::{
    accept_async, accept_hdr_async,
    tungstenite::{
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        Message,
    },
};
use tracing::{error, info, warn};

// ── Server configuration ─────────────────────────────────────────────────────

/// Configuration for `expose-server`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ServerConfig {
    pub capacity: CapacityConfig,
    pub heartbeat: HeartbeatConfig,
    /// When true, multiple tunnel clients may connect simultaneously (keyed by
    /// the WebSocket `Host` header), and incoming HTTP traffic is routed by its
    /// `Host` header to the matching tunnel. Non-HTTP traffic is dropped.
    pub multi_domain: bool,
}

// ── Tunnel state ─────────────────────────────────────────────────────────────

const DEFAULT_DOMAIN_KEY: &str = "";

type ConnMap = Arc<Mutex<HashMap<u32, ConnEntry>>>;

/// Holds an active tunnel's sender, connection map, and monotone session ID.
///
/// The session counter is incremented each time a new tunnel WebSocket connects.
/// Cleanup code checks that the session hasn't advanced before removing the
/// slot, preventing a race where stale cleanup from an old tunnel clobbers
/// the newly-registered slot of a replacement tunnel.
struct TunnelSlot {
    session: u64,
    tx: mpsc::UnboundedSender<Message>,
    conn_map: ConnMap,
}

#[derive(Default)]
struct TunnelRegistry {
    next_session: u64,
    slots: HashMap<String, TunnelSlot>,
}

struct AppState {
    tunnels: Mutex<TunnelRegistry>,
    next_id: AtomicU32,
    secret_token: String,
    config: CapacityConfig,
    heartbeat_config: HeartbeatConfig,
    multi_domain: bool,
}

struct ConnEntry {
    tx: mpsc::UnboundedSender<ProxyMsg>,
    remote_closed: bool,
    /// Visitor → tunnel: credits until the client ACKs after writing to upstream.
    inflight_to_tunnel: Option<Arc<tokio::sync::Semaphore>>,
    /// Signal sent to the local reader when a FRAME_WRITE_ERROR is received from
    /// the peer.  The reader selects on this to stop gracefully without abort.
    peer_write_error: watch::Sender<bool>,
}

enum ProxyMsg {
    Data(Vec<u8>),
    Close,
}

impl AppState {
    fn new(secret_token: String, server_config: ServerConfig) -> Self {
        AppState {
            tunnels: Mutex::new(TunnelRegistry::default()),
            next_id: AtomicU32::new(1),
            secret_token,
            config: server_config.capacity,
            heartbeat_config: server_config.heartbeat,
            multi_domain: server_config.multi_domain,
        }
    }

    fn next_conn_id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

/// Derive the domain-scoped tunnel token for `domain` using `secret_token`
/// as the HMAC-SHA256 key.
///
/// The domain is normalized (lowercased, port stripped) before hashing, and
/// the resulting MAC is encoded as 64 lowercase hexadecimal characters.
pub fn derive_domain_token(secret_token: &str, domain: &str) -> String {
    let normalized = normalize_host(domain).unwrap_or_else(|| domain.trim().to_ascii_lowercase());
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret_token.as_bytes());
    let tag = hmac::sign(&key, normalized.as_bytes());
    HEXLOWER.encode(tag.as_ref())
}

/// Verify a client-provided token against the expected HMAC-SHA256 token for
/// `domain` using constant-time equality.
pub fn verify_domain_token(secret_token: &str, domain: &str, provided_token: &str) -> bool {
    let expected = derive_domain_token(secret_token, domain);
    expected.as_bytes().ct_eq(provided_token.as_bytes()).into()
}
/// Run the expose-rs server on an already-bound listener.
pub async fn run_server(listener: TcpListener, secret_token: String) {
    run_server_with_config(listener, secret_token, ServerConfig::default()).await;
}

pub async fn run_server_with_channel_config(
    listener: TcpListener,
    secret_token: String,
    config: CapacityConfig,
    heartbeat_config: HeartbeatConfig,
) {
    run_server_with_config(
        listener,
        secret_token,
        ServerConfig {
            capacity: config,
            heartbeat: heartbeat_config,
            multi_domain: false,
        },
    )
    .await;
}

/// Run the expose-rs server with full `ServerConfig` options.
pub async fn run_server_with_config(
    listener: TcpListener,
    secret_token: String,
    server_config: ServerConfig,
) {
    let addr = listener
        .local_addr()
        .unwrap_or_else(|_| "?".parse().unwrap());
    let tunnel_prefix = format!("GET /{} ", secret_token);
    let state = Arc::new(AppState::new(secret_token, server_config));

    info!(
        "expose-server listening on {} (multi_domain={})",
        addr, server_config.multi_domain
    );

    loop {
        match listener.accept().await {
            Ok((stream, peer_addr)) => {
                info!("New connection from {}", peer_addr);
                let state = Arc::clone(&state);
                let tunnel_prefix = tunnel_prefix.clone();
                tokio::spawn(async move {
                    handle_connection(stream, state, &tunnel_prefix).await;
                });
            }
            Err(e) => error!("Accept error: {}", e),
        }
    }
}

async fn handle_connection(stream: TcpStream, state: Arc<AppState>, tunnel_prefix: &str) {
    if !state.multi_domain {
        let mut buf = [0u8; 512];
        let n = match stream.peek(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                error!("Peek error: {}", e);
                return;
            }
        };

        let is_tunnel = std::str::from_utf8(&buf[..n])
            .map(|s| s.starts_with(tunnel_prefix))
            .unwrap_or(false);

        if is_tunnel {
            handle_tunnel(stream, state).await;
        } else {
            handle_proxy_with_host(stream, state, None).await;
        }
        return;
    }

    let Some(req) = peek_http_request(&stream).await else {
        warn!("Could not extract HTTP request in multi-domain mode; dropping connection");
        return;
    };

    let is_tunnel = req.method == "GET"
        && req.is_websocket_upgrade
        && parse_tunnel_target(&req.path, &req.host)
            .is_some_and(|(tok, domain)| verify_domain_token(&state.secret_token, &domain, &tok));

    if is_tunnel {
        handle_tunnel(stream, state).await;
    } else {
        handle_proxy_with_host(stream, state, Some(req)).await;
    }
}

async fn handle_tunnel(stream: TcpStream, state: Arc<AppState>) {
    info!("Tunnel client connecting via WebSocket handshake");

    let (ws, domain_key) = if state.multi_domain {
        let mut extracted_host: Option<String> = None;
        let secret_token = state.secret_token.clone();
        #[allow(clippy::result_large_err)]
        let ws = match accept_hdr_async(stream, |req: &Request, resp: Response| {
            let host_header = req
                .headers()
                .get("host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");

            match parse_tunnel_target(req.uri().path(), host_header) {
                Some((token, domain)) if verify_domain_token(&secret_token, &domain, &token) => {
                    extracted_host = Some(domain);
                    Ok(resp)
                }
                None => {
                    let mut err_resp = ErrorResponse::new(Some(
                        "Missing or invalid Host header / expose domain for multi-domain tunnel"
                            .to_string(),
                    ));
                    *err_resp.status_mut() = StatusCode::BAD_REQUEST;
                    Err(err_resp)
                }
                _ => {
                    let mut err_resp = ErrorResponse::new(Some("Invalid domain token".to_string()));
                    *err_resp.status_mut() = StatusCode::UNAUTHORIZED;
                    Err(err_resp)
                }
            }
        })
        .await
        {
            Ok(ws) => ws,
            Err(e) => {
                error!("WebSocket handshake failed: {}", e);
                return;
            }
        };
        let domain_key = match extracted_host {
            Some(host) => host,
            None => return,
        };
        info!("Tunnel client connected for domain '{}'", domain_key);
        (ws, domain_key)
    } else {
        let ws = match accept_async(stream).await {
            Ok(ws) => ws,
            Err(e) => {
                error!("WebSocket handshake failed: {}", e);
                return;
            }
        };
        info!("Tunnel client connected");
        (ws, DEFAULT_DOMAIN_KEY.to_string())
    };

    let (mut ws_tx, mut ws_rx) = ws.split();
    let (tunnel_tx, mut tunnel_rx) = mpsc::unbounded_channel::<Message>();

    // Register this tunnel and record our session ID under the registry lock.
    // Incrementing the session counter under the lock lets cleanup distinguish
    // itself from a newer tunnel that may have registered in the meantime,
    // without requiring 64-bit atomics on 32-bit targets.
    //
    // The counter is u64 and increments once per tunnel connection.  Overflow would
    // require ~1.8 × 10¹⁹ reconnections — practically impossible — but note that if
    // it ever did wrap around exactly to a previous value the stale-cleanup guard
    // would fail to protect that specific session.  The wrapping_add is intentional
    // to avoid a panic in debug builds.
    let conn_map: ConnMap = Arc::new(Mutex::new(HashMap::new()));
    let (my_session, old_conn_map) = {
        let mut guard = state.tunnels.lock().await;
        guard.next_session = guard.next_session.wrapping_add(1);
        let session = guard.next_session;
        let old = guard.slots.insert(
            domain_key.clone(),
            TunnelSlot {
                session,
                tx: tunnel_tx.clone(),
                conn_map: Arc::clone(&conn_map),
            },
        );
        (session, old.map(|slot| slot.conn_map))
        // guard is dropped here — old conn_map is cleared without holding the tunnels lock
    };
    if let Some(old_map) = old_conn_map {
        old_map.lock().await.clear();
    }

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = tunnel_rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });

    // ── Heartbeat setup ───────────────────────────────────────────────────────
    let heartbeat_config = state.heartbeat_config;
    let missed_pongs = Arc::new(AtomicU32::new(0));
    let (hb_close_tx, hb_close_rx) = watch::channel(false);

    let heartbeat_enabled = !heartbeat_config.interval.is_zero();
    if heartbeat_enabled {
        let tunnel_tx_hb = tunnel_tx.clone();
        let missed_pongs_hb = Arc::clone(&missed_pongs);
        let hb_close_tx_hb = hb_close_tx.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(heartbeat_config.interval);
            ticker.tick().await; // skip the immediate first tick
            loop {
                ticker.tick().await;
                let missed = missed_pongs_hb.fetch_add(1, Ordering::Relaxed) + 1;
                if missed > heartbeat_config.max_missed {
                    warn!(
                        "Heartbeat timeout: {} consecutive missed pongs (max {}), closing tunnel",
                        missed, heartbeat_config.max_missed
                    );
                    let _ = hb_close_tx_hb.send(true);
                    break;
                }
                if tunnel_tx_hb.send(Message::Ping(vec![])).is_err() {
                    break;
                }
            }
        });
    }

    let mut hb_close_rx = hb_close_rx;

    loop {
        tokio::select! {
            _ = hb_close_rx.changed(), if heartbeat_enabled => {
                if *hb_close_rx.borrow() {
                    break;
                }
            }
            msg_result = ws_rx.next() => {
                match msg_result {
                    Some(Ok(Message::Binary(bytes))) => match Frame::decode(&bytes) {
                        Ok(frame) => dispatch_from_tunnel(frame, &conn_map).await,
                        Err(e) => warn!("Bad tunnel frame: {}", e),
                    },
                    Some(Ok(Message::Pong(_))) => {
                        missed_pongs.store(0, Ordering::Relaxed);
                    }
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        error!("Tunnel WebSocket error: {}", e);
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    if state.multi_domain {
        info!("Tunnel client disconnected for domain '{}'", domain_key);
    } else {
        info!("Tunnel client disconnected");
    }

    // Only clear tunnel state if no newer tunnel has registered since us.
    // Without this check a stale cleanup from an old tunnel would remove the
    // slot after a replacement tunnel has already written its entry, permanently
    // breaking the new tunnel.
    let was_active = {
        let mut guard = state.tunnels.lock().await;
        if guard
            .slots
            .get(&domain_key)
            .is_some_and(|slot| slot.session == my_session)
        {
            guard.slots.remove(&domain_key);
            true
        } else {
            false
        }
    };
    if was_active {
        conn_map.lock().await.clear();
    }

    writer_task.abort();
}

async fn dispatch_from_tunnel(frame: Frame, conn_map: &ConnMap) {
    match frame.frame_type {
        FRAME_DATA => {
            let tx = {
                let mut map = conn_map.lock().await;
                match map.get_mut(&frame.conn_id) {
                    Some(entry) if !entry.remote_closed => Some(entry.tx.clone()),
                    _ => None,
                }
            };

            if let Some(tx) = tx {
                let _ = tx.send(ProxyMsg::Data(frame.payload));
            } else {
                warn!("DATA for unknown conn_id {}", frame.conn_id);
            }
        }
        FRAME_ACK => {
            let ack_count = match frame.ack_count() {
                Ok(count) => count,
                Err(e) => {
                    warn!("Bad ACK frame for conn {}: {}", frame.conn_id, e);
                    return;
                }
            };
            let sem = {
                let map = conn_map.lock().await;
                map.get(&frame.conn_id)
                    .and_then(|e| e.inflight_to_tunnel.clone())
            };
            apply_flow_ack(sem.as_deref(), ack_count);
        }
        FRAME_CLOSE => {
            let tx = {
                let mut map = conn_map.lock().await;
                match map.get_mut(&frame.conn_id) {
                    Some(entry) if !entry.remote_closed => {
                        entry.remote_closed = true;
                        Some(entry.tx.clone())
                    }
                    _ => None,
                }
            };
            if let Some(tx) = tx {
                let _ = tx.send(ProxyMsg::Close);
            }
        }
        FRAME_WRITE_ERROR => {
            // The client could not write to upstream.
            // * Signal our local reader to stop gracefully (via watch channel).
            // * Do NOT remove conn_id from conn_map here; cleanup happens after
            //   both tasks finish in handle_proxy.
            let map = conn_map.lock().await;
            if let Some(entry) = map.get(&frame.conn_id) {
                let _ = entry.peer_write_error.send(true);
            }
        }
        other => {
            warn!("Unexpected frame type {:#04x} from tunnel", other);
        }
    }
}

async fn handle_proxy_with_host(
    mut stream: TcpStream,
    state: Arc<AppState>,
    prefetched_req: Option<HttpPeekInfo>,
) {
    let (domain_key, rewrite_close_req) = if state.multi_domain {
        let req = match prefetched_req {
            Some(r) => r,
            None => match peek_http_request(&stream).await {
                Some(r) => r,
                None => {
                    warn!("Could not extract HTTP Host header in multi-domain mode; dropping connection");
                    return;
                }
            },
        };
        let rewrite_info = if !req.is_websocket_upgrade {
            Some(req.header_len)
        } else {
            None
        };
        (req.host, rewrite_info)
    } else {
        (DEFAULT_DOMAIN_KEY.to_string(), None)
    };

    let (tunnel_tx, conn_map) = {
        let guard = state.tunnels.lock().await;
        match guard.slots.get(&domain_key) {
            Some(slot) => (slot.tx.clone(), Arc::clone(&slot.conn_map)),
            None => {
                if state.multi_domain {
                    warn!(
                        "No tunnel client connected for domain '{}'; dropping incoming connection",
                        domain_key
                    );
                } else {
                    warn!("No tunnel client connected; dropping incoming connection");
                }
                return;
            }
        }
    };

    let conn_id = state.next_conn_id();
    let inflight_to_tunnel = semaphore_for_limit(state.config.max_pending_messages_per_connection);
    let (data_tx, data_rx) = mpsc::unbounded_channel::<ProxyMsg>();
    let (peer_write_error_tx, peer_write_error_rx) = watch::channel(false);

    conn_map.lock().await.insert(
        conn_id,
        ConnEntry {
            tx: data_tx,
            remote_closed: false,
            inflight_to_tunnel: inflight_to_tunnel.clone(),
            peer_write_error: peer_write_error_tx,
        },
    );

    if tunnel_tx
        .send(Message::Binary(Frame::open(conn_id).encode()))
        .is_err()
    {
        conn_map.lock().await.remove(&conn_id);
        return;
    }

    info!("Proxying connection {} to tunnel", conn_id);

    // In multi-domain mode (for non-WebSocket HTTP requests), consume and rewrite
    // the request headers to inject `Connection: close` so reverse proxies (like
    // Caddy/Nginx) do not reuse the same backend TCP connection across domains.
    let initial_data = if let Some(header_len) = rewrite_close_req {
        let mut header_buf = vec![0u8; header_len];
        if stream.read_exact(&mut header_buf).await.is_err() {
            conn_map.lock().await.remove(&conn_id);
            return;
        }
        Some(rewrite_http_connection_close(&header_buf))
    } else {
        None
    };
    let force_response_close = rewrite_close_req.is_some();

    let (mut tcp_rx, mut tcp_tx) = stream.into_split();
    let tunnel_tx_clone = tunnel_tx.clone();

    let reader = tokio::spawn(async move {
        let mut peer_write_error_rx = peer_write_error_rx;
        let mut buf = vec![0u8; 16 * 1024];
        let mut stopped_by_peer_error = false;
        let mut pending_initial = initial_data;
        'reader: loop {
            // Wait for a flow-control permit, but also watch for a peer write
            // error signal so we don't block here indefinitely when the peer
            // stops sending ACKs after its own write error.
            let permit;
            tokio::select! {
                _ = peer_write_error_rx.changed() => {
                    stopped_by_peer_error = true;
                    break 'reader;
                }
                p = acquire_permit(&inflight_to_tunnel) => { permit = p; }
            }

            if let Some(init_bytes) = pending_initial.take() {
                let frame = Message::Binary(Frame::data(conn_id, init_bytes).encode());
                if tunnel_tx_clone.send(frame).is_err() {
                    drop(permit);
                    break 'reader;
                }
                if let Some(p) = permit {
                    p.forget();
                }
                continue;
            }

            // Read from the visitor TCP, but also watch for the peer write error
            // signal so we exit gracefully without aborting the task.
            tokio::select! {
                _ = peer_write_error_rx.changed() => {
                    drop(permit);
                    stopped_by_peer_error = true;
                    break 'reader;
                }
                result = tcp_rx.read(&mut buf) => {
                    match result {
                        Ok(0) => {
                            drop(permit);
                            break 'reader;
                        }
                        Ok(n) => {
                            let frame = Message::Binary(Frame::data(conn_id, buf[..n].to_vec()).encode());
                            // Forget the permit only after the send succeeds so credits
                            // are not permanently lost when the channel has already closed.
                            if tunnel_tx_clone.send(frame).is_err() {
                                drop(permit);
                                break 'reader;
                            }
                            if let Some(p) = permit {
                                p.forget();
                            }
                        }
                        Err(e) => {
                            drop(permit);
                            error!("TCP read error for conn {}: {}", conn_id, e);
                            break 'reader;
                        }
                    }
                }
            }
        }
        // Only send FRAME_CLOSE on a normal read EOF / error.  When stopped by a
        // peer write-error signal the peer already knows — sending FRAME_CLOSE
        // would be confusing and redundant.
        if !stopped_by_peer_error {
            let _ = tunnel_tx_clone.send(Message::Binary(Frame::close(conn_id).encode()));
        }
    });

    let writer = tokio::spawn(async move {
        let mut rx = data_rx;
        let mut ack_batch: u32 = 0;
        let mut resp_buf: Vec<u8> = Vec::new();
        let mut header_done = !force_response_close;
        while let Some(msg) = rx.recv().await {
            match msg {
                ProxyMsg::Data(payload) => {
                    let write_res = if !header_done {
                        resp_buf.extend_from_slice(&payload);
                        if let Some(end) = find_header_end(&resp_buf) {
                            header_done = true;
                            let rewritten = rewrite_http_connection_close(&resp_buf[..end]);
                            let rest = &resp_buf[end..];
                            let r1 = tcp_tx.write_all(&rewritten).await;
                            let r2 = if r1.is_ok() && !rest.is_empty() {
                                tcp_tx.write_all(rest).await
                            } else {
                                Ok(())
                            };
                            resp_buf = Vec::new();
                            r1.and(r2)
                        } else if resp_buf.len() >= 16 * 1024 {
                            header_done = true;
                            let r = tcp_tx.write_all(&resp_buf).await;
                            resp_buf = Vec::new();
                            r
                        } else {
                            Ok(())
                        }
                    } else {
                        tcp_tx.write_all(&payload).await
                    };

                    if let Err(e) = write_res {
                        error!(
                            "TCP write error for conn {}: {}; notifying client",
                            conn_id, e
                        );
                        // Signal the peer with FRAME_WRITE_ERROR.  We intentionally
                        // do NOT abort the reader or remove conn_id from conn_map
                        // here — the reader keeps running and conn_map is cleaned up
                        // after both tasks finish.
                        let _ =
                            tunnel_tx.send(Message::Binary(Frame::write_error(conn_id).encode()));
                        break;
                    }
                    ack_batch = ack_batch.saturating_add(1);
                    if ack_batch >= ACK_BATCH_SIZE {
                        let _ = tunnel_tx
                            .send(Message::Binary(Frame::ack(conn_id, ack_batch).encode()));
                        ack_batch = 0;
                    }
                }
                ProxyMsg::Close => {
                    if !resp_buf.is_empty() {
                        let _ = tcp_tx.write_all(&resp_buf).await;
                        resp_buf.clear();
                    }
                    break;
                }
            }
        }
        if ack_batch > 0 {
            let _ = tunnel_tx.send(Message::Binary(Frame::ack(conn_id, ack_batch).encode()));
        }
        let _ = tcp_tx.shutdown().await;
    });

    let _ = tokio::join!(reader, writer);

    conn_map.lock().await.remove(&conn_id);
    info!("Proxied connection {} closed", conn_id);
}

// ── HTTP Host extraction helpers ─────────────────────────────────────────────

/// Parse `(token, normalized_expose_domain)` from a WebSocket upgrade request.
///
/// Supports two path formats:
/// - `/<token>/<expose-domain>` (uses `<expose-domain>` explicitly, ignoring `Host`)
/// - `/<token>` (falls back to the normalized `Host` header)
fn parse_tunnel_target(path: &str, host_header: &str) -> Option<(String, String)> {
    let trimmed = path.strip_prefix('/')?;
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.split_once('/') {
        Some((token, domain)) => {
            if token.is_empty() || domain.is_empty() || domain.contains('/') {
                return None;
            }
            let normalized_domain = normalize_host(domain)?;
            Some((token.to_string(), normalized_domain))
        }
        None => {
            let normalized_domain = normalize_host(host_header)?;
            Some((trimmed.to_string(), normalized_domain))
        }
    }
}

/// Normalize a `Host` header value by stripping any `:port` suffix and
/// lowercasing. Supports bracketed IPv6 literals like `[::1]:8080`.
fn normalize_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let host = if trimmed.starts_with('[') {
        let end = trimmed.find(']')?;
        &trimmed[..=end]
    } else {
        trimmed.split(':').next()?
    };

    if host.is_empty() {
        return None;
    }

    Some(host.to_ascii_lowercase())
}

#[derive(Debug, PartialEq, Eq)]
struct HttpPeekInfo {
    method: String,
    path: String,
    host: String,
    is_websocket_upgrade: bool,
    header_len: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum HttpPeekStatus {
    Ready(HttpPeekInfo),
    InvalidOrMissingHost,
    Incomplete,
}

fn trim_ascii_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

/// Inspect a peeked prefix of an incoming TCP stream to extract the HTTP
/// method, request path, `Host` header, and whether it is a WebSocket upgrade.
///
/// Parses strictly at the byte level (`&[u8]`) and stops at the header
/// terminator (`\r\n\r\n` or `\n\n`), never inspecting or UTF-8-decoding
/// body bytes. Returns `InvalidOrMissingHost` immediately if the stream does
/// not look like an HTTP/1.x request or if headers complete without a `Host`
/// header.
fn parse_http_request(buf: &[u8]) -> HttpPeekStatus {
    if buf.is_empty() {
        return HttpPeekStatus::Incomplete;
    }

    let Some(first_nl) = buf.iter().position(|&b| b == b'\n') else {
        // Still reading the first line; reject non-printable/non-ASCII bytes (except \r).
        if buf.iter().any(|&b| (b < 0x20 && b != b'\r') || b >= 0x80) {
            return HttpPeekStatus::InvalidOrMissingHost;
        }
        return HttpPeekStatus::Incomplete;
    };

    let first_line_bytes = buf[..first_nl]
        .strip_suffix(b"\r")
        .unwrap_or(&buf[..first_nl]);
    let Ok(first_line) = std::str::from_utf8(first_line_bytes) else {
        return HttpPeekStatus::InvalidOrMissingHost;
    };

    let mut parts = first_line.split(' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    let extra = parts.next();

    let valid_method = !method.is_empty()
        && method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let valid_http_version = version.starts_with("HTTP/1.");
    if !valid_method || target.is_empty() || !valid_http_version || extra.is_some() {
        return HttpPeekStatus::InvalidOrMissingHost;
    }

    let mut host: Option<String> = None;
    let mut is_websocket_upgrade = false;
    let mut offset = first_nl + 1;

    while let Some(rel_nl) = buf[offset..].iter().position(|&b| b == b'\n') {
        let line_end = offset + rel_nl;
        let line = buf[offset..line_end]
            .strip_suffix(b"\r")
            .unwrap_or(&buf[offset..line_end]);
        offset = line_end + 1;

        if line.is_empty() {
            return match host {
                Some(h) => HttpPeekStatus::Ready(HttpPeekInfo {
                    method: method.to_string(),
                    path: target.to_string(),
                    host: h,
                    is_websocket_upgrade,
                    header_len: offset,
                }),
                None => HttpPeekStatus::InvalidOrMissingHost,
            };
        }

        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let name = trim_ascii_ws(&line[..colon]);
            let value = trim_ascii_ws(&line[colon + 1..]);
            if name.eq_ignore_ascii_case(b"host") {
                let Ok(host_str) = std::str::from_utf8(value) else {
                    return HttpPeekStatus::InvalidOrMissingHost;
                };
                host = normalize_host(host_str);
                if host.is_none() {
                    return HttpPeekStatus::InvalidOrMissingHost;
                }
            } else if name.eq_ignore_ascii_case(b"upgrade")
                && value.eq_ignore_ascii_case(b"websocket")
            {
                is_websocket_upgrade = true;
            }
        }
    }

    HttpPeekStatus::Incomplete
}

/// Find the byte offset immediately after the end of HTTP headers (`\r\n\r\n` or `\n\n`).
fn find_header_end(buf: &[u8]) -> Option<usize> {
    let crlfcrlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
    let lflf = buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2);
    match (crlfcrlf, lflf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Rewrite an HTTP/1.x request or response header block so that any existing
/// `Connection` header is replaced with `Connection: close`.
/// Leaves `101 Switching Protocols` responses untouched.
fn rewrite_http_connection_close(raw_headers: &[u8]) -> Vec<u8> {
    let Some(first_nl) = raw_headers.iter().position(|&b| b == b'\n') else {
        return raw_headers.to_vec();
    };
    let first_line = &raw_headers[..=first_nl];
    if first_line.starts_with(b"HTTP/1.") && first_line.windows(5).any(|w| w == b" 101 ") {
        return raw_headers.to_vec();
    }

    let mut out = Vec::with_capacity(raw_headers.len() + 20);
    out.extend_from_slice(first_line);

    let mut offset = first_nl + 1;
    while let Some(rel_nl) = raw_headers[offset..].iter().position(|&b| b == b'\n') {
        let line_end = offset + rel_nl;
        let line_with_nl = &raw_headers[offset..=line_end];
        let trimmed = raw_headers[offset..line_end]
            .strip_suffix(b"\r")
            .unwrap_or(&raw_headers[offset..line_end]);
        offset = line_end + 1;

        if trimmed.is_empty() {
            break;
        }
        if let Some(colon) = trimmed.iter().position(|&b| b == b':') {
            if trim_ascii_ws(&trimmed[..colon]).eq_ignore_ascii_case(b"connection") {
                continue;
            }
        }
        out.extend_from_slice(line_with_nl);
    }

    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out
}

async fn peek_http_request(stream: &TcpStream) -> Option<HttpPeekInfo> {
    let mut buf = [0u8; 16384];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut prev_len = 0;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }

        let n = match tokio::time::timeout(remaining, stream.peek(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return None,
        };

        match parse_http_request(&buf[..n]) {
            HttpPeekStatus::Ready(info) => return Some(info),
            HttpPeekStatus::InvalidOrMissingHost => return None,
            HttpPeekStatus::Incomplete => {
                if n == buf.len() {
                    return None;
                }
                if n == prev_len {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                prev_len = n;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_host_strips_port_and_lowercases() {
        assert_eq!(
            normalize_host("a.example.com"),
            Some("a.example.com".to_string())
        );
        assert_eq!(
            normalize_host("A.Example.COM:8080"),
            Some("a.example.com".to_string())
        );
        assert_eq!(normalize_host(" [::1]:8080 "), Some("[::1]".to_string()));
        assert_eq!(normalize_host(""), None);
        assert_eq!(normalize_host(":8080"), None);
    }

    #[test]
    fn parse_http_request_extracts_host_and_upgrade() {
        let req = b"GET /abc123 HTTP/1.1\r\nHost: a.example.com:8080\r\nUpgrade: websocket\r\n\r\n";
        assert_eq!(
            parse_http_request(req),
            HttpPeekStatus::Ready(HttpPeekInfo {
                method: "GET".to_string(),
                path: "/abc123".to_string(),
                host: "a.example.com".to_string(),
                is_websocket_upgrade: true,
                header_len: req.len(),
            })
        );
    }

    #[test]
    fn rewrite_connection_close_replaces_keep_alive() {
        let req = b"GET / HTTP/1.1\r\nHost: a.example.com\r\nConnection: keep-alive\r\n\r\n";
        let rewritten = rewrite_http_connection_close(req);
        assert_eq!(
            String::from_utf8_lossy(&rewritten),
            "GET / HTTP/1.1\r\nHost: a.example.com\r\nConnection: close\r\n\r\n"
        );

        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n";
        let rewritten_resp = rewrite_http_connection_close(resp);
        assert_eq!(
            String::from_utf8_lossy(&rewritten_resp),
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn parse_http_request_rejects_non_http_and_missing_host() {
        assert_eq!(
            parse_http_request(b"SSH-2.0-OpenSSH_8.9\r\n"),
            HttpPeekStatus::InvalidOrMissingHost
        );
        assert_eq!(
            parse_http_request(b"\x16\x03\x01\x00\x05"),
            HttpPeekStatus::InvalidOrMissingHost
        );
        assert_eq!(
            parse_http_request(b"GET / HTTP/1.1\r\nUser-Agent: test\r\n\r\n"),
            HttpPeekStatus::InvalidOrMissingHost
        );
    }

    #[test]
    fn parse_http_request_handles_incomplete_headers() {
        assert_eq!(
            parse_http_request(b"GET / HTTP/1.1\r\nUser-Agent: test\r\n"),
            HttpPeekStatus::Incomplete
        );
        assert_eq!(
            parse_http_request(b"GET / HTTP/1.1\r\nHost: a.example"),
            HttpPeekStatus::Incomplete
        );
    }

    #[test]
    fn domain_token_derivation_and_verification() {
        let tok_a = derive_domain_token("master-secret", "a.example.com");
        let tok_a_upper_port = derive_domain_token("master-secret", "A.Example.COM:8080");
        let tok_b = derive_domain_token("master-secret", "b.example.com");

        assert_eq!(tok_a.len(), 64);
        assert_eq!(tok_a, tok_a_upper_port);
        assert_ne!(tok_a, tok_b);

        assert!(verify_domain_token(
            "master-secret",
            "a.example.com",
            &tok_a
        ));
        assert!(!verify_domain_token(
            "master-secret",
            "b.example.com",
            &tok_a
        ));
        assert!(!verify_domain_token(
            "wrong-secret",
            "a.example.com",
            &tok_a
        ));
        assert!(!verify_domain_token(
            "master-secret",
            "a.example.com",
            "short"
        ));
    }

    #[test]
    fn parse_tunnel_target_supports_explicit_domain_and_host_fallback() {
        assert_eq!(
            parse_tunnel_target(
                "/tok123/Expose-Domain.Example.COM",
                "connect.example.com:8080"
            ),
            Some((
                "tok123".to_string(),
                "expose-domain.example.com".to_string()
            ))
        );
        assert_eq!(
            parse_tunnel_target("/tok123", "a.example.com:8080"),
            Some(("tok123".to_string(), "a.example.com".to_string()))
        );
        assert_eq!(parse_tunnel_target("/", "a.example.com"), None);
        assert_eq!(parse_tunnel_target("/tok123/", "connect.example.com"), None);
        assert_eq!(
            parse_tunnel_target("/tok123/a.example.com/extra", "connect.example.com"),
            None
        );
    }

    #[test]
    fn parse_http_request_allows_non_utf8_binary_body_and_unrelated_headers() {
        let headers = b"POST /health HTTP/1.1\r\nX-Weird: \xff\xfe\r\nhost:   Foo.Bar:8080  \r\nContent-Length: 4\r\n\r\n";
        let mut payload = headers.to_vec();
        payload.extend_from_slice(b"\xff\xfe\x80\x81");

        assert_eq!(
            parse_http_request(&payload),
            HttpPeekStatus::Ready(HttpPeekInfo {
                method: "POST".to_string(),
                path: "/health".to_string(),
                host: "foo.bar".to_string(),
                is_websocket_upgrade: false,
                header_len: headers.len(),
            })
        );
    }

    #[test]
    fn parse_http_request_case_insensitive_host() {
        let req = b"GET / HTTP/1.1\r\nHOST: MyHost.Example.Com:9090\r\n\r\n";
        assert_eq!(
            parse_http_request(req),
            HttpPeekStatus::Ready(HttpPeekInfo {
                method: "GET".to_string(),
                path: "/".to_string(),
                host: "myhost.example.com".to_string(),
                is_websocket_upgrade: false,
                header_len: req.len(),
            })
        );
    }
}
