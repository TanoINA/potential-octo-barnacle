use super::types::{McpServerConfig, McpTransport};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Mutex};
use url::Url;

const MAX_MCP_FRAME_BYTES: usize = 1024 * 1024;
const MCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
    buffer: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, String> {
    loop {
        if let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
            if end > MAX_MCP_FRAME_BYTES {
                return Err("MCP frame exceeds 1 MiB".into());
            }
            return Ok(Some(buffer.drain(..=end).collect()));
        }
        if buffer.len() > MAX_MCP_FRAME_BYTES {
            return Err("MCP frame exceeds 1 MiB".into());
        }
        let mut chunk = [0u8; 8192];
        let count = reader
            .read(&mut chunk)
            .await
            .map_err(|e| format!("MCP frame read failed: {e}"))?;
        if count == 0 {
            return if buffer.is_empty() {
                Ok(None)
            } else {
                Err("MCP frame truncated at EOF".into())
            };
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
}

struct Shared {
    stdin: Mutex<ChildStdin>,
    pending: StdMutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>>,
    next_id: AtomicU64,
    failure: StdMutex<Option<String>>,
}

#[derive(Clone)]
pub struct StdioMcpClient {
    shared: Arc<Shared>,
    child: Arc<Mutex<Child>>,
    reader: Arc<tokio::task::JoinHandle<()>>,
}

#[derive(Clone)]
pub struct RemoteMcpClient {
    http: reqwest::Client,
    post_url: String,
    headers: HashMap<String, String>,
    session_id: Arc<StdMutex<Option<String>>>,
    next_id: Arc<AtomicU64>,
    sse_pending: Option<Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>>>>,
    sse_failure: Option<Arc<StdMutex<Option<String>>>>,
    sse_reader: Option<Arc<tokio::task::JoinHandle<()>>>,
}

#[derive(Clone)]
pub enum McpClient {
    Stdio(StdioMcpClient),
    Remote(RemoteMcpClient),
}

async fn kill_pid_tree(pid: u32) {
    #[cfg(windows)]
    let mut killer = {
        let mut cmd = super::create_hidden_command("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        cmd
    };
    #[cfg(unix)]
    let mut killer = {
        let mut cmd = super::create_hidden_command("kill");
        cmd.args(["-KILL", "--", &format!("-{pid}")]);
        cmd
    };
    #[cfg(any(windows, unix))]
    {
        killer
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), killer.status()).await;
    }
}

async fn kill_child_tree(child: &mut Child) {
    if let Some(pid) = child.id() {
        kill_pid_tree(pid).await;
    }
    let _ = child.kill().await;
}

impl Drop for StdioMcpClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.reader) == 1 {
            self.reader.abort();
            if let Ok(mut child) = self.child.try_lock() {
                let pid = child.id();
                let _ = child.start_kill();
                if let (Some(pid), Ok(runtime)) = (pid, tokio::runtime::Handle::try_current()) {
                    runtime.spawn(kill_pid_tree(pid));
                }
            } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let child = self.child.clone();
                runtime.spawn(async move {
                    let mut guard = child.lock().await;
                    kill_child_tree(&mut guard).await;
                });
            }
        }
    }
}

impl Drop for RemoteMcpClient {
    fn drop(&mut self) {
        if let Some(reader) = &self.sse_reader {
            if Arc::strong_count(reader) == 1 {
                reader.abort();
            }
        }
    }
}

struct PendingRequest {
    shared: Arc<Shared>,
    id: u64,
}
impl Drop for PendingRequest {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.shared.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

impl StdioMcpClient {
    pub async fn connect(config: &McpServerConfig, cwd: &str) -> Result<Self, String> {
        if config.command.trim().is_empty() {
            return Err("MCP server command must not be empty".into());
        }
        let work_dir = if cwd.trim().is_empty() {
            std::env::temp_dir()
        } else {
            std::path::PathBuf::from(cwd)
        };
        let mut command = super::create_hidden_command(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .current_dir(work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("Could not start MCP server '{}': {error}", config.name))?;
        let stdin = child
            .stdin
            .take()
            .ok_or("MCP server stdin was not available")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("MCP server stdout was not available")?;
        let shared = Arc::new(Shared {
            stdin: Mutex::new(stdin),
            pending: StdMutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            failure: StdMutex::new(None),
        });
        let reader_shared = shared.clone();
        let child = Arc::new(Mutex::new(child));
        let reader_child = child.clone();
        let reader = tokio::spawn(async move {
            let mut stdout = stdout;
            let mut buffer = Vec::new();
            let failure = loop {
                let line = match read_frame(&mut stdout, &mut buffer).await {
                    Ok(Some(line)) => line,
                    Ok(None) => break "MCP server closed stdio".to_string(),
                    Err(error) => break error,
                };
                let Ok(message) = serde_json::from_slice::<serde_json::Value>(&line) else {
                    continue;
                };
                if message.get("method").is_some() {
                    continue;
                }
                let Some(id) = message.get("id").and_then(|value| value.as_u64()) else {
                    continue;
                };
                let sender = reader_shared
                    .pending
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.remove(&id));
                if let Some(sender) = sender {
                    if let Some(error) = message.get("error") {
                        let text = error
                            .get("message")
                            .and_then(|value| value.as_str())
                            .unwrap_or("MCP server returned an error");
                        let _ = sender.send(Err(text.to_string()));
                    } else {
                        let _ = sender.send(Ok(message
                            .get("result")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null)));
                    }
                }
            };
            if let Ok(mut state) = reader_shared.failure.lock() {
                *state = Some(failure.clone());
            }
            if let Ok(mut pending) = reader_shared.pending.lock() {
                for (_, sender) in pending.drain() {
                    let _ = sender.send(Err(failure.clone()));
                }
            }
            kill_child_tree(&mut *reader_child.lock().await).await;
        });
        let client = Self {
            shared,
            child,
            reader: Arc::new(reader),
        };
        client
            .request(
                "initialize",
                serde_json::json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "clientInfo": { "name": "AetherAgent", "version": "0.2.0" }
                }),
            )
            .await?;
        client
            .notify("notifications/initialized", serde_json::json!({}))
            .await?;
        Ok(client)
    }

    async fn write(&self, mut value: serde_json::Value) -> Result<(), String> {
        if let Some(error) = self
            .shared
            .failure
            .lock()
            .map_err(|_| "MCP failure lock poisoned")?
            .clone()
        {
            return Err(error);
        }
        value["jsonrpc"] = "2.0".into();
        let mut encoded = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        if encoded.len() > MAX_MCP_FRAME_BYTES {
            return Err("MCP request frame exceeds 1 MiB".into());
        }
        encoded.push(b'\n');
        let mut stdin = self.shared.stdin.lock().await;
        stdin
            .write_all(&encoded)
            .await
            .map_err(|error| format!("MCP stdio write failed: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("MCP stdio flush failed: {error}"))
    }

    pub async fn notify(&self, method: &str, params: serde_json::Value) -> Result<(), String> {
        tokio::time::timeout(
            MCP_REQUEST_TIMEOUT,
            self.write(serde_json::json!({ "method": method, "params": params })),
        )
        .await
        .map_err(|_| "MCP notification timed out".to_string())?
    }

    pub async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.request_with_timeout(method, params, MCP_REQUEST_TIMEOUT)
            .await
    }

    async fn request_with_timeout(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .map_err(|_| "MCP pending-request lock was poisoned".to_string())?
            .insert(id, sender);
        let _pending = PendingRequest {
            shared: self.shared.clone(),
            id,
        };
        match tokio::time::timeout(timeout, async {
            self.write(serde_json::json!({ "id": id, "method": method, "params": params }))
                .await?;
            receiver
                .await
                .map_err(|_| "MCP response channel closed".to_string())?
        })
        .await
        {
            Ok(result) => result,
            Err(_) => {
                self.shutdown().await;
                Err(format!(
                    "MCP request '{method}' timed out; server side effects are indeterminate"
                ))
            }
        }
    }

    pub async fn shutdown(&self) {
        let mut child = self.child.lock().await;
        self.reader.abort();
        if let Ok(mut state) = self.shared.failure.lock() {
            *state = Some("MCP transport closed".into());
        }
        if let Ok(mut pending) = self.shared.pending.lock() {
            for (_, sender) in pending.drain() {
                let _ = sender.send(Err("MCP transport closed".into()));
            }
        }
        kill_child_tree(&mut child).await;
    }
}

