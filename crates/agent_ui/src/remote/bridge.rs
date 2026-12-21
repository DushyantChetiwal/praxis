//! Cross-process bridge for Praxis Remote.
//!
//! Each profile runs in its own Praxis process, while Praxis Remote uses a
//! single GitHub gist and Nostr channel (`base_data_dir()/remote/state.json`).
//! Every running process registers a loopback TCP peer endpoint under
//! `base_data_dir()/remote/peers/<pid>.json`. The process holding `state.lock`
//! aggregates windows from all live peers into `status` and routes watched
//! snapshots and paired ops to whichever process owns the target window.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::channel::oneshot;
use gpui::{App, AppContext as _, AsyncApp, Task};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use util::ResultExt as _;

use super::{
    Watch, crypto, handle_paired, ordered_workspace_windows, snapshot, status, thread,
    with_workspace,
};

const STATUS_TIMEOUT: Duration = Duration::from_millis(600);
const OP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const FIRST_SYNTHETIC_WINDOW_ID: u64 = 0x4000_0000_0000_0001;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PeerRecord {
    pid: u32,
    port: u16,
    token: String,
    profile: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct PeerEndpoint {
    pub pid: u32,
    pub port: u16,
    pub token: String,
}

#[derive(Clone, Debug)]
pub(super) struct RemoteWindowTarget {
    pub endpoint: PeerEndpoint,
    pub local_window_id: u64,
}

struct BridgeRegistry {
    next_synthetic_id: u64,
    window_to_peer: HashMap<u64, RemoteWindowTarget>,
    peer_to_window: HashMap<(u32, u64), u64>,
    upload_routes: HashMap<String, PeerEndpoint>,
    image_routes: HashMap<String, PeerEndpoint>,
}

impl Default for BridgeRegistry {
    fn default() -> Self {
        Self {
            next_synthetic_id: FIRST_SYNTHETIC_WINDOW_ID,
            window_to_peer: HashMap::new(),
            peer_to_window: HashMap::new(),
            upload_routes: HashMap::new(),
            image_routes: HashMap::new(),
        }
    }
}

static REGISTRY: LazyLock<Mutex<BridgeRegistry>> =
    LazyLock::new(|| Mutex::new(BridgeRegistry::default()));

#[derive(Serialize, Deserialize)]
struct WireRequest {
    token: String,
    #[serde(flatten)]
    kind: WireKind,
}

#[derive(Serialize)]
struct WireRequestRef<'a> {
    token: &'a str,
    #[serde(flatten)]
    kind: &'a WireKind,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireKind {
    Status {
        device: String,
    },
    Thread {
        window: Option<u64>,
        session_id: Option<String>,
        include_details: bool,
    },
    Op {
        op: String,
        args: Value,
        device: String,
        phone: String,
    },
}

#[derive(Serialize, Deserialize)]
struct WireResponse {
    ok: bool,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<String>,
}

struct IncomingRequest {
    kind: WireKind,
    reply: oneshot::Sender<Result<Value>>,
}

pub(super) struct PeerServerHandle {
    peer_file: PathBuf,
    _task: Task<()>,
}

impl Drop for PeerServerHandle {
    fn drop(&mut self) {
        std::fs::remove_file(&self.peer_file).ok();
    }
}

fn peers_dir() -> PathBuf {
    paths::base_data_dir().join("remote").join("peers")
}

fn peer_file_path(pid: u32) -> PathBuf {
    peers_dir().join(format!("{pid}.json"))
}

