//! Background worker that owns the vCenter session.
//!
//! The UI thread sends [`Command`]s over a channel; the worker runs them on a Tokio runtime and
//! reports back through the `post` callback with [`UiEvent`]s.
//!
//! # Session expiry
//!
//! vCenter caps a session's lifetime (configurable by admins), so a long batch of deletions can
//! outlive it. The app doesn't store the password, so it can't log in again by itself. When an
//! operation is told its session is no longer authenticated (VIM `NotAuthenticated` fault, or
//! HTTP 401 from the tagging REST API), it calls [`Session::renew_after`]. The first caller marks
//! the session expired and asks the UI for fresh credentials. Every caller then waits until the
//! user has signed in again (or disconnected) and retries with the new connection. Removal tasks
//! already running keep running on vCenter, and their progress is picked up again afterwards.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use vim_rs::core::ClientBuilder;
use vim_rs::core::client::{self, Client};
use vim_rs::core::pc_retrieve::ObjectRetriever;
use vim_rs::mo::{Task, VirtualMachineSnapshot};
use vim_rs::types::enums::{TaskInfoStateEnum, VirtualMachinePowerStateEnum};
use vim_rs::types::struct_enum::StructType;
use vim_rs::types::structs::{MethodFault, VirtualMachineSnapshotTree};
use vim_rs::vim_retrievable;

use crate::tags::{TagClient, TagError, VmTag};

/// Tagging REST session, or why there isn't one.
type Tags = Result<Arc<TagClient>, String>;

vim_retrievable!(
    struct VmSnapshots: VirtualMachine {
        name = "name",
        power_state = "runtime.power_state",
        snapshot = "snapshot",
    }
);

/// One snapshot, flattened out of a VM's snapshot tree.
#[derive(Clone, Debug)]
pub struct SnapshotEntry {
    pub vm_id: String,
    pub vm_name: String,
    pub snap_id: String,
    pub name: String,
    pub description: String,
    pub created: String,
    pub created_ts: i64,
    pub age_days: i64,
    pub depth: i32,
    pub power: String,
    pub is_current: bool,
    /// Tag names attached to the VM, for display.
    pub tags: Vec<String>,
    /// Lower-cased `category/name` for each tag, matched by `tag:` search terms.
    pub tag_keys: Vec<String>,
    /// Lower-cased text used by the plain search terms (includes the tag keys).
    pub haystack: String,
}

impl SnapshotEntry {
    pub fn set_tags(&mut self, tags: &[VmTag]) {
        self.tags = tags.iter().map(|t| t.name.clone()).collect();
        self.tag_keys = tags.iter().map(|t| format!("{}/{}", t.category, t.name).to_lowercase()).collect();
        for k in &self.tag_keys {
            self.haystack.push(' ');
            self.haystack.push_str(k);
        }
    }
}

#[derive(Clone, Debug)]
pub struct JobSpec {
    pub job_id: u64,
    pub vm_id: String,
    pub snap_id: String,
    pub depth: i32,
}

pub enum Command {
    Connect { host: String, user: String, password: String, insecure: bool },
    /// Fresh credentials after [`UiEvent::ReauthRequired`].
    Reauth { user: String, password: String },
    Refresh,
    Disconnect,
    Delete { jobs: Vec<JobSpec>, consolidate: bool, parallel: usize },
    CancelPending,
    Shutdown,
}

pub enum JobUpdate {
    Started,
    Progress { percent: Option<i32>, status: String },
    Succeeded,
    Failed(String),
    /// The removal may or may not have happened (e.g. the task was lost track of).
    Unknown(String),
    Cancelled,
}

pub enum UiEvent {
    /// `insecure` = connected with certificate/hostname verification disabled.
    Connected { host: String, insecure: bool },
    ConnectFailed(String),
    /// The session is no longer authenticated; ask the user to sign in again.
    ReauthRequired { user: String },
    ReauthFailed(String),
    Reauthenticated,
    Loading,
    /// `tag_warning` is set when tags could not be loaded (the snapshot list is still valid).
    Snapshots { list: Vec<SnapshotEntry>, tag_warning: Option<String> },
    LoadFailed(String),
    Disconnected,
    Job { job_id: u64, snap_id: String, update: JobUpdate },
    BatchFinished { succeeded: usize, failed: usize, unknown: usize, cancelled: usize },
}