fn validate_remote_mcp_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|e| format!("Invalid MCP URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("Remote MCP URL must use http:// or https://".into());
    }
    Ok(url)
}

fn same_origin(base: &Url, target: &Url) -> bool {
    base.scheme().eq_ignore_ascii_case(target.scheme())
        && base
            .host_str()
            .zip(target.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && base.port_or_known_default() == target.port_or_known_default()
}

fn find_sse_event_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, 2));
        }
        if i + 3 < buf.len()
            && buf[i] == b'\r'
            && buf[i + 1] == b'\n'
            && buf[i + 2] == b'\r'
            && buf[i + 3] == b'\n'
        {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

fn parse_sse_event_block(raw_bytes: &[u8]) -> (String, String) {
    let text = String::from_utf8_lossy(raw_bytes);
    let mut ev_name = String::new();
    let mut data_lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if let Some(ev) = trimmed.strip_prefix("event:") {
            ev_name = ev.trim().to_string();
        } else if let Some(d) = trimmed.strip_prefix("data:") {
            data_lines.push(d.trim_start().to_string());
        }
    }
    (ev_name, data_lines.join("\n"))
}

fn parse_jsonrpc_for_id(
    payload: &str,
    expected_id: u64,
) -> Option<Result<serde_json::Value, String>> {
    let val = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    if val.get("id").and_then(|v| v.as_u64()) != Some(expected_id) {
        return None;
    }
    if let Some(error) = val.get("error") {
        let text = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("MCP server returned an error");
        return Some(Err(text.to_string()));
    }
    Some(Ok(val
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null)))
}

async fn read_sse_response_for_id(
    resp: reqwest::Response,
    expected_id: u64,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::<u8>::new();
    let mut total_seen = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("MCP SSE response read failed: {e}"))?;
        total_seen += chunk.len();
        if total_seen > limit || buf.len() + chunk.len() > limit {
            return Err("MCP HTTP response exceeds 1 MiB".into());
        }
        buf.extend_from_slice(&chunk);
        while let Some((pos, sep_len)) = find_sse_event_boundary(&buf) {
            let block = buf[..pos].to_vec();
            buf.drain(..pos + sep_len);
            let (_, payload) = parse_sse_event_block(&block);
            if !payload.is_empty() {
                if let Some(res) = parse_jsonrpc_for_id(&payload, expected_id) {
                    return res;
                }
            }
        }
    }
    if !buf.is_empty() {
        let (_, payload) = parse_sse_event_block(&buf);
        if !payload.is_empty() {
            if let Some(res) = parse_jsonrpc_for_id(&payload, expected_id) {
                return res;
            }
        }
    }
    Err(format!(
        "Remote MCP SSE response contained no JSON-RPC payload matching id {expected_id}"
    ))
}

struct SsePendingGuard {
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>>>,
    id: u64,
}

impl Drop for SsePendingGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.pending.lock() {
            map.remove(&self.id);
        }
    }
}

fn apply_remote_headers(
    mut req: reqwest::RequestBuilder,
    headers: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        if !k.trim().is_empty() {
            req = req.header(k.trim(), v.as_str());
        }
    }
    req
}

async fn read_bounded_bytes(resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("MCP HTTP read error: {e}"))?;
        if buf.len() + bytes.len() > limit {
            return Err("Remote MCP response exceeds 1 MiB".into());
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(buf)
}

impl RemoteMcpClient {
    async fn connect(config: &McpServerConfig, transport: McpTransport) -> Result<Self, String> {
        let base_url = validate_remote_mcp_url(&config.url)?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("Failed to initialize HTTP client: {e}"))?;

