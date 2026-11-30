use super::policy::EffectivePolicy;
use super::storage::load_settings;
use super::tools::{new_artifact, validate_public_url, ToolContext, ToolExecutionResult};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const MAX_BROWSER_SESSIONS: usize = 4;
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SCREENSHOT_BASE64_BYTES: usize = 4 * 1024 * 1024;
const MAX_SNAPSHOT_TEXT_CHARS: usize = 12_000;

struct BrowserSession {
    child: Mutex<Child>,
    profile_dir: PathBuf,
    ws: Mutex<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    next_id: Mutex<u64>,
}

async fn kill_browser_process_tree(child: &mut Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                super::create_hidden_command("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
            .await;
        }
        #[cfg(unix)]
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                super::create_hidden_command("kill")
                    .args(["-KILL", "--", &format!("-{pid}")])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
            .await;
        }
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
    }
}

impl BrowserSession {
    async fn cdp(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let id = {
            let mut guard = self.next_id.lock().await;
            let current = *guard;
            *guard += 1;
            current
        };
        let payload = serde_json::json!({ "id": id, "method": method, "params": params });
        let mut ws = self.ws.lock().await;
        tokio::time::timeout(CDP_COMMAND_TIMEOUT, async {
            ws.send(Message::Text(payload.to_string().into()))
                .await
                .map_err(|e| format!("CDP send failed ({method}): {e}"))?;
            loop {
                match ws.next().await {
                    Some(Ok(Message::Text(txt))) => {
                        if txt.len() > 8 * 1024 * 1024 {
                            return Err(format!("CDP response too large for {method}"));
                        }
                        let val: serde_json::Value = match serde_json::from_str(&txt) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        if val.get("id").and_then(|v| v.as_u64()) == Some(id) {
                            if let Some(err) = val.get("error") {
                                let msg = err
                                    .get("message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Unknown CDP error");
                                return Err(format!("CDP error ({method}): {msg}"));
                            }
                            return Ok(val.get("result").cloned().unwrap_or(serde_json::json!({})));
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return Err("Browser DevTools connection closed".into());
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(format!("CDP read error: {e}")),
                }
            }
        })
        .await
        .map_err(|_| format!("CDP command timed out: {method}"))?
    }

    async fn navigate_and_wait(
        &self,
        url: &str,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let id = {
            let mut guard = self.next_id.lock().await;
            let current = *guard;
            *guard += 1;
            current
        };
        let payload = serde_json::json!({
            "id": id,
            "method": "Page.navigate",
            "params": { "url": url }
        });
        let mut ws = self.ws.lock().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        let mut nav_ack = false;
        let mut frame_id: Option<String> = None;

        ws.send(Message::Text(payload.to_string().into()))
            .await
            .map_err(|e| format!("CDP send failed (Page.navigate): {e}"))?;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return if nav_ack {
                    Ok(())
                } else {
                    Err("Browser navigation timed out".into())
                };
            }
            let frame = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("Cancelled during browser navigation".into()),
                res = tokio::time::timeout(remaining, ws.next()) => {
                    match res {
                        Ok(item) => item,
                        Err(_) => return if nav_ack { Ok(()) } else { Err("Browser navigation timed out".into()) },
                    }
                }
            };
            match frame {
                Some(Ok(Message::Text(txt))) => {
                    if txt.len() > 8 * 1024 * 1024 {
                        continue;
                    }
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) else {
                        continue;
                    };
                    if val.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("Unknown CDP navigate error");
                            return Err(format!("CDP error (Page.navigate): {msg}"));
                        }
                        if let Some(err_text) = val
                            .get("result")
                            .and_then(|r| r.get("errorText"))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            return Err(format!("Navigation failed: {err_text}"));
                        }
                        frame_id = val
                            .get("result")
                            .and_then(|r| r.get("frameId"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        nav_ack = true;
                        continue;
                    }
                    if nav_ack {
                        let ev_method = val.get("method").and_then(|v| v.as_str());
                        if ev_method == Some("Page.loadEventFired") {
                            return Ok(());
                        }
                        if ev_method == Some("Page.frameStoppedLoading") {
                            let ev_frame = val
                                .get("params")
                                .and_then(|p| p.get("frameId"))
                                .and_then(|v| v.as_str());
                            if frame_id.is_none() || ev_frame == frame_id.as_deref() {
                                return Ok(());
                            }
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err("Browser DevTools connection closed".into());
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(format!("CDP read error: {e}")),
            }
        }
    }

