//! Praxis Remote: following and steering the agent from an Android phone.
//!
//! Nothing listens on the network, and there is nothing to set up beyond
//! signing in. Praxis signs in to the user's GitHub account with the device
//! flow and keeps a secret gist there as the channel to their phones:
//!
//! - The gist's `praxis-remote.json` names this computer and says when it was
//!   last seen. Its `state.json` holds a snapshot of what Praxis is doing
//!   (windows, the watched conversation, what is waiting for approval),
//!   encrypted separately for each paired phone. It is refreshed every
//!   minute, and every few seconds while a phone is watching.
//! - A phone sends an encrypted request as a comment on the gist. Praxis
//!   carries it out and answers by editing that comment, which the phone then
//!   deletes.
//! - A phone pairs through a comment too, agreeing a key with this computer,
//!   and is only accepted once the user allows it here after comparing a code
//!   shown on both screens.
//!
//! `docs/src/ai/praxis-remote-protocol.md` specifies the wire format, which
//! the Android app in `remote-android/` follows as well. Files can be read
//! and downloaded remotely but never written: changes go through the agent.

mod bridge;
mod channel;
mod crypto;
mod delta;
pub(crate) mod direct;
mod folders;
mod github;
mod images;
mod mentions;
mod modal;
mod model_options;
mod plan_inspector;
mod questions;
mod relay;
mod store;
mod transcript;
mod uploads;

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use acp_thread::{
    AgentThreadEntry, PermissionOptions, SelectedPermissionOutcome, ThreadStatus, ToolCallStatus,
};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use futures::channel::mpsc;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, Focusable as _, Global, Task, TaskExt as _,
    WeakEntity,
};
use http_client::HttpClient;
use project::{Project, ProjectPath, WorktreeSettings};
use remote_connection::RemoteConnectionModal;
use serde_json::{Value, json};
use settings::Settings as _;
use util::ResultExt as _;
use util::rel_path::RelPath;
use workspace::{MultiWorkspace, Workspace};

use crate::automation::{architect_pane, workspace_windows};
use crate::conversation_view::{ConversationView, ThreadView};
use crate::thread_metadata_store::ThreadMetadataStore;
use crate::{AgentPanel, NewThread};

pub(crate) use modal::PraxisRemoteModal;
use store::PhoneInfo;

const TRANSCRIPT_BUDGET: usize = 36_000;
const LIVE_HEADER_BUDGET: usize = 8_000;
const HEADER_PAGE_BUDGET: usize = 12_000;
const ENTRY_LIMIT: usize = 6_000;
const LIVE_HEADER_ENTRIES: usize = 24;
const HEADER_PAGE_ENTRIES: usize = 30;
const HISTORY_PAGE_ENTRIES: usize = 100;
const PERMISSION_DETAIL_LIMIT: usize = 4_000;
const FILE_LIMIT: usize = 20_000;
/// What a file's content may take once escaped as JSON, which leaves room
/// for the rest of the answer in the 46,000 bytes an answer may have.
pub(super) const FILE_JSON_BUDGET: usize = 40_000;
const MAX_FILE_BYTES: u64 = 2_000_000;
/// A download travels in pieces that each fit in one answer once base64
/// encoded.
const DOWNLOAD_CHUNK_BYTES: u64 = 32 * 1024;
/// Every piece is a comment that the phone writes and Praxis rewrites, and
/// GitHub limits how many comments an account may write in an hour.
const MAX_DOWNLOAD_BYTES: u64 = 5 * 1024 * 1024;
const MAX_DIR_ENTRIES: usize = 500;
/// What a directory listing's entries may take once they are JSON.
const DIR_JSON_BUDGET: usize = 40_000;
const MAX_THREADS: usize = 30;

pub fn init(cx: &mut App) {
    let remote = cx.new(|_| PraxisRemote::new());
    cx.set_global(GlobalPraxisRemote(remote.clone()));
    remote.update(cx, |remote, cx| {
        remote._bridge_server = bridge::start_peer_server(cx);
        remote.start(false, cx);
    });

    cx.background_spawn(async {
        let legacy_config = store::legacy_config_path();
        if legacy_config.is_file() {
            // Nothing has read this file since Praxis Remote moved to GitHub
            // sign-in, so remove it once instead of warning on every launch.
            match std::fs::remove_file(&legacy_config) {
                Ok(()) => log::info!(
                    "Removed {}, which Praxis Remote no longer uses",
                    legacy_config.display()
                ),
                Err(error) => log::warn!(
                    "Could not remove {}, which Praxis Remote no longer uses: {error}",
                    legacy_config.display()
                ),
            }
        }
    })
    .detach();
}

/// What Praxis Remote is doing, as its modal shows it.
#[derive(Clone, Debug, PartialEq)]
enum RemoteStatus {
    Off,
    /// Waiting for the user to enter `user_code` at `verification_uri`.
    SigningIn {
        user_code: String,
        verification_uri: String,
    },
    Connecting,
    Connected,
    /// Another Praxis profile process owns the phone connection; this process
    /// exposes its windows to it via the local bridge.
    Shared,
    /// GitHub cannot be reached for now; Praxis keeps trying.
    Offline(String),
    /// Praxis Remote stopped. `sign_in` says whether signing in again is the
    /// way out, as opposed to retrying.
    Failed {
        reason: String,
        sign_in: bool,
    },
}

/// Praxis Remote's state for the whole app, and whatever it is running:
/// signing in, the channel, or turning off.
pub(crate) struct PraxisRemote {
    status: RemoteStatus,
    login: Option<String>,
    device: Option<String>,
    phones: Vec<PhoneInfo>,
    commands: Option<mpsc::UnboundedSender<channel::Command>>,
    /// Set while `praxis --remote pair` waits, so pairing is approved in that
    /// terminal instead of a window, which a headless machine may not show.
    terminal_approver: Option<mpsc::UnboundedSender<PairingQuestion>>,
    _bridge_server: Option<bridge::PeerServerHandle>,
    _task: Option<Task<()>>,
}

/// A phone asking to pair, put to the terminal running `praxis --remote pair`.
pub struct PairingQuestion {
    pub phone: String,
    pub device: String,
    /// The six-digit code both screens show, formatted for reading.
    pub code: String,
    pub answer: futures::channel::oneshot::Sender<bool>,
}

/// Praxis Remote as `praxis --remote status` reports it.
pub struct CliStatus {
    pub summary: String,
    /// The code to enter and where, while waiting for GitHub sign-in.
    pub sign_in: Option<(String, String)>,
    pub connected: bool,
    /// Stopped for good: retrying will not help until something changes.
    pub failed: bool,
    /// Turned off, or never set up.
    pub off: bool,
    /// Running without a display server.
    pub headless: bool,
    pub login: Option<String>,
    pub device: Option<String>,
    pub projects: Vec<String>,
    pub phones: Vec<String>,
    /// Where the sign-in is kept when the system keychain is unavailable.
    pub secrets_file: Option<PathBuf>,
}

pub fn cli_status(cx: &App) -> Option<CliStatus> {
    let remote = PraxisRemote::global(cx)?;
    let remote = remote.read(cx);
    let (summary, sign_in, connected, failed) = match &remote.status {
        RemoteStatus::Off => ("Praxis Remote is off.".to_string(), None, false, false),
        RemoteStatus::SigningIn {
            user_code,
            verification_uri,
        } => (
            "Waiting for you to sign in to GitHub.".to_string(),
            Some((user_code.clone(), verification_uri.clone())),
            false,
            false,
        ),
        RemoteStatus::Connecting => ("Connecting to GitHub.".to_string(), None, false, false),
        RemoteStatus::Connected => ("Connected.".to_string(), None, true, false),
        RemoteStatus::Shared => (
            "Connected via another Praxis profile window.".to_string(),
            None,
            true,
            false,
        ),
        RemoteStatus::Offline(reason) => (
            format!("GitHub can't be reached, and Praxis keeps trying: {reason}"),
            None,
            false,
            false,
        ),
        RemoteStatus::Failed { reason, .. } => (reason.clone(), None, false, true),
    };
    let mut projects = Vec::new();
    for window in ordered_workspace_windows(cx) {
        let Some(Ok(multi_workspace)) = window.downcast::<MultiWorkspace>().map(|w| w.read(cx))
        else {
            continue;
        };
        for (name, _) in project_roots(multi_workspace.workspace(), cx) {
            if !projects.contains(&name) {
                projects.push(name);
            }
        }
    }
    Some(CliStatus {
        summary,
        sign_in,
        connected,
        failed,
        off: remote.status == RemoteStatus::Off,
        headless: cx.compositor_name() == "headless",
        login: remote.login.clone(),
        device: remote.device.clone(),
        projects,
        phones: remote
            .phones
            .iter()
            .map(|phone| phone.name.clone())
            .collect(),
        secrets_file: store::secrets_file_in_use(),
    })
}

/// Starts signing in, or retries a stopped connection. Returns false when
/// Praxis Remote is already connected or on its way.
pub fn cli_sign_in(cx: &mut App) -> bool {
    let Some(remote) = PraxisRemote::global(cx) else {
        return false;
    };
    remote.update(cx, |remote, cx| match remote.status {
        RemoteStatus::Off | RemoteStatus::Failed { sign_in: true, .. } => {
            remote.sign_in(cx);
            true
        }
        RemoteStatus::Failed { sign_in: false, .. } => {
            // Cleared first so a caller waiting on the status does not read
            // the old failure as the outcome of this attempt.
            remote.status = RemoteStatus::Connecting;
            remote.retry(cx);
            true
        }
        RemoteStatus::SigningIn { .. }
        | RemoteStatus::Connecting
        | RemoteStatus::Connected
        | RemoteStatus::Shared
        | RemoteStatus::Offline(_) => false,
    })
}

/// Routes pairing approval to the caller for as long as it keeps the
/// receiver, instead of prompting in a window.
pub fn cli_pairing_questions(cx: &mut App) -> Option<mpsc::UnboundedReceiver<PairingQuestion>> {
    let remote = PraxisRemote::global(cx)?;
    let (sender, receiver) = mpsc::unbounded();
    remote.update(cx, |remote, _| remote.terminal_approver = Some(sender));
    Some(receiver)
}

/// Unpairs the phone with this name. Names are not unique, so an ambiguous
/// name is refused rather than guessed at.
pub fn cli_unpair(name: &str, cx: &mut App) -> Result<String> {
    let remote = PraxisRemote::global(cx).context("Praxis Remote is not running.")?;
    remote.update(cx, |remote, cx| {
        let matching = remote
            .phones
            .iter()
            .filter(|phone| phone.name == name || phone.id == name)
            .map(|phone| phone.id.clone())
            .collect::<Vec<_>>();
        match matching.as_slice() {
            [id] => {
                remote.unpair(id.clone(), cx);
                Ok(format!("Unpaired “{name}”."))
            }
            [] => bail!(
                "No paired phone is called “{name}”. Run `praxis --remote status` to see the paired phones."
            ),
            _ => bail!(
                "More than one paired phone is called “{name}”. Unpair it from Praxis Remote in a Praxis window instead."
            ),
        }
    })
}

struct GlobalPraxisRemote(Entity<PraxisRemote>);

impl Global for GlobalPraxisRemote {}

impl PraxisRemote {
    fn new() -> Self {
        Self {
            status: RemoteStatus::Off,
            login: None,
            device: None,
            phones: Vec::new(),
            commands: None,
            terminal_approver: None,
            _bridge_server: None,
            _task: None,
        }
    }

    fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalPraxisRemote>()
            .map(|global| global.0.clone())
    }

    /// Runs the channel, after signing in first if `sign_in` is set. Without
    /// it, the channel stops at once unless Praxis Remote was set up before.
    fn start(&mut self, sign_in: bool, cx: &mut Context<Self>) {
        let (sender, commands) = mpsc::unbounded();
        self.commands = Some(sender.clone());
        if sign_in {
            self.status = RemoteStatus::Connecting;
        }
        cx.notify();
        let http = cx.http_client();
        self._task = Some(cx.spawn(async move |this, cx| {
            let mut resolved_device: Option<String> = None;
            let _channel_lock = loop {
                match cx
                    .background_spawn(async { store::acquire_channel_lock() })
                    .await
                {
                    Ok(store::ChannelLock::Acquired(lock)) => break lock,
                    Ok(store::ChannelLock::Busy) => {
                        let state = cx.background_spawn(async { store::load_state() }).await;
                        if let Ok(Some(state)) = state {
                            if resolved_device.is_none() {
                                resolved_device = Some(resolve_device_name().await);
                            }
                            let device_name = resolved_device.clone();
                            if this
                                .update(cx, |this, cx| {
                                    let changed = this.status != RemoteStatus::Shared
                                        || this.login.as_deref() != Some(state.login.as_str())
                                        || this.phones != state.phones
                                        || this.device != device_name;
                                    if changed {
                                        this.status = RemoteStatus::Shared;
                                        this.login = Some(state.login);
                                        this.device = device_name;
                                        this.phones = state.phones;
                                        cx.notify();
                                    }
                                })
                                .is_err()
                            {
                                return;
                            }
                        } else if sign_in {
                            this.update(cx, |this, cx| {
                                this.status = RemoteStatus::Failed {
                                    reason: "Another Praxis window is already signing in to Praxis Remote."
                                        .to_string(),
                                    sign_in: false,
                                };
                                cx.notify();
                            })
                            .log_err();
                            return;
                        } else if this
                            .update(cx, |this, cx| {
                                if this.status != RemoteStatus::Off {
                                    this.status = RemoteStatus::Off;
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(2))
                            .await;
                    }
                    Err(error) => {
                        this.update(cx, |this, cx| {
                            this.status = RemoteStatus::Failed {
                                reason: format!("{error:#}"),
                                sign_in: false,
                            };
                            cx.notify();
                        })
                        .log_err();
                        return;
                    }
                }
            };
            if sign_in {
                if let Err(error) = sign_in_with_github(&this, &http, cx).await {
                    log::warn!("Praxis Remote could not sign in: {error:#}");
                    this.update(cx, |this, cx| {
                        this.status = RemoteStatus::Failed {
                            reason: format!("Could not sign in: {error:#}"),
                            sign_in: true,
                        };
                        cx.notify();
                    })
                    .log_err();
                    return;
                }
            }
            channel::run(this, http, sender, commands, cx).await;
        }));
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        self.start(true, cx);
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        self.start(false, cx);
    }

    fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        self._task = None;
        self.commands = None;
        self.status = if self.login.is_some() {
            RemoteStatus::Failed {
                reason: "Praxis Remote is signed out. Sign in again to reconnect.".into(),
                sign_in: true,
            }
        } else {
            RemoteStatus::Off
        };
        cx.notify();
    }

    /// Stops the channel and forgets everything: the gist, the sign-in and
    /// every paired phone.
    fn turn_off(&mut self, cx: &mut Context<Self>) {
        self.commands = None;
        self.status = RemoteStatus::Off;
        self.login = None;
        self.device = None;
        self.phones.clear();
        cx.notify();
        let http = cx.http_client();
        // Replacing the task stops the channel first.
        self._task = Some(cx.spawn(async move |this, cx| {
            if let Err(error) = channel::forget_everything(http, cx).await {
                this.update(cx, |this, cx| {
                    this.status = RemoteStatus::Failed {
                        reason: format!("Could not disconnect Praxis Remote: {error:#}"),
                        sign_in: false,
                    };
                    cx.notify();
                })
                .log_err();
            }
        }));
    }

    fn unpair(&mut self, phone_id: String, cx: &mut Context<Self>) {
        self.phones.retain(|phone| phone.id != phone_id);
        cx.notify();
        let command = channel::Command::Unpair(phone_id.clone());
        let sent = self
            .commands
            .as_ref()
            .is_some_and(|commands| commands.unbounded_send(command).is_ok());
        if !sent {
            // The channel is not running, so the phone is removed from what
            // it would load next time.
            cx.spawn(async move |_, cx| channel::forget_phone(phone_id, cx).await)
                .detach_and_log_err(cx);
        }
    }
}

pub fn cli_describe(status: &CliStatus) -> String {
    let mut lines = vec![status.summary.clone()];
    if let Some((code, uri)) = &status.sign_in {
        lines.push(cli_sign_in_instructions(code, uri));
    }
    if let Some(login) = &status.login {
        lines.push(format!("GitHub account: {login}"));
    }
    if let Some(device) = &status.device {
        lines.push(format!("This computer: {device}"));
    }
    if status.headless {
        lines.push("Display: headless (no window server needed)".to_string());
    }
    if !status.projects.is_empty() {
        lines.push(format!("Open projects: {}", status.projects.join(", ")));
    }
    if status.phones.is_empty() {
        lines.push("Paired phones: none".to_string());
    } else {
        lines.push(format!("Paired phones: {}", status.phones.join(", ")));
    }
    if let Some(path) = &status.secrets_file {
        lines.push(format!(
            "No system keychain is available, so the sign-in is kept in {}, which only you can read.",
            path.display()
        ));
    }
    lines.join("\n")
}

pub fn cli_sign_in_instructions(code: &str, uri: &str) -> String {
    format!("To sign in to GitHub, open {uri} on any device, your phone included, and enter {code}")
}

pub fn cli_pairing_prompt(phone: &str, device: &str, code: &str) -> String {
    format!(
        "\u{201c}{phone}\u{201d} wants to control Praxis on {device}. \
         Allow it only if the phone shows the code {code}. Allow?"
    )
}

async fn sign_in_with_github(
    this: &WeakEntity<PraxisRemote>,
    http: &Arc<dyn HttpClient>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let code = github::start_device_flow(http).await?;
    this.update(cx, |this, cx| {
        this.status = RemoteStatus::SigningIn {
            user_code: code.user_code.clone(),
            verification_uri: code.verification_uri.clone(),
        };
        cx.notify();
    })?;
    let executor = cx.background_executor().clone();
    let tokens = github::await_device_token(http, &code, &executor).await?;
    this.update(cx, |this, cx| {
        this.status = RemoteStatus::Connecting;
        cx.notify();
    })?;
    let login = github::Api::new(http.clone(), tokens.clone())
        .login()
        .await?;
    channel::remember_sign_in(login, tokens, cx).await
}

async fn resolve_device_name() -> String {
    for variable in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(name) = std::env::var(variable)
            && !name.trim().is_empty()
        {
            return name.trim().to_string();
        }
    }
    match util::command::new_command("hostname").output().await {
        Ok(output) if output.status.success() => {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !name.is_empty() {
                return name;
            }
        }
        Ok(output) => log::warn!("`hostname` failed with {}", output.status),
        Err(error) => log::warn!("could not run `hostname`: {error}"),
    }
    "Computer".to_string()
}

/// What the phone asked to watch, and until when.
#[derive(Clone, Debug, PartialEq)]
struct Watch {
    window: Option<u64>,
    session_id: Option<String>,
    include_details: bool,
    deltas: bool,
    until: DateTime<Utc>,
}

impl Watch {
    fn to_json(&self) -> Value {
        json!({
            "window": self.window,
            "session_id": self.session_id,
            "until": self.until.to_rfc3339(),
        })
    }
}

/// What a phone sees without asking: every window, which `status` has
/// already described, and the conversation it is watching.
fn snapshot(status: &Value, watch: Option<&Watch>, cx: &mut App) -> Value {
    let (thread, thread_error) = match watch {
        Some(watch) => {
            let args = json!({
                "session_id": watch.session_id,
                "include_details": watch.include_details,
            });
            match with_workspace(watch.window, cx, |workspace, _, cx| {
                thread(workspace, &args, cx)
            }) {
                Ok(thread) => (thread, Value::Null),
                Err(error) => (Value::Null, json!(format!("{error:#}"))),
            }
        }
        None => (Value::Null, Value::Null),
    };
    json!({
        "watch": watch.map(Watch::to_json),
        "status": status,
        "thread": thread,
        "thread_error": thread_error,
    })
}