pub(super) fn start_peer_server(cx: &mut App) -> Option<PeerServerHandle> {
    if cfg!(test) {
        return None;
    }
    let token = match (crypto::random_id(), crypto::random_id()) {
        (Ok(a), Ok(b)) => format!("{a}{b}"),
        (Err(error), _) | (_, Err(error)) => {
            log::warn!("Praxis Remote bridge could not generate token: {error:#}");
            return None;
        }
    };

    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) => {
            log::warn!("Praxis Remote bridge could not bind loopback socket: {error:#}");
            return None;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(error) => {
            log::warn!("Praxis Remote bridge has no local port: {error:#}");
            return None;
        }
    };

    let pid = std::process::id();
    let record = PeerRecord {
        pid,
        port,
        token: token.clone(),
        profile: paths::profile().map(str::to_string),
    };
    let peer_file = peer_file_path(pid);
    if let Err(error) = write_peer_record(&peer_file, &record) {
        log::warn!("Praxis Remote bridge could not write peer file: {error:#}");
        return None;
    }

    let (tx, rx) = async_channel::unbounded::<IncomingRequest>();
    std::thread::Builder::new()
        .name("praxis-remote-bridge".to_string())
        .spawn(move || accept_loop(listener, token, tx))
        .log_err();

    let cleanup_path = peer_file.clone();
    cx.on_app_quit(move |_| {
        std::fs::remove_file(&cleanup_path).ok();
        Task::ready(())
    })
    .detach();

    let task = cx.spawn(async move |cx| {
        while let Ok(incoming) = rx.recv().await {
            let reply = incoming.reply;
            let result = match incoming.kind {
                WireKind::Status { device } => cx.update(|cx| Ok(status(&device, cx))),
                WireKind::Thread {
                    window,
                    session_id,
                    include_details,
                } => cx.update(|cx| {
                    let args = json!({
                        "session_id": session_id,
                        "include_details": include_details,
                    });
                    with_workspace(window, cx, |workspace, _, cx| thread(workspace, &args, cx))
                }),
                WireKind::Op {
                    op,
                    args,
                    device,
                    phone,
                } => {
                    let op_task = cx.update(|cx| handle_paired(&op, &args, &device, &phone, cx));
                    op_task.await
                }
            };
            reply.send(result).ok();
        }
    });

    Some(PeerServerHandle {
        peer_file,
        _task: task,
    })
}

fn accept_loop(
    listener: TcpListener,
    expected_token: String,
    tx: async_channel::Sender<IncomingRequest>,
) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            break;
        };
        let expected_token = expected_token.clone();
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("praxis-remote-bridge-conn".to_string())
            .spawn(move || handle_connection(stream, &expected_token, &tx))
            .log_err();
    }
}

fn handle_connection(
    mut stream: TcpStream,
    expected_token: &str,
    tx: &async_channel::Sender<IncomingRequest>,
) {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok();

    let response = match read_limited_line(&stream, MAX_LINE_BYTES) {
        Ok(line) => match serde_json::from_str::<WireRequest>(&line) {
            Ok(req) if req.token == expected_token => {
                let (reply_tx, reply_rx) = oneshot::channel();
                if tx
                    .send_blocking(IncomingRequest {
                        kind: req.kind,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    WireResponse {
                        ok: false,
                        result: Value::Null,
                        error: Some("Praxis is shutting down".to_string()),
                    }
                } else {
                    match futures::executor::block_on(reply_rx) {
                        Ok(Ok(result)) => WireResponse {
                            ok: true,
                            result,
                            error: None,
                        },
                        Ok(Err(error)) => WireResponse {
                            ok: false,
                            result: Value::Null,
                            error: Some(format!("{error:#}")),
                        },
                        Err(_) => WireResponse {
                            ok: false,
                            result: Value::Null,
                            error: Some("Praxis cancelled the request".to_string()),
                        },
                    }
                }
            }
            Ok(_) => WireResponse {
                ok: false,
                result: Value::Null,
                error: Some("unauthorized bridge request".to_string()),
            },
            Err(error) => WireResponse {
                ok: false,
                result: Value::Null,
                error: Some(format!("invalid bridge request: {error}")),
            },
        },
        Err(error) => WireResponse {
            ok: false,
            result: Value::Null,
            error: Some(format!("could not read bridge request: {error:#}")),
        },
    };

    if let Ok(encoded) = serde_json::to_string(&response) {
        let mut line = encoded.into_bytes();
        line.push(b'\n');
        stream.write_all(&line).ok();
    }
}

fn read_limited_line(stream: &TcpStream, max_bytes: usize) -> Result<String> {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    let mut buf = Vec::new();
    loop {
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if bytes.len().saturating_add(buf.len()) > max_bytes {
            bail!("bridge message exceeded {max_bytes} bytes");
        }
        bytes.extend_from_slice(&buf);
        buf.clear();
        if bytes.ends_with(b"\n") {
            break;
        }
    }
    String::from_utf8(bytes).context("bridge message is not valid UTF-8")
}

fn write_peer_record(path: &Path, record: &PeerRecord) -> Result<()> {
    let dir = path
        .parent()
        .context("Praxis Remote peer record has no folder")?;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(record)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, &bytes)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn list_other_peers() -> Vec<PeerRecord> {
    if cfg!(test) {
        return Vec::new();
    }
    let my_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir(peers_dir()) else {
        return Vec::new();
    };
    let mut peers = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<PeerRecord>(&bytes) else {
            continue;
        };
        if record.pid != my_pid {
            peers.push(record);
        }
    }
    peers.sort_by_key(|peer| peer.pid);
    peers
}