    async fn evaluate(&self, expression: &str) -> Result<serde_json::Value, String> {
        let res = self
            .cdp(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("Page script evaluation failed");
            return Err(desc.to_string());
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    async fn close(&self) {
        let mut child = self.child.lock().await;
        kill_browser_process_tree(&mut child).await;
        if self.profile_dir.exists() {
            // Brief retry on Windows if helper processes just released file locks.
            if tokio::fs::remove_dir_all(&self.profile_dir).await.is_err() {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let _ = tokio::fs::remove_dir_all(&self.profile_dir).await;
            }
        }
    }
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<BrowserSession>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<BrowserSession>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn launch_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn is_connection_fatal(err: &str) -> bool {
    err.contains("connection closed") || err.contains("CDP send failed") || err.contains("CDP read error")
}

async fn evict_if_dead(session_id: &str, err: &str) {
    if is_connection_fatal(err) {
        let _ = close_session(session_id).await;
    }
}

pub fn detect_chromium_binary(override_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = override_path.map(str::trim).filter(|s| !s.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("Configured browser binary does not exist: {raw}"));
    }

    #[cfg(target_os = "windows")]
    let candidates: Vec<PathBuf> = {
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        let pf86 =
            std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let mut list = vec![
            PathBuf::from(&pf).join(r"Google\Chrome\Application\chrome.exe"),
            PathBuf::from(&pf86).join(r"Google\Chrome\Application\chrome.exe"),
            PathBuf::from(&pf86).join(r"Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(&pf).join(r"Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(&pf).join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
        ];
        if !local.is_empty() {
            list.push(PathBuf::from(&local).join(r"Google\Chrome\Application\chrome.exe"));
            list.push(PathBuf::from(&local).join(r"Microsoft\Edge\Application\msedge.exe"));
        }
        list
    };

    #[cfg(target_os = "linux")]
    let candidates: Vec<PathBuf> = vec![
        PathBuf::from("/usr/bin/google-chrome"),
        PathBuf::from("/usr/bin/chromium"),
        PathBuf::from("/usr/bin/chromium-browser"),
        PathBuf::from("/usr/bin/microsoft-edge"),
        PathBuf::from("/usr/bin/brave-browser"),
        PathBuf::from("/snap/bin/chromium"),
    ];

    #[cfg(target_os = "macos")]
    let candidates: Vec<PathBuf> = vec![
        PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
        PathBuf::from("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
        PathBuf::from("/Applications/Chromium.app/Contents/MacOS/Chromium"),
    ];

    for path in &candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }

    if let Some(path_env) = std::env::var_os("PATH") {
        let names: &[&str] = if cfg!(windows) {
            &["chrome.exe", "msedge.exe", "chromium.exe", "brave.exe"]
        } else {
            &[
                "google-chrome",
                "chromium",
                "chromium-browser",
                "microsoft-edge",
                "brave-browser",
            ]
        };
        for dir in std::env::split_paths(&path_env) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }

    Err(
        "No Chromium, Chrome, Edge, or Brave executable found. Configure one in Settings -> Skills & MCP -> Browser Automation."
            .into(),
    )
}

fn is_explicit_local_dev_host(url: &Url) -> bool {
    match url.host_str() {
        Some(h) => {
            let h = h.to_ascii_lowercase();
            h == "localhost"
                || h.ends_with(".localhost")
                || h == "127.0.0.1"
                || h == "[::1]"
                || h == "::1"
        }
        None => false,
    }
}

pub async fn validate_browser_url(
    raw: &str,
    policy: Option<&EffectivePolicy>,
) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|e| format!("Invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only http:// and https:// URLs are supported by browser tools".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with embedded credentials are not allowed".into());
    }
    if let Some(p) = policy {
        p.check_url_allowed(&url)?;
    }
    if is_explicit_local_dev_host(&url) {
        return Ok(url);
    }
    validate_public_url(&url).await?;
    Ok(url)
}

pub fn resolve_target_selector(target: &str) -> String {
    let trimmed = target.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Some(rest) = unbracketed.strip_prefix('e') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return format!(r#"[data-aether-ref="{unbracketed}"]"#);
        }
    }
    trimmed.to_string()
}

async fn wait_for_devtools_ws_url(
    profile_dir: &Path,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let active_port_file = profile_dir.join("DevToolsActivePort");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let port: u16 = loop {
        if cancel.is_cancelled() {
            return Err("Cancelled while launching browser".into());
        }
        if let Ok(content) = tokio::fs::read_to_string(&active_port_file).await {
            if let Some(first_line) = content.lines().next() {
                if let Ok(p) = first_line.trim().parse::<u16>() {
                    if p > 0 {
                        break p;
                    }
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Timed out waiting for Chromium DevToolsActivePort".into());
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err("Cancelled while launching browser".into()),
            _ = tokio::time::sleep(Duration::from_millis(75)) => {}
        }
    };

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;
    let list_url = format!("http://127.0.0.1:{port}/json/list");
    loop {
        if cancel.is_cancelled() {
            return Err("Cancelled while launching browser".into());
        }
        if let Ok(resp) = client.get(&list_url).send().await {
            if let Ok(targets) = resp.json::<Vec<serde_json::Value>>().await {
                if let Some(ws_url) = targets
                    .iter()
                    .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                    .and_then(|t| t.get("webSocketDebuggerUrl"))
                    .and_then(|v| v.as_str())
                {
                    return Ok(ws_url.to_string());
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Timed out finding DevTools page WebSocket target".into());
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err("Cancelled while launching browser".into()),
            _ = tokio::time::sleep(Duration::from_millis(80)) => {}
        }
    }
}

async fn get_or_launch_session(
    session_id: &str,
    cancel: &CancellationToken,
) -> Result<Arc<BrowserSession>, String> {
    let key = if session_id.trim().is_empty() {
        "default"
    } else {
        session_id.trim()
    };
    {
        let map = sessions().lock().await;
        if let Some(existing) = map.get(key) {
            return Ok(Arc::clone(existing));
        }
    }

    // Serialize launches to prevent concurrent duplicate spawns and enforce MAX_BROWSER_SESSIONS strictly.
    let _launch_guard = launch_lock().lock().await;
    {
        let map = sessions().lock().await;
        if let Some(existing) = map.get(key) {
            return Ok(Arc::clone(existing));
        }
        if map.len() >= MAX_BROWSER_SESSIONS {
            return Err(
                "Maximum concurrent browser sessions (4) reached. Call browser_close first.".into(),
            );
        }
    }

    let settings = load_settings().await.ok();
    let binary = detect_chromium_binary(
        settings
            .as_ref()
            .and_then(|s| s.browser_executable_path.as_deref()),
    )?;

    let profile_dir = std::env::temp_dir().join(format!("aether-browser-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&profile_dir)
        .await
        .map_err(|e| format!("Failed creating browser temp profile: {e}"))?;

    let mut cmd = super::create_hidden_command(&binary);
    cmd.args([
        "--headless=new",
        "--remote-debugging-port=0",
        "--remote-debugging-address=127.0.0.1",
        &format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run",
        "--no-default-browser-check",
        "--no-proxy-server",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-gpu",
        "--window-size=1280,800",
        "about:blank",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning headless browser: {e}"))?;

    let ws_url = match wait_for_devtools_ws_url(&profile_dir, cancel).await {
        Ok(u) => u,
        Err(err) => {
            kill_browser_process_tree(&mut child).await;
            let _ = tokio::fs::remove_dir_all(&profile_dir).await;
            return Err(err);
        }
    };

    let (ws, _) = match tokio::select! {
        _ = cancel.cancelled() => Err("Cancelled while connecting to CDP WebSocket".to_string()),
        res = tokio::time::timeout(Duration::from_secs(5), connect_async(&ws_url)) => {
            match res {
                Ok(Ok(pair)) => Ok(pair),
                Ok(Err(e)) => Err(format!("Failed connecting to CDP WebSocket: {e}")),
                Err(_) => Err("Timed out connecting to CDP WebSocket".into()),
            }
        }
    } {
        Ok(pair) => pair,
        Err(err) => {
            kill_browser_process_tree(&mut child).await;
            let _ = tokio::fs::remove_dir_all(&profile_dir).await;
            return Err(err);
        }
    };

    let session = Arc::new(BrowserSession {
        child: Mutex::new(child),
        profile_dir,
        ws: Mutex::new(ws),
        next_id: Mutex::new(1),
    });
    let _ = session.cdp("Page.enable", serde_json::json!({})).await;

    let mut map = sessions().lock().await;
    map.insert(key.to_string(), Arc::clone(&session));
    Ok(session)
}

pub async fn close_session(session_id: &str) -> bool {
    let key = if session_id.trim().is_empty() {
        "default"
    } else {
        session_id.trim()
    };
    let removed = sessions().lock().await.remove(key);
    if let Some(sess) = removed {
        sess.close().await;
        true
    } else {
        false
    }
}

pub async fn close_all_sessions() {
    let drained: Vec<Arc<BrowserSession>> = {
        let mut map = sessions().lock().await;
        map.drain().map(|(_, s)| s).collect()
    };
    for sess in drained {
        sess.close().await;
    }
}

async fn enforce_current_page_policy(
    session: &BrowserSession,
    policy: Option<&EffectivePolicy>,
) -> Result<String, String> {
    let current = session
        .evaluate("location.href")
        .await?
        .as_str()
        .unwrap_or("")
        .to_string();
    if current.is_empty() || current == "about:blank" {
        return Ok(current);
    }
    if let Err(err) = validate_browser_url(&current, policy).await {
        let _ = session
            .cdp("Page.navigate", serde_json::json!({ "url": "about:blank" }))
            .await;
        return Err(format!("Blocked page '{current}': {err}"));
    }
    Ok(current)
}

pub async fn browser_navigate(
    args: &serde_json::Value,
    context: &ToolContext,
) -> Result<ToolExecutionResult, String> {
    let raw_url = args
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Missing required string argument: url")?;
    let parsed = validate_browser_url(raw_url, context.policy.as_ref()).await?;
    let session = get_or_launch_session(&context.session_id, &context.cancel).await?;
    if let Err(err) = session
        .navigate_and_wait(parsed.as_str(), &context.cancel)
        .await
    {
        evict_if_dead(&context.session_id, &err).await;
        return Err(err);
    }
    let final_url = match enforce_current_page_policy(&session, context.policy.as_ref()).await {
        Ok(u) => u,
        Err(err) => {
            evict_if_dead(&context.session_id, &err).await;
            return Err(err);
        }
    };
    let title = session
        .evaluate("document.title || ''")
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    Ok(ToolExecutionResult::success(
        format!("Navigated to {final_url} (title: \"{title}\")"),
        None,
    ))
}

pub async fn browser_snapshot(context: &ToolContext) -> Result<ToolExecutionResult, String> {
    let session = get_or_launch_session(&context.session_id, &context.cancel).await?;
    if let Err(err) = enforce_current_page_policy(&session, context.policy.as_ref()).await {
        evict_if_dead(&context.session_id, &err).await;
        return Err(err);
    }
    let script = format!(
        r#"(() => {{
            const els = Array.from(document.querySelectorAll('a,button,input,textarea,select,[role="button"],[role="link"],[tabindex]:not([tabindex="-1"])'))
              .filter(el => {{
                const r = el.getBoundingClientRect();
                const s = getComputedStyle(el);
                return s.visibility !== 'hidden' && s.display !== 'none' && (r.width > 0 || r.height > 0);
              }})
              .slice(0, 150);
            const items = els.map((el, i) => {{
              const ref = 'e' + (i + 1);
              el.setAttribute('data-aether-ref', ref);
              const tag = el.tagName.toLowerCase();
              const label = (el.getAttribute('aria-label') || el.innerText || el.value || el.placeholder || el.getAttribute('href') || '').trim().replace(/\s+/g, ' ').slice(0, 80);
              const role = el.getAttribute('role') || el.getAttribute('type') || '';
              return '[' + ref + '] <' + tag + (role ? ' type=' + role : '') + '> ' + label;
            }});
            const text = (document.body ? document.body.innerText : '').replace(/\s+/g, ' ').trim().slice(0, {MAX_SNAPSHOT_TEXT_CHARS});
            return {{ url: location.href, title: document.title || '', elements: items, text }};
        }})()"#
    );
    let data = match session.evaluate(&script).await {
        Ok(d) => d,
        Err(err) => {
            evict_if_dead(&context.session_id, &err).await;
            return Err(err);
        }
    };
    let url = data.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let title = data.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let elements = data
        .get("elements")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let text = data.get("text").and_then(|v| v.as_str()).unwrap_or("");
    Ok(ToolExecutionResult::success(
        format!("URL: {url}\nTitle: {title}\n\nInteractive Elements:\n{elements}\n\nVisible Text:\n{text}"),
        None,
    ))
}

pub async fn browser_click(
    args: &serde_json::Value,
    context: &ToolContext,
) -> Result<ToolExecutionResult, String> {
    let target = args
        .get("target")
        .and_then(|v| v.as_str())
        .ok_or("Missing required string argument: target")?;
    let selector = resolve_target_selector(target);
    let session = get_or_launch_session(&context.session_id, &context.cancel).await?;
    let sel_json = serde_json::to_string(&selector).map_err(|e| e.to_string())?;
    let script = format!(
        r#"(() => {{
            const el = document.querySelector({sel_json});
            if (!el) return {{ ok: false, error: 'Element not found for selector' }};
            el.scrollIntoView({{ block: 'center', inline: 'center' }});
            el.click();
            return {{ ok: true, url: location.href, tag: el.tagName.toLowerCase() }};
        }})()"#
    );
    let res = match session.evaluate(&script).await {
        Ok(r) => r,
        Err(err) => {
            evict_if_dead(&context.session_id, &err).await;
            return Err(err);
        }
    };
    if !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err(format!("Could not click '{target}': element not found"));
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let url = enforce_current_page_policy(&session, context.policy.as_ref()).await?;
    Ok(ToolExecutionResult::success(
        format!("Clicked '{target}' (current URL: {url})"),
        None,
    ))
}

pub async fn browser_type(
    args: &serde_json::Value,
    context: &ToolContext,
) -> Result<ToolExecutionResult, String> {
    let target = args
        .get("target")
        .and_then(|v| v.as_str())
        .ok_or("Missing required string argument: target")?;
    let text = args
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or("Missing required string argument: text")?;
    let submit = args.get("submit").and_then(|v| v.as_bool()).unwrap_or(false);
    let selector = resolve_target_selector(target);
    let session = get_or_launch_session(&context.session_id, &context.cancel).await?;
    let sel_json = serde_json::to_string(&selector).map_err(|e| e.to_string())?;
    let text_json = serde_json::to_string(text).map_err(|e| e.to_string())?;
    let submit_flag = if submit { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            const el = document.querySelector({sel_json});
            if (!el) return {{ ok: false }};
            el.focus();
            if ('value' in el) {{
              el.value = {text_json};
            }} else {{
              el.textContent = {text_json};
            }}
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            if ({submit_flag} && el.form) {{
              if (typeof el.form.requestSubmit === 'function') el.form.requestSubmit();
              else el.form.submit();
            }}
            return {{ ok: true }};
        }})()"#
    );
    let res = match session.evaluate(&script).await {
        Ok(r) => r,
        Err(err) => {
            evict_if_dead(&context.session_id, &err).await;
            return Err(err);
        }
    };
    if !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err(format!("Could not type into '{target}': element not found"));
    }
    if submit {
        tokio::time::sleep(Duration::from_millis(250)).await;
        enforce_current_page_policy(&session, context.policy.as_ref()).await?;
    }
    Ok(ToolExecutionResult::success(
        format!(
            "Typed into '{target}'{}",
            if submit { " and submitted form" } else { "" }
        ),
        None,
    ))
}