pub type Post = fn(UiEvent);

// ---------------------------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------------------------

/// The logged-in VIM and tagging REST sessions.
pub struct Conn {
    client: Arc<Client>,
    tags: Tags,
}

/// What an operation holds: a connection and the generation it belongs to.
struct Lease<C> {
    generation: u64,
    conn: Arc<C>,
}

impl<C> std::ops::Deref for Lease<C> {
    type Target = C;
    fn deref(&self) -> &C {
        &self.conn
    }
}

enum Link<C> {
    Live(u64, Arc<C>),
    /// Waiting for the user to sign in again. Keeps the old connection so it can be closed.
    Expired(u64, Arc<C>),
    Closed,
}

/// A connection whose credentials can be renewed in place. Generic so the expiry/renewal
/// logic can be unit-tested without a vCenter.
struct Session<C = Conn> {
    host: String,
    insecure: bool,
    user: Mutex<String>,
    link: watch::Sender<Link<C>>,
    post: Post,
}

impl<C> Session<C> {
    fn new(host: String, user: String, insecure: bool, conn: C, post: Post) -> Arc<Self> {
        let (link, _) = watch::channel(Link::Live(1, Arc::new(conn)));
        Arc::new(Self { host, insecure, user: Mutex::new(user), link, post })
    }

    fn user(&self) -> String {
        self.user.lock().map(|u| u.clone()).unwrap_or_default()
    }

    fn is_expired(&self) -> bool {
        matches!(*self.link.borrow(), Link::Expired(..))
    }

    /// The live connection, waiting while a renewal is pending. `None` once closed.
    async fn current(&self) -> Option<Lease<C>> {
        self.wait_live(0).await
    }

    /// Called when an operation using generation `generation` was told it is no longer
    /// authenticated. Asks the user to sign in again (once per generation), then waits for the
    /// renewed connection. `None` if the session is closed instead.
    async fn renew_after(&self, generation: u64) -> Option<Lease<C>> {
        let newly_expired = self.link.send_if_modified(|l| match l {
            Link::Live(g, c) if *g == generation => {
                *l = Link::Expired(*g, c.clone());
                true
            }
            _ => false,
        });
        if newly_expired {
            (self.post)(UiEvent::ReauthRequired { user: self.user() });
        }
        self.wait_live(generation + 1).await
    }