fn handle_paired(
    op: &str,
    args: &Value,
    device: &str,
    phone: &str,
    cx: &mut App,
) -> Task<Result<Value>> {
    let window = args.get("window").and_then(Value::as_u64);
    if matches!(
        op,
        "image_begin" | "image_chunk" | "image_finish" | "image_discard"
    ) {
        let session = with_workspace(window, cx, |workspace, _, cx| {
            anyhow::ensure!(!phone.is_empty(), "Images require an authenticated phone");
            required(args, "session_id")?;
            let view = requested_root_view(workspace, args, cx)?;
            anyhow::ensure!(
                view.read(cx)
                    .thread
                    .read(cx)
                    .prompt_capabilities()
                    .image
                    .is_some(),
                "This model does not accept images. Select a vision-capable model."
            );
            Ok(view.read(cx).session_id.to_string())
        });
        return match session {
            Ok(session) => images::handle(phone, &session, op, args, cx),
            Err(error) => Task::ready(Err(error)),
        };
    }
    if op == "file_begin" {
        let result = with_workspace(window, cx, |workspace, _, cx| {
            anyhow::ensure!(!phone.is_empty(), "Uploads require an authenticated phone");
            let roots = project_roots(workspace, cx);
            if args.get("attachment").and_then(Value::as_bool) != Some(true) {
                let path = required(args, "path")?;
                let (root_name, relative) = split_project_path(&roots, path)?;
                if is_private(workspace, root_name, relative, cx) {
                    bail!("{path} is private, so Praxis will not save files there");
                }
            }
            let project = workspace.read(cx).project().clone();
            uploads::destination(project, &roots, args, cx)
        })
        .and_then(|destination| uploads::begin(phone, destination, args, cx));
        return Task::ready(result);
    }
    if matches!(op, "file_chunk" | "file_finish" | "file_discard") {
        if phone.is_empty() {
            return Task::ready(Err(anyhow!("Uploads require an authenticated phone")));
        }
        return uploads::handle(phone, op, args, cx);
    }
    let result = match op {
        "status" => Ok(status(device, cx)),
        "host_folders" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let requested_target = args.get("target").and_then(Value::as_str);
            let offset = match transcript::index(args, "offset") {
                Ok(offset) => offset.unwrap_or(0),
                Err(error) => return Task::ready(Err(error)),
            };
            let app_state = match workspace::AppState::try_global(cx)
                .context("Praxis is still starting. Retry browsing folders.")
            {
                Ok(app_state) => app_state,
                Err(error) => return Task::ready(Err(error)),
            };
            let (project, fallback, remote_host) =
                match with_workspace(window, cx, |workspace, _, cx| {
                    let project = workspace.read(cx).project().clone();
                    let remote = project.read(cx).remote_connection_options(cx);
                    // A project on another computer starts at its own folder, since
                    // this computer's home directory is not on that filesystem.
                    let fallback = remote.as_ref().and_then(|_| {
                        project
                            .read(cx)
                            .visible_worktrees(cx)
                            .next()
                            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                    });
                    let remote_host = remote.map(|options| options.display_name());
                    Ok((project, fallback, remote_host))
                }) {
                    Ok(listing) => listing,
                    Err(error) => return Task::ready(Err(error)),
                };
            let target = match folders::resolve_target(
                requested_target,
                &path,
                remote_host.is_some(),
                util::paths::PathStyle::local(),
            ) {
                Ok(target) => target,
                Err(error) => return Task::ready(Err(error)),
            };
            return match target {
                folders::FolderTarget::Local => {
                    folders::list_local(app_state.fs.clone(), remote_host, &path, offset, cx)
                }
                folders::FolderTarget::Remote => {
                    let host = remote_host.unwrap_or_else(|| std::env::consts::OS.to_string());
                    folders::list(project, fallback, host, &path, offset, cx)
                }
            };
        }
        "open_folder" => {
            return match required(args, "path").and_then(|path| {
                let app_state = workspace::AppState::try_global(cx)
                    .context("Praxis is still starting. Retry opening the folder.")?;
                let requested_target = args.get("target").and_then(Value::as_str);
                let (project, has_remote) = with_workspace(window, cx, |workspace, _, cx| {
                    let project = workspace.read(cx).project().clone();
                    let has_remote = project.read(cx).remote_connection_options(cx).is_some();
                    Ok((project, has_remote))
                })?;
                let target = folders::resolve_target(
                    requested_target,
                    path,
                    has_remote,
                    util::paths::PathStyle::local(),
                )?;
                Ok(folders::open(path, target, project, app_state, cx))
            }) {
                Ok(task) => task,
                Err(error) => Task::ready(Err(error)),
            };
        }
        "threads" => with_workspace(window, cx, |workspace, _, cx| threads(workspace, cx)),
        "thread" => {
            return match with_workspace(window, cx, |workspace, _, cx| {
                Ok(request_thread(workspace, args, cx))
            }) {
                Ok(task) => task,
                Err(error) => Task::ready(Err(error)),
            };
        }
        "prompt" => with_workspace(window, cx, |workspace, window, cx| {
            let text = required(args, "text")?.to_string();
            let view = requested_root_view(workspace, args, cx)?;
            let session = view.read(cx).session_id.to_string();
            let mut content = if args.get("images").is_some() {
                anyhow::ensure!(!phone.is_empty(), "Images require an authenticated phone");
                required(args, "session_id")?;
                anyhow::ensure!(
                    view.read(cx)
                        .thread
                        .read(cx)
                        .prompt_capabilities()
                        .image
                        .is_some(),
                    "This model does not accept images. Select a vision-capable model."
                );
                images::contents(phone, &session, args, cx)?
            } else {
                Vec::new()
            };
            content.extend(uploads::attachments(
                workspace.read(cx).project(),
                &project_roots(workspace, cx),
                args,
                cx,
            )?);
            if !text.trim().is_empty() {
                content.insert(0, acp::ContentBlock::Text(acp::TextContent::new(text)));
            }
            anyhow::ensure!(!content.is_empty(), "the message is empty");
            let send_now = args.get("send_now").and_then(Value::as_bool) == Some(true);
            let steer = args.get("steer").and_then(Value::as_bool) == Some(true);
            if steer && (send_now || view.read(cx).as_native_thread(cx).is_none()) {
                bail!("Choose either supported steering or Send Now, not both");
            }
            let session_id = view.read(cx).session_id.clone();
            let queue_id = view
                .update(cx, |view, cx| {
                    let id = if let [acp::ContentBlock::Text(text)] = content.as_slice() {
                        view.send_text(text.text.clone(), send_now, window, cx)
                    } else {
                        view.send_remote_content(content, send_now, window, cx)
                    };
                    if let Some(id) = id
                        && steer
                    {
                        view.message_queue.set_steer(id, true);
                        view.sync_queue_flag_to_native_thread(cx);
                        cx.notify();
                    }
                    id
                })
                .map(|id| id.to_string());
            images::consume(phone, args, cx);
            Ok(json!({
                "queued": queue_id.is_some(),
                "steer": queue_id.is_some() && steer,
                "queue_id": queue_id,
                "session_id": session_id.0.as_ref(),
            }))
        }),
        "queue_content" => {
            let text = with_workspace(window, cx, |workspace, _, cx| {
                required(args, "session_id")?;
                let view = requested_root_view(workspace, args, cx)?;
                let id = required(args, "queue_id")?;
                let entry = view
                    .read(cx)
                    .message_queue
                    .iter()
                    .find(|entry| entry.id.to_string() == id)
                    .context("That message is no longer queued. Refresh the queue.")?;
                entry
                    .content
                    .iter()
                    .map(|content| match content {
                        acp::ContentBlock::Text(text) => Ok(text.text.clone()),
                        content => serde_json::to_string_pretty(content).map_err(Into::into),
                    })
                    .collect::<Result<Vec<_>>>()
                    .map(|parts| parts.join("\n\n"))
            });
            return match text {
                Ok(text) => {
                    let args = args.clone();
                    cx.background_spawn(async move { transcript::body_chunk(&text, &args) })
                }
                Err(error) => Task::ready(Err(error)),
            };
        }
        "queue" => with_workspace(window, cx, |workspace, _, cx| {
            required(args, "session_id")?;
            let view = requested_root_view(workspace, args, cx)?;
            let offset = transcript::index(args, "offset")?.unwrap_or(0);
            let view = view.read(cx);
            let mut entries = Vec::new();
            let mut remaining = FILE_JSON_BUDGET;
            for entry in view.message_queue.iter().skip(offset).take(100) {
                let preview = entry
                    .content
                    .iter()
                    .find_map(|content| match content {
                        acp::ContentBlock::Text(text) => Some(truncate(&text.text, 160)),
                        _ => None,
                    })
                    .unwrap_or_else(|| "Message with attachments".into());
                let value =
                    json!({ "id": entry.id.to_string(), "text": preview, "steer": entry.steer });
                let cost = value.to_string().len() + 1;
                if cost > remaining {
                    break;
                }
                remaining -= cost;
                entries.push(value);
            }
            let total = view.message_queue.len();
            let next = offset.saturating_add(entries.len());
            Ok(
                json!({ "entries": entries, "total": total, "next_offset": (next < total).then_some(next) }),
            )
        }),
        "steer" => with_workspace(window, cx, |workspace, _, cx| {
            required(args, "session_id")?;
            let view = requested_root_view(workspace, args, cx)?;
            if view.read(cx).as_native_thread(cx).is_none() {
                bail!("This agent does not support steering at turn boundaries");
            }
            let queue_id = required(args, "queue_id")?;
            let steer = args
                .get("steer")
                .and_then(Value::as_bool)
                .context("expected steer: true or false")?;
            let id = view
                .read(cx)
                .message_queue
                .iter()
                .find(|entry| entry.id.to_string() == queue_id)
                .map(|entry| entry.id);
            let found = if let Some(id) = id {
                view.update(cx, |view, cx| {
                    let found = view.message_queue.set_steer(id, steer);
                    view.sync_queue_flag_to_native_thread(cx);
                    cx.notify();
                    found
                })
            } else {
                false
            };
            Ok(json!({ "found": found, "steer": steer }))
        }),
        "send_now" => with_workspace(window, cx, |workspace, window, cx| {
            required(args, "session_id")?;
            let view = requested_root_view(workspace, args, cx)?;
            let queue_id = required(args, "queue_id")?;
            let id = view
                .read(cx)
                .message_queue
                .iter()
                .find(|entry| entry.id.to_string() == queue_id)
                .map(|entry| entry.id);
            if let Some(id) = id {
                view.update(cx, |view, cx| view.send_queued_message_now(id, window, cx));
            }
            // A delivered or removed entry must never be resent from phone text.
            Ok(json!({ "sent": id.is_some() }))
        }),
        "models" | "model" => {
            return match with_workspace(window, cx, |workspace, _, cx| {
                required(args, "session_id")?;
                let view = requested_root_view(workspace, args, cx)?;
                let model = if op == "model" {
                    Some(required(args, "model")?.to_string())
                } else {
                    None
                };
                let offset = args
                    .get("offset")
                    .and_then(Value::as_u64)
                    .and_then(|offset| usize::try_from(offset).ok())
                    .unwrap_or(0);
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|query| !query.is_empty())
                    .map(ToOwned::to_owned);
                let selector = {
                    let thread = view.read(cx).thread.read(cx);
                    thread.connection().model_selector(thread.session_id())
                };
                if let Some(selector) = selector {
                    return Ok(request_models(selector, model, offset, query, cx));
                }
                let config_view = view
                    .read(cx)
                    .config_options_view
                    .clone()
                    .filter(|config_view| {
                        model_options::has_selectable_model_option(config_view.read(cx))
                    })
                    .context("This agent does not support model selection")?;
                Ok(request_config_option_models(
                    config_view,
                    model,
                    offset,
                    query,
                    cx,
                ))
            }) {
                Ok(task) => task,
                Err(error) => Task::ready(Err(error)),
            };
        }
        "stop" => with_workspace(window, cx, |workspace, _, cx| {
            let view = root_thread_view(workspace, cx)?;
            let keep_commands = args.get("keep_commands").and_then(Value::as_bool) == Some(true);
            view.update(cx, |view, cx| {
                if keep_commands {
                    view.stop_agent_only(cx);
                } else {
                    view.cancel_generation(cx);
                }
            });
            Ok(json!({ "stopped": true, "kept_commands": keep_commands }))
        }),
        "retry" => with_workspace(window, cx, |workspace, _, cx| {
            required(args, "session_id")?;
            let view = requested_root_view(workspace, args, cx)?;
            anyhow::ensure!(
                view.read(cx).thread.read(cx).can_retry(cx),
                "There is nothing to retry. Send a message to continue."
            );
            view.update(cx, |view, cx| view.retry_generation(cx));
            Ok(json!({ "retrying": true }))
        }),
        "reconnect" => with_workspace(window, cx, |workspace, window, cx| {
            let (host, state) = remote_connection(workspace, cx)
                .context("This window has no remote project to reconnect.")?;
            let reopening = workspace
                .read(cx)
                .active_modal::<RemoteConnectionModal>(cx)
                .is_some();
            if state == remote::ConnectionState::Disconnected && !reopening {
                // The disconnected overlay owns reopening the project. Its
                // action is registered on the workspace, which only a focus
                // inside it reaches, so dispatch from the active pane.
                let focus_handle = workspace.read(cx).focus_handle(cx);
                window.defer(cx, move |window, cx| {
                    focus_handle.dispatch_action(&zed_actions::remote::Reconnect, window, cx);
                });
                return Ok(json!({ "host": host, "state": "reconnecting" }));
            }
            Ok(connection_status(host, state, reopening))
        }),
        "dismiss_error" => with_workspace(window, cx, |workspace, _, cx| {
            required(args, "session_id")?;
            let view = requested_root_view(workspace, args, cx)?;
            view.update(cx, |view, cx| view.clear_thread_error(cx));
            Ok(json!({ "dismissed": true }))
        }),
        "compact" => with_workspace(window, cx, |workspace, window, cx| {
            required(args, "session_id")?;
            let view = requested_root_view(workspace, args, cx)?;
            anyhow::ensure!(
                view.read(cx).as_native_thread(cx).is_some(),
                "This agent cannot compact its conversation"
            );
            let command = format!("/{}", agent::COMPACT_COMMAND_NAME);
            let queue_id = view
                .update(cx, |view, cx| view.send_text(command, false, window, cx))
                .map(|id| id.to_string());
            Ok(json!({ "queued": queue_id.is_some(), "queue_id": queue_id }))
        }),
        "terminals" => with_workspace(window, cx, |workspace, _, cx| {
            let thread = requested_native_thread(workspace, args, cx)?;
            let terminals: Vec<Value> = thread
                .read(cx)
                .terminal_tasks(cx)
                .into_iter()
                .rev()
                .map(|task| {
                    json!({
                        "id": task.id,
                        "command": truncate(&task.command, MAX_TERMINAL_COMMAND_BYTES),
                        "running": task.running,
                        "in_background": task.in_background,
                        "elapsed_ms": u64::try_from(task.elapsed.as_millis()).unwrap_or(u64::MAX),
                    })
                })
                .collect();
            Ok(json!({ "terminals": terminals }))
        }),
        "terminal_output" => {
            let task_id = match required(args, "task_id") {
                Ok(task_id) => task_id.to_string(),
                Err(error) => return Task::ready(Err(error)),
            };
            let before = args
                .get("before")
                .and_then(Value::as_u64)
                .and_then(|before| usize::try_from(before).ok());
            let thread = match with_workspace(window, cx, |workspace, _, cx| {
                requested_native_thread(workspace, args, cx)
            }) {
                Ok(thread) => thread,
                Err(error) => return Task::ready(Err(error)),
            };
            // Reading a live capture must happen outside this update.
            return cx.spawn(async move |cx| {
                let running = thread.read_with(cx, |thread, cx| {
                    thread
                        .terminal_tasks(cx)
                        .iter()
                        .any(|task| task.id == task_id && task.running)
                });
                let output = agent::Thread::read_terminal_task_output(&thread, &task_id, cx)?;
                Ok(terminal_output_page(&output, before, running))
            });
        }
        "terminal_stop" => with_workspace(window, cx, |workspace, _, cx| {
            let thread = requested_native_thread(workspace, args, cx)?;
            thread
                .read(cx)
                .stop_terminal_task(required(args, "task_id")?)?;
            Ok(json!({ "stopped": true }))
        }),
        "new_thread" => with_workspace(window, cx, |workspace, window, cx| {
            let panel = agent_panel(workspace, cx)?;
            window.defer(cx, move |window, cx| {
                panel.update(cx, |panel, cx| panel.new_thread(&NewThread, window, cx));
            });
            Ok(json!({ "started": true }))
        }),
        "open_thread" => with_workspace(window, cx, |workspace, window, cx| {
            open_thread(workspace, required(args, "session_id")?, window, cx)
        }),
        "questions" => with_workspace(window, cx, |workspace, _, cx| {
            let view = conversation_view(workspace, cx)?;
            let headers = questions::headers(&question_threads(view.read(cx), cx), cx);
            let offset = transcript::index(args, "offset")?.unwrap_or(0);
            let total = headers.len();
            let entries: Vec<_> = headers.into_iter().skip(offset).take(20).collect();
            let next = offset.saturating_add(entries.len());
            Ok(
                json!({ "questions": entries, "total": total, "next_offset": (next < total).then_some(next) }),
            )
        }),
        "question_content" => {
            let content = with_workspace(window, cx, |workspace, _, cx| {
                let thread = question_thread(workspace, args, cx)?;
                questions::content(&thread, args, cx)
            });
            return match content {
                Ok(text) => {
                    let args = args.clone();
                    cx.background_spawn(async move { transcript::body_chunk(&text, &args) })
                }
                Err(error) => Task::ready(Err(error)),
            };
        }
        "question_answer" => with_workspace(window, cx, |workspace, _, cx| {
            let thread = question_thread(workspace, args, cx)?;
            questions::answer(&thread, args, cx)
        }),
        "permission" => with_workspace(window, cx, |workspace, _, cx| {
            answer_permission(workspace, args, cx)
        }),
        "mode" => with_workspace(window, cx, |workspace, _, cx| {
            set_mode(workspace, required(args, "mode")?, cx)
        }),
        "architect" => with_workspace(window, cx, |workspace, window, cx| {
            architect(workspace, required(args, "op")?, window, cx)
        }),
        "plan_inspect" => with_workspace(window, cx, |workspace, _, cx| {
            plan_inspector::inspect(workspace, cx)
        }),
        "plan_action" => with_workspace(window, cx, |workspace, window, cx| {
            plan_inspector::action(workspace, args, window, cx)
        }),
        "mentions" => {
            return match with_workspace(window, cx, |workspace, _, cx| {
                Ok(mentions::search(workspace, args, cx))
            }) {
                Ok(task) => task,
                Err(error) => Task::ready(Err(error)),
            };
        }
        "skills" => with_workspace(window, cx, |workspace, _, cx| {
            mentions::skills(workspace, args, cx)
        }),
        "watchdog_status" => {
            return cx
                .background_executor()
                .spawn(async move { watchdog_status() });
        }
        "watchdog_restart" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("remote_restart_requested")
                .to_string();
            return cx
                .background_executor()
                .spawn(async move { watchdog_restart(&reason) });
        }
        "worktree_list" => {
            return match with_workspace(window, cx, |workspace, _, cx| worktree_list(workspace, cx))
            {
                Ok(task) => task,
                Err(error) => Task::ready(Err(error)),
            };
        }
        "worktree_create" => {
            return match with_workspace(window, cx, |workspace, _, cx| {
                worktree_create(workspace, args, cx)
            }) {
                Ok(task) => task,
                Err(error) => Task::ready(Err(error)),
            };
        }
        "worktree_merge" => {
            return match with_workspace(window, cx, |workspace, _, cx| {
                worktree_merge(workspace, args, cx)
            }) {
                Ok(task) => task,
                Err(error) => Task::ready(Err(error)),
            };
        }
        "list_dir" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            return match with_workspace(window, cx, |workspace, _, cx| {
                Ok((project_roots(workspace, cx), remote_project(workspace, cx)))
            }) {
                Ok((roots, Some(project))) => list_remote_dir(project, roots, path, cx),
                Ok((roots, None)) => cx
                    .background_executor()
                    .spawn(async move { list_dir(&roots, &path) }),
                Err(error) => Task::ready(Err(error)),
            };
        }
        "read_file" => {
            let path = match required(args, "path") {
                Ok(path) => path.to_string(),
                Err(error) => return Task::ready(Err(error)),
            };
            return match readable_roots(window, &path, cx) {
                Ok((roots, Some(project))) => read_remote_file(project, roots, path, cx),
                Ok((roots, None)) => cx
                    .background_executor()
                    .spawn(async move { read_file(&roots, &path) }),
                Err(error) => Task::ready(Err(error)),
            };
        }
        "download" => {
            let path = match required(args, "path") {
                Ok(path) => path.to_string(),
                Err(error) => return Task::ready(Err(error)),
            };
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
            return match readable_roots(window, &path, cx) {
                Ok((_, Some(_))) => Task::ready(Err(anyhow!(
                    "Downloading from a WSL or SSH project is not available yet. Open the file to read it."
                ))),
                Ok((roots, None)) => cx
                    .background_executor()
                    .spawn(async move { download_chunk(&roots, &path, offset) }),
                Err(error) => Task::ready(Err(error)),
            };
        }
        op => Err(anyhow!("Praxis does not know the request {op:?}")),
    };
    Task::ready(result)
}