        let client = match transport {
            McpTransport::Http => Self {
                http,
                post_url: base_url.to_string(),
                headers: config.headers.clone(),
                session_id: Arc::new(StdMutex::new(None)),
                next_id: Arc::new(AtomicU64::new(1)),
                sse_pending: None,
                sse_failure: None,
                sse_reader: None,
            },
            McpTransport::Sse => {
                let req = apply_remote_headers(
                    http.get(base_url.clone())
                        .header("Accept", "text/event-stream"),
                    &config.headers,
                );
                let resp = tokio::time::timeout(MCP_REQUEST_TIMEOUT, req.send())
                    .await
                    .map_err(|_| "Timed out connecting to MCP SSE stream".to_string())?
                    .map_err(|e| format!("Could not connect to MCP SSE endpoint: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("MCP SSE endpoint returned HTTP {}", resp.status()));
                }
                let pending = Arc::new(StdMutex::new(HashMap::<
                    u64,
                    oneshot::Sender<Result<serde_json::Value, String>>,
                >::new()));
                let sse_failure = Arc::new(StdMutex::new(None::<String>));
                let (ep_tx, ep_rx) = oneshot::channel::<Result<String, String>>();
                let reader_pending = pending.clone();
                let reader_failure = sse_failure.clone();
                let reader_base = base_url.clone();
                let reader = tokio::spawn(async move {
                    let mut stream = resp.bytes_stream();
                    let mut buf = Vec::<u8>::new();
                    let mut ep_tx = Some(ep_tx);
                    let failure = loop {
                        match stream.next().await {
                            Some(Ok(chunk)) => {
                                if buf.len() + chunk.len() > MAX_MCP_FRAME_BYTES {
                                    break "MCP SSE stream frame exceeds 1 MiB".to_string();
                                }
                                buf.extend_from_slice(&chunk);
                                while let Some((pos, sep_len)) = find_sse_event_boundary(&buf) {
                                    let block = buf[..pos].to_vec();
                                    buf.drain(..pos + sep_len);
                                    let (ev_name, payload) = parse_sse_event_block(&block);
                                    if payload.is_empty() {
                                        continue;
                                    }
                                    if ev_name == "endpoint" {
                                        if let Some(tx) = ep_tx.take() {
                                            let resolved = reader_base
                                                .join(payload.trim())
                                                .map_err(|e| format!("Invalid SSE endpoint URL: {e}"))
                                                .and_then(|u| {
                                                    if !same_origin(&reader_base, &u) {
                                                        Err("Rejected cross-origin MCP SSE endpoint URL".into())
                                                    } else {
                                                        Ok(u.to_string())
                                                    }
                                                });
                                            let _ = tx.send(resolved);
                                        }
                                        continue;
                                    }
                                    if let Ok(msg) = serde_json::from_str::<serde_json::Value>(&payload) {
                                        if msg.get("method").is_some() {
                                            continue;
                                        }
                                        if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                                            let sender = reader_pending
                                                .lock()
                                                .ok()
                                                .and_then(|mut map| map.remove(&id));
                                            if let Some(sender) = sender {
                                                if let Some(error) = msg.get("error") {
                                                    let text = error
                                                        .get("message")
                                                        .and_then(|v| v.as_str())
                                                        .unwrap_or("MCP server returned an error");
                                                    let _ = sender.send(Err(text.to_string()));
                                                } else {
                                                    let _ = sender.send(Ok(msg
                                                        .get("result")
                                                        .cloned()
                                                        .unwrap_or(serde_json::Value::Null)));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Some(Err(e)) => break format!("MCP SSE stream error: {e}"),
                            None => break "MCP SSE stream closed".to_string(),
                        }
                    };
                    if let Ok(mut state) = reader_failure.lock() {
                        *state = Some(failure.clone());
                    }
                    if let Some(tx) = ep_tx.take() {
                        let _ = tx.send(Err(failure.clone()));
                    }
                    if let Ok(mut map) = reader_pending.lock() {
                        for (_, tx) in map.drain() {
                            let _ = tx.send(Err(failure.clone()));
                        }
                    }
                });
                let post_url = match tokio::time::timeout(MCP_REQUEST_TIMEOUT, ep_rx).await {
                    Ok(Ok(Ok(url))) => url,
                    Ok(Ok(Err(err))) => {
                        reader.abort();
                        return Err(err);
                    }
                    Ok(Err(_)) => {
                        reader.abort();
                        return Err("MCP SSE stream closed before sending endpoint".into());
                    }
                    Err(_) => {
                        reader.abort();
                        return Err("Timed out waiting for MCP SSE endpoint event".into());
                    }
                };
                Self {
                    http,
                    post_url,
                    headers: config.headers.clone(),
                    session_id: Arc::new(StdMutex::new(None)),
                    next_id: Arc::new(AtomicU64::new(1)),
                    sse_pending: Some(pending),
                    sse_failure: Some(sse_failure),
                    sse_reader: Some(Arc::new(reader)),
                }
            }
            McpTransport::Stdio => unreachable!(),
        };

        client
            .request_with_timeout(
                "initialize",
                serde_json::json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "clientInfo": { "name": "AetherAgent", "version": env!("CARGO_PKG_VERSION") }
                }),
                MCP_REQUEST_TIMEOUT,
            )
            .await?;
        let _ = client
            .notify("notifications/initialized", serde_json::json!({}))
            .await;
        Ok(client)
    }

    async fn notify(&self, method: &str, params: serde_json::Value) -> Result<(), String> {
        let mut req = apply_remote_headers(
            self.http
                .post(&self.post_url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream"),
            &self.headers,
        );
        if let Some(sid) = self.session_id.lock().ok().and_then(|g| g.clone()) {
            req = req.header("Mcp-Session-Id", sid);
        }
        let body = serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let _ = tokio::time::timeout(MCP_REQUEST_TIMEOUT, req.json(&body).send()).await;
        Ok(())
    }

    async fn request_with_timeout(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut req = apply_remote_headers(
            self.http
                .post(&self.post_url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream"),
            &self.headers,
        );
        if let Some(sid) = self.session_id.lock().ok().and_then(|g| g.clone()) {
            req = req.header("Mcp-Session-Id", sid);
        }

        if let Some(pending) = &self.sse_pending {
            if let Some(failure) = self
                .sse_failure
                .as_ref()
                .and_then(|f| f.lock().ok())
                .and_then(|g| g.clone())
            {
                return Err(failure);
            }
            let (tx, rx) = oneshot::channel();
            pending
                .lock()
                .map_err(|_| "MCP SSE lock poisoned")?
                .insert(id, tx);
            let _guard = SsePendingGuard {
                pending: pending.clone(),
                id,
            };
            let res = tokio::time::timeout(timeout, async {
                let resp = req
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| format!("MCP POST failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("MCP server returned HTTP {}", resp.status()));
                }
                rx.await
                    .map_err(|_| "MCP SSE response channel closed".to_string())?
            })
            .await;
            return res.map_err(|_| format!("MCP request '{method}' timed out"))?;
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let resp = tokio::time::timeout_at(deadline, req.json(&payload).send())
            .await
            .map_err(|_| format!("MCP request '{method}' timed out"))?
            .map_err(|e| format!("MCP HTTP request failed: {e}"))?;
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            if let Ok(mut guard) = self.session_id.lock() {
                *guard = Some(sid.to_string());
            }
        }
        if !resp.status().is_success() {
            return Err(format!("MCP server returned HTTP {}", resp.status()));
        }
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if ct.contains("text/event-stream") {
            return tokio::time::timeout_at(
                deadline,
                read_sse_response_for_id(resp, id, MAX_MCP_FRAME_BYTES),
            )
            .await
            .map_err(|_| format!("MCP response '{method}' timed out"))?;
        }
        let bytes = tokio::time::timeout_at(deadline, read_bounded_bytes(resp, MAX_MCP_FRAME_BYTES))
            .await
            .map_err(|_| format!("MCP response '{method}' timed out"))??;
        let text = String::from_utf8_lossy(&bytes);
        let msg: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("Invalid MCP JSON response: {e}"))?;
        if let Some(error) = msg.get("error") {
            let err_text = error
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("MCP server returned an error");
            return Err(err_text.to_string());
        }
        Ok(msg.get("result").cloned().unwrap_or(serde_json::Value::Null))
    }

    async fn shutdown(&self) {
        if let Some(reader) = &self.sse_reader {
            reader.abort();
        }
        if let Some(pending) = &self.sse_pending {
            if let Ok(mut map) = pending.lock() {
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err("MCP transport closed".into()));
                }
            }
        }
    }
}

impl McpClient {
    pub async fn connect(config: &McpServerConfig, cwd: &str) -> Result<Self, String> {
        match config.transport {
            McpTransport::Stdio => StdioMcpClient::connect(config, cwd).await.map(Self::Stdio),
            McpTransport::Http | McpTransport::Sse => RemoteMcpClient::connect(config, config.transport)
                .await
                .map(Self::Remote),
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.request_with_timeout(method, params, MCP_REQUEST_TIMEOUT)
            .await
    }

    pub async fn request_with_timeout(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        match self {
            Self::Stdio(c) => c.request_with_timeout(method, params, timeout).await,
            Self::Remote(c) => c.request_with_timeout(method, params, timeout).await,
        }
    }

    pub async fn list_tools(&self) -> Result<Vec<serde_json::Value>, String> {
        let mut tools = Vec::new();
        let mut params = serde_json::json!({});
        let mut seen = std::collections::HashSet::new();
        let mut bytes = 0;
        for _ in 0..64 {
            let result = self.request("tools/list", params).await?;
            let page = result
                .get("tools")
                .and_then(|value| value.as_array())
                .ok_or("MCP tools/list missing tools array")?;
            bytes += serde_json::to_vec(&result)
                .map_err(|e| e.to_string())?
                .len();
            if tools.len() + page.len() > 4096 || bytes > 8 * MAX_MCP_FRAME_BYTES {
                return Err("MCP tool catalog exceeds limit".into());
            }
            tools.extend(page.iter().cloned());
            match result.get("nextCursor") {
                None | Some(serde_json::Value::Null) => return Ok(tools),
                Some(cursor) => {
                    let cursor = cursor.as_str().ok_or("MCP next cursor must be a string")?;
                    if !seen.insert(cursor.to_string()) {
                        return Err("MCP tools/list repeated cursor".into());
                    }
                    params = serde_json::json!({"cursor":cursor});
                }
            }
        }
        Err("MCP tool pagination exceeds 64 pages".into())
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.request(
            "tools/call",
            serde_json::json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    pub async fn shutdown(&self) {
        match self {
            Self::Stdio(c) => c.shutdown().await,
            Self::Remote(c) => c.shutdown().await,
        }
    }

    #[cfg(test)]
    fn stdio(&self) -> &StdioMcpClient {
        match self {
            Self::Stdio(c) => c,
            Self::Remote(_) => panic!("Expected stdio MCP client"),
        }
    }
}

pub struct McpManager {
    clients: Vec<McpClient>,
    calls: HashMap<String, (McpClient, String)>,
    pub tools: Vec<serde_json::Value>,
    pub warnings: Vec<String>,
}

impl McpManager {
    pub async fn connect(configs: &[McpServerConfig], cwd: &str) -> Self {
        let mut manager = Self {
            clients: Vec::new(),
            calls: HashMap::new(),
            tools: Vec::new(),
            warnings: Vec::new(),
        };
        let enabled_configs: Vec<_> = configs.iter().filter(|c| c.enabled).cloned().collect();
        let connect_futures = enabled_configs.iter().map(|config| {
            let cwd = cwd.to_string();
            async move {
                match McpClient::connect(config, &cwd).await {
                    Ok(client) => match client.list_tools().await {
                        Ok(tools) => (config, Ok((client, tools))),
                        Err(error) => {
                            let _ = client.shutdown().await;
                            (config, Err(format!("MCP '{}': {error}", config.name)))
                        }
                    },
                    Err(error) => (config, Err(error)),
                }
            }
        });
        let results = futures_util::future::join_all(connect_futures).await;

        for (config, res) in results {
            match res {
                Ok((client, tools)) => {
                    for tool in tools {
                        let Some(original_name) =
                            tool.get("name").and_then(|value| value.as_str())
                        else {
                            continue;
                        };
                        let base_alias = build_alias(&config.id, original_name, None);
                        let mut alias = base_alias.clone();
                        let mut suffix = 2;
                        while manager.calls.contains_key(&alias) {
                            alias = build_alias(&config.id, original_name, Some(suffix));
                            suffix += 1;
                        }
                        let description = tool
                            .get("description")
                            .and_then(|value| value.as_str())
                            .unwrap_or("External MCP tool");
                        let parameters = tool
                            .get("inputSchema")
                            .or_else(|| tool.get("input_schema"))
                            .cloned()
                            .unwrap_or_else(
                                || serde_json::json!({"type":"object","properties":{}}),
                            );
                        manager.tools.push(serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": alias,
                                "description": format!("[MCP: {}] {}", config.name, description),
                                "parameters": parameters,
                            }
                        }));
                        manager
                            .calls
                            .insert(alias, (client.clone(), original_name.to_string()));
                    }
                    manager.clients.push(client);
                }
                Err(error) => manager.warnings.push(error),
            }
        }
        manager
    }

    pub fn contains(&self, name: &str) -> bool {
        self.calls.contains_key(name)
    }

    pub async fn call(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let (client, original_name) = self
            .calls
            .get(name)
            .ok_or_else(|| format!("Unknown MCP tool alias: {name}"))?;
        client.call_tool(original_name, arguments).await
    }

    pub async fn shutdown(&self) {
        for client in &self.clients {
            client.shutdown().await;
        }
    }
}

pub fn result_text(value: &serde_json::Value) -> String {
    let mut text = unbounded_result_text(value);
    if text.len() > 200_000 {
        let mut end = 200_000;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[MCP result truncated at 200000 bytes]");
    }
    text
}

fn unbounded_result_text(value: &serde_json::Value) -> String {
    if let Some(content) = value.get("content").and_then(|value| value.as_array()) {
        let text = content
            .iter()
            .filter_map(|item| item.get("text").and_then(|value| value.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            return text;
        }
    }
    serde_json::to_string_pretty(value)
        .unwrap_or_else(|_| "MCP returned an unserializable result".into())
}

fn sanitize_name(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "server".into()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// Providers (OpenAI, Anthropic, ...) reject function names longer than 64
/// characters, which would fail the whole request. Native tool names are all
/// short, so MCP aliases have to be capped explicitly.
const MAX_ALIAS_CHARS: usize = 64;
/// Room reserved for the longest de-duplication suffix (`_9999`).
const ALIAS_SUFFIX_CHARS: usize = 5;

fn build_alias(server_id: &str, tool_name: &str, suffix: Option<u32>) -> String {
    let base = format!(
        "mcp__{}__{}",
        sanitize_name(server_id),
        sanitize_name(tool_name)
    );
    match suffix {
        None => base.chars().take(MAX_ALIAS_CHARS).collect(),
        Some(suffix) => {
            // Reserve room for the suffix before capping, so a suffixed alias
            // can never push the name back over the limit.
            let head: String = base
                .chars()
                .take(MAX_ALIAS_CHARS - ALIAS_SUFFIX_CHARS)
                .collect();
            let suffix = format!("_{suffix}");
            let keep = MAX_ALIAS_CHARS.saturating_sub(suffix.chars().count());
            let head: String = head.chars().take(keep).collect();
            format!("{head}{suffix}")
        }
    }
}

pub async fn list_server_tools(
    config: &McpServerConfig,
    cwd: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let client = McpClient::connect(config, cwd).await?;
    let result = client.list_tools().await;
    client.shutdown().await;
    result
}

pub async fn call_server_tool(
    config: &McpServerConfig,
    cwd: &str,
    name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let client = McpClient::connect(config, cwd).await?;
    let result = client.call_tool(name, arguments).await;
    client.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_config(script: &str) -> McpServerConfig {
        let mut config = audit_server_config();
        config.args = vec!["-e".into(), script.into()];
        config
    }

    #[tokio::test]
    async fn discovery_follows_pages_and_rejects_cursor_cycles() {
        let script = r#"
const rl = require('readline').createInterface({input:process.stdin});
rl.on('line', line => {
 const m=JSON.parse(line), send=result=>process.stdout.write(JSON.stringify({jsonrpc:'2.0',id:m.id,result})+'\n');
 if(m.method==='initialize') send({});
 if(m.method==='tools/list') send(m.params.cursor ? {tools:[{name:'second',inputSchema:{type:'object'}}]} : {tools:[{name:'first'}],nextCursor:'page2'});
 if(m.method==='tools/call') send({content:[{text:m.params.name}]});
});"#;
        let manager = McpManager::connect(&[server_config(script)], &audit_cwd()).await;
        assert!(manager.warnings.is_empty(), "{:?}", manager.warnings);
        assert_eq!(manager.tools.len(), 2);
        assert!(manager.contains("mcp__mock__second"));
        assert_eq!(
            result_text(
                &manager
                    .call("mcp__mock__second", serde_json::json!({}))
                    .await
                    .unwrap()
            ),
            "second"
        );
        manager.shutdown().await;
        let cycle = script.replace(
            "m.params.cursor ? {tools:[{name:'second',inputSchema:{type:'object'}}]} : ",
            "",
        );
        let client = McpClient::connect(&server_config(&cycle), &audit_cwd())
            .await
            .unwrap();
        assert!(client.list_tools().await.unwrap_err().contains("cursor"));
        client.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_frames_fail_and_transport_is_closed() {
        let script = r#"
const rl=require('readline').createInterface({input:process.stdin});
rl.on('line',line=>{
 const m=JSON.parse(line);
 if(m.method==='initialize') process.stdout.write(JSON.stringify({id:m.id,result:{}})+'\n');
 if(m.method==='tools/list') process.stdout.write('x'.repeat(2*1024*1024));
});"#;
        let client = McpClient::connect(&server_config(script), &audit_cwd())
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), client.list_tools()).await;
        client.shutdown().await;
        let error = result
            .expect("oversized frame must fail before request timeout")
            .unwrap_err();
        assert!(error.contains("frame"), "{error}");
        assert!(client.stdio().shared.pending.lock().unwrap().is_empty());
        assert!(client.stdio().child.lock().await.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    async fn full_request_deadline_covers_blocked_stdin_and_pending_cleanup() {
        let script = r#"
const rl=require('readline').createInterface({input:process.stdin});
rl.on('line',line=>{
 const m=JSON.parse(line);
 if(m.method==='initialize') process.stdout.write(JSON.stringify({id:m.id,result:{}})+'\n');
 if(m.method==='fixture/ready') { process.stdout.write(JSON.stringify({id:m.id,result:{ready:true}})+'\n'); process.stdin.pause(); rl.pause(); setInterval(()=>{},1000); }
});"#;
        let client = McpClient::connect(&server_config(script), &audit_cwd())
            .await
            .unwrap();
        // Explicit server handshake separates process startup from blocked-write timing.
        assert_eq!(
            client
                .request("fixture/ready", serde_json::json!({}))
                .await
                .unwrap()["ready"],
            true
        );
        let params = serde_json::json!({"text":"x".repeat(800_000)});
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(6),
            client.request_with_timeout("blocked", params, Duration::from_millis(150)),
        )
        .await;
        let request_elapsed = started.elapsed();
        client.shutdown().await;
        assert!(result.unwrap().unwrap_err().contains("timed out"));
        // Child-tree cleanup has a separate production bound, not the request deadline.
        assert!(request_elapsed < Duration::from_secs(6));
        assert!(client.stdio().shared.pending.lock().unwrap().is_empty());
        assert!(client.stdio().child.lock().await.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    async fn dropping_request_removes_pending_entry() {
        let script = r#"
require('readline').createInterface({input:process.stdin}).on('line',line=>{
 const m=JSON.parse(line); if(m.method==='initialize') process.stdout.write(JSON.stringify({id:m.id,result:{}})+'\n');
});"#;
        let client = McpClient::connect(&server_config(script), &audit_cwd())
            .await
            .unwrap();
        assert!(tokio::time::timeout(
            Duration::from_millis(50),
            client.request("never", serde_json::json!({}))
        )
        .await
        .is_err());
        assert!(client.stdio().shared.pending.lock().unwrap().is_empty());
        client.shutdown().await;
    }

    #[test]
    fn published_result_text_has_utf8_safe_byte_cap() {
        let text = "雪".repeat(100_000);
        let result = result_text(&serde_json::json!({"content":[{"text":text}]}));
        assert!(result.len() <= 200_100);
        assert!(result.contains("truncated"));
    }

    #[tokio::test]
    async fn dropping_last_client_stops_reader_and_child() {
        let client = McpClient::connect(&audit_server_config(), &audit_cwd())
            .await
            .unwrap();
        let stdio = client.stdio();
        let child = stdio.child.clone();
        let reader = Arc::downgrade(&stdio.reader);
        drop(client);
        // Poll observable teardown rather than assuming taskkill + process scheduling
        // always completes within a fixed 200ms on a parallel test runner.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if reader.upgrade().is_none() && child.lock().await.try_wait().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("last-client drop must reap the child and reader");
    }

    #[test]
    fn aliases_are_provider_safe() {
        assert_eq!(sanitize_name("My Server!"), "my_server");
        assert_eq!(sanitize_name("***"), "server");
    }

    #[test]
    fn extracts_mcp_text_content() {
        let value = serde_json::json!({"content":[{"type":"text","text":"one"},{"type":"text","text":"two"}]});
        assert_eq!(result_text(&value), "one\ntwo");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn json_rpc_stdio_round_trip_with_real_child_process() {
        let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const m = JSON.parse(line);
  const send = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result }) + '\n');
  if (m.method === 'initialize') send({ protocolVersion: '2024-11-05', capabilities: { tools: {} }, serverInfo: { name: 'mock', version: '1' } });
  if (m.method === 'tools/list') send({ tools: [{ name: 'echo', description: 'Echo text', inputSchema: { type: 'object', properties: { text: { type: 'string' } } } }] });
  if (m.method === 'tools/call') send({ content: [{ type: 'text', text: m.params.arguments.text }] });
});
"#;
        let config = McpServerConfig {
            id: "mock".into(),
            name: "Mock MCP".into(),
            command: "node".into(),
            args: vec!["-e".into(), script.into()],
            env: HashMap::new(),
            enabled: true,
            ..Default::default()
        };
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let client = McpClient::connect(&config, &cwd).await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools[0]["name"], "echo");
        let result = client
            .call_tool("echo", serde_json::json!({"text":"mcp-ok"}))
            .await
            .unwrap();
        assert_eq!(result_text(&result), "mcp-ok");
        client.shutdown().await;
    }

    /// Mock MCP server exercising alias de-duplication, schema forwarding and
    /// server-side errors.
    const AUDIT_SERVER_SCRIPT: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const m = JSON.parse(line);
  const send = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result }) + '\n');
  const fail = (message) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, error: { code: -32000, message } }) + '\n');
  if (m.method === 'initialize') send({ protocolVersion: '2024-11-05', capabilities: { tools: {} }, serverInfo: { name: 'mock', version: '1' } });
  if (m.method === 'tools/list') send({ tools: [
    { name: 'echo', description: 'Echo text back', inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] } },
    { name: 'Echo Text', description: 'Second echo', inputSchema: { type: 'object', properties: { text: { type: 'string' } } } },
    { name: 'echo-text', description: 'Third echo', inputSchema: { type: 'object', properties: { extra: { type: 'boolean' } } } },
    { name: 'boom', description: 'Always fails', inputSchema: { type: 'object', properties: {} } },
    { name: 'no-schema', description: 'Missing schema' }
  ]});
  if (m.method === 'tools/call') {
    if (m.params.name === 'boom') fail('boom exploded');
    else send({ content: [{ type: 'text', text: 'called:' + m.params.name }] });
  }
});
"#;

    fn audit_server_config() -> McpServerConfig {
        McpServerConfig {
            id: "mock".into(),
            name: "Mock MCP".into(),
            command: "node".into(),
            args: vec!["-e".into(), AUDIT_SERVER_SCRIPT.into()],
            env: HashMap::new(),
            enabled: true,
            ..Default::default()
        }
    }

    fn audit_cwd() -> String {
        std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    fn published_alias(tool: &serde_json::Value) -> String {
        tool.pointer("/function/name")
            .and_then(|value| value.as_str())
            .expect("published tool must expose a function name")
            .to_string()
    }

    /// (a) The alias advertised to the model must be exactly the alias the
    /// dispatcher accepts, including de-duplicated names.
    /// (b) Description and JSON schema must survive publication.
    /// (c) MCP server errors must reach the caller as a plain error string,
    /// the same shape native tool errors use.
    #[cfg(windows)]
    #[tokio::test]
    async fn mcp_aliases_schema_and_errors_match_the_native_tool_contract() {
        let manager = McpManager::connect(&[audit_server_config()], &audit_cwd()).await;
        assert!(
            manager.warnings.is_empty(),
            "unexpected connect warnings: {:?}",
            manager.warnings
        );

        // --- (a) published alias == accepted alias -------------------------
        let published: Vec<String> = manager.tools.iter().map(published_alias).collect();
        assert_eq!(
            published,
            vec![
                "mcp__mock__echo",
                "mcp__mock__echo_text",
                "mcp__mock__echo_text_2",
                "mcp__mock__boom",
                "mcp__mock__no_schema",
            ],
            "alias generation and de-duplication must be deterministic"
        );
        for alias in &published {
            assert!(
                manager.contains(alias),
                "dispatcher must accept the published alias {alias}"
            );
        }
        assert!(!manager.contains("mcp__mock__echo_text_3"));
        assert!(!manager.contains("echo"), "raw MCP names must not leak");

        // Each alias must route back to its own original tool name.
        for (alias, expected_original) in [
            ("mcp__mock__echo", "echo"),
            ("mcp__mock__echo_text", "Echo Text"),
            ("mcp__mock__echo_text_2", "echo-text"),
        ] {
            let value = manager
                .call(alias, serde_json::json!({"text": "x"}))
                .await
                .unwrap_or_else(|error| panic!("{alias} must be callable: {error}"));
            assert_eq!(
                result_text(&value),
                format!("called:{expected_original}"),
                "{alias} must dispatch to its own original tool"
            );
        }

        // --- (b) description and schema forwarded intact -------------------
        let find = |alias: &str| {
            manager
                .tools
                .iter()
                .find(|tool| published_alias(tool) == alias)
                .unwrap_or_else(|| panic!("missing published tool {alias}"))
                .clone()
        };
        let echo = find("mcp__mock__echo");
        let description = echo["function"]["description"].as_str().unwrap();
        assert!(
            description.contains("Echo text back"),
            "original description must survive: {description}"
        );
        assert!(
            description.contains("Mock MCP"),
            "server attribution must be present: {description}"
        );
        assert_eq!(
            echo["function"]["parameters"],
            serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
            "inputSchema must be forwarded verbatim"
        );
        // A schema that only differs per tool must not be shared or dropped.
        assert_eq!(
            find("mcp__mock__echo_text_2")["function"]["parameters"],
            serde_json::json!({"type":"object","properties":{"extra":{"type":"boolean"}}}),
        );
        // A missing inputSchema must fall back to an empty object schema.
        assert_eq!(
            find("mcp__mock__no_schema")["function"]["parameters"],
            serde_json::json!({"type":"object","properties":{}}),
        );
        // Every published tool must carry the same envelope as native tools.
        for tool in &manager.tools {
            assert_eq!(tool["type"], "function");
            assert!(tool["function"]["parameters"].is_object());
        }

        // --- (c) MCP server errors ----------------------------------------
        let error = manager
            .call("mcp__mock__boom", serde_json::json!({}))
            .await
            .expect_err("a failing MCP tool must surface an error");
        assert_eq!(
            error, "boom exploded",
            "the server message must reach the caller unwrapped"
        );
        // The same call through an unknown alias is refused, like native tools.
        let unknown = manager
            .call("mcp__mock__nope", serde_json::json!({}))
            .await
            .expect_err("unknown aliases must be refused");
        assert!(unknown.contains("mcp__mock__nope"), "{unknown}");

        manager.shutdown().await;
    }

    /// Native tool names are short; MCP aliases are built from the server id and
    /// the tool name, so they can grow far past what providers accept (OpenAI
    /// and Anthropic both cap function names at 64 characters and reject the
    /// whole request otherwise).
    #[cfg(windows)]
    #[tokio::test]
    async fn mcp_aliases_stay_within_the_provider_function_name_limit() {
        let long_id = "a".repeat(80);
        let long_name = "b".repeat(80);
        let other_long_name = "c".repeat(80);
        let script = format!(
            r#"
const rl = require('readline').createInterface({{ input: process.stdin }});
rl.on('line', (line) => {{
  const m = JSON.parse(line);
  const send = (result) => process.stdout.write(JSON.stringify({{ jsonrpc: '2.0', id: m.id, result }}) + '\n');
  if (m.method === 'initialize') send({{ protocolVersion: '2024-11-05', capabilities: {{ tools: {{}} }}, serverInfo: {{ name: 'mock', version: '1' }} }});
  if (m.method === 'tools/list') send({{ tools: [
    {{ name: '{long_name}', description: 'Long tool', inputSchema: {{ type: 'object', properties: {{}} }} }},
    {{ name: '{other_long_name}', description: 'Colliding long tool', inputSchema: {{ type: 'object', properties: {{}} }} }}
  ]}});
  if (m.method === 'tools/call') send({{ content: [{{ type: 'text', text: 'called:' + m.params.name }}] }});
}});
"#
        );
        let config = McpServerConfig {
            id: long_id.clone(),
            name: "Long MCP".into(),
            command: "node".into(),
            args: vec!["-e".into(), script],
            env: HashMap::new(),
            enabled: true,
            ..Default::default()
        };

        let manager = McpManager::connect(&[config], &audit_cwd()).await;
        assert!(
            manager.warnings.is_empty(),
            "unexpected warnings: {:?}",
            manager.warnings
        );

        let published: Vec<String> = manager.tools.iter().map(published_alias).collect();
        assert_eq!(published.len(), 2);
        for alias in &published {
            assert!(
                alias.chars().count() <= 64,
                "alias {alias} ({} chars) exceeds the provider function-name limit",
                alias.chars().count()
            );
            assert!(
                manager.contains(alias),
                "the shortened alias must still be the one the dispatcher accepts"
            );
            let value = manager
                .call(alias, serde_json::json!({}))
                .await
                .unwrap_or_else(|error| panic!("{alias} must be callable: {error}"));
            assert!(result_text(&value).starts_with("called:"), "{value}");
        }
        // The two long names sanitize to different bases, so both stay distinct.
        assert_ne!(published[0], published[1]);

        manager.shutdown().await;
    }

    /// De-duplication must keep working once aliases are capped, and the
    /// suffix must stay inside the limit.
    #[cfg(windows)]
    #[tokio::test]
    async fn mcp_alias_dedup_survives_the_length_cap() {
        // Three tools whose names all sanitize to the same base.
        let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const m = JSON.parse(line);
  const send = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result }) + '\n');
  if (m.method === 'initialize') send({ protocolVersion: '2024-11-05', capabilities: { tools: {} }, serverInfo: { name: 'mock', version: '1' } });
  if (m.method === 'tools/list') send({ tools: [
    { name: 'same name', description: 'one', inputSchema: { type: 'object', properties: {} } },
    { name: 'same-name', description: 'two', inputSchema: { type: 'object', properties: {} } },
    { name: 'same_name', description: 'three', inputSchema: { type: 'object', properties: {} } }
  ]});
  if (m.method === 'tools/call') send({ content: [{ type: 'text', text: 'called:' + m.params.name }] });
});
"#;
        let config = McpServerConfig {
            id: "srv".into(),
            name: "Dedup MCP".into(),
            command: "node".into(),
            args: vec!["-e".into(), script.into()],
            env: HashMap::new(),
            enabled: true,
            ..Default::default()
        };

        let manager = McpManager::connect(&[config], &audit_cwd()).await;
        let published: Vec<String> = manager.tools.iter().map(published_alias).collect();
        assert_eq!(
            published,
            vec![
                "mcp__srv__same_name",
                "mcp__srv__same_name_2",
                "mcp__srv__same_name_3"
            ]
        );
        for alias in &published {
            assert!(alias.chars().count() <= 64, "{alias} is too long");
            assert!(manager.contains(alias));
            let value = manager.call(alias, serde_json::json!({})).await.unwrap();
            assert!(result_text(&value).starts_with("called:"), "{value}");
        }
        manager.shutdown().await;
    }

    /// Short aliases must be left exactly as they were.
    #[test]
    fn short_mcp_aliases_are_not_reshaped() {
        assert_eq!(build_alias("mock", "echo", None), "mcp__mock__echo");
        assert_eq!(
            build_alias("My Server!", "Echo Text", None),
            "mcp__my_server__echo_text"
        );
        assert_eq!(build_alias("mock", "echo", Some(2)), "mcp__mock__echo_2");
    }

    /// Every de-duplication suffix must yield a distinct, in-limit alias, so the
    /// `while calls.contains_key(...)` loop can never spin forever.
    #[test]
    fn capped_mcp_aliases_stay_unique_for_every_dedup_suffix() {
        let long_id = "a".repeat(80);
        let long_name = "b".repeat(80);
        let base = build_alias(&long_id, &long_name, None);
        assert_eq!(base.chars().count(), MAX_ALIAS_CHARS);

        let mut seen = std::collections::HashSet::new();
        seen.insert(base);
        for suffix in 2..=2000u32 {
            let alias = build_alias(&long_id, &long_name, Some(suffix));
            assert!(
                alias.chars().count() <= MAX_ALIAS_CHARS,
                "suffix {suffix} produced a {}-char alias",
                alias.chars().count()
            );
            assert!(seen.insert(alias), "suffix {suffix} collided with another");
        }
    }

    #[tokio::test]
    async fn remote_http_mcp_round_trip() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let v: serde_json::Value = serde_json::from_str(body_str.trim()).unwrap_or_default();
                    let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    let id = v.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    let resp_body = match method {
                        "initialize" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "protocolVersion": "2024-11-05", "capabilities": { "tools": {} } }
                        }).to_string(),
                        "tools/list" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "tools": [{ "name": "ping", "description": "Ping remote", "inputSchema": { "type": "object", "properties": {} } }] }
                        }).to_string(),
                        "tools/call" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "content": [{ "type": "text", "text": "pong-http" }] }
                        }).to_string(),
                        _ => String::new(),
                    };
                    let status = if resp_body.is_empty() { "202 Accepted" } else { "200 OK" };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });

        let config = McpServerConfig {
            id: "remote".into(),
            name: "Remote HTTP".into(),
            transport: McpTransport::Http,
            url: format!("http://{addr}/mcp"),
            enabled: true,
            ..Default::default()
        };
        let manager = McpManager::connect(&[config], "").await;
        assert!(manager.warnings.is_empty(), "{:?}", manager.warnings);
        assert!(manager.contains("mcp__remote__ping"));
        let res = manager.call("mcp__remote__ping", serde_json::json!({})).await.unwrap();
        assert_eq!(result_text(&res), "pong-http");
        manager.shutdown().await;
        server.abort();
    }

    #[test]
    fn sse_framing_utf8_same_origin_and_id_matching_are_strict() {
        // Same-origin enforcement
        let base = url::Url::parse("https://mcp.example.com/sse").unwrap();
        let ok = url::Url::parse("https://mcp.example.com/messages?id=1").unwrap();
        let evil = url::Url::parse("http://169.254.169.254/latest/meta-data").unwrap();
        assert!(same_origin(&base, &ok));
        assert!(!same_origin(&base, &evil));

        // Raw byte SSE boundary scan preserves multi-byte UTF-8 across chunk splits.
        let mut buf = Vec::new();
        let payload = "data: {\"text\":\"日本語\"}\n\n";
        let bytes = payload.as_bytes();
        let mid = bytes.iter().position(|&b| b >= 0x80).unwrap() + 1;
        buf.extend_from_slice(&bytes[..mid]);
        assert!(find_sse_event_boundary(&buf).is_none());
        buf.extend_from_slice(&bytes[mid..]);
        let (end, sep) = find_sse_event_boundary(&buf).unwrap();
        let raw = std::str::from_utf8(&buf[..end]).unwrap();
        assert!(raw.contains("日本語"));
        assert_eq!(sep, 2);

        // JSON-RPC ID matching rejects mismatched IDs instead of returning wrong response.
        let wrong_id = serde_json::json!({"jsonrpc": "2.0", "id": 99, "result": {"ok": true}});
        let right_id = serde_json::json!({"jsonrpc": "2.0", "id": 42, "result": {"ok": true}});
        assert!(parse_jsonrpc_for_id(&wrong_id.to_string(), 42).is_none());
        assert!(parse_jsonrpc_for_id(&right_id.to_string(), 42).is_some());
    }
}