pub async fn browser_screenshot(
    args: &serde_json::Value,
    context: &ToolContext,
) -> Result<ToolExecutionResult, String> {
    let full_page = args
        .get("fullPage")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let session = get_or_launch_session(&context.session_id, &context.cancel).await?;
    let page_url = enforce_current_page_policy(&session, context.policy.as_ref()).await?;
    let res = match session
        .cdp(
            "Page.captureScreenshot",
            serde_json::json!({
                "format": "png",
                "captureBeyondViewport": full_page
            }),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => {
            evict_if_dead(&context.session_id, &err).await;
            return Err(err);
        }
    };
    let data = res
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or("CDP screenshot response missing base64 data")?;
    if data.len() > MAX_SCREENSHOT_BASE64_BYTES {
        return Err("Captured screenshot exceeds 4 MiB safety cap; try fullPage=false".into());
    }
    let display_url = if page_url.is_empty() { "page" } else { &page_url };
    let artifact = new_artifact(
        format!("Screenshot: {display_url}"),
        "image",
        None,
        format!("data:image/png;base64,{data}"),
        None,
    );
    Ok(ToolExecutionResult::success(
        format!("Captured screenshot of {display_url} (artifact attached)"),
        Some(artifact),
    ))
}

pub async fn browser_close(context: &ToolContext) -> Result<ToolExecutionResult, String> {
    let closed = close_session(&context.session_id).await;
    Ok(ToolExecutionResult::success(
        if closed {
            "Closed browser session and temporary profile.".into()
        } else {
            "No active browser session to close.".into()
        },
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::policy::{AccessPolicy, SecurityPolicyConfig};

    #[test]
    fn resolve_target_selector_converts_ref_tokens() {
        assert_eq!(resolve_target_selector("e12"), r#"[data-aether-ref="e12"]"#);
        assert_eq!(resolve_target_selector("[e4]"), r#"[data-aether-ref="e4"]"#);
        assert_eq!(resolve_target_selector("button.submit"), "button.submit");
    }

    #[test]
    fn detect_chromium_binary_rejects_missing_override() {
        assert!(detect_chromium_binary(Some("/nonexistent/chrome-bin")).is_err());
    }

    #[tokio::test]
    async fn browser_url_validation_allows_localhost_blocks_metadata_and_obeys_denylist() {
        let ok_local = validate_browser_url("http://127.0.0.1:3000/dashboard", None).await;
        assert!(ok_local.is_ok());

        let ok_localhost = validate_browser_url("http://localhost:5173/", None).await;
        assert!(ok_localhost.is_ok());

        for bad in [
            "http://169.254.169.254/latest/meta-data/",
            "http://192.168.1.10/",
            "http://10.0.0.1/",
            "file:///etc/passwd",
            "https://user:pass@example.com/",
        ] {
            assert!(
                validate_browser_url(bad, None).await.is_err(),
                "expected '{bad}' to be rejected"
            );
        }

        let policy = EffectivePolicy {
            execution_mode_override: None,
            security: SecurityPolicyConfig {
                domain_denylist: vec!["localhost".into(), "evil.example".into()],
                internet_policy: AccessPolicy::Allow,
                ..Default::default()
            },
            system_prompt_append: None,
            trusted: true,
            workspace_cwd: None,
        };
        assert!(validate_browser_url("http://localhost:5173/", Some(&policy))
            .await
            .is_err());
        assert!(validate_browser_url("https://evil.example/a", Some(&policy))
            .await
            .is_err());
    }
}