/// The window's projects, once the path is known not to be private, and the
/// project itself when it lives on WSL or another computer.
fn readable_roots(
    window: Option<u64>,
    path: &str,
    cx: &mut App,
) -> Result<(Vec<(String, PathBuf)>, Option<Entity<Project>>)> {
    with_workspace(window, cx, |workspace, _, cx| {
        let roots = project_roots(workspace, cx);
        let (root_name, relative) = split_project_path(&roots, path)?;
        if is_private(workspace, root_name, relative, cx) {
            bail!("{path} is private, so Praxis will not share it");
        }
        Ok((roots, remote_project(workspace, cx)))
    })
}

/// The window's project when its files are on WSL or another computer, which
/// this computer can only reach through the project.
fn remote_project(workspace: &Entity<Workspace>, cx: &App) -> Option<Entity<Project>> {
    let project = workspace.read(cx).project().clone();
    let remote = project.read(cx).remote_connection_options(cx).is_some();
    remote.then_some(project)
}

pub(super) fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("expected \"{key}\""))
}

pub(super) fn agent_panel(workspace: &Entity<Workspace>, cx: &App) -> Result<Entity<AgentPanel>> {
    workspace
        .read(cx)
        .panel::<AgentPanel>(cx)
        .context("the Agent panel is not loaded in that window")
}

fn ordered_workspace_windows(cx: &App) -> Vec<gpui::AnyWindowHandle> {
    let mut windows = workspace_windows(cx);
    if cx.window_stack().is_none() {
        if cx.compositor_name() == "headless" {
            windows.reverse();
        }
        windows.sort_by_key(|window| {
            window
                .downcast::<MultiWorkspace>()
                .and_then(|window| window.read(cx).ok())
                .is_none_or(|mw| project_roots(mw.workspace(), cx).is_empty())
        });
    }
    windows
}

fn ensure_workspace_conversation(
    workspace: &Entity<Workspace>,
    window: &mut gpui::Window,
    cx: &mut App,
) {
    if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx)
        && panel.read(cx).active_conversation_view().is_none()
    {
        panel.update(cx, |panel, cx| {
            panel.ensure_conversation_for_remote(window, cx);
        });
    }
}

fn with_workspace<R>(
    window_id: Option<u64>,
    cx: &mut App,
    f: impl FnOnce(&Entity<Workspace>, &mut gpui::Window, &mut App) -> Result<R>,
) -> Result<R> {
    let window = ordered_workspace_windows(cx)
        .into_iter()
        .find(|window| window_id.is_none_or(|id| window.window_id().as_u64() == id))
        .with_context(|| match window_id {
            Some(id) => format!("no Praxis window has the id {id}"),
            None => "no Praxis window is open".to_string(),
        })?;
    window.update(cx, |root, window, cx| {
        let multi_workspace = root
            .downcast::<MultiWorkspace>()
            .map_err(|_| anyhow!("the window no longer shows a workspace"))?;
        let workspace = multi_workspace.read(cx).workspace().clone();
        ensure_workspace_conversation(&workspace, window, cx);
        f(&workspace, window, cx)
    })?
}

pub(super) fn conversation_view(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Result<Entity<ConversationView>> {
    let panel = agent_panel(workspace, cx)?;
    if let Some(view) = panel.read(cx).active_conversation_view().cloned() {
        return Ok(view);
    }
    if project_roots(workspace, cx).is_empty() {
        bail!("Open a project folder first to start a conversation.");
    }
    bail!("The Agent panel is not showing a conversation.")
}

pub(super) fn root_thread_view(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Result<Entity<ThreadView>> {
    conversation_view(workspace, cx)?
        .read(cx)
        .root_thread_view()
        .context("the conversation has not loaded yet")
}

fn requested_root_view(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &App,
) -> Result<Entity<ThreadView>> {
    let view = root_thread_view(workspace, cx)?;
    if let Some(expected) = args.get("session_id").and_then(Value::as_str)
        && view.read(cx).session_id.0.as_ref() != expected
    {
        bail!("The active conversation changed. Refresh and try again.");
    }
    Ok(view)
}

fn deduplicate_and_filter_models(
    models: Vec<(Option<String>, acp_thread::AgentModelInfo)>,
    query: Option<&str>,
) -> Vec<(Option<String>, acp_thread::AgentModelInfo)> {
    let mut provider_groups = std::collections::HashMap::<String, String>::new();
    for (group, model) in &models {
        if let Some(group_name) = group.as_deref()
            && !group_name.eq_ignore_ascii_case("Recommended")
        {
            provider_groups
                .entry(model.id.as_str().to_string())
                .or_insert_with(|| group_name.to_string());
        }
    }

    let mut seen = HashSet::new();
    let needle = query
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let mut filtered = Vec::with_capacity(models.len());

    for (group, model) in models {
        if !seen.insert(model.id.as_str().to_string()) {
            continue;
        }
        let merged_group = match (group, provider_groups.get(model.id.as_str())) {
            (Some(group_name), Some(provider))
                if group_name.eq_ignore_ascii_case("Recommended")
                    && !provider.eq_ignore_ascii_case("Recommended") =>
            {
                Some(format!("{group_name} · {provider}"))
            }
            (group_name, _) => group_name,
        };
        if let Some(needle) = needle.as_deref() {
            let matches = model.name.as_ref().to_lowercase().contains(needle)
                || model.id.as_str().to_lowercase().contains(needle)
                || merged_group
                    .as_deref()
                    .is_some_and(|group_name| group_name.to_lowercase().contains(needle));
            if !matches {
                continue;
            }
        }
        filtered.push((merged_group, model));
    }
    filtered
}

fn request_models(
    selector: std::rc::Rc<dyn acp_thread::AgentModelSelector>,
    requested: Option<String>,
    offset: usize,
    query: Option<String>,
    cx: &mut App,
) -> Task<Result<Value>> {
    let models = selector.list_models(cx);
    cx.spawn(async move |cx| {
        let models: Vec<(Option<String>, acp_thread::AgentModelInfo)> = match models.await? {
            acp_thread::AgentModelList::Flat(models) => {
                models.into_iter().map(|model| (None, model)).collect()
            }
            acp_thread::AgentModelList::Grouped(groups) => groups
                .into_iter()
                .flat_map(|(group, models)| {
                    models
                        .into_iter()
                        .map(move |model| (Some(group.0.to_string()), model))
                })
                .collect(),
        };
        if let Some(requested) = requested {
            let model = models
                .iter()
                .map(|(_, model)| model)
                .find(|model| model.id.as_str() == requested)
                .context("That model is no longer available. Refresh the model list.")?;
            if model.disabled.is_some() {
                bail!("That model is unavailable. Check its provider on the computer.");
            }
            cx.update(|cx| selector.select_model(model.id.clone(), cx))
                .await?;
        }
        let selected = cx.update(|cx| selector.selected_model(cx)).await?;
        let models = deduplicate_and_filter_models(models, query.as_deref());
        model_page(models, selected.id.as_str(), offset)
    })
}

fn request_config_option_models(
    config_view: Entity<crate::config_options::ConfigOptionsView>,
    requested: Option<String>,
    offset: usize,
    query: Option<String>,
    cx: &mut App,
) -> Task<Result<Value>> {
    cx.spawn(async move |cx| {
        if let Some(requested) = requested {
            cx.update(|cx| {
                config_view.update(cx, |config_view, cx| {
                    model_options::select_model_option(config_view, &requested, cx)
                })
            })
            .await?;
        }
        let (selected, models) = cx.update(|cx| {
            model_options::model_options(config_view.read(cx))
                .context("This agent does not support model selection")
        })?;
        let models = deduplicate_and_filter_models(models, query.as_deref());
        model_page(models, &selected, offset)
    })
}

fn model_page(
    models: Vec<(Option<String>, acp_thread::AgentModelInfo)>,
    selected: &str,
    offset: usize,
) -> Result<Value> {
    let total = models.len();
    let mut page = Vec::new();
    let mut remaining = FILE_JSON_BUDGET;
    for (group, model) in models.into_iter().skip(offset) {
        let value = json!({
            "id": model.id.as_str(),
            "name": model.name.as_ref(),
            "group": group,
            "disabled": model.disabled.is_some(),
        });
        let cost = value.to_string().len() + 1;
        if cost > remaining || page.len() == 100 {
            break;
        }
        remaining -= cost;
        page.push(value);
    }
    if page.is_empty() && offset < total {
        bail!("A model description is too large to send. Select it on the computer.");
    }
    let next = offset.saturating_add(page.len());
    Ok(json!({
        "current": selected,
        "available": page,
        "next_offset": (next < total).then_some(next),
    }))
}

fn status(device: &str, cx: &mut App) -> Value {
    let handles = ordered_workspace_windows(cx);
    for handle in &handles {
        handle
            .update(cx, |root, window, cx| {
                if let Ok(multi_workspace) = root.downcast::<MultiWorkspace>() {
                    let workspace = multi_workspace.read(cx).workspace().clone();
                    ensure_workspace_conversation(&workspace, window, cx);
                }
            })
            .ok();
    }
    let active = cx
        .active_window()
        .or_else(|| handles.first().copied())
        .map(|window| window.window_id());
    let windows: Vec<Value> = handles
        .into_iter()
        .filter_map(|window| {
            // A window that closed since it was listed is simply left out.
            let workspace = window
                .downcast::<MultiWorkspace>()?
                .read(cx)
                .ok()?
                .workspace()
                .clone();
            Some(window_status(
                window.window_id().as_u64(),
                Some(window.window_id()) == active,
                &workspace,
                cx,
            ))
        })
        .collect();
    json!({
        "device": device,
        "windows": windows,
        "capabilities": {
            "open_folder": true,
            "file_upload": { "max_bytes": uploads::MAX_UPLOAD_BYTES },
        },
    })
}

fn window_status(id: u64, active: bool, workspace: &Entity<Workspace>, cx: &App) -> Value {
    let projects: Vec<String> = project_roots(workspace, cx)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let panel = workspace.read(cx).panel::<AgentPanel>(cx);
    let thread = panel.as_ref().and_then(|panel| thread_summary(panel, cx));
    let architect = panel
        .as_ref()
        .and_then(|panel| architect_summary(panel, cx));
    let connection = remote_connection(workspace, cx).map(|(host, state)| {
        let reopening = workspace
            .read(cx)
            .active_modal::<RemoteConnectionModal>(cx)
            .is_some();
        connection_status(host, state, reopening)
    });
    json!({
        "window": id,
        "projects": projects,
        "active": active,
        "thread": thread,
        "architect": architect,
        "connection": connection,
    })
}

/// The host a window's remote project lives on, and its connection's state.
fn remote_connection(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Option<(String, remote::ConnectionState)> {
    let project = workspace.read(cx).project().read(cx);
    Some((
        project.remote_connection_options(cx)?.display_name(),
        project.remote_connection_state(cx)?,
    ))
}

/// A reopen started from the disconnected overlay or the phone leaves the
/// old client disconnected until it succeeds, so it reads as reconnecting.
fn connection_status(host: String, state: remote::ConnectionState, reopening: bool) -> Value {
    let state = match state {
        remote::ConnectionState::Connected => "connected",
        remote::ConnectionState::Connecting => "connecting",
        remote::ConnectionState::Disconnected if !reopening => "disconnected",
        remote::ConnectionState::HeartbeatMissed
        | remote::ConnectionState::Reconnecting
        | remote::ConnectionState::Disconnected => "reconnecting",
    };
    json!({ "host": host, "state": state })
}

fn project_roots(workspace: &Entity<Workspace>, cx: &App) -> Vec<(String, PathBuf)> {
    workspace
        .read(cx)
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| {
            let worktree = worktree.read(cx);
            (
                worktree.root_name_str().to_string(),
                worktree.abs_path().to_path_buf(),
            )
        })
        .collect()
}

fn thread_summary(panel: &Entity<AgentPanel>, cx: &App) -> Option<Value> {
    let conversation_view = panel.read(cx).active_conversation_view()?;
    let root = conversation_view.read(cx).root_thread_view()?;
    let view = root.read(cx);
    let thread = view.thread.read(cx);
    let mode = thread
        .connection()
        .session_modes(thread.session_id(), cx)
        .map(|modes| {
            let available: Vec<Value> = modes
                .all_modes()
                .into_iter()
                .map(|mode| json!({ "id": mode.value.0.as_ref(), "name": mode.name }))
                .collect();
            json!({ "current": modes.current_mode().0.as_ref(), "available": available })
        });
    let questions = questions::headers(&question_threads(conversation_view.read(cx), cx), cx);
    let question_count = questions.len();
    let questions: Vec<_> = questions.into_iter().take(8).collect();
    let native_thread = view.as_native_thread(cx);
    let (model_id, model_name) = native_thread
        .as_ref()
        .and_then(|native| {
            let model = native.read(cx).model()?;
            Some((
                format!("{}/{}", model.provider_id().0, model.id().0),
                model.name().0.to_string(),
            ))
        })
        .or_else(|| {
            let selector = view.model_selector.as_ref()?;
            let model = selector.read(cx).active_model(cx)?;
            Some((model.id.to_string(), model.name.to_string()))
        })
        .or_else(|| {
            let config_view = view.config_options_view.as_ref()?;
            model_options::selected_model_option(config_view.read(cx))
        })
        .map_or((None, None), |(id, name)| (Some(id), Some(name)));
    let has_model_selector = thread
        .connection()
        .model_selector(thread.session_id())
        .is_some();
    let has_config_model = view
        .config_options_view
        .as_ref()
        .is_some_and(|config_view| {
            model_options::has_selectable_model_option(config_view.read(cx))
        });
    let model_selection = has_model_selector || has_config_model;
    let error = view
        .thread_error_description(cx)
        .map(|(kind, message)| {
            json!({ "kind": kind, "message": message, "retryable": thread.can_retry(cx) })
        });
    // The retry callout, without a refusal's model fallback, which has no countdown.
    let retrying = view
        .thread_retry_status
        .as_ref()
        .filter(|status| acp_thread::refusal_fallback_model_from_meta(&status.meta).is_none())
        .map(|status| {
            json!({
                "attempt": status.attempt,
                "max_attempts": status.max_attempts,
                "message": status.last_error,
            })
        });
    let plan = plan_summary(thread);
    Some(json!({
        "session_id": thread.session_id().0.as_ref(),
        "title": thread.title().map(|title| title.to_string()),
        "status": status_name(thread.status()),
        "entries": thread.entries().len(),
        "queued": view.message_queue.len(),
        "mode": mode,
        "model": model_id,
        "model_name": model_name,
        "model_selection": model_selection,
        "send_now": true,
        "steering": view.as_native_thread(cx).is_some(),
        "queue_management": true,
        "image_input": thread.prompt_capabilities().image.is_some(),
        "error": error,
        "dismiss_error": true,
        "retrying": retrying,
        "compact": native_thread.is_some(),
        "terminals": native_thread.is_some(),
        "background_commands": native_thread
            .as_ref()
            .map_or(0, |thread| thread.read(cx).running_background_terminal_count()),
        "questions": questions,
        "question_count": question_count,
        "pending": pending_permissions(conversation_view.read(cx), cx),
        "plan": plan,
    }))
}

/// A checklist is short by design, so the phone receives it whole with the
/// summary instead of loading it on demand.
const MAX_PLAN_STEPS: usize = 50;
const MAX_PLAN_STEP_BYTES: usize = 300;

/// The checklist the desktop shows above the message box, or none when the
/// user dismissed it.
fn plan_summary(thread: &acp_thread::AcpThread) -> Vec<Value> {
    let Some(plan) = thread.plan() else {
        return Vec::new();
    };
    plan.entries()
        .iter()
        .take(MAX_PLAN_STEPS)
        .map(|entry| {
            json!({
                "step": truncate(&entry.source.content, MAX_PLAN_STEP_BYTES),
                "status": plan_status_name(&entry.source.status),
            })
        })
        .collect()
}

fn plan_status_name(status: &acp::PlanEntryStatus) -> &'static str {
    match status {
        acp::PlanEntryStatus::InProgress => "in_progress",
        acp::PlanEntryStatus::Completed => "completed",
        acp::PlanEntryStatus::Cancelled => "cancelled",
        _ => "pending",
    }
}

/// Commands are listed for recognition; the full text is in the output.
const MAX_TERMINAL_COMMAND_BYTES: usize = 300;
const TERMINAL_OUTPUT_PAGE_BYTES: usize = 16 * 1024;

fn requested_native_thread(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &App,
) -> Result<Entity<agent::Thread>> {
    required(args, "session_id")?;
    requested_root_view(workspace, args, cx)?
        .read(cx)
        .as_native_thread(cx)
        .context("This agent does not run background commands")
}

/// The page of a command's output that ends at `before`, or at the end. The
/// phone shows the latest output first and asks for earlier pages on demand.
fn terminal_output_page(output: &str, before: Option<usize>, running: bool) -> Value {
    let mut end = before.unwrap_or(output.len()).min(output.len());
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    let mut start = end.saturating_sub(TERMINAL_OUTPUT_PAGE_BYTES);
    while !output.is_char_boundary(start) {
        start += 1;
    }
    loop {
        let escaped = json_len(&output[start..end]);
        if escaped <= FILE_JSON_BUDGET {
            break;
        }
        let step = ((escaped - FILE_JSON_BUDGET) / 6).max(1);
        start = (start + step).min(end);
        while !output.is_char_boundary(start) {
            start += 1;
        }
    }
    json!({
        "text": &output[start..end],
        "start": start,
        "end": end,
        "total": output.len(),
        "running": running,
    })
}

pub(super) fn status_name(status: ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Idle => "idle",
        // Unconfirmed activity may still be running, so the phone keeps Stop.
        ThreadStatus::Generating | ThreadStatus::Unconfirmed => "generating",
    }
}