fn call_peer_blocking(
    endpoint: &PeerEndpoint,
    kind: &WireKind,
    timeout: Duration,
) -> std::result::Result<Value, PeerCallError> {
    let addr: SocketAddr = format!("127.0.0.1:{}", endpoint.port)
        .parse()
        .map_err(|e| PeerCallError::Failed(anyhow!("invalid peer port: {e}")))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(300))
        .map_err(|error| PeerCallError::Unreachable(anyhow!(error)))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok();

    let payload = serde_json::to_string(&WireRequestRef {
        token: &endpoint.token,
        kind,
    })
    .map_err(|e| PeerCallError::Failed(anyhow!(e)))?;

    let mut line = payload.into_bytes();
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| PeerCallError::Failed(anyhow!(e)))?;

    let reply = read_limited_line(&stream, MAX_LINE_BYTES).map_err(PeerCallError::Failed)?;
    let parsed: WireResponse =
        serde_json::from_str(&reply).map_err(|e| PeerCallError::Failed(anyhow!(e)))?;
    if parsed.ok {
        Ok(parsed.result)
    } else {
        Err(PeerCallError::Failed(anyhow!(
            parsed
                .error
                .unwrap_or_else(|| "peer request failed".to_string())
        )))
    }
}

#[derive(Debug)]
enum PeerCallError {
    Unreachable(anyhow::Error),
    Failed(anyhow::Error),
}

impl From<PeerCallError> for anyhow::Error {
    fn from(error: PeerCallError) -> Self {
        match error {
            PeerCallError::Unreachable(err) | PeerCallError::Failed(err) => err,
        }
    }
}

async fn call_peer(
    endpoint: PeerEndpoint,
    kind: WireKind,
    timeout: Duration,
    cx: &AsyncApp,
) -> Result<Value> {
    let pid = endpoint.pid;
    let result = cx
        .background_spawn(async move { call_peer_blocking(&endpoint, &kind, timeout) })
        .await;
    match result {
        Ok(value) => Ok(value),
        Err(PeerCallError::Unreachable(error)) => {
            std::fs::remove_file(peer_file_path(pid)).ok();
            Err(error)
        }
        Err(PeerCallError::Failed(error)) => Err(error),
    }
}

pub(super) fn lookup_window(exposed_id: u64) -> Option<RemoteWindowTarget> {
    REGISTRY.lock().window_to_peer.get(&exposed_id).cloned()
}