    async fn wait_live(&self, min_generation: u64) -> Option<Lease<C>> {
        let mut rx = self.link.subscribe();
        loop {
            let ready = match &*rx.borrow_and_update() {
                Link::Live(g, c) if *g >= min_generation => Some(Some(Lease { generation: *g, conn: c.clone() })),
                Link::Closed => Some(None),
                _ => None,
            };
            if let Some(lease) = ready {
                return lease;
            }
            if rx.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Install a freshly logged-in connection. Returns the expired one for logout, or gives the
    /// new one back if the session isn't waiting for renewal (closed, or already renewed).
    fn renew(&self, user: &str, conn: C) -> Result<Arc<C>, C> {
        let mut conn = Some(conn);
        let mut old = None;
        self.link.send_if_modified(|l| match l {
            Link::Expired(g, c) => {
                old = Some(c.clone());
                *l = Link::Live(*g + 1, Arc::new(conn.take().expect("conn")));
                true
            }
            _ => false,
        });
        match old {
            Some(old) => {
                if let Ok(mut u) = self.user.lock() {
                    *u = user.to_string();
                }
                Ok(old)
            }
            None => Err(conn.take().expect("conn")),
        }
    }

    /// Close the session, waking all waiters. Returns the connection to log out of.
    fn close(&self) -> Option<Arc<C>> {
        match self.link.send_replace(Link::Closed) {
            Link::Live(_, c) | Link::Expired(_, c) => Some(c),
            Link::Closed => None,
        }
    }
}

/// True if vCenter says the session is not (or no longer) authenticated.
fn is_not_authenticated(e: &client::Error) -> bool {
    is_fault(e, StructType::NotAuthenticated)
}

fn is_fault(e: &client::Error, kind: StructType) -> bool {
    matches!(e, client::Error::MethodFault(f) if f.type_.is_some_and(|t| t.child_of(kind)))
}

/// Log in to both the VIM API and the tagging REST API.
async fn login(host: &str, user: &str, password: &str, insecure: bool) -> Result<Conn, String> {
    let client = ClientBuilder::new(host)
        .basic_authn(user, password)
        .app_details(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
        .insecure(insecure)
        .build()
        .await
        .map_err(|e| connect_error_text(&e, host, insecure))?;
    // Tags need a separate REST session. Failure here is not fatal: the snapshot list still
    // works, just without tags.
    let tags = TagClient::login(host, user, password, insecure).await.map(Arc::new);
    Ok(Conn { client, tags })
}

/// Log out of both the VIM and the tagging REST sessions.
async fn close_conn(conn: &Conn) {
    if let Ok(t) = &conn.tags {
        t.logout().await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.client.close()).await;
}

async fn close_session(session: &mut Option<Arc<Session>>) {
    if let Some(s) = session.take()
        && let Some(conn) = s.close()
    {
        close_conn(&conn).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------------------------

/// Spawn the worker thread with its own multi-threaded Tokio runtime.
pub fn spawn_worker(post: Post) -> (mpsc::UnboundedSender<Command>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = std::thread::Builder::new()
        .name("vcenter-worker".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build Tokio runtime");
            rt.block_on(worker_loop(rx, post));
        })
        .expect("failed to spawn worker thread");
    (tx, handle)
}

async fn worker_loop(mut rx: mpsc::UnboundedReceiver<Command>, post: Post) {
    let mut session: Option<Arc<Session>> = None;
    let mut cancel = Arc::new(AtomicBool::new(false));

    while let Some(cmd) = rx.recv().await {
        match cmd {
            Command::Connect { host, user, password, insecure } => {
                close_session(&mut session).await;
                let host = normalize_host(&host);
                match login(&host, &user, &password, insecure).await {
                    Ok(conn) => {
                        let s = Session::new(host.clone(), user, insecure, conn, post);
                        post(UiEvent::Connected { host, insecure });
                        spawn_load(s.clone(), post);
                        session = Some(s);
                    }
                    Err(msg) => post(UiEvent::ConnectFailed(msg)),
                }
            }
            Command::Reauth { user, password } => {
                let Some(s) = session.clone() else { continue };
                if !s.is_expired() {
                    post(UiEvent::Reauthenticated);
                    continue;
                }
                match login(&s.host, &user, &password, s.insecure).await {
                    Ok(conn) => match s.renew(&user, conn) {
                        Ok(old) => {
                            post(UiEvent::Reauthenticated);
                            close_conn(&old).await;
                        }
                        Err(unused) => close_conn(&unused).await,
                    },
                    Err(msg) => post(UiEvent::ReauthFailed(msg)),
                }
            }
            Command::Refresh => match &session {
                Some(s) => spawn_load(s.clone(), post),
                None => post(UiEvent::LoadFailed("Not connected".into())),
            },
            Command::Disconnect => {
                cancel.store(true, Ordering::SeqCst);
                close_session(&mut session).await;
                post(UiEvent::Disconnected);
            }
            Command::Delete { jobs, consolidate, parallel } => {
                let Some(s) = session.clone() else {
                    for j in jobs {
                        post(UiEvent::Job {
                            job_id: j.job_id,
                            snap_id: j.snap_id,
                            update: JobUpdate::Failed("Not connected".into()),
                        });
                    }
                    post(UiEvent::BatchFinished { succeeded: 0, failed: 0, unknown: 0, cancelled: 0 });
                    continue;
                };
                cancel = Arc::new(AtomicBool::new(false));
                tokio::spawn(run_batch(s, jobs, consolidate, parallel.max(1), cancel.clone(), post));
            }
            Command::CancelPending => cancel.store(true, Ordering::SeqCst),
            Command::Shutdown => break,
        }
    }

    cancel.store(true, Ordering::SeqCst);
    close_session(&mut session).await;
}

/// Flatten an error and its sources into one line (reqwest hides the TLS cause in `source()`).
fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        let part = s.to_string();
        if !text.contains(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        src = s.source();
    }
    text
}

fn is_certificate_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    ["certificate", "unknownissuer", "unknown issuer", "invalid peer", "notvalidforname"]
        .iter()
        .any(|k| lower.contains(k))
}

fn connect_error_text(e: &(dyn std::error::Error + 'static), host: &str, insecure: bool) -> String {
    let chain = error_chain(e);
    if !insecure && is_certificate_error(&chain) {
        format!(
            "The vCenter TLS certificate could not be verified, so the connection was refused \
             before any credentials were sent.\n\nTo fix this securely, download the vCenter root CA \
             from https://{host}/certs/download.zip and import it into the Windows \"Trusted Root \
             Certification Authorities\" store, then connect again. Only tick \"Accept untrusted \
             certificates\" if you trust the network path to vCenter.\n\nDetails: {chain}"
        )
    } else {
        format!("Connection failed: {chain}")
    }
}

fn normalize_host(host: &str) -> String {
    let h = host.trim();
    let h = h.strip_prefix("https://").or_else(|| h.strip_prefix("http://")).unwrap_or(h);
    let h = h.split('/').next().unwrap_or(h);
    h.to_string()
}

// ---------------------------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------------------------

enum LoadError {
    Unauthenticated,
    Failed(String),
}

fn spawn_load(session: Arc<Session>, post: Post) {
    post(UiEvent::Loading);
    tokio::spawn(async move {
        let Some(mut lease) = session.current().await else { return };
        loop {
            match load_all(&lease).await {
                Ok((list, tag_warning)) => {
                    post(UiEvent::Snapshots { list, tag_warning });
                    return;
                }
                Err(LoadError::Unauthenticated) => match session.renew_after(lease.generation).await {
                    Some(l) => lease = l,
                    None => return, // disconnected
                },
                Err(LoadError::Failed(msg)) => {
                    post(UiEvent::LoadFailed(msg));
                    return;
                }
            }
        }
    });
}

async fn load_all(conn: &Conn) -> Result<(Vec<SnapshotEntry>, Option<String>), LoadError> {
    let mut list = load_snapshots(&conn.client).await.map_err(|e| {
        if e.client_error().is_some_and(is_not_authenticated) {
            LoadError::Unauthenticated
        } else {
            LoadError::Failed(format!("Failed to load snapshots: {e}"))
        }
    })?;
    let tag_warning = match &conn.tags {
        Ok(t) => match attach_tags(t, &mut list).await {
            Ok(()) => None,
            Err(TagError::Unauthenticated) => return Err(LoadError::Unauthenticated),
            Err(e) => Some(e.to_string()),
        },
        Err(e) => Some(e.clone()),
    };
    Ok((list, tag_warning.map(|e| format!("Tags unavailable ({e})"))))
}

/// Look up tags for every VM that has snapshots and attach them to its entries.
async fn attach_tags(tags: &Arc<TagClient>, list: &mut [SnapshotEntry]) -> Result<(), TagError> {
    let mut vm_ids: Vec<String> = list.iter().map(|e| e.vm_id.clone()).collect();
    vm_ids.sort();
    vm_ids.dedup();
    if vm_ids.is_empty() {
        return Ok(());
    }
    let by_vm = tags.tags_for_vms(&vm_ids).await?;
    for e in list.iter_mut() {
        if let Some(t) = by_vm.get(&e.vm_id) {
            e.set_tags(t);
        }
    }
    Ok(())
}

async fn load_snapshots(client: &Arc<Client>) -> vim_rs::core::error::Result<Vec<SnapshotEntry>> {
    let retriever = ObjectRetriever::new(client.clone())?;
    let vms: Vec<VmSnapshots> = retriever
        .retrieve_objects_from_container(&client.service_content().root_folder)
        .await?;

    let now = Utc::now();
    let mut out = Vec::new();
    for vm in vms {
        let Some(info) = vm.snapshot else { continue };
        let power = power_text(&vm.power_state);
        let current = info.current_snapshot.as_ref().map(|m| m.value.clone());
        for tree in &info.root_snapshot_list {
            flatten(tree, 0, &vm.id.value, &vm.name, &power, current.as_deref(), now, &mut out);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn flatten(
    node: &VirtualMachineSnapshotTree,
    depth: i32,
    vm_id: &str,
    vm_name: &str,
    power: &str,
    current: Option<&str>,
    now: DateTime<Utc>,
    out: &mut Vec<SnapshotEntry>,
) {
    let (created, created_ts, age_days) = match DateTime::parse_from_rfc3339(&node.create_time) {
        Ok(dt) => {
            let utc = dt.with_timezone(&Utc);
            (
                dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string(),
                utc.timestamp(),
                (now - utc).num_days().max(0),
            )
        }
        Err(_) => (node.create_time.clone(), 0, 0),
    };
    let haystack = format!("{} {} {} {}", vm_name, node.name, node.description, power).to_lowercase();
    out.push(SnapshotEntry {
        vm_id: vm_id.to_string(),
        vm_name: vm_name.to_string(),
        snap_id: node.snapshot.value.clone(),
        name: node.name.clone(),
        description: node.description.replace(['\r', '\n'], " "),
        created,
        created_ts,
        age_days,
        depth,
        power: power.to_string(),
        is_current: current == Some(node.snapshot.value.as_str()),
        tags: Vec::new(),
        tag_keys: Vec::new(),
        haystack,
    });
    if let Some(children) = &node.child_snapshot_list {
        for child in children {
            flatten(child, depth + 1, vm_id, vm_name, power, current, now, out);
        }
    }
}

fn power_text(p: &VirtualMachinePowerStateEnum) -> String {
    match p {
        VirtualMachinePowerStateEnum::PoweredOn => "On".into(),
        VirtualMachinePowerStateEnum::PoweredOff => "Off".into(),
        VirtualMachinePowerStateEnum::Suspended => "Suspended".into(),
        VirtualMachinePowerStateEnum::Other_(s) => s.clone(),
    }
}

// ---------------------------------------------------------------------------------------------
// Deletion
// ---------------------------------------------------------------------------------------------

const WAITING_FOR_SIGN_IN: &str = "Session expired: waiting for sign-in…";

#[derive(Default)]
struct Tally {
    succeeded: usize,
    failed: usize,
    unknown: usize,
    cancelled: usize,
}

async fn run_batch(
    session: Arc<Session>,
    jobs: Vec<JobSpec>,
    consolidate: bool,
    parallel: usize,
    cancel: Arc<AtomicBool>,
    post: Post,
) {
    // vCenter rejects concurrent snapshot operations on the same VM, so jobs are grouped per VM
    // and run sequentially within a group; up to `parallel` VMs are processed at once.
    let mut groups: BTreeMap<String, Vec<JobSpec>> = BTreeMap::new();
    for j in jobs {
        groups.entry(j.vm_id.clone()).or_default().push(j);
    }

    let sem = Arc::new(Semaphore::new(parallel));
    let mut set = JoinSet::new();
    for (_, mut group) in groups {
        // Deepest snapshots first: removing leaves before their parents keeps each
        // consolidation small.
        group.sort_by_key(|j| std::cmp::Reverse(j.depth));
        let session = session.clone();
        let sem = sem.clone();
        let cancel = cancel.clone();
        set.spawn(async move {
            let mut tally = Tally::default();
            let _permit = sem.acquire_owned().await;
            for job in group {
                if cancel.load(Ordering::SeqCst) {
                    post(UiEvent::Job { job_id: job.job_id, snap_id: job.snap_id, update: JobUpdate::Cancelled });
                    tally.cancelled += 1;
                    continue;
                }
                post(UiEvent::Job { job_id: job.job_id, snap_id: job.snap_id.clone(), update: JobUpdate::Started });
                let update = delete_one(&session, &job, consolidate, &cancel, post).await;
                match &update {
                    JobUpdate::Succeeded => tally.succeeded += 1,
                    JobUpdate::Unknown(_) => tally.unknown += 1,
                    JobUpdate::Cancelled => tally.cancelled += 1,
                    _ => tally.failed += 1,
                }
                post(UiEvent::Job { job_id: job.job_id, snap_id: job.snap_id, update });
            }
            tally
        });
    }

    let mut total = Tally::default();
    while let Some(res) = set.join_next().await {
        if let Ok(t) = res {
            total.succeeded += t.succeeded;
            total.failed += t.failed;
            total.unknown += t.unknown;
            total.cancelled += t.cancelled;
        }
    }
    post(UiEvent::BatchFinished {
        succeeded: total.succeeded,
        failed: total.failed,
        unknown: total.unknown,
        cancelled: total.cancelled,
    });
}

/// Remove one snapshot and follow its task to the end. Returns the final job state.
async fn delete_one(
    session: &Session,
    job: &JobSpec,
    consolidate: bool,
    cancel: &AtomicBool,
    post: Post,
) -> JobUpdate {
    let report = |percent: Option<i32>, status: String| {
        post(UiEvent::Job {
            job_id: job.job_id,
            snap_id: job.snap_id.clone(),
            update: JobUpdate::Progress { percent, status },
        })
    };

    let Some(mut lease) = session.current().await else {
        return JobUpdate::Failed("Not started: disconnected".into());
    };

    // Start the removal. A NotAuthenticated fault means vCenter rejected the call before doing
    // anything, so retrying with a renewed session is safe.
    let task_ref = loop {
        let snap = VirtualMachineSnapshot::new(lease.client.clone(), &job.snap_id);
        match snap.remove_snapshot_task(false, Some(consolidate)).await {
            Ok(t) => break t,
            Err(e) if is_not_authenticated(&e) => {
                report(None, WAITING_FOR_SIGN_IN.into());
                match session.renew_after(lease.generation).await {
                    Some(l) => lease = l,
                    None => return JobUpdate::Failed("Not started: disconnected".into()),
                }
                // The user may have cancelled the waiting jobs while the prompt was up.
                if cancel.load(Ordering::SeqCst) {
                    return JobUpdate::Cancelled;
                }
            }
            Err(e) => return JobUpdate::Failed(format!("Could not start removal: {e}")),
        }
    };

    // Follow the task. It runs on vCenter regardless of our session, so after a renewal we
    // simply carry on polling it with the new session.
    let mut consecutive_errors = 0;
    let mut last: Option<(Option<i32>, String)> = None;
    loop {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let task = Task::new(lease.client.clone(), &task_ref.value);
        let info = match task.info().await {
            Ok(i) => {
                consecutive_errors = 0;
                i
            }
            Err(e) if is_not_authenticated(&e) => {
                report(None, WAITING_FOR_SIGN_IN.into());
                last = None;
                match session.renew_after(lease.generation).await {
                    Some(l) => lease = l,
                    None => return JobUpdate::Unknown("Unknown: disconnected while removing. Refresh to check".into()),
                }
                continue;
            }
            Err(e) if is_fault(&e, StructType::ManagedObjectNotFound) => {
                return JobUpdate::Unknown("Unknown: vCenter no longer has the task. Refresh to check".into());
            }
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors >= 10 {
                    return JobUpdate::Unknown(format!("Unknown: lost track of the task ({e}). Refresh to check"));
                }
                continue;
            }
        };
        let (percent, status) = match &info.state {
            TaskInfoStateEnum::Success => return JobUpdate::Succeeded,
            TaskInfoStateEnum::Error => {
                return JobUpdate::Failed(info.error.as_ref().map(fault_text).unwrap_or_else(|| "Task failed".into()));
            }
            TaskInfoStateEnum::Queued => (None, "Queued on vCenter".to_string()),
            TaskInfoStateEnum::Running => {
                let msg = info
                    .description
                    .as_ref()
                    .and_then(|d| d.message.clone())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "Removing snapshot…".to_string());
                (info.progress, msg)
            }
            TaskInfoStateEnum::Other_(s) => (info.progress, s.clone()),
        };
        if last.as_ref() != Some(&(percent, status.clone())) {
            last = Some((percent, status.clone()));
            report(percent, status);
        }
    }
}

fn fault_text(fault: &MethodFault) -> String {
    let messages: Vec<String> = fault
        .fault_message
        .iter()
        .flatten()
        .filter_map(|m| m.message.clone())
        .filter(|m| !m.is_empty())
        .collect();
    if !messages.is_empty() {
        return messages.join("; ");
    }
    for key in ["localizedMessage", "msg", "text", "reason"] {
        if let Some(miniserde::json::Value::String(s)) = fault.extra_fields_.get(key)
            && !s.is_empty()
        {
            return s.clone();
        }
    }
    match fault.type_ {
        Some(t) => format!("Task failed: {}", t.as_str()),
        None => "Task failed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn normalize_host_strips_scheme_and_path() {
        assert_eq!(normalize_host(" https://vc.example.com/ui/ "), "vc.example.com");
        assert_eq!(normalize_host("vc.example.com:8443"), "vc.example.com:8443");
    }

    fn fault(json: &str) -> client::Error {
        client::Error::MethodFault(Arc::new(miniserde::json::from_str(json).expect("fault json")))
    }

    #[test]
    fn detects_not_authenticated_fault() {
        // Shape of the VI/JSON error body vCenter returns for an expired session.
        let e = fault(r#"{"_typeName":"NotAuthenticated","faultMessage":[],"privilegeId":"System.View"}"#);
        assert!(is_not_authenticated(&e));
        assert!(!is_not_authenticated(&fault(r#"{"_typeName":"NoPermission","privilegeId":"VirtualMachine.State.RemoveSnapshot"}"#)));
        assert!(!is_not_authenticated(&fault(r#"{"_typeName":"ManagedObjectNotFound"}"#)));
        assert!(!is_not_authenticated(&client::Error::ParseError("x".into())));
        assert!(is_fault(&fault(r#"{"_typeName":"ManagedObjectNotFound"}"#), StructType::ManagedObjectNotFound));
    }

    static PROMPTS: AtomicUsize = AtomicUsize::new(0);
    fn count_prompts(ev: UiEvent) {
        if matches!(ev, UiEvent::ReauthRequired { .. }) {
            PROMPTS.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn concurrent_expiries_prompt_once_and_all_resume_on_renewal() {
        let s: Arc<Session<&'static str>> = Session::new("vc".into(), "alice".into(), false, "first", count_prompts);
        let lease = s.current().await.unwrap();
        assert_eq!(lease.generation, 1);

        // Three operations hit NotAuthenticated on generation 1 at the same time.
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let s = s.clone();
                tokio::spawn(async move { s.renew_after(1).await.map(|l| (l.generation, *l.conn)) })
            })
            .collect();
        tokio::task::yield_now().await;
        while !s.is_expired() {
            tokio::task::yield_now().await;
        }

        // A new operation started while expired waits too, rather than using the dead session.
        let late = {
            let s = s.clone();
            tokio::spawn(async move { s.current().await.map(|l| *l.conn) })
        };

        let old = s.renew("bob", "second").expect("session was waiting for renewal");
        assert_eq!(*old, "first");
        assert_eq!(s.user(), "bob");
        for w in waiters {
            assert_eq!(w.await.unwrap(), Some((2, "second")));
        }
        assert_eq!(late.await.unwrap(), Some("second"));
        assert_eq!(PROMPTS.load(Ordering::SeqCst), 1, "only the first expiry should prompt");

        // A stale expiry report from generation 1 must not expire the renewed session.
        let l = s.renew_after(1).await.unwrap();
        assert_eq!(l.generation, 2);
        assert!(!s.is_expired());
        // Renewing when nothing is waiting hands the connection back.
        assert_eq!(s.renew("bob", "third").unwrap_err(), "third");
    }

    #[tokio::test]
    async fn closing_releases_waiters() {
        fn ignore(_: UiEvent) {}
        let s: Arc<Session<u8>> = Session::new("vc".into(), "u".into(), false, 7, ignore);
        let waiter = {
            let s = s.clone();
            tokio::spawn(async move { s.renew_after(1).await.is_none() })
        };
        while !s.is_expired() {
            tokio::task::yield_now().await;
        }
        assert_eq!(s.close().map(|c| *c), Some(7));
        assert!(waiter.await.unwrap(), "waiter must give up when the session is closed");
        assert!(s.current().await.is_none());
        assert_eq!(s.renew("u", 8).unwrap_err(), 8);
    }

    /// Needs internet access: `cargo test -- --ignored`. The TLS handshake fails before any
    /// HTTP request is sent, so the dummy credentials never leave the machine.
    #[tokio::test]
    #[ignore]
    async fn self_signed_certificate_is_rejected_by_default() {
        let host = "self-signed.badssl.com";
        let err = ClientBuilder::new(host)
            .basic_authn("nobody", "nothing")
            .insecure(false)
            .build()
            .await
            .err()
            .expect("a self-signed certificate must be rejected");
        let text = connect_error_text(&err, host, false);
        assert!(text.contains("could not be verified"), "unexpected message: {text}");
    }
}