fn architect_summary(panel: &Entity<AgentPanel>, cx: &App) -> Option<Value> {
    // Canvas focus and the selected step chat are not the owner of the run.
    let conversation = panel.read(cx).active_conversation_view()?;
    let owner = conversation.read(cx).as_native_thread(cx)?;
    architect_thread_summary(owner.read(cx))
}

fn architect_thread_summary(thread: &agent::Thread) -> Option<Value> {
    let graph = thread.architect_status_graph()?;
    let run = thread.architect_run();
    // A plan that is only a checklist is already in the plan summary.
    if run.is_none() && graph.is_plain_checklist() {
        return None;
    }
    let running = run.is_some_and(agent::ArchitectRun::is_running);
    // Branches of a plan run side by side, so there can be several at once.
    let running_steps: Vec<Value> = run
        .filter(|run| run.is_running())
        .map(|run| {
            run.running_steps()
                .iter()
                .map(|step| json!({ "title": step.title.to_string(), "path": step.path }))
                .collect()
        })
        .unwrap_or_default();
    Some(json!({
        "steps": graph.step_count_deeply(),
        "running": running,
        "paused": run.is_some_and(agent::ArchitectRun::is_paused),
        "can_resume": run.is_some_and(agent::ArchitectRun::can_resume),
        "running_steps": running_steps,
        "current_step": run
            .filter(|run| run.is_running())
            .map(|run| run.current_title.to_string()),
        "step_number": run.map_or(0, |run| run.step_number),
        "outcome": run
            .and_then(|run| run.outcome.as_ref())
            .map(|outcome| outcome.describe(graph)),
    }))
}

/// Every option a permission prompt offers, flattened, with the outcome
/// choosing it produces.
fn permission_choices(
    options: &PermissionOptions,
) -> Vec<(acp::PermissionOption, SelectedPermissionOutcome)> {
    let mut choices: Vec<(acp::PermissionOption, SelectedPermissionOutcome)> = Vec::new();
    let mut push = |option: &acp::PermissionOption, outcome: SelectedPermissionOutcome| {
        if !choices
            .iter()
            .any(|(existing, _)| existing.option_id == option.option_id)
        {
            choices.push((option.clone(), outcome));
        }
    };
    match options {
        PermissionOptions::Flat(options) => {
            for option in options {
                push(
                    option,
                    SelectedPermissionOutcome::new(option.option_id.clone(), option.kind.clone()),
                );
            }
        }
        PermissionOptions::Dropdown(dropdown)
        | PermissionOptions::DropdownWithPatterns {
            choices: dropdown, ..
        } => {
            for choice in dropdown {
                push(&choice.allow, choice.build_outcome(true));
                push(&choice.deny, choice.build_outcome(false));
            }
        }
    }
    choices
}

fn question_threads(view: &ConversationView, cx: &App) -> Vec<Entity<acp_thread::AcpThread>> {
    let mut threads: Vec<_> = view
        .conversation()
        .map(|conversation| conversation.read(cx).threads().cloned().collect())
        .unwrap_or_default();
    if let Some(owner) = view.as_native_thread(cx)
        && let Some(run) = owner.read(cx).architect_run()
    {
        for thread in run
            .running_steps()
            .iter()
            .filter_map(|step| step.step_thread())
            .chain(run.step_thread())
        {
            if !threads.contains(&thread) {
                threads.push(thread);
            }
        }
    }
    threads
}

fn question_thread(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &App,
) -> Result<Entity<acp_thread::AcpThread>> {
    let session = required(args, "session_id")?;
    let view = conversation_view(workspace, cx)?;
    question_threads(view.read(cx), cx)
        .into_iter()
        .find(|thread| thread.read(cx).session_id().0.as_ref() == session)
        .context("That question's conversation is no longer open in this window")
}

fn pending_permissions(view: &ConversationView, cx: &App) -> Vec<Value> {
    let Some(conversation) = view.conversation() else {
        return Vec::new();
    };
    conversation
        .read(cx)
        .pending_tool_calls(cx)
        .into_iter()
        .filter_map(|(thread, tool_call_id)| {
            let thread = thread.read(cx);
            let (_, call) = thread.tool_call(&tool_call_id)?;
            let options = call
                .authorization_id()
                .and_then(|id| thread.permission_request(id))
                .and_then(|request| request.legacy_options())?;
            let options: Vec<Value> = permission_choices(options)
                .into_iter()
                .map(|(option, _)| {
                    json!({
                        "id": option.option_id.0.as_ref(),
                        "name": option.name,
                        "kind": option.kind,
                    })
                })
                .collect();
            Some(json!({
                "session_id": thread.session_id().0.as_ref(),
                "tool_call_id": tool_call_id.0.as_ref(),
                "title": call.label.read(cx).source().to_string(),
                "detail": truncate(&call.to_markdown(cx), PERMISSION_DETAIL_LIMIT),
                "options": options,
            }))
        })
        .collect()
}

fn answer_permission(workspace: &Entity<Workspace>, args: &Value, cx: &mut App) -> Result<Value> {
    let session_id = required(args, "session_id")?;
    let tool_call_id = required(args, "tool_call_id")?;
    let option_id = required(args, "option_id")?;
    let conversation = conversation_view(workspace, cx)?
        .read(cx)
        .conversation()
        .cloned()
        .context("the conversation is not connected")?;

    let (session, request_id, outcome) = {
        let pending = conversation.read(cx).pending_tool_calls(cx);
        let (thread, tool_call) = pending
            .into_iter()
            .find(|(thread, id)| {
                id.0.as_ref() == tool_call_id
                    && thread.read(cx).session_id().0.as_ref() == session_id
            })
            .context("that request is no longer waiting for an answer")?;
        let thread = thread.read(cx);
        let (_, call) = thread
            .tool_call(&tool_call)
            .context("that request is no longer waiting for an answer")?;
        let Some((request_id, options)) = call.authorization_id().and_then(|id| {
            let options = thread.permission_request(id)?.legacy_options()?;
            Some((id, options))
        }) else {
            bail!("that request is no longer waiting for an answer");
        };
        let (_, outcome) = permission_choices(options)
            .into_iter()
            .find(|(option, _)| option.option_id.0.as_ref() == option_id)
            .with_context(|| format!("that request has no option {option_id:?}"))?;
        (thread.session_id().clone(), request_id, outcome)
    };
    conversation.update(cx, |conversation, cx| {
        conversation.authorize_permission_request(session, request_id, outcome, cx);
    });
    Ok(json!({ "answered": true }))
}

fn set_mode(workspace: &Entity<Workspace>, mode: &str, cx: &mut App) -> Result<Value> {
    let view = root_thread_view(workspace, cx)?;
    let thread = view.read(cx).thread.read(cx);
    let modes = thread
        .connection()
        .session_modes(thread.session_id(), cx)
        .context("this agent has no modes")?;
    let id = modes
        .all_modes()
        .into_iter()
        .find(|candidate| candidate.value.0.as_ref() == mode)
        .with_context(|| format!("this agent has no {mode:?} mode"))?
        .value;
    modes.set_mode(id, cx).detach_and_log_err(cx);
    Ok(json!({ "mode": mode }))
}

pub(super) fn architect(
    workspace: &Entity<Workspace>,
    op: &str,
    window: &mut gpui::Window,
    cx: &mut App,
) -> Result<Value> {
    if !matches!(op, "run" | "pause" | "resume" | "stop") {
        bail!("Praxis Remote can only \"run\", \"pause\", \"resume\", or \"stop\" a plan");
    }
    // Pausing and stopping through the canvas records it in the plan's
    // activity. Starting and resuming go through the runner directly, since
    // the canvas only shows why a run could not start, and the phone needs to
    // be told.
    if matches!(op, "pause" | "stop")
        && let Some(pane) = architect_pane(workspace.read(cx), cx)
    {
        pane.update(cx, |pane, cx| {
            pane.automation_command(op, &Value::Null, window, cx)
        })?;
        return Ok(json!({ "op": op, "done": true }));
    }
    let panel = agent_panel(workspace, cx)?;
    let thread = panel
        .read(cx)
        .active_native_agent_thread(cx)
        .context("the conversation has no plan")?;
    let acp_thread = panel
        .read(cx)
        .active_agent_thread(cx)
        .context("the conversation has not loaded yet")?;
    if op == "run" {
        let graph = thread
            .read(cx)
            .architect_graph()
            .cloned()
            .context("the conversation has no plan")?;
        agent::start_architect_run(thread, acp_thread, graph, cx)
            .map_err(|error| anyhow!("{error}"))?;
    } else if op == "resume" {
        agent::resume_architect_run(thread, acp_thread, cx).map_err(|error| anyhow!("{error}"))?;
    } else if op == "pause" {
        agent::pause_architect_run(&thread, cx);
    } else {
        agent::stop_architect_run(&thread, Some(&acp_thread), cx);
    }
    Ok(json!({ "op": op, "done": true }))
}

fn threads(workspace: &Entity<Workspace>, cx: &App) -> Result<Value> {
    let store = ThreadMetadataStore::try_global(cx).context("thread history is not available")?;
    let roots: Vec<PathBuf> = project_roots(workspace, cx)
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    let installed = installed_external_agents(workspace, cx);
    let active = root_thread_view(workspace, cx)
        .ok()
        .map(|view| view.read(cx).session_id.clone());
    let mut entries: Vec<_> = store
        .read(cx)
        .entries()
        .filter(|metadata| {
            !metadata.archived
                && phone_can_open(&metadata.agent_id, &installed)
                && metadata.session_id.is_some()
                && metadata
                    .folder_paths()
                    .paths()
                    .iter()
                    .any(|path| roots.contains(path))
        })
        .collect();
    entries.sort_by_key(|metadata| std::cmp::Reverse(metadata.updated_at));
    let threads: Vec<Value> = entries
        .into_iter()
        .take(MAX_THREADS)
        .filter_map(|metadata| {
            let session_id = metadata.session_id.as_ref()?;
            Some(json!({
                "session_id": session_id.0.as_ref(),
                "title": metadata.display_title().to_string(),
                "updated_at": metadata.updated_at.to_rfc3339(),
                "active": active.as_ref() == Some(session_id),
            }))
        })
        .collect();
    Ok(json!({ "threads": threads }))
}

/// Threads of installed external agents reach the phone too, so a Cursor or
/// other ACP conversation can be opened and driven from it. Uninstalled
/// agents are left out: their threads cannot be resumed.
fn phone_can_open(agent_id: &project::AgentId, installed: &HashSet<project::AgentId>) -> bool {
    agent_id.as_ref() == agent::ZED_AGENT_ID.as_ref() || installed.contains(agent_id)
}

fn installed_external_agents(workspace: &Entity<Workspace>, cx: &App) -> HashSet<project::AgentId> {
    workspace
        .read(cx)
        .project()
        .read(cx)
        .agent_server_store()
        .read(cx)
        .external_agents()
        .cloned()
        .collect()
}