fn merge_peer_statuses(mut local: Value, peer_statuses: Vec<(PeerEndpoint, Value)>) -> Value {
    let mut registry = REGISTRY.lock();
    let live_pids: HashSet<u32> = peer_statuses.iter().map(|(ep, _)| ep.pid).collect();
    registry
        .window_to_peer
        .retain(|_, target| live_pids.contains(&target.endpoint.pid));
    registry
        .peer_to_window
        .retain(|(pid, _), _| live_pids.contains(pid));

    let local_has_active = local
        .get("windows")
        .and_then(Value::as_array)
        .is_some_and(|windows| {
            windows
                .iter()
                .any(|window| window.get("active").and_then(Value::as_bool) == Some(true))
        });
    let mut any_active = local_has_active;

    let mut merged_peer_windows = Vec::new();
    for (endpoint, peer_status) in peer_statuses {
        let Some(windows) = peer_status.get("windows").and_then(Value::as_array) else {
            continue;
        };
        for win in windows {
            let Some(local_window_id) = win.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let exposed_id = if let Some(&existing) = registry
                .peer_to_window
                .get(&(endpoint.pid, local_window_id))
            {
                existing
            } else {
                let id = registry.next_synthetic_id;
                registry.next_synthetic_id = registry.next_synthetic_id.saturating_add(1);
                registry
                    .peer_to_window
                    .insert((endpoint.pid, local_window_id), id);
                id
            };
            registry.window_to_peer.insert(
                exposed_id,
                RemoteWindowTarget {
                    endpoint: endpoint.clone(),
                    local_window_id,
                },
            );

            let mut win = win.clone();
            if let Some(obj) = win.as_object_mut() {
                obj.insert("id".to_string(), json!(exposed_id));
                let is_active = obj.get("active").and_then(Value::as_bool) == Some(true);
                if any_active && is_active {
                    obj.insert("active".to_string(), json!(false));
                } else if is_active {
                    any_active = true;
                }
            }
            merged_peer_windows.push(win);
        }
    }

    if let Some(windows) = local.get_mut("windows").and_then(Value::as_array_mut) {
        windows.extend(merged_peer_windows);
    }
    local
}

pub(super) async fn aggregated_status(device: &str, cx: &mut AsyncApp) -> Value {
    let device_owned = device.to_string();
    let local = cx.update(|cx| status(&device_owned, cx));
    let peers = cx.background_spawn(async { list_other_peers() }).await;
    if peers.is_empty() {
        return merge_peer_statuses(local, Vec::new());
    }

    let tasks: Vec<_> = peers
        .into_iter()
        .map(|peer| {
            let endpoint = PeerEndpoint {
                pid: peer.pid,
                port: peer.port,
                token: peer.token,
            };
            let device_owned = device.to_string();
            let task = call_peer(
                endpoint.clone(),
                WireKind::Status {
                    device: device_owned,
                },
                STATUS_TIMEOUT,
                cx,
            );
            async move { (endpoint, task.await) }
        })
        .collect();

    let results = futures::future::join_all(tasks).await;
    let peer_statuses = results
        .into_iter()
        .filter_map(|(endpoint, result)| Some((endpoint, result.ok()?)))
        .collect();
    merge_peer_statuses(local, peer_statuses)
}

pub(super) async fn aggregated_snapshot(
    status_value: &Value,
    watch: Option<&Watch>,
    cx: &mut AsyncApp,
) -> Value {
    if let Some(watch) = watch
        && let Some(window_id) = watch.window
        && let Some(target) = lookup_window(window_id)
    {
        let (thread, thread_error) = match call_peer(
            target.endpoint,
            WireKind::Thread {
                window: Some(target.local_window_id),
                session_id: watch.session_id.clone(),
                include_details: watch.include_details,
            },
            STATUS_TIMEOUT,
            cx,
        )
        .await
        {
            Ok(thread) => (thread, Value::Null),
            Err(error) => (Value::Null, json!(format!("{error:#}"))),
        };
        return json!({
            "watch": watch.to_json(),
            "status": status_value,
            "thread": thread,
            "thread_error": thread_error,
        });
    }
    cx.update(|cx| snapshot(status_value, watch, cx))
}