fn open_thread(
    workspace: &Entity<Workspace>,
    session_id: &str,
    window: &mut gpui::Window,
    cx: &mut App,
) -> Result<Value> {
    let panel = agent_panel(workspace, cx)?;
    let session_id = acp::SessionId::new(session_id.to_string());
    let metadata = ThreadMetadataStore::try_global(cx)
        .and_then(|store| store.read(cx).entry_by_session(&session_id).cloned())
        .context("Praxis has no conversation with that id")?;
    // A thread opened by session id may belong to any agent, so its own agent
    // is used rather than the one selected in the panel.
    let agent = crate::Agent::from(metadata.agent_id.clone());
    let thread_id = metadata.thread_id;
    let title = metadata.display_title();
    window.defer(cx, move |window, cx| {
        panel.update(cx, |panel, cx| {
            panel.load_agent_thread(
                agent,
                thread_id,
                None,
                Some(title),
                true,
                crate::AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
    });
    Ok(json!({ "opened": true }))
}

/// A bounded page of conversation entries, newest last. Without a cursor,
/// follows the live root and its active step conversations.
fn thread(workspace: &Entity<Workspace>, args: &Value, cx: &App) -> Result<Value> {
    if args.get("entry_index").is_some() {
        required(args, "session_id")?;
    }
    let (thread, owner) = requested_acp_thread(workspace, args, cx)?;
    requested_thread_snapshot(&thread, owner.as_ref(), args, cx)
}

fn requested_acp_thread(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &App,
) -> Result<(Entity<acp_thread::AcpThread>, Option<Entity<agent::Thread>>)> {
    let conversation_view = conversation_view(workspace, cx)?;
    let conversation = conversation_view.read(cx);
    let owner = conversation.as_native_thread(cx);
    let thread = match args.get("session_id").and_then(Value::as_str) {
        Some(session_id) => {
            let session_id = acp::SessionId::new(session_id.to_string());
            conversation
                .thread_view(&session_id)
                .map(|view| view.read(cx).thread.clone())
                .or_else(|| live_step_thread(owner.as_ref()?, &session_id, cx))
                .or_else(|| {
                    conversation.conversation().and_then(|conv| {
                        conv.read(cx)
                            .threads()
                            .find_map(|thread| thread.read(cx).subagent(&session_id).cloned())
                    })
                })
                .context("that conversation is not open or running in this window")?
        }
        None => conversation
            .root_thread_view()
            .map(|view| view.read(cx).thread.clone())
            .context("the conversation has not loaded yet")?,
    };
    Ok((thread, owner))
}

/// A reopened conversation leaves the output of older tool calls out until
/// it is asked for, so it is loaded before the phone is sent an entry.
fn deferred_entry_details(
    thread: &Entity<acp_thread::AcpThread>,
    args: &Value,
    cx: &mut App,
) -> Option<Task<Result<()>>> {
    let index = usize::try_from(args.get("entry_index")?.as_u64()?).ok()?;
    let tool_call_id = match thread.read(cx).entries().get(index)? {
        AgentThreadEntry::ToolCall(call) if call.details_deferred() => call.id.clone(),
        _ => return None,
    };
    Some(crate::conversation_view::load_deferred_tool_call_details(
        thread,
        [tool_call_id],
        cx,
    ))
}

fn requested_thread_snapshot(
    thread: &Entity<acp_thread::AcpThread>,
    owner: Option<&Entity<agent::Thread>>,
    args: &Value,
    cx: &App,
) -> Result<Value> {
    if args.get("entry_index").is_some() {
        return transcript_detail(thread.read(cx).entries(), args, cx);
    }
    let include_details = args.get("include_details").and_then(Value::as_bool) != Some(false);
    if let Some(before) = history_before_index(args)? {
        let budget = if include_details {
            TRANSCRIPT_BUDGET
        } else {
            HEADER_PAGE_BUDGET
        };
        Ok(thread_page_snapshot(
            thread.read(cx),
            None,
            budget,
            Some(before),
            include_details,
            cx,
        ))
    } else {
        Ok(watched_thread_snapshot(thread, owner, include_details, cx))
    }
}

fn transcript_detail(source: &[AgentThreadEntry], args: &Value, cx: &App) -> Result<Value> {
    let index = args
        .get("entry_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .context("entry_index must be a non-negative integer")?;
    let entry = source
        .get(index)
        .context("That entry is no longer available. Refresh the conversation.")?;
    let text = match entry {
        AgentThreadEntry::ToolCall(call) => call.to_markdown(cx),
        AgentThreadEntry::UserMessage(message) => snapshot_message_text(&message.content, cx),
        AgentThreadEntry::AssistantMessage(message) => {
            if let Some(part) = args.get("part_index") {
                let part = part
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
                    .context("part_index must be a non-negative integer")?;
                match message.chunks.get(part) {
                    Some(
                        acp_thread::AssistantMessageChunk::Thought { block, .. }
                        | acp_thread::AssistantMessageChunk::Message { block, .. },
                    ) => snapshot_message_text(block, cx),
                    None => {
                        bail!("That message part is no longer available. Refresh the conversation.")
                    }
                }
            } else {
                let has_thinking = message.chunks.iter().any(|chunk| {
                    matches!(chunk, acp_thread::AssistantMessageChunk::Thought { .. })
                });
                message
                    .chunks
                    .iter()
                    .map(|chunk| {
                        let (label, block) = match chunk {
                            acp_thread::AssistantMessageChunk::Thought { block, .. } => {
                                ("Thinking", block)
                            }
                            acp_thread::AssistantMessageChunk::Message { block, .. } => {
                                ("Assistant", block)
                            }
                        };
                        let text = snapshot_message_text(block, cx);
                        if has_thinking {
                            format!("## {label}\n\n{text}")
                        } else {
                            text
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            }
        }
        entry => entry.to_markdown(cx),
    };
    if args.get("chunked").and_then(Value::as_bool) == Some(true) {
        return Ok(json!({ "text": text }));
    }
    fit_transcript_entry(
        json!({ "text": text, "truncated": false }),
        FILE_JSON_BUDGET,
        "detail_limit",
    )
    .context("Could not fit these details in a remote response")
}

fn request_thread(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &mut App,
) -> Task<Result<Value>> {
    let chunked = args.get("chunked").and_then(Value::as_bool) == Some(true);
    if chunked && args.get("entry_index").is_none() {
        return Task::ready(Err(anyhow!("Chunked content needs entry_index")));
    }
    let source = request_thread_source(workspace, args, cx);
    if !chunked {
        return source;
    }
    let args = args.clone();
    cx.spawn(async move |cx| {
        let mut source = source.await?;
        let Some(Value::String(text)) = source
            .as_object_mut()
            .and_then(|source| source.remove("text"))
        else {
            bail!("The requested content is unavailable");
        };
        cx.background_spawn(async move { transcript::body_chunk(&text, &args) })
            .await
    })
}

fn request_thread_source(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &mut App,
) -> Task<Result<Value>> {
    if let Ok((thread, _)) = requested_acp_thread(workspace, args, cx)
        && let Some(details) = deferred_entry_details(&thread, args, cx)
    {
        let workspace = workspace.clone();
        let args = args.clone();
        return cx.spawn(async move |cx| {
            details.await?;
            cx.update(|cx| loaded_thread_source(&workspace, &args, cx))
                .await
        });
    }
    loaded_thread_source(workspace, args, cx)
}

fn loaded_thread_source(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &mut App,
) -> Task<Result<Value>> {
    let error = match thread(workspace, args, cx) {
        Ok(snapshot) => return Task::ready(Ok(snapshot)),
        Err(error) => error,
    };
    let load =
        (|| {
            if history_before_index(args)?.is_none() && args.get("entry_index").is_none() {
                bail!("history needs before_index or entry_index");
            }
            let session_id = acp::SessionId::new(required(args, "session_id")?.to_string());
            let conversation = conversation_view(workspace, cx)?;
            let owner = conversation.read(cx).as_native_thread(cx).context(
                "Open the root plan on the computer, then retry loading its step history",
            )?;
            let connection = conversation.read(cx).as_native_connection(cx).context(
                "Open the root plan on the computer, then retry loading its step history",
            )?;
            if !owns_step_session(owner.read(cx), &session_id) {
                return Err(error);
            }
            Ok((
                args.clone(),
                load_owned_step_thread(owner, connection, session_id, cx),
            ))
        })();
    let (args, load) = match load {
        Ok(load) => load,
        Err(error) => return Task::ready(Err(error)),
    };
    cx.spawn(async move |cx| {
        let thread = load.await?;
        if let Some(details) = cx.update(|cx| deferred_entry_details(&thread, &args, cx)) {
            details.await?;
        }
        cx.update(|cx| requested_thread_snapshot(&thread, None, &args, cx))
    })
}

fn owns_step_session(owner: &agent::Thread, session_id: &acp::SessionId) -> bool {
    owner.architect_run().is_some_and(|run| {
        run.history()
            .iter()
            .any(|step| step.session_id.as_ref() == Some(session_id))
    })
}

fn load_owned_step_thread(
    owner: Entity<agent::Thread>,
    connection: std::rc::Rc<agent::NativeAgentConnection>,
    session_id: acp::SessionId,
    cx: &mut App,
) -> Task<Result<Entity<acp_thread::AcpThread>>> {
    if !owns_step_session(owner.read(cx), &session_id) {
        return Task::ready(Err(anyhow!(
            "That step is no longer in this plan's run history. Open its conversation on the computer and retry."
        )));
    }
    let project = owner.read(cx).project().clone();
    let load = connection.0.update(cx, |agent, cx| {
        agent.open_thread(session_id.clone(), project, cx)
    });
    cx.spawn(async move |cx| {
        let thread = load.await?;
        cx.update(|cx| {
            if !owns_step_session(owner.read(cx), &session_id) {
                bail!("The plan's run history changed. Open the step conversation on the computer and retry.");
            }
            Ok(thread)
        })
    })
}

fn history_before_index(args: &Value) -> Result<Option<usize>> {
    args.get("before_index")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .context("before_index must be a non-negative integer")
        })
        .transpose()
}

fn live_step_thread(
    owner: &Entity<agent::Thread>,
    session_id: &acp::SessionId,
    cx: &App,
) -> Option<Entity<acp_thread::AcpThread>> {
    let run = owner
        .read(cx)
        .architect_run()
        .filter(|run| run.is_running())?;
    run.running_steps()
        .iter()
        .filter_map(|step| step.step_thread())
        .chain(run.step_thread())
        .find(|thread| thread.read(cx).session_id() == session_id)
}

fn watched_thread_snapshot(
    thread: &Entity<acp_thread::AcpThread>,
    owner: Option<&Entity<agent::Thread>>,
    include_details: bool,
    cx: &App,
) -> Value {
    let thread = thread.read(cx);
    let mut steps = Vec::new();
    if let Some(owner) = owner {
        let owner = owner.read(cx);
        // A pinned child chat must not acquire an unrelated root's live steps.
        if owner.id() == thread.session_id()
            && let Some(run) = owner.architect_run().filter(|run| run.is_running())
        {
            for step in run.running_steps() {
                if let Some(step_thread) = step.step_thread()
                    && step_thread.read(cx).session_id() != thread.session_id()
                    && !steps.iter().any(|(_, existing)| existing == &step_thread)
                {
                    steps.push((step.title.to_string(), step_thread));
                }
            }
            // A branch decision can still be streaming after its step has finished.
            if let Some(step_thread) = run.step_thread()
                && step_thread.read(cx).status() == ThreadStatus::Generating
                && step_thread.read(cx).session_id() != thread.session_id()
                && !steps.iter().any(|(_, existing)| existing == &step_thread)
            {
                steps.push((run.current_title.to_string(), step_thread));
            }
        }
    }
    // Reserve the step_threads field and array separators, then share one budget.
    let budget = TRANSCRIPT_BUDGET.saturating_sub(32 + steps.len()) / (steps.len() + 1);
    let budget = if include_details {
        budget
    } else {
        budget.min(LIVE_HEADER_BUDGET)
    };
    let mut snapshot = thread_snapshot(thread, None, budget, include_details, cx);
    let step_threads: Vec<Value> = steps
        .into_iter()
        .filter_map(|(title, thread)| {
            let snapshot =
                thread_snapshot(thread.read(cx), Some(&title), budget, include_details, cx);
            (snapshot.to_string().len() <= budget).then_some(snapshot)
        })
        .collect();
    snapshot["step_threads"] = json!(step_threads);
    snapshot
}

fn thread_snapshot(
    thread: &acp_thread::AcpThread,
    title: Option<&str>,
    budget: usize,
    include_details: bool,
    cx: &App,
) -> Value {
    thread_page_snapshot(thread, title, budget, None, include_details, cx)
}

fn thread_page_snapshot(
    thread: &acp_thread::AcpThread,
    title: Option<&str>,
    budget: usize,
    before: Option<usize>,
    include_details: bool,
    cx: &App,
) -> Value {
    let end = before
        .unwrap_or(thread.entries().len())
        .min(thread.entries().len());
    let mut snapshot = json!({
        "session_id": thread.session_id().0.as_ref(),
        "before_index": before,
        "next_before": end,
        "has_more": false,
        "title": title.map(|title| truncate(title, 256))
            .or_else(|| thread.title().map(|title| truncate(&title, 256))),
        "status": status_name(thread.status()),
        "total": thread.entries().len(),
        "entries": [],
    });
    let budget = budget.saturating_sub(snapshot.to_string().len());
    let (entries, next_before) = collect_transcript_page(
        thread.entries(),
        end,
        budget,
        before.is_none(),
        include_details,
        cx,
    );
    snapshot["entries"] = json!(entries);
    snapshot["next_before"] = json!(next_before);
    snapshot["has_more"] = json!(next_before > 0);
    snapshot
}

#[cfg(test)]
fn transcript_entries(source: &[AgentThreadEntry], budget: usize, cx: &App) -> Vec<Value> {
    collect_transcript_page(source, source.len(), budget, true, true, cx).0
}

#[cfg(test)]
fn transcript_page(
    source: &[AgentThreadEntry],
    before: usize,
    budget: usize,
    cx: &App,
) -> (Vec<Value>, usize) {
    collect_transcript_page(source, before, budget, false, true, cx)
}

fn collect_transcript_page(
    source: &[AgentThreadEntry],
    before: usize,
    mut budget: usize,
    preview: bool,
    include_details: bool,
    cx: &App,
) -> (Vec<Value>, usize) {
    let end = before.min(source.len());
    let mut next_before = end;
    let mut entries = Vec::new();
    let max_entries = match (include_details, preview) {
        (true, _) => HISTORY_PAGE_ENTRIES,
        (false, true) => LIVE_HEADER_ENTRIES,
        (false, false) => HEADER_PAGE_ENTRIES,
    };
    for (index, entry) in source
        .iter()
        .take(end)
        .enumerate()
        .rev()
        .take(HISTORY_PAGE_ENTRIES)
    {
        let Some(value) = transcript_entry(index, entry, include_details, cx) else {
            next_before = index;
            continue;
        };
        if entries.len() >= max_entries {
            break;
        }
        let value = if include_details {
            fit_transcript_entry(value, ENTRY_LIMIT, "entry_limit")
        } else {
            fit_transcript_header(value, ENTRY_LIMIT)
        };
        let Some(value) = value else {
            break;
        };
        let cost = value.to_string().len() + 1;
        if cost > budget {
            let preview_value = if include_details {
                fit_transcript_entry(value, budget.saturating_sub(1), "snapshot_budget")
            } else {
                fit_transcript_header(value, budget.saturating_sub(1))
            };
            if preview
                && entries.is_empty()
                && let Some(value) = preview_value
            {
                entries.push(value);
                // This preview does not cover the entry. History must revisit it.
                next_before = index + 1;
            }
            break;
        }
        budget -= cost;
        entries.push(value);
        next_before = index;
    }
    entries.reverse();
    (entries, next_before)
}

fn snapshot_message_text(content: &acp_thread::MessageContent, cx: &App) -> String {
    // Plain text reaches the source before the desktop's streaming animation
    // reveals it. Remote snapshots must not depend on that animation's clock.
    let text = content
        .source_blocks()
        .iter()
        .map(|block| match block {
            acp::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    match text {
        Some(parts) => parts.concat(),
        None => content.to_markdown(cx),
    }
}

/// What the phone matches a message it sent against. Files it attached
/// arrive as links after the text, which the phone did not type.
fn user_message_fingerprint(content: &acp_thread::MessageContent, cx: &App) -> String {
    let blocks = content.source_blocks();
    if let Some(fingerprint) = images::fingerprint(blocks) {
        return fingerprint;
    }
    let only_attachments = blocks.iter().all(|block| {
        matches!(
            block,
            acp::ContentBlock::Text(_) | acp::ContentBlock::ResourceLink(_)
        )
    });
    if only_attachments {
        let text: String = blocks
            .iter()
            .filter_map(|block| match block {
                acp::ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        return transcript::fingerprint(text.trim());
    }
    transcript::fingerprint(snapshot_message_text(content, cx).trim())
}

pub(super) fn transcript_entry(
    index: usize,
    entry: &AgentThreadEntry,
    include_details: bool,
    cx: &App,
) -> Option<Value> {
    // An empty user message only anchors a turn the agent started itself, such
    // as one resumed by finished background work. The desktop hides it too.
    if let AgentThreadEntry::UserMessage(message) = entry
        && message.content.source_blocks().is_empty()
    {
        return None;
    }
    let (role, text, status) = describe_entry(entry, include_details, cx);
    let mut value = json!({
        "index": index, "role": role, "text": text.trim(), "status": status,
        "truncated": false,
    });
    if !include_details {
        value["details_pending"] = json!(true);
        if let AgentThreadEntry::UserMessage(message) = entry {
            value["fingerprint"] = json!(user_message_fingerprint(&message.content, cx));
        }
    }
    // Its output loads when the phone asks for this entry's details.
    if let AgentThreadEntry::ToolCall(call) = entry
        && call.details_deferred()
    {
        value["details_pending"] = json!(true);
    }
    if let AgentThreadEntry::AssistantMessage(message) = entry
        && message
            .chunks
            .iter()
            .any(|chunk| matches!(chunk, acp_thread::AssistantMessageChunk::Thought { .. }))
    {
        let parts: Vec<Value> = message
            .chunks
            .iter()
            .enumerate()
            .filter_map(|(index, chunk)| {
                let (role, block) = match chunk {
                    acp_thread::AssistantMessageChunk::Message { block, .. } => {
                        ("assistant", block)
                    }
                    acp_thread::AssistantMessageChunk::Thought { block, .. } => {
                        ("reasoning", block)
                    }
                };
                if !include_details {
                    let preview = if role == "reasoning" {
                        String::new()
                    } else {
                        message_preview(block)
                    };
                    return Some(json!({
                        "index": index, "role": role, "text": preview, "details_pending": true,
                    }));
                }
                let text = snapshot_message_text(block, cx);
                (!text.trim().is_empty())
                    .then(|| json!({ "index": index, "role": role, "text": text.trim() }))
            })
            .collect();
        if parts.is_empty() {
            return None;
        }
        value["parts"] = json!(parts);
        update_legacy_text(&mut value);
    } else if include_details && text.trim().is_empty() {
        return None;
    }
    Some(value)
}

fn message_preview(content: &acp_thread::MessageContent) -> String {
    content
        .source_blocks()
        .iter()
        .find_map(|block| match block {
            acp::ContentBlock::Text(text) if !text.text.trim().is_empty() => {
                Some(truncate(text.text.trim(), 160))
            }
            _ => None,
        })
        .unwrap_or_else(|| {
            if content
                .source_blocks()
                .iter()
                .any(|block| matches!(block, acp::ContentBlock::Image(_)))
            {
                "Image attachment".into()
            } else {
                String::new()
            }
        })
}

fn fit_transcript_header(mut value: Value, limit: usize) -> Option<Value> {
    if value.to_string().len() <= limit {
        return Some(value);
    }
    // A single entry may contain many typed parts. Keep its aggregate body
    // addressable instead of permanently dropping parts to fit a header page.
    if let Some(object) = value.as_object_mut() {
        object.remove("parts");
    }
    value["text"] = json!("");
    value["details_pending"] = json!(true);
    (value.to_string().len() <= limit).then_some(value)
}

fn update_legacy_text(value: &mut Value) {
    if let Some(parts) = value["parts"].as_array() {
        let text = parts
            .iter()
            .filter(|part| part["role"] == "assistant")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        value["text"] = json!(text);
    }
}

fn fit_transcript_entry(mut value: Value, limit: usize, reason: &str) -> Option<Value> {
    if value.to_string().len() <= limit {
        return Some(value);
    }
    value["truncated"] = json!(true);
    value["truncation"] = json!(reason);
    while value.to_string().len() > limit {
        if let Some(parts) = value["parts"].as_array_mut() {
            if parts.len() > 1 {
                parts.remove(0);
            } else {
                let part = parts.first_mut()?;
                part["text"] = json!(shorten_transcript_text(part["text"].as_str()?)?);
            }
            update_legacy_text(&mut value);
        } else {
            value["text"] = json!(shorten_transcript_text(value["text"].as_str()?)?);
        }
    }
    Some(value)
}

fn shorten_transcript_text(text: &str) -> Option<String> {
    let shortened = truncate(text, text.len() / 2);
    (shortened.len() < text.len()).then_some(shortened)
}

fn describe_entry(
    entry: &AgentThreadEntry,
    include_details: bool,
    cx: &App,
) -> (&'static str, String, Option<&'static str>) {
    match entry {
        AgentThreadEntry::UserMessage(message) => (
            "user",
            if include_details {
                message.content.to_markdown(cx)
            } else {
                message_preview(&message.content)
            },
            None,
        ),
        AgentThreadEntry::AssistantMessage(message) => {
            if !include_details {
                let preview = message
                    .chunks
                    .iter()
                    .find_map(|chunk| match chunk {
                        acp_thread::AssistantMessageChunk::Message { block, .. } => {
                            Some(message_preview(block))
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                return ("assistant", preview, None);
            }
            let text = message
                .chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    acp_thread::AssistantMessageChunk::Message { block, .. } => {
                        Some(snapshot_message_text(block, cx))
                    }
                    acp_thread::AssistantMessageChunk::Thought { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            ("assistant", text, None)
        }
        AgentThreadEntry::ToolCall(call) => {
            let status = match call.status() {
                ToolCallStatus::Pending => "pending",
                ToolCallStatus::WaitingForConfirmation => "waiting",
                ToolCallStatus::InProgress => "running",
                ToolCallStatus::Paused => "paused",
                ToolCallStatus::Completed => "completed",
                ToolCallStatus::Failed => "failed",
                ToolCallStatus::Rejected => "rejected",
                ToolCallStatus::Canceled => "canceled",
            };
            let text = if include_details {
                call.to_markdown(cx)
            } else {
                truncate(call.label.read(cx).source(), 256)
            };
            ("tool", text, Some(status))
        }
        AgentThreadEntry::BackgroundWakeNotice(notice) => {
            ("notice", notice.label().to_string(), None)
        }
        entry => {
            let text = entry.to_markdown(cx);
            (
                "notice",
                if include_details {
                    text
                } else {
                    truncate(&text, 160)
                },
                None,
            )
        }
    }
}

pub(super) fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// How many bytes `text` takes as a JSON string.
fn json_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(text.len(), |json| json.len())
}

/// Splits a path the phone names, such as `project/src/main.rs`, into the
/// project it is in and the path inside that project, refusing anything that
/// would climb out of the project or into its Git internals.
fn split_project_path<'a>(
    roots: &'a [(String, PathBuf)],
    path: &'a str,
) -> Result<(&'a str, &'a str)> {
    let path = path.trim().trim_matches('/');
    let (root_name, relative) = match path.split_once('/') {
        Some((first, rest)) if roots.iter().any(|(name, _)| name == first) => (first, rest),
        _ if roots.iter().any(|(name, _)| name == path) => (path, ""),
        _ => match roots {
            [(name, _)] => (name.as_str(), path),
            _ => bail!("{path:?} does not start with the name of one of this window's projects"),
        },
    };
    let plain = Path::new(relative)
        .components()
        .all(|component| match component {
            Component::Normal(name) => name != ".git",
            Component::CurDir => true,
            _ => false,
        });
    if !plain {
        bail!("{relative:?} is not a plain path inside the project");
    }
    Ok((root_name, relative))
}

/// Resolves a path the phone names to where it is on disk, and the name to
/// show for it.
fn resolve_project_path(roots: &[(String, PathBuf)], path: &str) -> Result<(String, PathBuf)> {
    let (root_name, relative) = split_project_path(roots, path)?;
    let (_, root) = roots
        .iter()
        .find(|(name, _)| name == root_name)
        .context("no such project")?;
    let display = if relative.is_empty() {
        root_name.to_string()
    } else {
        format!("{root_name}/{relative}")
    };
    Ok((display, root.join(relative)))
}

/// Whether the project's `private_files` setting covers a path, in which
/// case the agent would not read it either.
pub(super) fn is_private(
    workspace: &Entity<Workspace>,
    root_name: &str,
    relative: &str,
    cx: &App,
) -> bool {
    // A path Praxis cannot represent is refused rather than guessed about.
    let Ok(relative) = RelPath::from_unix_str(relative) else {
        return true;
    };
    workspace
        .read(cx)
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .any(|worktree| {
            let worktree = worktree.read(cx);
            worktree.root_name_str() == root_name
                && match worktree.as_local() {
                    Some(local) => local.is_path_private(relative),
                    None => WorktreeSettings::get(
                        Some(settings::SettingsLocation {
                            worktree_id: worktree.id(),
                            path: relative,
                        }),
                        cx,
                    )
                    .is_path_private(relative),
                }
        })
}

/// Where a path the phone names is inside a project on another computer, as
/// the project knows it.
fn remote_project_path(
    project: &Entity<Project>,
    roots: &[(String, PathBuf)],
    path: &str,
    cx: &App,
) -> Result<(String, ProjectPath)> {
    let (root_name, relative) = split_project_path(roots, path)?;
    let worktree = project
        .read(cx)
        .visible_worktrees(cx)
        .find(|worktree| worktree.read(cx).root_name_str() == root_name)
        .context("no such project")?;
    let relative = RelPath::new(Path::new(relative), util::paths::PathStyle::Unix)?;
    let display = if relative.is_empty() {
        root_name.to_string()
    } else {
        format!("{root_name}/{}", relative.as_unix_str())
    };
    Ok((
        display,
        ProjectPath {
            worktree_id: worktree.read(cx).id(),
            path: relative.into_arc(),
        },
    ))
}

/// Lists a folder of a project on WSL or another computer from the project's
/// own copy of its file tree, loading an ignored folder's entries on demand.
fn list_remote_dir(
    project: Entity<Project>,
    roots: Vec<(String, PathBuf)>,
    path: String,
    cx: &mut App,
) -> Task<Result<Value>> {
    if path.trim().trim_matches('/').is_empty() {
        return Task::ready(list_dir(&roots, &path));
    }
    let (display, project_path) = match remote_project_path(&project, &roots, &path, cx) {
        Ok(resolved) => resolved,
        Err(error) => return Task::ready(Err(error)),
    };
    cx.spawn(async move |cx| {
        let worktree = project
            .read_with(cx, |project, cx| {
                project.worktree_for_id(project_path.worktree_id, cx)
            })
            .context("no such project")?;
        let unloaded = worktree.read_with(cx, |worktree, _| {
            worktree
                .entry_for_path(&project_path.path)
                .map(|entry| (entry.is_dir(), entry.kind.is_unloaded(), entry.id))
        });
        let Some((is_dir, is_unloaded, entry_id)) = unloaded else {
            bail!("{display} does not exist");
        };
        if !is_dir {
            bail!("{display} is not a folder");
        }
        if is_unloaded {
            let expand = project.update(cx, |project, cx| {
                project.expand_entry(project_path.worktree_id, entry_id, cx)
            });
            if let Some(expand) = expand {
                expand.await.with_context(|| format!("listing {display}"))?;
            }
        }
        let entries = worktree.read_with(cx, |worktree, _| {
            worktree
                .child_entries(&project_path.path)
                .filter_map(|entry| {
                    let name = entry.path.file_name()?.to_string();
                    (name != ".git").then_some((entry.is_dir(), name))
                })
                .collect::<Vec<_>>()
        });
        Ok(directory_listing(&display, entries))
    })
}

/// Reads a text file of a project on WSL or another computer by opening it the
/// way the editor does, since this computer cannot read that disk.
fn read_remote_file(
    project: Entity<Project>,
    roots: Vec<(String, PathBuf)>,
    path: String,
    cx: &mut App,
) -> Task<Result<Value>> {
    let (display, project_path) = match remote_project_path(&project, &roots, &path, cx) {
        Ok(resolved) => resolved,
        Err(error) => return Task::ready(Err(error)),
    };
    cx.spawn(async move |cx| {
        let size = project.read_with(cx, |project, cx| {
            let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
            let entry = worktree.read(cx).entry_for_path(&project_path.path)?;
            Some((entry.is_file(), entry.size))
        });
        match size {
            Some((false, _)) => bail!("{display} is not a file"),
            Some((true, size)) if size > MAX_FILE_BYTES => {
                bail!("{display} is too large to show ({size} bytes); download it instead")
            }
            // An ignored file is not in the snapshot until it is opened.
            _ => {}
        }
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(project_path, cx))
            .await
            .with_context(|| format!("reading {display}"))?;
        let text = buffer.read_with(cx, |buffer, _| buffer.text());
        if text.len() as u64 > MAX_FILE_BYTES {
            bail!(
                "{display} is too large to show ({} bytes); download it instead",
                text.len()
            );
        }
        if text.contains('\0') {
            bail!("{display} is not a text file; download it instead");
        }
        Ok(text_file_json(&display, text.len() as u64, &text))
    })
}

/// Refuses a path that leaves its project through a link.
fn ensure_inside(roots: &[(String, PathBuf)], path: &Path) -> Result<PathBuf> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("{} does not exist", path.display()))?;
    let inside = roots.iter().any(|(_, root)| {
        root.canonicalize()
            .is_ok_and(|root| canonical.starts_with(root))
    });
    if !inside {
        bail!("that path leads outside the project");
    }
    Ok(canonical)
}

fn list_dir(roots: &[(String, PathBuf)], path: &str) -> Result<Value> {
    if path.trim().trim_matches('/').is_empty() {
        let entries: Vec<Value> = roots
            .iter()
            .map(|(name, _)| json!({ "name": name, "path": name, "dir": true }))
            .collect();
        return Ok(json!({ "path": "", "entries": entries }));
    }
    let (display, path) = resolve_project_path(roots, path)?;
    let path = ensure_inside(roots, &path)?;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&path).with_context(|| format!("listing {display}"))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let dir = entry.file_type()?.is_dir();
        entries.push((dir, name));
    }
    Ok(directory_listing(&display, entries))
}

/// Folders first, then by name, cut to what one answer can carry.
fn directory_listing(display: &str, mut entries: Vec<(bool, String)>) -> Value {
    entries.sort_by(|(a_dir, a_name), (b_dir, b_name)| {
        b_dir
            .cmp(a_dir)
            .then_with(|| a_name.to_lowercase().cmp(&b_name.to_lowercase()))
    });
    let total = entries.len();
    let mut budget = DIR_JSON_BUDGET;
    let mut listed = Vec::new();
    for (dir, name) in entries {
        let entry = json!({ "path": format!("{display}/{name}"), "name": name, "dir": dir });
        let cost = entry.to_string().len() + 1;
        if listed.len() == MAX_DIR_ENTRIES || cost > budget {
            break;
        }
        budget -= cost;
        listed.push(entry);
    }
    let truncated = listed.len() < total;
    json!({ "path": display, "entries": listed, "truncated": truncated })
}

fn read_file(roots: &[(String, PathBuf)], path: &str) -> Result<Value> {
    let (display, path) = resolve_project_path(roots, path)?;
    let path = ensure_inside(roots, &path)?;
    let metadata = std::fs::metadata(&path)?;
    if !metadata.is_file() {
        bail!("{display} is not a file");
    }
    if metadata.len() > MAX_FILE_BYTES {
        bail!(
            "{display} is too large to show ({} bytes); download it instead",
            metadata.len()
        );
    }
    let bytes = std::fs::read(&path).with_context(|| format!("reading {display}"))?;
    if bytes.contains(&0) {
        bail!("{display} is not a text file; download it instead");
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(text_file_json(&display, metadata.len(), &text))
}

fn text_file_json(display: &str, size: u64, text: &str) -> Value {
    // Escaping makes some text longer (quotes, backslashes, control
    // characters), and the answer has to fit in one comment.
    let mut limit = FILE_LIMIT;
    let mut content = truncate(&text, limit);
    loop {
        let escaped = json_len(&content);
        if escaped <= FILE_JSON_BUDGET {
            break;
        }
        // In proportion, which is exact for text that escapes evenly.
        limit = (limit * FILE_JSON_BUDGET / escaped).min(limit.saturating_sub(1));
        content = truncate(&text, limit);
    }
    json!({
        "path": display,
        "truncated": text.len() > limit,
        "size": size,
        "content": content,
    })
}

/// One piece of a file, starting at `offset`. The phone asks for the pieces in
/// order and checks that `version` stays the same, so a file that changes
/// while it downloads is noticed instead of saved half old and half new.
fn download_chunk(roots: &[(String, PathBuf)], path: &str, offset: u64) -> Result<Value> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let (display, path) = resolve_project_path(roots, path)?;
    let path = ensure_inside(roots, &path)?;
    let mut file = std::fs::File::open(&path).with_context(|| format!("opening {display}"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("{display} is not a file");
    }
    let size = metadata.len();
    if size > MAX_DOWNLOAD_BYTES {
        bail!(
            "{display} is too large to download ({:.1} MB; the limit is {} MB)",
            size as f64 / (1024.0 * 1024.0),
            MAX_DOWNLOAD_BYTES / (1024 * 1024)
        );
    }
    if offset > size {
        bail!("{display} changed while it was downloading; try again");
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.by_ref()
        .take(DOWNLOAD_CHUNK_BYTES)
        .read_to_end(&mut data)
        .with_context(|| format!("reading {display}"))?;
    Ok(json!({
        "size": size,
        "offset": offset,
        "version": format!("{size}:{modified}"),
        "data": BASE64.encode(&data),
    }))
}

fn watchdog_dir() -> PathBuf {
    paths::data_dir().join("watchdog")
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn watchdog_status() -> Result<Value> {
    let directory = watchdog_dir();
    let now_ms = current_unix_ms();
    let status: Option<Value> = std::fs::read(directory.join("status.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let heartbeat: Option<Value> = std::fs::read(directory.join("heartbeat.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let heartbeat_age_ms = heartbeat
        .as_ref()
        .and_then(|entry| entry.get("updated_at_unix_ms").and_then(Value::as_u64))
        .map(|updated_at| now_ms.saturating_sub(updated_at));

    match status {
        Some(status) => {
            let child_pid = status.get("child_pid").and_then(Value::as_u64);
            Ok(json!({
                "supervised": child_pid.is_some(),
                "supervisor_pid": status.get("supervisor_pid").and_then(Value::as_u64),
                "child_pid": child_pid,
                "restarts": status.get("restarts").and_then(Value::as_u64).unwrap_or(0),
                "heartbeat_age_ms": heartbeat_age_ms,
                "last_exit_reason": status
                    .get("last_exit_reason")
                    .cloned()
                    .unwrap_or(Value::Null),
            }))
        }
        None => Ok(json!({
            "supervised": false,
            "supervisor_pid": Value::Null,
            "child_pid": Value::Null,
            "restarts": 0,
            "heartbeat_age_ms": heartbeat_age_ms,
            "last_exit_reason": Value::Null,
        })),
    }
}

fn watchdog_restart(reason: &str) -> Result<Value> {
    let directory = watchdog_dir();
    let token_path = directory.join("watchdog.token");
    let token = std::fs::read_to_string(&token_path)
        .map(|contents| contents.trim().to_string())
        .map_err(|_| {
            anyhow!(
                "Praxis is not running under the watchdog supervisor, so it cannot restart remotely."
            )
        })?;
    if token.is_empty() {
        bail!(
            "Praxis is not running under the watchdog supervisor, so it cannot restart remotely."
        );
    }

    let request = json!({
        "token": token,
        "requested_at_unix_ms": current_unix_ms(),
        "reason": reason,
    });
    let payload = serde_json::to_vec_pretty(&request)?;
    let target_path = directory.join("restart_request.json");
    let temp_path = directory.join("restart_request.json.tmp");
    std::fs::write(&temp_path, &payload)
        .with_context(|| format!("writing {}", temp_path.display()))?;
    std::fs::rename(&temp_path, &target_path)
        .with_context(|| format!("renaming {}", target_path.display()))?;
    Ok(json!({ "requested": true }))
}

fn latest_session_for_worktree(
    store: Option<&Entity<ThreadMetadataStore>>,
    path: &Path,
    cx: &App,
) -> Option<String> {
    let store = store?;
    store
        .read(cx)
        .entries()
        .filter(|metadata| !metadata.archived && metadata.references_folder_path(path))
        .max_by_key(|metadata| metadata.updated_at)
        .and_then(|metadata| metadata.session_id.as_ref())
        .map(|session_id| session_id.0.as_ref().to_string())
}

fn worktree_list(workspace: &Entity<Workspace>, cx: &App) -> Result<Task<Result<Value>>> {
    let summaries =
        crate::thread_worktree_archive::list_workspace_worktrees(workspace.read(cx), cx);
    let git_store = workspace.read(cx).project().read(cx).git_store().read(cx);
    let metadata_store = ThreadMetadataStore::try_global(cx);
    let mut seen_paths = HashSet::new();
    let mut entries = Vec::new();

    for summary in summaries {
        if !seen_paths.insert(summary.path.clone()) {
            continue;
        }
        let session_id = latest_session_for_worktree(metadata_store.as_ref(), &summary.path, cx);
        entries.push((
            summary.path,
            summary.name,
            summary.branch,
            summary.is_main,
            session_id,
        ));
    }

    for repository in git_store.repositories().values() {
        let snapshot = repository.read(cx).snapshot();
        for linked in snapshot.linked_worktrees() {
            if !seen_paths.insert(linked.path.clone()) {
                continue;
            }
            let name = linked
                .path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| linked.path.display().to_string());
            let branch = linked.ref_name.as_ref().map(|ref_name| {
                ref_name
                    .as_ref()
                    .strip_prefix("refs/heads/")
                    .unwrap_or(ref_name.as_ref())
                    .to_string()
            });
            let session_id = latest_session_for_worktree(metadata_store.as_ref(), &linked.path, cx);
            entries.push((
                linked.path.clone(),
                name,
                branch,
                linked.is_main,
                session_id,
            ));
        }
    }

    Ok(cx.background_executor().spawn(async move {
        let mut worktrees = Vec::with_capacity(entries.len());
        for (path, name, branch, is_main, session_id) in entries {
            let changed_files = if !is_main {
                if let Some(branch_name) = branch.as_deref() {
                    agent::worktree_isolation::summarize_local_worktree_diff(&path, branch_name)
                        .await
                        .map(|diff| diff.changed_files)
                        .unwrap_or(0)
                } else {
                    0
                }
            } else {
                0
            };
            worktrees.push(json!({
                "path": path.display().to_string(),
                "name": name,
                "branch": branch,
                "is_main": is_main,
                "session_id": session_id,
                "changed_files": changed_files,
            }));
        }
        Ok(json!({ "worktrees": worktrees }))
    }))
}

fn validate_git_branch_name(branch: &str) -> Result<String> {
    let branch = branch.trim();
    anyhow::ensure!(!branch.is_empty(), "expected a non-empty \"branch\"");
    anyhow::ensure!(
        !branch.starts_with('-')
            && branch != "@"
            && !branch.contains("..")
            && !branch.contains("@{")
            && !branch.starts_with('/')
            && !branch.ends_with('/')
            && !branch.contains("//")
            && !branch.starts_with('.')
            && !branch.ends_with('.')
            && !branch.contains("/.")
            && !branch.split('/').any(|segment| segment.ends_with(".lock"))
            && !branch.bytes().any(|byte| {
                byte.is_ascii_control()
                    || byte.is_ascii_whitespace()
                    || matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
            }),
        "invalid branch name {branch:?}"
    );
    Ok(branch.to_string())
}

fn validate_worktree_path(repo_root: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    anyhow::ensure!(!trimmed.is_empty(), "expected a non-empty \"path\"");
    let candidate = Path::new(trimmed);
    anyhow::ensure!(
        !candidate.is_absolute(),
        "worktree path must be relative to the repository: {trimmed:?}"
    );
    let mut has_normal = false;
    for component in candidate.components() {
        match component {
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                bail!("worktree path cannot escape the repository: {trimmed:?}");
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(_) => {
                has_normal = true;
            }
        }
    }
    anyhow::ensure!(
        has_normal,
        "worktree path must name a subdirectory inside the repository: {trimmed:?}"
    );
    Ok(repo_root.join(candidate))
}

fn worktree_create(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &mut App,
) -> Result<Task<Result<Value>>> {
    if remote_project(workspace, cx).is_some() {
        bail!("Creating a git worktree on a remote WSL or SSH project is not supported yet.");
    }
    let branch = validate_git_branch_name(required(args, "branch")?)?;

    let repo_path = {
        let project = workspace.read(cx).project().read(cx);
        let git_store = project.git_store().read(cx);
        git_store
            .repositories()
            .values()
            .map(|repo| repo.read(cx).snapshot())
            .find(|snapshot| !snapshot.is_linked_worktree())
            .or_else(|| {
                git_store
                    .repositories()
                    .values()
                    .map(|repo| repo.read(cx).snapshot())
                    .next()
            })
            .map(|snapshot| snapshot.work_directory_abs_path.to_path_buf())
            .context("No git repository is open in this window.")?
    };

    let explicit_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(|raw| validate_worktree_path(&repo_path, raw))
        .transpose()?;

    let spec = match explicit_path {
        Some(path) => agent::worktree_isolation::IsolatedWorktreeSpec {
            repo_root: repo_path,
            worktree_path: path,
            branch_name: branch,
        },
        None => {
            let setting = &project::project_settings::ProjectSettings::get_global(cx)
                .git
                .worktree_directory;
            agent::worktree_isolation::plan_isolated_worktree(
                &repo_path,
                &branch,
                "",
                setting,
                util::paths::PathStyle::local(),
            )?
        }
    };

    Ok(cx.background_executor().spawn(async move {
        agent::worktree_isolation::create_local_git_worktree(&spec).await?;
        Ok(json!({
            "created": true,
            "path": spec.worktree_path.to_string_lossy(),
            "branch": spec.branch_name,
        }))
    }))
}

fn worktree_merge(
    workspace: &Entity<Workspace>,
    args: &Value,
    cx: &mut App,
) -> Result<Task<Result<Value>>> {
    if remote_project(workspace, cx).is_some() {
        bail!("Merging a git worktree on a remote WSL or SSH project is not supported yet.");
    }
    let branch = validate_git_branch_name(required(args, "branch")?)?;

    let main_repo_path = {
        let project = workspace.read(cx).project().read(cx);
        let git_store = project.git_store().read(cx);
        git_store
            .repositories()
            .values()
            .map(|repo| repo.read(cx).snapshot())
            .find(|snapshot| !snapshot.is_linked_worktree())
            .or_else(|| {
                git_store
                    .repositories()
                    .values()
                    .map(|repo| repo.read(cx).snapshot())
                    .next()
            })
            .map(|snapshot| snapshot.work_directory_abs_path.to_path_buf())
            .context("No git repository is open in this window.")?
    };

    Ok(cx.background_executor().spawn(async move {
        let outcome =
            agent::worktree_isolation::merge_local_git_worktree(&main_repo_path, &branch).await?;
        Ok(json!({
            "merged": outcome.merged,
            "branch": outcome.branch,
            "summary": outcome.summary,
        }))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_lists_threads_of_installed_external_agents() {
        let mut installed = HashSet::new();
        assert!(phone_can_open(&agent::ZED_AGENT_ID, &installed));
        let cursor = project::AgentId::new("cursor");
        assert!(
            !phone_can_open(&cursor, &installed),
            "a thread whose agent is gone cannot be resumed from the phone"
        );
        installed.insert(cursor.clone());
        assert!(phone_can_open(&cursor, &installed));
        assert!(!phone_can_open(
            &project::AgentId::new("uninstalled"),
            &installed
        ));
    }

    fn assistant_entry(parts: &[(bool, &str)], cx: &mut App) -> AgentThreadEntry {
        let registry = Arc::new(language::LanguageRegistry::new(
            cx.background_executor().clone(),
        ));
        AgentThreadEntry::AssistantMessage(acp_thread::AssistantMessage {
            chunks: parts
                .iter()
                .map(|(thinking, text)| {
                    let block = acp_thread::MessageContent::new(
                        (*text).into(),
                        &registry,
                        util::paths::PathStyle::local(),
                        cx,
                    );
                    if *thinking {
                        acp_thread::AssistantMessageChunk::Thought {
                            identity: acp_thread::MessageIdentity::Legacy(None),
                            meta: None,
                            block,
                        }
                    } else {
                        acp_thread::AssistantMessageChunk::Message {
                            identity: acp_thread::MessageIdentity::Legacy(None),
                            meta: None,
                            block,
                        }
                    }
                })
                .collect(),
            indented: false,
            is_subagent_output: false,
        })
    }

    #[gpui::test]
    fn compact_snapshots_defer_thinking_without_truncating_the_answer(cx: &mut App) {
        let thought = "provider thought ".repeat(2_000);
        let source = vec![assistant_entry(
            &[(true, &thought), (false, "Partial answer")],
            cx,
        )];
        let (page, next) = collect_transcript_page(&source, 1, 512, true, false, cx);
        assert_eq!(next, 0);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["text"], "Partial answer");
        assert_eq!(page[0]["truncated"], false);
        assert_eq!(page[0]["parts"][0]["details_pending"], true);
        assert_eq!(page[0]["parts"][0]["text"], "");
        assert!(!page[0].to_string().contains("provider thought"));
        let detail = transcript_detail(&source, &json!({ "entry_index": 0, "part_index": 0 }), cx)
            .expect("thinking details");
        assert_eq!(detail["text"], thought);
        assert_eq!(detail["truncated"], false);
        for args in [
            json!({ "entry_index": -1, "part_index": 0 }),
            json!({ "entry_index": 0, "part_index": 9 }),
            json!({ "entry_index": 2, "part_index": 0 }),
            json!({ "entry_index": 0, "part_index": "0" }),
        ] {
            assert!(transcript_detail(&source, &args, cx).is_err());
        }
    }

    #[gpui::test]
    fn header_pages_keep_large_messages_retrievable_without_body_truncation(cx: &mut App) {
        let text = format!("  {}  \n", "Long response 🦀 ".repeat(8_000));
        let source = vec![assistant_entry(&[(false, &text)], cx)];
        let (headers, next) = collect_transcript_page(&source, 1, 512, true, false, cx);
        assert_eq!(next, 0);
        assert_eq!(headers[0]["details_pending"], true);
        assert_eq!(headers[0]["truncated"], false);
        assert!(headers[0].to_string().len() < 512);
        let full = transcript_detail(&source, &json!({ "entry_index": 0, "chunked": true }), cx)
            .expect("untruncated source for chunking");
        assert_eq!(full["text"], text);
        let header = fit_transcript_header(json!({
            "index": 4, "role": "assistant", "text": "preview", "truncated": false,
            "parts": (0..300).map(|index| json!({ "index": index, "role": "reasoning", "text": "", "details_pending": true })).collect::<Vec<_>>(),
        }), 200).expect("aggregate header");
        assert!(header.get("parts").is_none());
        assert_eq!(header["details_pending"], true);
        assert_eq!(header["truncated"], false);
    }

    #[gpui::test]
    fn live_header_snapshots_send_only_visible_tail_and_page_backward(cx: &mut App) {
        let source: Vec<_> = (0..90)
            .map(|index| assistant_entry(&[(false, &format!("Message {index}"))], cx))
            .collect();
        let (tail, mut before) =
            collect_transcript_page(&source, source.len(), LIVE_HEADER_BUDGET, true, false, cx);
        assert_eq!(tail.len(), LIVE_HEADER_ENTRIES);
        assert_eq!(before, 90 - LIVE_HEADER_ENTRIES);
        let tail_indices: Vec<usize> = tail
            .iter()
            .map(|entry| entry["index"].as_u64().expect("entry index") as usize)
            .collect();
        assert_eq!(tail_indices, (66..90).collect::<Vec<_>>());

        let mut paged_indices = tail_indices;
        let mut expected_stops = Vec::new();
        while before > 0 {
            let (page, next) =
                collect_transcript_page(&source, before, HEADER_PAGE_BUDGET, false, false, cx);
            assert!(page.len() <= HEADER_PAGE_ENTRIES);
            assert!(next < before);
            let mut indices: Vec<usize> = page
                .iter()
                .map(|entry| entry["index"].as_u64().expect("entry index") as usize)
                .collect();
            indices.extend(paged_indices);
            paged_indices = indices;
            expected_stops.push(next);
            before = next;
        }
        assert_eq!(expected_stops, vec![36, 6, 0]);
        assert_eq!(paged_indices, (0..90).collect::<Vec<_>>());

        let mut blank_prefixed: Vec<_> = (0..10)
            .map(|_| {
                AgentThreadEntry::UserMessage(acp_thread::UserMessage {
                    identity: acp_thread::MessageIdentity::Legacy(None),
                    meta: None,
                    client_id: None,
                    is_optimistic: false,
                    content: acp_thread::MessageContent::default(),
                    indented: false,
                })
            })
            .collect();
        for index in 0..LIVE_HEADER_ENTRIES {
            blank_prefixed.push(assistant_entry(&[(false, &format!("Tail {index}"))], cx));
        }
        let (tail, next) = collect_transcript_page(
            &blank_prefixed,
            blank_prefixed.len(),
            LIVE_HEADER_BUDGET,
            true,
            false,
            cx,
        );
        assert_eq!(tail.len(), LIVE_HEADER_ENTRIES);
        assert_eq!(next, 0);
    }

    #[gpui::test]
    fn detail_responses_obey_the_escaped_byte_budget(cx: &mut App) {
        let source = vec![assistant_entry(&[(true, &"🦀\\\"\n".repeat(20_000))], cx)];
        let detail = transcript_detail(&source, &json!({ "entry_index": 0, "part_index": 0 }), cx)
            .expect("bounded details");
        assert_eq!(detail["truncated"], true);
        assert!(detail.to_string().len() <= FILE_JSON_BUDGET);
    }

    #[gpui::test]
    async fn remote_models_use_the_session_selector_and_reject_unknown_ids(
        cx: &mut gpui::TestAppContext,
    ) {
        let selector = acp_thread::StubAgentConnection::new().model_selector_impl();
        let listed = cx
            .update(|cx| request_models(selector.clone(), None, 0, None, cx))
            .await
            .expect("model list");
        assert_eq!(listed["current"], "visual-test-model");
        let selected = cx
            .update(|cx| {
                request_models(
                    selector.clone(),
                    Some("visual-test-model".into()),
                    0,
                    None,
                    cx,
                )
            })
            .await
            .expect("select listed model");
        assert_eq!(selected["current"], "visual-test-model");
        assert!(
            cx.update(|cx| request_models(selector, Some("unknown/model".into()), 0, None, cx))
                .await
                .is_err()
        );
    }

    #[test]
    fn remote_connection_offers_reconnect_only_when_nothing_is_reopening() {
        use remote::ConnectionState;
        let state = |connection, reopening| {
            connection_status("Debian".to_string(), connection, reopening)["state"].clone()
        };
        assert_eq!(state(ConnectionState::Disconnected, false), "disconnected");
        assert_eq!(state(ConnectionState::Disconnected, true), "reconnecting");
        assert_eq!(state(ConnectionState::Reconnecting, false), "reconnecting");
        assert_eq!(
            state(ConnectionState::HeartbeatMissed, false),
            "reconnecting"
        );
        assert_eq!(state(ConnectionState::Connecting, false), "connecting");
        assert_eq!(state(ConnectionState::Connected, true), "connected");
        let status = connection_status("Debian".to_string(), ConnectionState::Connected, false);
        assert_eq!(status["host"], "Debian");
    }

    #[test]
    fn model_lists_are_bounded_and_page_without_losing_ids() {
        let models: Vec<_> = (0..201)
            .map(|index| {
                (
                    Some("Provider".to_string()),
                    acp_thread::AgentModelInfo {
                        id: acp_thread::AgentModelId::new(format!("provider/model/{index}")),
                        name: format!("Model {index}").into(),
                        description: None,
                        icon: None,
                        is_latest: false,
                        cost: None,
                        disabled: None,
                    },
                )
            })
            .collect();
        let first = model_page(models.clone(), "provider/model/0", 0).expect("first page");
        assert_eq!(first["available"].as_array().expect("models").len(), 100);
        assert_eq!(first["next_offset"], 100);
        let second = model_page(models.clone(), "provider/model/0", 100).expect("second page");
        assert_eq!(second["available"][0]["id"], "provider/model/100");
        assert_eq!(second["next_offset"], 200);
        let last = model_page(models, "provider/model/0", 200).expect("last page");
        assert_eq!(last["available"].as_array().expect("models").len(), 1);
        assert_eq!(last["next_offset"], Value::Null);
    }

    #[test]
    fn model_list_deduplicates_recommended_duplicates_and_filters_queries() {
        let neon = acp_thread::AgentModelInfo {
            id: acp_thread::AgentModelId::new("google/gemini-4-neon"),
            name: "Gemini 4 Neon".into(),
            description: None,
            icon: None,
            is_latest: true,
            cost: None,
            disabled: None,
        };
        let sonnet = acp_thread::AgentModelInfo {
            id: acp_thread::AgentModelId::new("openrouter/anthropic/claude-sonnet-4"),
            name: "Claude Sonnet 4".into(),
            description: None,
            icon: None,
            is_latest: false,
            cost: None,
            disabled: None,
        };
        let raw = vec![
            (Some("Recommended".to_string()), neon.clone()),
            (Some("Google".to_string()), neon),
            (Some("OpenRouter".to_string()), sonnet),
        ];

        let deduplicated = deduplicate_and_filter_models(raw.clone(), None);
        assert_eq!(deduplicated.len(), 2);
        assert_eq!(deduplicated[0].1.id.as_str(), "google/gemini-4-neon");
        assert_eq!(deduplicated[0].0.as_deref(), Some("Recommended · Google"));

        let by_provider = deduplicate_and_filter_models(raw.clone(), Some("google"));
        assert_eq!(by_provider.len(), 1);
        assert_eq!(by_provider[0].1.id.as_str(), "google/gemini-4-neon");

        let by_id = deduplicate_and_filter_models(raw, Some("sonnet"));
        assert_eq!(by_id.len(), 1);
        assert_eq!(
            by_id[0].1.id.as_str(),
            "openrouter/anthropic/claude-sonnet-4"
        );
    }

    #[test]
    fn terminal_output_pages_start_from_the_latest_output() {
        let output = format!("{}tail", "日".repeat(10_000));
        let page = terminal_output_page(&output, None, true);
        let text = page["text"].as_str().expect("text");
        assert!(text.ends_with("tail"));
        assert!(text.len() <= TERMINAL_OUTPUT_PAGE_BYTES);
        assert_eq!(page["end"].as_u64(), Some(output.len() as u64));
        assert_eq!(page["total"].as_u64(), Some(output.len() as u64));
        assert_eq!(page["running"], true);

        let start = page["start"].as_u64().expect("start");
        let earlier = terminal_output_page(&output, usize::try_from(start).ok(), true);
        assert_eq!(earlier["end"].as_u64(), Some(start));
        let earlier_start = earlier["start"].as_u64().expect("start");
        assert!(output.is_char_boundary(earlier_start as usize));
        assert!(earlier_start < start);

        let empty = terminal_output_page("", Some(10), false);
        assert_eq!(empty["text"], "");
        assert_eq!(empty["end"].as_u64(), Some(0));
    }

    #[test]
    fn terminal_output_page_respects_json_budget_for_escaped_output() {
        let output = "\x1b".repeat(TERMINAL_OUTPUT_PAGE_BYTES);
        let page = terminal_output_page(&output, None, false);
        let text = page["text"].as_str().expect("text");
        assert!(json_len(text) <= FILE_JSON_BUDGET);
        assert!(page.to_string().len() <= channel::MAX_ANSWER_LEN);
        assert!(page["start"].as_u64().expect("start") > 0);
        assert_eq!(page["end"].as_u64(), Some(output.len() as u64));
    }

    #[test]
    fn validate_worktree_path_rejects_traversal_and_absolute_paths() {
        let root = Path::new("repo");
        assert_eq!(
            validate_worktree_path(root, "worktrees/feat").expect("relative path"),
            root.join("worktrees/feat")
        );
        for invalid in [
            "",
            "   ",
            ".",
            "./.",
            "../outside",
            "a/../../b",
            "/abs/path",
        ] {
            assert!(
                validate_worktree_path(root, invalid).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn validate_git_branch_name_rejects_revision_syntax() {
        for valid in ["main", "feature/test-1", "release_v2", "user@host/topic"] {
            assert!(validate_git_branch_name(valid).is_ok(), "{valid:?}");
        }
        for invalid in [
            "-flag",
            "@",
            "main@{0}",
            "main~1",
            "main^2",
            "a:b",
            "a?b",
            "a*b",
            "a[0]",
            "a\\b",
            "/leading",
            "trailing/",
            "a//b",
            ".hidden",
            "dot.",
            "a/.b",
            "branch.lock",
            "dir.lock/branch",
        ] {
            assert!(validate_git_branch_name(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn history_cursor_requires_a_non_negative_integer() {
        assert_eq!(history_before_index(&json!({})).expect("no cursor"), None);
        assert_eq!(
            history_before_index(&json!({ "before_index": 0 })).expect("zero"),
            Some(0)
        );
        assert_eq!(
            history_before_index(&json!({ "before_index": 42 })).expect("cursor"),
            Some(42)
        );
        for value in [json!(-1), json!(1.5), json!("42"), json!(true)] {
            assert!(history_before_index(&json!({ "before_index": value })).is_err());
        }
    }

    #[gpui::test]
    fn history_pages_are_exclusive_bounded_and_keep_original_indices(cx: &mut App) {
        let source: Vec<_> = (0..137)
            .map(|index| assistant_entry(&[(index % 2 == 0, "Provider content")], cx))
            .collect();
        for budget in [512, TRANSCRIPT_BUDGET] {
            let mut before = source.len() + 20;
            let mut received = Vec::new();
            while before > 0 {
                let (page, next) = transcript_page(&source, before, budget - 2, cx);
                assert!(next < before, "each nonterminal page makes progress");
                assert!(page.len() <= HISTORY_PAGE_ENTRIES);
                assert!(serde_json::to_string(&page).expect("page JSON").len() <= budget);
                for entry in page {
                    let index = entry["index"].as_u64().expect("entry index") as usize;
                    assert!(index < before);
                    assert!(index >= next);
                    received.push(index);
                }
                before = next;
            }
            received.sort_unstable();
            assert_eq!(received, (0..source.len()).collect::<Vec<_>>());
        }
        let (empty, next) = transcript_page(&source, 0, TRANSCRIPT_BUDGET, cx);
        assert!(empty.is_empty());
        assert_eq!(next, 0);
        let (empty, next) = transcript_page(&source, 5, 0, cx);
        assert!(empty.is_empty());
        assert_eq!(next, 5, "a budget-rejected entry must not be skipped");
    }

    #[gpui::test]
    fn history_boundary_entries_are_deferred_intact(cx: &mut App) {
        let boundary = "ordinary message ".repeat(120);
        let newest = "newest ".repeat(300);
        let source = vec![
            assistant_entry(&[(false, &boundary)], cx),
            assistant_entry(&[(false, &newest)], cx),
        ];
        let budget = transcript_entry(1, &source[1], true, cx)
            .expect("newest")
            .to_string()
            .len()
            + 201;
        let (first, next) = transcript_page(&source, source.len(), budget, cx);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["index"], 1);
        assert_eq!(first[0]["text"], newest.trim());
        assert_eq!(first[0]["truncated"], false);
        assert_eq!(next, 1);
        let (second, next) = transcript_page(&source, next, TRANSCRIPT_BUDGET, cx);
        assert_eq!(second[0]["text"], boundary.trim());
        assert_eq!(second[0]["truncated"], false);
        assert_eq!(next, 0);
    }

    #[gpui::test]
    fn history_truncation_is_explicit_and_snapshot_previews_are_revisited(cx: &mut App) {
        let text = "🦀\\\"\n".repeat(8_000);
        let source = vec![assistant_entry(&[(true, &text), (false, &text)], cx)];
        let (page, next) = transcript_page(&source, 1, TRANSCRIPT_BUDGET, cx);
        assert_eq!(next, 0);
        assert_eq!(page[0]["truncated"], true);
        assert_eq!(page[0]["truncation"], "entry_limit");
        assert!(page[0].to_string().len() <= ENTRY_LIMIT);
        let (preview, next) = collect_transcript_page(&source, 1, 256, true, true, cx);
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0]["truncation"], "snapshot_budget");
        assert_eq!(next, 1, "the preview does not consume the source entry");
        assert!(serde_json::to_string(&preview).expect("preview JSON").len() <= 258);
        let (history, next) = transcript_page(&source, next, TRANSCRIPT_BUDGET, cx);
        assert_eq!(history, page);
        assert_eq!(next, 0);
    }

    #[gpui::test]
    fn history_cursor_advances_over_bounded_blank_pages(cx: &mut App) {
        let source: Vec<_> = (0..205)
            .map(|_| assistant_entry(&[(true, "  ")], cx))
            .collect();
        let mut before = source.len();
        for expected in [105, 5, 0] {
            let (page, next) = transcript_page(&source, before, TRANSCRIPT_BUDGET, cx);
            assert!(page.is_empty());
            assert_eq!(next, expected);
            before = next;
        }
    }

    #[gpui::test]
    fn provider_thoughts_keep_their_type_order_and_legacy_entry_indices(cx: &mut App) {
        let source = vec![
            assistant_entry(&[(false, "An ordinary answer")], cx),
            assistant_entry(
                &[
                    (true, "Provider thought"),
                    (false, "Answer"),
                    (true, "More thought"),
                ],
                cx,
            ),
            assistant_entry(&[(true, "Still thinking")], cx),
            assistant_entry(&[(true, "  ")], cx),
        ];
        let entries = transcript_entries(&source, TRANSCRIPT_BUDGET, cx);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["index"], 0);
        assert!(entries[0].get("parts").is_none(), "never invent reasoning");
        assert_eq!(entries[1]["index"], 1);
        assert_eq!(entries[1]["text"], "Answer");
        assert_eq!(
            entries[1]["parts"],
            json!([
                { "index": 0, "role": "reasoning", "text": "Provider thought" },
                { "index": 1, "role": "assistant", "text": "Answer" },
                { "index": 2, "role": "reasoning", "text": "More thought" },
            ])
        );
        assert_eq!(entries[2]["index"], 2);
        assert_eq!(entries[2]["text"], "");
        assert_eq!(entries[2]["parts"][0]["text"], "Still thinking");
    }

    #[gpui::test]
    fn reasoning_and_legacy_text_share_the_escaped_transcript_budget(cx: &mut App) {
        let text = "\"\\\n\t🦀".repeat(4_000);
        let source: Vec<_> = (0..20)
            .map(|_| assistant_entry(&[(true, &text), (false, &text)], cx))
            .collect();
        for budget in [256, 1_024, TRANSCRIPT_BUDGET] {
            let entries = transcript_entries(&source, budget - 2, cx);
            assert!(!entries.is_empty());
            assert!(
                serde_json::to_string(&entries)
                    .expect("entries serialize")
                    .len()
                    <= budget
            );
            assert!(entries.len() < source.len());
            assert_eq!(entries.last().expect("newest entry")["index"], 19);
        }
    }

    #[gpui::test]
    async fn deferred_tool_output_stays_pending_for_the_phone(cx: &mut gpui::TestAppContext) {
        use acp_thread::AgentConnection as _;
        use agent_client_protocol::v1::schema as acp_v1;
        use std::rc::Rc;
        use util::path_list::PathList;

        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });
        let filesystem = project::FakeFs::new(cx.executor());
        filesystem.insert_tree("/", json!({ "project": {} })).await;
        let project = project::Project::test(filesystem.clone(), [Path::new("/project")], cx).await;
        let connection = cx.update(|cx| {
            let store = agent::ThreadStore::global(cx);
            Rc::new(agent::NativeAgentConnection(agent::NativeAgent::new(
                store,
                agent::Templates::new(),
                filesystem,
                cx,
            )))
        });
        let session = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project, PathList::new(&[Path::new("/project")]), cx)
            })
            .await
            .expect("session");
        session.update(cx, |thread, cx| {
            thread
                .upsert_tool_call(
                    acp_v1::ToolCall::new("reopened-read", "Read a file")
                        .status(acp_v1::ToolCallStatus::Completed)
                        .meta(acp_v1::Meta::from_iter([(
                            acp_thread::TOOL_DETAILS_DEFERRED_META_KEY.into(),
                            true.into(),
                        )])),
                    cx,
                )
                .expect("tool entry");
        });
        cx.read(|cx| {
            let snapshot = thread_snapshot(session.read(cx), None, TRANSCRIPT_BUDGET, true, cx);
            assert_eq!(
                snapshot["entries"][0]["details_pending"], true,
                "the phone asks for output a reopened conversation left out"
            );
        });
    }

    #[gpui::test]
    async fn root_snapshot_includes_nested_totals_and_live_step_thinking(
        cx: &mut gpui::TestAppContext,
    ) {
        use acp_thread::AgentConnection as _;
        use architect::{ArchitectGraph, ArchitectNode, NodePath};
        use std::rc::Rc;
        use util::path_list::PathList;

        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });
        let filesystem = project::FakeFs::new(cx.executor());
        filesystem.insert_tree("/", json!({ "project": {} })).await;
        let project = project::Project::test(filesystem.clone(), [Path::new("/project")], cx).await;
        let connection = cx.update(|cx| {
            let store = agent::ThreadStore::global(cx);
            Rc::new(agent::NativeAgentConnection(agent::NativeAgent::new(
                store,
                agent::Templates::new(),
                filesystem,
                cx,
            )))
        });
        let session = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project, PathList::new(&[Path::new("/project")]), cx)
            })
            .await
            .expect("root session");
        let session_id = session.read_with(cx, |thread, _| thread.session_id().clone());
        let owner = cx
            .update(|cx| connection.thread(&session_id, cx))
            .expect("root owner");
        session.update(cx, |thread, cx| {
            thread
                .upsert_tool_call(
                    agent_client_protocol::v1::schema::ToolCall::new("remote-tool", "Read a file")
                        .raw_output(json!({ "output": "tool output body" })),
                    cx,
                )
                .expect("tool entry");
        });
        cx.read(|cx| {
            let snapshot = thread_snapshot(session.read(cx), None, TRANSCRIPT_BUDGET, false, cx);
            let entry = &snapshot["entries"][0];
            assert_eq!(entry["details_pending"], true);
            assert!(
                entry["text"]
                    .as_str()
                    .expect("label")
                    .contains("Read a file")
            );
            assert!(!snapshot.to_string().contains("tool output body"));
            let detail =
                transcript_detail(session.read(cx).entries(), &json!({ "entry_index": 0 }), cx)
                    .expect("tool details");
            assert!(
                detail["text"]
                    .as_str()
                    .expect("body")
                    .contains("tool output body")
            );
        });
        let mut inner = ArchitectGraph::default();
        inner.add_node(ArchitectNode::new("leaf", "Leaf"));
        let mut child = ArchitectNode::new("child", "Child");
        child.subplan = Some(Box::new(inner));
        let mut nested = ArchitectGraph::default();
        nested.add_node(child);
        nested.add_node(ArchitectNode::new("sibling", "Sibling"));
        let mut parent = ArchitectNode::new("parent", "Parent");
        parent.subplan = Some(Box::new(nested));
        let mut graph = ArchitectGraph::default();
        graph.add_node(parent);
        graph.add_node(ArchitectNode::new("other", "Other"));
        let path = NodePath(vec!["parent".into(), "child".into(), "leaf".into()]);
        owner.update(cx, |thread, cx| {
            thread.set_architect_graph(Some(graph), cx);
            thread.start_architect_run(path.clone(), "Leaf".into(), Task::ready(()), cx);
        });
        let mut steps = Vec::new();
        for (index, (path, title)) in [(path, "Leaf"), (NodePath::root("other".into()), "Other")]
            .into_iter()
            .enumerate()
        {
            let step = cx
                .update(|cx| {
                    connection.create_architect_step_thread(
                        &session_id,
                        path.clone(),
                        title.into(),
                        cx,
                    )
                })
                .expect("step session");
            step.update(cx, |thread, cx| {
                thread.push_assistant_content_block(
                    format!("Thinking in {title}").into(),
                    true,
                    cx,
                );
            });
            let visit = owner.update(cx, |thread, cx| {
                let visit =
                    thread.note_architect_run_position(path, title.into(), index + 1, 1, cx);
                thread.set_architect_run_step_thread(visit, &step, cx);
                visit
            });
            steps.push((visit, step));
        }
        cx.read(|cx| {
            let summary = architect_thread_summary(owner.read(cx)).expect("plan summary");
            assert_eq!(
                summary["steps"], 5,
                "all depths, not just the two root nodes"
            );
            assert_eq!(
                summary["running_steps"]
                    .as_array()
                    .expect("running steps")
                    .len(),
                2
            );
            let snapshot = watched_thread_snapshot(&session, Some(&owner), true, cx);
            assert_eq!(snapshot["session_id"], session_id.0.as_ref());
            assert_eq!(
                snapshot["step_threads"]
                    .as_array()
                    .expect("live threads")
                    .len(),
                2
            );
            let thinking = &snapshot["step_threads"][0]["entries"][0]["parts"][0];
            assert_eq!(thinking["role"], "reasoning");
            assert_eq!(thinking["text"], "Thinking in Leaf");
            assert!(snapshot.to_string().len() <= TRANSCRIPT_BUDGET);
            let pinned = watched_thread_snapshot(&steps[0].1, Some(&owner), true, cx);
            assert_eq!(pinned["step_threads"], json!([]));
            let step_session = steps[0].1.read(cx).session_id();
            assert_eq!(
                live_step_thread(&owner, step_session, cx),
                Some(steps[0].1.clone())
            );
            assert!(live_step_thread(&owner, &acp::SessionId::new("unrelated"), cx).is_none());
            let page = thread_page_snapshot(
                steps[0].1.read(cx),
                None,
                TRANSCRIPT_BUDGET,
                Some(1),
                true,
                cx,
            );
            assert_eq!(page["before_index"], 1);
            assert_eq!(page["next_before"], 0);
            assert_eq!(page["has_more"], false);
            assert_eq!(page["entries"][0]["parts"][0]["role"], "reasoning");
            assert!(page.get("step_threads").is_none());
            assert!(page.to_string().len() <= TRANSCRIPT_BUDGET);
        });
        steps[0].1.update(cx, |thread, cx| {
            thread.push_assistant_content_block(" — more provider text".into(), true, cx);
        });
        cx.read(|cx| {
            let snapshot = watched_thread_snapshot(&session, Some(&owner), true, cx);
            assert_eq!(
                snapshot["step_threads"][0]["entries"][0]["parts"][0]["text"],
                "Thinking in Leaf — more provider text"
            );
        });
        steps[0].1.update(cx, |thread, cx| {
            thread.push_assistant_content_block("Answer".into(), false, cx);
            thread.push_assistant_content_block(" — more response text".into(), false, cx);
        });
        cx.read(|cx| {
            let snapshot = watched_thread_snapshot(&session, Some(&owner), true, cx);
            let entry = &snapshot["step_threads"][0]["entries"][0];
            assert_eq!(entry["text"], "Answer — more response text");
            assert_eq!(entry["parts"][1]["text"], entry["text"]);
            assert_eq!(entry["parts"][1]["role"], "assistant");
            assert_eq!(
                entry["parts"][0]["text"],
                "Thinking in Leaf — more provider text"
            );
            assert!(snapshot.to_string().len() <= TRANSCRIPT_BUDGET);
        });
        for (visit, _) in &steps {
            owner.update(cx, |thread, cx| {
                thread.finish_architect_run_step(*visit, None, cx)
            });
        }
        cx.read(|cx| {
            assert_eq!(
                watched_thread_snapshot(&session, Some(&owner), true, cx)["step_threads"],
                json!([])
            );
        });
        let finished_id = steps[0]
            .1
            .read_with(cx, |thread, _| thread.session_id().clone());
        let resolved = cx
            .update(|cx| load_owned_step_thread(owner.clone(), connection.clone(), finished_id, cx))
            .await
            .expect("finished step remains owned and readable");
        assert_eq!(resolved, steps[0].1);
        let unrelated = cx
            .update(|cx| {
                load_owned_step_thread(
                    owner.clone(),
                    connection.clone(),
                    acp::SessionId::new("unrelated"),
                    cx,
                )
            })
            .await;
        assert!(
            unrelated.is_err(),
            "history resolution must enforce root ownership"
        );
    }

    #[test]
    fn a_file_downloads_in_pieces_that_reassemble_exactly() {
        let temp = tempfile::tempdir().expect("a temporary directory");
        let root = temp.path().join("app");
        std::fs::create_dir_all(&root).expect("create");
        let bytes: Vec<u8> = (0..DOWNLOAD_CHUNK_BYTES * 2 + 123)
            .map(|index| (index % 251) as u8)
            .collect();
        std::fs::write(root.join("image.bin"), &bytes).expect("write");
        let roots = vec![("app".to_string(), root)];

        let mut received = Vec::new();
        let mut version = None;
        loop {
            let chunk =
                download_chunk(&roots, "app/image.bin", received.len() as u64).expect("a piece");
            assert_eq!(chunk["size"], bytes.len() as u64);
            assert_eq!(chunk["offset"], received.len() as u64);
            let this_version = chunk["version"].as_str().expect("version").to_string();
            assert_eq!(
                *version.get_or_insert_with(|| this_version.clone()),
                this_version
            );
            let data = BASE64
                .decode(chunk["data"].as_str().expect("data"))
                .expect("base64");
            assert!(data.len() as u64 <= DOWNLOAD_CHUNK_BYTES);
            if data.is_empty() {
                break;
            }
            received.extend(data);
        }
        assert_eq!(received, bytes);
    }

    #[test]
    fn a_full_download_piece_fits_in_one_answer() {
        let temp = tempfile::tempdir().expect("a temporary directory");
        let root = temp.path().join("app");
        std::fs::create_dir_all(&root).expect("create");
        std::fs::write(
            root.join("large.bin"),
            vec![0xff; MAX_DOWNLOAD_BYTES as usize],
        )
        .expect("write");
        let roots = vec![("app".to_string(), root)];

        let offset = MAX_DOWNLOAD_BYTES - DOWNLOAD_CHUNK_BYTES;
        let chunk = download_chunk(&roots, "app/large.bin", offset).expect("a piece");
        let envelope = json!({
            "id": "m".repeat(64),
            "ok": true,
            "result": chunk,
        });
        assert!(envelope.to_string().len() <= channel::MAX_ANSWER_LEN);
    }

    #[test]
    fn downloads_stay_inside_the_project_and_under_the_size_limit() {
        let temp = tempfile::tempdir().expect("a temporary directory");
        let root = temp.path().join("app");
        std::fs::create_dir_all(&root).expect("create");
        std::fs::write(temp.path().join("secret.txt"), "hidden").expect("write");
        std::fs::write(
            root.join("huge.bin"),
            vec![0; MAX_DOWNLOAD_BYTES as usize + 1],
        )
        .expect("write");
        std::fs::write(root.join("small.txt"), "small").expect("write");
        let roots = vec![("app".to_string(), root)];

        assert!(download_chunk(&roots, "app/../secret.txt", 0).is_err());
        assert!(download_chunk(&roots, "app", 0).is_err(), "not a file");
        let too_large = download_chunk(&roots, "app/huge.bin", 0).expect_err("too large");
        assert!(too_large.to_string().contains("too large to download"));
        assert!(
            download_chunk(&roots, "app/small.txt", 6).is_err(),
            "an offset past the end means the file changed"
        );
    }

    #[test]
    fn paths_name_a_project_and_cannot_climb_out_of_it() {
        let roots = vec![
            ("app".to_string(), PathBuf::from("/work/app")),
            ("docs".to_string(), PathBuf::from("/work/docs")),
        ];
        let (display, path) = resolve_project_path(&roots, "app/src/main.rs").expect("resolves");
        assert_eq!(display, "app/src/main.rs");
        assert_eq!(path, Path::new("/work/app").join("src/main.rs"));
        assert_eq!(
            resolve_project_path(&roots, "docs").expect("a root").0,
            "docs"
        );
        assert!(resolve_project_path(&roots, "app/../secrets").is_err());
        assert!(resolve_project_path(&roots, "elsewhere/file").is_err());
        assert!(
            resolve_project_path(&roots, "app/.git/config").is_err(),
            "Git's own files can hold credentials"
        );

        let single = vec![("app".to_string(), PathBuf::from("/work/app"))];
        assert_eq!(
            resolve_project_path(&single, "src/lib.rs")
                .expect("resolves")
                .0,
            "app/src/lib.rs"
        );
    }

    #[test]
    fn files_are_read_but_never_from_outside_the_project() {
        let temp = tempfile::tempdir().expect("a temporary directory");
        let root = temp.path().join("app");
        std::fs::create_dir_all(root.join("src")).expect("create");
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("write");
        std::fs::write(temp.path().join("secret.txt"), "hidden").expect("write");
        let roots = vec![("app".to_string(), root)];

        let file = read_file(&roots, "app/src/main.rs").expect("reads");
        assert_eq!(file["content"], "fn main() {}\n");
        assert_eq!(file["truncated"], false);

        let listing = list_dir(&roots, "app").expect("lists");
        assert_eq!(listing["entries"][0]["name"], "src");
        assert_eq!(listing["entries"][0]["dir"], true);

        assert!(read_file(&roots, "app/../secret.txt").is_err());
        assert_eq!(
            list_dir(&roots, "").expect("roots")["entries"][0]["name"],
            "app"
        );
    }

    #[test]
    fn truncation_keeps_whole_characters() {
        assert_eq!(truncate("héllo", 2), "h…");
        assert_eq!(truncate("short", 10), "short");
    }

    #[test]
    fn a_file_answer_fits_in_one_comment_however_it_escapes() {
        let temp = tempfile::tempdir().expect("a temporary directory");
        let root = temp.path().join("app");
        std::fs::create_dir_all(&root).expect("create");
        std::fs::write(root.join("quotes.txt"), "\"".repeat(FILE_LIMIT)).expect("write");
        std::fs::write(root.join("controls.txt"), "\u{1}".repeat(FILE_LIMIT)).expect("write");
        let roots = vec![("app".to_string(), root)];

        for name in ["app/quotes.txt", "app/controls.txt"] {
            let file = read_file(&roots, name).expect("reads");
            let content = file["content"].as_str().expect("content");
            assert!(json_len(content) <= FILE_JSON_BUDGET, "{name}");
            assert_eq!(file["truncated"], true, "{name}");
        }
    }

    #[test]
    fn a_long_directory_listing_is_cut_to_fit_in_one_comment() {
        let temp = tempfile::tempdir().expect("a temporary directory");
        let root = temp.path().join("app");
        std::fs::create_dir_all(&root).expect("create");
        for index in 0..400 {
            let name = format!("{index:03}-{}", "n".repeat(100));
            std::fs::write(root.join(name), "").expect("write");
        }
        let roots = vec![("app".to_string(), root)];

        let listing = list_dir(&roots, "app").expect("lists");
        assert_eq!(listing["truncated"], true);
        assert!(listing["entries"].to_string().len() <= DIR_JSON_BUDGET + 2);
        let first = format!("000-{}", "n".repeat(100));
        assert_eq!(listing["entries"][0]["name"], first);
    }

    fn status() -> CliStatus {
        CliStatus {
            summary: "Connected.".to_string(),
            sign_in: None,
            connected: true,
            failed: false,
            off: false,
            headless: false,
            login: Some("octocat".to_string()),
            device: Some("debian-vm".to_string()),
            projects: Vec::new(),
            phones: vec!["Pixel 8".to_string(), "Tablet".to_string()],
            secrets_file: None,
        }
    }

    #[test]
    fn test_remote_status_lists_account_computer_and_phones() {
        assert_eq!(
            cli_describe(&status()),
            "Connected.\nGitHub account: octocat\nThis computer: debian-vm\nPaired phones: Pixel 8, Tablet"
        );
    }

    #[test]
    fn test_remote_status_explains_sign_in_and_keychain_fallback() {
        let status = CliStatus {
            summary: "Waiting for you to sign in to GitHub.".to_string(),
            sign_in: Some((
                "ABCD-1234".to_string(),
                "https://github.com/login/device".to_string(),
            )),
            connected: false,
            login: None,
            device: None,
            phones: Vec::new(),
            secrets_file: Some(PathBuf::from(
                "/home/me/.local/share/praxis/remote/secrets.json",
            )),
            ..status()
        };
        let text = cli_describe(&status);
        assert!(text.contains("open https://github.com/login/device on any device"));
        assert!(text.contains("enter ABCD-1234"));
        assert!(text.contains("Paired phones: none"));
        assert!(text.contains("remote/secrets.json, which only you can read"));
    }

    #[test]
    fn test_remote_pairing_question_names_phone_computer_and_code() {
        let question = cli_pairing_prompt("Pixel 8", "debian-vm", "807 021");
        assert!(
            question.starts_with("\u{201c}Pixel 8\u{201d} wants to control Praxis on debian-vm.")
        );
        assert!(question.contains("shows the code 807 021"));
    }

    #[test]
    fn test_remote_status_describes_headless_mode_and_projects() {
        let status = CliStatus {
            headless: true,
            projects: vec!["praxis".to_string(), "docs".to_string()],
            ..status()
        };
        assert_eq!(
            cli_describe(&status),
            "Connected.\nGitHub account: octocat\nThis computer: debian-vm\nDisplay: headless (no window server needed)\nOpen projects: praxis, docs\nPaired phones: Pixel 8, Tablet"
        );
    }

    #[gpui::test]
    async fn test_headless_workspace_initializes_conversation_without_open_dock(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::test_support::init_test(cx);
        let stub =
            crate::test_support::set_stub_agent_connection(acp_thread::StubAgentConnection::new());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            ThreadMetadataStore::init_global(cx);
        });

        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(util::path!("/repo"), json!({ "README.md": "hi" }))
            .await;

        // Open an empty placeholder window first, then a project window whose
        // Agent dock is closed and never drawn, matching a display-less host.
        let empty_project = Project::test(fs.clone(), [], cx).await;
        let _empty_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(empty_project, window, cx));

        let repo_project = Project::test(fs, [Path::new(util::path!("/repo"))], cx).await;
        let repo_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(repo_project, window, cx));
        let repo_workspace = repo_window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .expect("workspace");
        let panel = repo_window
            .update(cx, |_, window, cx| {
                repo_workspace.update(cx, |workspace, cx| {
                    let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                    panel.update(cx, |panel, _| panel.selected_agent = crate::Agent::Stub);
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
            .expect("panel");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _| {
            assert!(
                panel.active_conversation_view().is_none(),
                "dock is closed and unrendered before phone requests arrive"
            );
        });

        cx.update(|cx| handle_paired("status", &json!({}), "headless-vm", "phone-1", cx))
            .await
            .expect("status");
        cx.run_until_parked();

        // Now that the conversation spawned its stub session, status reports the
        // project window first, active, and with a live thread summary.
        let status = cx
            .update(|cx| handle_paired("status", &json!({}), "headless-vm", "phone-1", cx))
            .await
            .expect("status after session init");
        assert_eq!(status["windows"][0]["projects"], json!(["repo"]));
        assert_eq!(status["windows"][0]["active"], json!(true));
        let session_id = status["windows"][0]["thread"]["session_id"]
            .as_str()
            .expect("headless conversation session")
            .to_string();

        let sent = cx
            .update(|cx| {
                handle_paired(
                    "prompt",
                    &json!({ "text": "hello from phone", "session_id": session_id }),
                    "headless-vm",
                    "phone-1",
                    cx,
                )
            })
            .await
            .expect("prompt succeeds without a rendered dock");
        assert_eq!(sent["session_id"], session_id);
        cx.run_until_parked();

        let _ = stub;
        panel.read_with(cx, |panel, cx| {
            let view = panel
                .active_conversation_view()
                .expect("conversation initialized")
                .read(cx)
                .root_thread_view()
                .expect("root thread");
            let entries = view.read(cx).thread.read(cx).entries();
            assert!(
                entries.iter().any(|entry| matches!(
                    entry,
                    AgentThreadEntry::UserMessage(message)
                        if snapshot_message_text(&message.content, cx) == "hello from phone"
                )),
                "expected prompt in headless thread, got {} entries",
                entries.len()
            );
        });
    }
}