pub(super) async fn handle_paired_routed(
    op: &str,
    args: &Value,
    device: &str,
    phone: &str,
    cx: &mut AsyncApp,
) -> Result<Value> {
    if op == "status" {
        return Ok(aggregated_status(device, cx).await);
    }

    if matches!(op, "file_chunk" | "file_finish" | "file_discard")
        && let Some(upload_id) = args.get("upload_id").and_then(Value::as_str)
    {
        let endpoint = REGISTRY.lock().upload_routes.get(upload_id).cloned();
        if let Some(endpoint) = endpoint {
            let result = call_peer(
                endpoint,
                WireKind::Op {
                    op: op.to_string(),
                    args: args.clone(),
                    device: device.to_string(),
                    phone: phone.to_string(),
                },
                OP_TIMEOUT,
                cx,
            )
            .await;
            if matches!(op, "file_finish" | "file_discard") {
                REGISTRY.lock().upload_routes.remove(upload_id);
            }
            return result;
        }
    }

    if matches!(op, "image_chunk" | "image_finish" | "image_discard")
        && let Some(session_id) = args.get("session_id").and_then(Value::as_str)
    {
        let endpoint = REGISTRY.lock().image_routes.get(session_id).cloned();
        if let Some(endpoint) = endpoint {
            let result = call_peer(
                endpoint,
                WireKind::Op {
                    op: op.to_string(),
                    args: args.clone(),
                    device: device.to_string(),
                    phone: phone.to_string(),
                },
                OP_TIMEOUT,
                cx,
            )
            .await;
            if matches!(op, "image_finish" | "image_discard") {
                REGISTRY.lock().image_routes.remove(session_id);
            }
            return result;
        }
    }

    let window = args.get("window").and_then(Value::as_u64);
    let routed_target = if let Some(window_id) = window {
        lookup_window(window_id)
    } else {
        let has_local_window = cx.update(|cx| !ordered_workspace_windows(cx).is_empty());
        if has_local_window {
            None
        } else {
            // If the host process has no open window, route to a live peer window
            // (refreshing peer statuses first if needed).
            let existing = REGISTRY.lock().window_to_peer.values().next().cloned();
            if existing.is_some() {
                existing
            } else {
                let _ = aggregated_status(device, cx).await;
                REGISTRY.lock().window_to_peer.values().next().cloned()
            }
        }
    };

    if let Some(target) = routed_target {
        let mut rewritten_args = args.clone();
        if let Some(obj) = rewritten_args.as_object_mut() {
            obj.insert("window".to_string(), json!(target.local_window_id));
        }
        let result = call_peer(
            target.endpoint.clone(),
            WireKind::Op {
                op: op.to_string(),
                args: rewritten_args,
                device: device.to_string(),
                phone: phone.to_string(),
            },
            OP_TIMEOUT,
            cx,
        )
        .await?;
        if op == "file_begin"
            && let Some(upload_id) = result.get("upload_id").and_then(Value::as_str)
        {
            REGISTRY
                .lock()
                .upload_routes
                .insert(upload_id.to_string(), target.endpoint);
        } else if op == "image_begin"
            && let Some(session_id) = args.get("session_id").and_then(Value::as_str)
        {
            REGISTRY
                .lock()
                .image_routes
                .insert(session_id.to_string(), target.endpoint);
        }
        return Ok(result);
    }

    let task = cx.update(|cx| handle_paired(op, args, device, phone, cx));
    task.await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_peer_statuses_assigns_unique_window_ids_and_active_flag() {
        let local = json!({
            "device": "ZENBOOK",
            "windows": [{ "id": 1, "active": true, "projects": ["GUI ACP"] }],
        });
        let endpoint = PeerEndpoint {
            pid: 99999,
            port: 12345,
            token: "secret".to_string(),
        };
        let peer = json!({
            "device": "ZENBOOK",
            "windows": [{ "id": 1, "active": true, "projects": ["turing-ekw"] }],
        });

        let merged = merge_peer_statuses(local, vec![(endpoint, peer)]);
        let windows = merged["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0]["id"], json!(1));
        assert_eq!(windows[0]["active"], json!(true));

        let peer_exposed_id = windows[1]["id"].as_u64().unwrap();
        assert_ne!(peer_exposed_id, 1);
        assert_eq!(windows[1]["active"], json!(false));

        let target = lookup_window(peer_exposed_id).expect("peer window must be registered");
        assert_eq!(target.endpoint.pid, 99999);
        assert_eq!(target.local_window_id, 1);

        // Clean up global registry state for subsequent tests.
        merge_peer_statuses(json!({ "windows": [] }), Vec::new());
    }

    #[test]
    fn test_bridge_loopback_rejects_bad_token_and_accepts_valid_token() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = async_channel::unbounded::<IncomingRequest>();

        std::thread::spawn(move || accept_loop(listener, "good-token".to_string(), tx));
        std::thread::spawn(move || {
            while let Ok(req) = rx.recv_blocking() {
                let res = match req.kind {
                    WireKind::Status { device } => Ok(json!({ "device": device, "windows": [] })),
                    _ => Err(anyhow!("unexpected")),
                };
                req.reply.send(res).ok();
            }
        });

        let bad_ep = PeerEndpoint {
            pid: 1,
            port,
            token: "wrong-token".to_string(),
        };
        assert!(
            call_peer_blocking(
                &bad_ep,
                &WireKind::Status {
                    device: "D".to_string()
                },
                Duration::from_secs(1),
            )
            .is_err()
        );

        let good_ep = PeerEndpoint {
            pid: 1,
            port,
            token: "good-token".to_string(),
        };
        let ok = call_peer_blocking(
            &good_ep,
            &WireKind::Status {
                device: "D".to_string(),
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(ok["device"], json!("D"));
    }

    #[test]
    fn test_bridge_loopback_forwards_thread_and_op_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = async_channel::unbounded::<IncomingRequest>();

        std::thread::spawn(move || accept_loop(listener, "bridge-token".to_string(), tx));
        std::thread::spawn(move || {
            while let Ok(req) = rx.recv_blocking() {
                let res = match req.kind {
                    WireKind::Thread {
                        window,
                        session_id,
                        include_details,
                    } => Ok(json!({
                        "window": window,
                        "session_id": session_id,
                        "include_details": include_details,
                    })),
                    WireKind::Op {
                        op,
                        args,
                        device,
                        phone,
                    } => Ok(json!({
                        "op": op,
                        "window": args["window"],
                        "device": device,
                        "phone": phone,
                    })),
                    WireKind::Status { .. } => Err(anyhow!("unexpected")),
                };
                req.reply.send(res).ok();
            }
        });

        let endpoint = PeerEndpoint {
            pid: 2,
            port,
            token: "bridge-token".to_string(),
        };

        let thread_reply = call_peer_blocking(
            &endpoint,
            &WireKind::Thread {
                window: Some(42),
                session_id: Some("sess-1".to_string()),
                include_details: false,
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(thread_reply["window"], json!(42));
        assert_eq!(thread_reply["session_id"], json!("sess-1"));
        assert_eq!(thread_reply["include_details"], json!(false));

        let op_reply = call_peer_blocking(
            &endpoint,
            &WireKind::Op {
                op: "prompt".to_string(),
                args: json!({ "window": 42, "text": "hello" }),
                device: "ZENBOOK".to_string(),
                phone: "phone-1".to_string(),
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(op_reply["op"], json!("prompt"));
        assert_eq!(op_reply["window"], json!(42));
        assert_eq!(op_reply["device"], json!("ZENBOOK"));
        assert_eq!(op_reply["phone"], json!("phone-1"));
    }
}
