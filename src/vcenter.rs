//! Background worker that owns the vCenter sessions.
//!
//! The UI thread sends [`Command`]s over a channel; the worker runs them on a Tokio runtime and
//! reports back through the `post` callback with [`UiEvent`]s.
//!
//! # Multiple vCenters
//!
//! Each connected vCenter has its own [`Session`] (VIM + tagging REST), keyed by its normalized,
//! lower-cased host name. Managed object ids such as `snapshot-45` are only unique *within* one
//! vCenter, so everything that identifies a snapshot outside this module uses
//! [`SnapshotEntry::key`] (`<host>/<snapshot id>`), and every job carries the host it belongs to.
//! Logins run as background tasks so one slow or unreachable vCenter never blocks another.
//!
//! # Session expiry
//!
//! vCenter caps a session's lifetime (configurable by admins), so a long batch of snapshot tasks can
//! outlive it. The app doesn't store the password, so it can't log in again by itself. When an
//! operation is told its session is no longer authenticated (VIM `NotAuthenticated` fault, or
//! HTTP 401 from the tagging REST API), it calls [`Session::renew_after`]. The first caller marks
//! the session expired and asks the UI for fresh credentials. Every caller then waits until the
//! user has signed in again (or disconnected) and retries with the new connection. Tasks
//! already running keep running on vCenter, and their progress is picked up again afterwards.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use vim_rs::core::ClientBuilder;
use vim_rs::core::client::{self, Client};
use vim_rs::core::pc_retrieve::ObjectRetriever;
use vim_rs::mo::{Task, VirtualMachine, VirtualMachineSnapshot};
use vim_rs::types::enums::{TaskInfoStateEnum, VirtualMachinePowerStateEnum};
use vim_rs::types::struct_enum::StructType;
use vim_rs::types::structs::{ManagedObjectReference, MethodFault, VirtualMachineSnapshotTree};
use vim_rs::vim_retrievable;

use crate::tags::{TagClient, TagError, VmTag};

/// Tagging REST session, or why there isn't one.
type Tags = Result<Arc<TagClient>, String>;

vim_retrievable!(
    struct VmInventory: VirtualMachine {
        name = "name",
        power_state = "runtime.power_state",
        snapshot = "snapshot",
        template = "config.template",
    }
);

/// One snapshot, flattened out of a VM's snapshot tree.
#[derive(Clone, Debug)]
pub struct SnapshotEntry {
    /// The vCenter this snapshot lives on (normalized host, as used for the connection).
    pub vc: String,
    /// Globally unique identity: `<vc>/<snap_id>`. Use this, never `snap_id` alone, to identify
    /// a snapshot: ids are only unique within one vCenter.
    pub key: String,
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
    /// Power state recorded in the snapshot, i.e. what the VM returns to on revert ("Off" for a
    /// snapshot of a running VM taken without memory).
    pub snapshot_power: String,
    pub is_current: bool,
    /// False when this vCenter's tags could not be loaded, so `tags` may be incomplete.
    pub tags_loaded: bool,
    /// Tag names attached to the VM, for display.
    pub tags: Vec<String>,
    /// Lower-cased `category/name` for each tag, matched by `tag:` search terms.
    pub tag_keys: Vec<String>,
    /// Lower-cased text used by the plain search terms (includes the tag keys).
    pub haystack: String,
}

impl SnapshotEntry {
    pub fn make_key(vc: &str, snap_id: &str) -> String {
        // `/` can't occur in a normalized host, so the key is unambiguous.
        format!("{vc}/{snap_id}")
    }

    pub fn set_tags(&mut self, tags: &[VmTag]) {
        self.tags = tags.iter().map(|t| t.name.clone()).collect();
        self.tag_keys = tags.iter().map(|t| format!("{}/{}", t.category, t.name).to_lowercase()).collect();
        for k in &self.tag_keys {
            self.haystack.push(' ');
            self.haystack.push_str(k);
        }
    }
}

/// A virtual machine (templates excluded), for choosing where to create snapshots.
#[derive(Clone, Debug)]
pub struct VmEntry {
    pub vc: String,
    /// Globally unique identity: `<vc>/<vm_id>`.
    pub key: String,
    pub vm_id: String,
    pub name: String,
    pub power: String,
    pub snapshot_count: usize,
    pub tags_loaded: bool,
    pub tags: Vec<String>,
    pub tag_keys: Vec<String>,
    pub haystack: String,
}

impl VmEntry {
    fn set_tags(&mut self, tags: &[VmTag]) {
        self.tags = tags.iter().map(|t| t.name.clone()).collect();
        self.tag_keys = tags.iter().map(|t| format!("{}/{}", t.category, t.name).to_lowercase()).collect();
        for k in &self.tag_keys {
            self.haystack.push(' ');
            self.haystack.push_str(k);
        }
    }
}

#[derive(Clone, Debug)]
pub enum JobOp {
    /// Remove snapshot `snap_id`; `depth` orders removals within a VM (leaves first).
    Remove { snap_id: String, depth: i32, consolidate: bool },
    /// Take a new snapshot of the VM.
    Create { name: String, description: String, memory: bool, quiesce: bool },
    /// Revert the VM to snapshot `snap_id`, first taking a disk-only snapshot of its current
    /// state if `safety` is set (the revert is skipped if that fails), and powering it on
    /// afterwards if `power_on` is set.
    Revert { snap_id: String, safety: Option<SafetySnapshot>, power_on: bool },
}

#[derive(Clone, Debug)]
pub struct SafetySnapshot {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug)]
pub struct JobSpec {
    pub job_id: u64,
    /// vCenter to run on.
    pub vc: String,
    /// [`SnapshotEntry::key`] or [`VmEntry::key`], echoed back in [`UiEvent::Job`].
    pub key: String,
    pub vm_id: String,
    pub op: JobOp,
}

impl JobSpec {
    fn depth(&self) -> i32 {
        match self.op {
            JobOp::Remove { depth, .. } => depth,
            JobOp::Create { .. } | JobOp::Revert { .. } => 0,
        }
    }
}

pub enum Command {
    /// Add a connection. `host` is normalized here.
    Connect { host: String, user: String, password: String, insecure: bool },
    /// Fresh credentials for `host` after [`UiEvent::ReauthRequired`].
    Reauth { host: String, user: String, password: String },
    /// Reload one vCenter, or all of them.
    Refresh { host: Option<String> },
    Disconnect { host: String },
    DisconnectAll,
    /// Run a batch of snapshot removals and/or creations.
    RunJobs { jobs: Vec<JobSpec>, parallel_per_vc: usize },
    CancelPending,
    Shutdown,
}

pub enum JobUpdate {
    Started,
    Progress { percent: Option<i32>, status: String },
    Succeeded,
    Failed(String),
    /// The operation may or may not have happened (e.g. the task was lost track of).
    Unknown(String),
    Cancelled,
}

pub enum UiEvent {
    /// `insecure` = connected with certificate/hostname verification disabled.
    Connected { host: String, insecure: bool },
    ConnectFailed { host: String, message: String },
    /// `host`'s session is no longer authenticated; ask the user to sign in again.
    ReauthRequired { host: String, user: String },
    ReauthFailed { host: String, message: String },
    Reauthenticated { host: String },
    Loading { host: String },
    /// `tag_warning` is set when tags could not be loaded (the snapshot list is still valid).
    /// `vms` lists every VM (not only those with snapshots), for creating snapshots.
    Snapshots { host: String, list: Vec<SnapshotEntry>, vms: Vec<VmEntry>, tag_warning: Option<String> },
    LoadFailed { host: String, message: String },
    Disconnected { host: String },
    Job { job_id: u64, key: String, update: JobUpdate },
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

impl Conn {
    /// vCenter's own identity, to spot the same server added under two names.
    fn instance_uuid(&self) -> Option<String> {
        self.client.service_content().about.instance_uuid.clone().filter(|u| !u.is_empty())
    }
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
    instance_uuid: Option<String>,
    user: Mutex<String>,
    link: watch::Sender<Link<C>>,
    /// Incremented per load; only the latest load's result is shown.
    load_seq: AtomicU64,
    post: Post,
}

impl<C> Session<C> {
    fn new(host: String, user: String, insecure: bool, instance_uuid: Option<String>, conn: C, post: Post) -> Arc<Self> {
        let (link, _) = watch::channel(Link::Live(1, Arc::new(conn)));
        Arc::new(Self {
            host,
            insecure,
            instance_uuid,
            user: Mutex::new(user),
            link,
            load_seq: AtomicU64::new(0),
            post,
        })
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
            (self.post)(UiEvent::ReauthRequired { host: self.host.clone(), user: self.user() });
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

async fn close_session(session: &Session) {
    if let Some(conn) = session.close() {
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

/// Results of logins that run in the background, fed back into the worker loop.
enum LoginDone {
    Connect { host: String, attempt: u64, user: String, insecure: bool, result: Result<Conn, String> },
    Reauth { host: String, user: String, result: Result<Conn, String> },
}

async fn worker_loop(mut rx: mpsc::UnboundedReceiver<Command>, post: Post) {
    let mut sessions: HashMap<String, Arc<Session>> = HashMap::new();
    // Logins in flight: host -> attempt number (a Disconnect meanwhile makes the result stale).
    let mut connecting: HashMap<String, u64> = HashMap::new();
    let mut reauthing: HashSet<String> = HashSet::new();
    let mut next_attempt = 0u64;
    let mut cancel = Arc::new(AtomicBool::new(false));
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<LoginDone>();

    loop {
        let cmd = tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(c) => c,
                None => break,
            },
            Some(done) = done_rx.recv() => {
                match done {
                    LoginDone::Connect { host, attempt, user, insecure, result } => {
                        let current = connecting.get(&host) == Some(&attempt);
                        match result {
                            Ok(conn) if !current => close_conn(&conn).await,
                            Ok(conn) => {
                                connecting.remove(&host);
                                let uuid = conn.instance_uuid();
                                let duplicate = uuid.as_ref().and_then(|u| {
                                    sessions.values().find(|s| s.instance_uuid.as_ref() == Some(u)).map(|s| s.host.clone())
                                });
                                if let Some(existing) = duplicate {
                                    close_conn(&conn).await;
                                    post(UiEvent::ConnectFailed {
                                        host,
                                        message: format!("This is the same vCenter as {existing}, which is already connected."),
                                    });
                                    continue;
                                }
                                let s = Session::new(host.clone(), user, insecure, uuid, conn, post);
                                sessions.insert(host.clone(), s.clone());
                                post(UiEvent::Connected { host, insecure });
                                spawn_load(s, post);
                            }
                            Err(message) => {
                                if current {
                                    connecting.remove(&host);
                                    post(UiEvent::ConnectFailed { host, message });
                                }
                            }
                        }
                    }
                    LoginDone::Reauth { host, user, result } => {
                        reauthing.remove(&host);
                        let session = sessions.get(&host).cloned();
                        match (result, session) {
                            (Ok(conn), Some(s)) => match s.renew(&user, conn) {
                                Ok(old) => {
                                    post(UiEvent::Reauthenticated { host });
                                    close_conn(&old).await;
                                }
                                Err(unused) => close_conn(&unused).await,
                            },
                            (Ok(conn), None) => close_conn(&conn).await, // disconnected meanwhile
                            (Err(message), Some(_)) => post(UiEvent::ReauthFailed { host, message }),
                            (Err(_), None) => {}
                        }
                    }
                }
                continue;
            }
        };

        match cmd {
            Command::Connect { host, user, password, insecure } => {
                let host = normalize_host(&host);
                if host.is_empty() {
                    continue;
                }
                if sessions.contains_key(&host) || connecting.contains_key(&host) {
                    post(UiEvent::ConnectFailed { host, message: "Already connected (or connecting).".into() });
                    continue;
                }
                next_attempt += 1;
                connecting.insert(host.clone(), next_attempt);
                let (attempt, tx) = (next_attempt, done_tx.clone());
                tokio::spawn(async move {
                    let result = login(&host, &user, &password, insecure).await;
                    let _ = tx.send(LoginDone::Connect { host, attempt, user, insecure, result });
                });
            }
            Command::Reauth { host, user, password } => {
                let Some(s) = sessions.get(&host) else { continue };
                if !s.is_expired() {
                    post(UiEvent::Reauthenticated { host });
                    continue;
                }
                if !reauthing.insert(host.clone()) {
                    continue; // a sign-in for this vCenter is already in progress
                }
                let (insecure, tx) = (s.insecure, done_tx.clone());
                tokio::spawn(async move {
                    let result = login(&host, &user, &password, insecure).await;
                    let _ = tx.send(LoginDone::Reauth { host, user, result });
                });
            }
            Command::Refresh { host } => match host {
                Some(h) => {
                    if let Some(s) = sessions.get(&h) {
                        spawn_load(s.clone(), post);
                    }
                }
                None => {
                    for s in sessions.values() {
                        spawn_load(s.clone(), post);
                    }
                }
            },
            Command::Disconnect { host } => {
                connecting.remove(&host);
                reauthing.remove(&host);
                // Jobs for this vCenter see the closed session and stop; others carry on.
                if let Some(s) = sessions.remove(&host) {
                    close_session(&s).await;
                }
                post(UiEvent::Disconnected { host });
            }
            Command::DisconnectAll => {
                cancel.store(true, Ordering::SeqCst);
                connecting.clear();
                reauthing.clear();
                for (host, s) in sessions.drain() {
                    close_session(&s).await;
                    post(UiEvent::Disconnected { host });
                }
            }
            Command::RunJobs { jobs, parallel_per_vc } => {
                cancel = Arc::new(AtomicBool::new(false));
                tokio::spawn(run_batch(sessions.clone(), jobs, parallel_per_vc.max(1), cancel.clone(), post));
            }
            Command::CancelPending => cancel.store(true, Ordering::SeqCst),
            Command::Shutdown => break,
        }
    }

    cancel.store(true, Ordering::SeqCst);
    for s in sessions.values() {
        close_session(s).await;
    }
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

/// Strip scheme and path and lower-case, so one vCenter always gets the same identity.
pub fn normalize_host(host: &str) -> String {
    let h = host.trim();
    let h = h.strip_prefix("https://").or_else(|| h.strip_prefix("http://")).unwrap_or(h);
    let h = h.split('/').next().unwrap_or(h);
    h.to_lowercase()
}

// ---------------------------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------------------------

enum LoadError {
    Unauthenticated,
    Failed(String),
}

fn spawn_load(session: Arc<Session>, post: Post) {
    let seq = session.load_seq.fetch_add(1, Ordering::SeqCst) + 1;
    post(UiEvent::Loading { host: session.host.clone() });
    tokio::spawn(async move {
        let host = session.host.clone();
        let Some(mut lease) = session.current().await else { return };
        loop {
            let result = load_all(&host, &lease).await;
            // A newer refresh of this vCenter started meanwhile: its result wins.
            if session.load_seq.load(Ordering::SeqCst) != seq {
                return;
            }
            match result {
                Ok(Inventory { snapshots, vms, tag_warning }) => {
                    post(UiEvent::Snapshots { host, list: snapshots, vms, tag_warning });
                    return;
                }
                Err(LoadError::Unauthenticated) => match session.renew_after(lease.generation).await {
                    Some(l) => lease = l,
                    None => return, // disconnected
                },
                Err(LoadError::Failed(message)) => {
                    post(UiEvent::LoadFailed { host, message });
                    return;
                }
            }
        }
    });
}

/// One vCenter's snapshots and VMs.
struct Inventory {
    snapshots: Vec<SnapshotEntry>,
    vms: Vec<VmEntry>,
    /// Set when tags could not be loaded.
    tag_warning: Option<String>,
}

async fn load_all(vc: &str, conn: &Conn) -> Result<Inventory, LoadError> {
    let (mut snapshots, mut vms) = load_inventory(vc, &conn.client).await.map_err(|e| {
        if e.client_error().is_some_and(is_not_authenticated) {
            LoadError::Unauthenticated
        } else {
            LoadError::Failed(format!("Failed to load snapshots: {e}"))
        }
    })?;
    let tag_warning = match &conn.tags {
        Ok(t) => match attach_tags(t, &mut snapshots, &mut vms).await {
            Ok(()) => None,
            Err(TagError::Unauthenticated) => return Err(LoadError::Unauthenticated),
            Err(e) => Some(e.to_string()),
        },
        Err(e) => Some(e.clone()),
    };
    if tag_warning.is_some() {
        snapshots.iter_mut().for_each(|e| e.tags_loaded = false);
        vms.iter_mut().for_each(|v| v.tags_loaded = false);
    }
    Ok(Inventory { snapshots, vms, tag_warning: tag_warning.map(|e| format!("Tags unavailable ({e})")) })
}

/// Look up the tags of every VM and attach them to its VM and snapshot entries.
async fn attach_tags(tags: &Arc<TagClient>, snapshots: &mut [SnapshotEntry], vms: &mut [VmEntry]) -> Result<(), TagError> {
    let vm_ids: Vec<String> = vms.iter().map(|v| v.vm_id.clone()).collect();
    if vm_ids.is_empty() {
        return Ok(());
    }
    let by_vm = tags.tags_for_vms(&vm_ids).await?;
    for e in snapshots.iter_mut() {
        if let Some(t) = by_vm.get(&e.vm_id) {
            e.set_tags(t);
        }
    }
    for v in vms.iter_mut() {
        if let Some(t) = by_vm.get(&v.vm_id) {
            v.set_tags(t);
        }
    }
    Ok(())
}

async fn load_inventory(
    vc: &str,
    client: &Arc<Client>,
) -> vim_rs::core::error::Result<(Vec<SnapshotEntry>, Vec<VmEntry>)> {
    let retriever = ObjectRetriever::new(client.clone())?;
    let vms: Vec<VmInventory> = retriever
        .retrieve_objects_from_container(&client.service_content().root_folder)
        .await?;

    let now = Utc::now();
    let mut snapshots = Vec::new();
    let mut vm_list = Vec::new();
    for vm in vms {
        let power = power_text(&vm.power_state);
        let before = snapshots.len();
        // Templates can have snapshots (listed for deletion), but can't take new ones.
        if let Some(info) = &vm.snapshot {
            let current = info.current_snapshot.as_ref().map(|m| m.value.clone());
            let ctx = VmCtx { vc, vm_id: &vm.id.value, vm_name: &vm.name, power: &power, current: current.as_deref(), now };
            for tree in &info.root_snapshot_list {
                flatten(tree, 0, &ctx, &mut snapshots);
            }
        }
        if vm.template != Some(true) {
            vm_list.push(VmEntry {
                vc: vc.to_string(),
                key: SnapshotEntry::make_key(vc, &vm.id.value),
                haystack: format!("{} {}", vm.name, power).to_lowercase(),
                vm_id: vm.id.value.clone(),
                name: vm.name.clone(),
                power,
                snapshot_count: snapshots.len() - before,
                tags_loaded: true,
                tags: Vec::new(),
                tag_keys: Vec::new(),
            });
        }
    }
    Ok((snapshots, vm_list))
}

struct VmCtx<'a> {
    vc: &'a str,
    vm_id: &'a str,
    vm_name: &'a str,
    power: &'a str,
    current: Option<&'a str>,
    now: DateTime<Utc>,
}

fn flatten(node: &VirtualMachineSnapshotTree, depth: i32, vm: &VmCtx, out: &mut Vec<SnapshotEntry>) {
    let (created, created_ts, age_days) = match DateTime::parse_from_rfc3339(&node.create_time) {
        Ok(dt) => {
            let utc = dt.with_timezone(&Utc);
            (
                dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string(),
                utc.timestamp(),
                (vm.now - utc).num_days().max(0),
            )
        }
        Err(_) => (node.create_time.clone(), 0, 0),
    };
    let haystack = format!("{} {} {} {}", vm.vm_name, node.name, node.description, vm.power).to_lowercase();
    let snap_id = node.snapshot.value.clone();
    out.push(SnapshotEntry {
        vc: vm.vc.to_string(),
        key: SnapshotEntry::make_key(vm.vc, &snap_id),
        vm_id: vm.vm_id.to_string(),
        vm_name: vm.vm_name.to_string(),
        is_current: vm.current == Some(snap_id.as_str()),
        snap_id,
        name: node.name.clone(),
        description: node.description.replace(['\r', '\n'], " "),
        created,
        created_ts,
        age_days,
        depth,
        power: vm.power.to_string(),
        snapshot_power: power_text(&node.state),
        tags_loaded: true,
        tags: Vec::new(),
        tag_keys: Vec::new(),
        haystack,
    });
    if let Some(children) = &node.child_snapshot_list {
        for child in children {
            flatten(child, depth + 1, vm, out);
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

impl Tally {
    fn count(&mut self, u: &JobUpdate) {
        match u {
            JobUpdate::Succeeded => self.succeeded += 1,
            JobUpdate::Unknown(_) => self.unknown += 1,
            JobUpdate::Cancelled => self.cancelled += 1,
            _ => self.failed += 1,
        }
    }
}

/// Group jobs by (vCenter, VM), each group deepest snapshot first.
fn group_jobs(jobs: Vec<JobSpec>) -> BTreeMap<(String, String), Vec<JobSpec>> {
    let mut groups: BTreeMap<(String, String), Vec<JobSpec>> = BTreeMap::new();
    for j in jobs {
        groups.entry((j.vc.clone(), j.vm_id.clone())).or_default().push(j);
    }
    for group in groups.values_mut() {
        // Removing leaves before their parents keeps each consolidation small.
        group.sort_by_key(|j| std::cmp::Reverse(j.depth()));
    }
    groups
}

async fn run_batch(
    sessions: HashMap<String, Arc<Session>>,
    jobs: Vec<JobSpec>,
    parallel_per_vc: usize,
    cancel: Arc<AtomicBool>,
    post: Post,
) {
    // vCenter rejects concurrent snapshot operations on the same VM, so jobs are grouped per VM
    // and run sequentially within a group. Each vCenter runs up to `parallel_per_vc` VMs at once,
    // independently of the others.
    let limits: HashMap<String, Arc<Semaphore>> =
        sessions.keys().map(|h| (h.clone(), Arc::new(Semaphore::new(parallel_per_vc)))).collect();

    let mut total = Tally::default();
    let mut set = JoinSet::new();
    for ((vc, _), group) in group_jobs(jobs) {
        let (Some(session), Some(sem)) = (sessions.get(&vc).cloned(), limits.get(&vc).cloned()) else {
            for job in group {
                let update = JobUpdate::Failed(format!("Not connected to {vc}"));
                total.count(&update);
                post(UiEvent::Job { job_id: job.job_id, key: job.key, update });
            }
            continue;
        };
        let cancel = cancel.clone();
        set.spawn(async move {
            let mut tally = Tally::default();
            let _permit = sem.acquire_owned().await;
            for job in group {
                if cancel.load(Ordering::SeqCst) {
                    tally.count(&JobUpdate::Cancelled);
                    post(UiEvent::Job { job_id: job.job_id, key: job.key, update: JobUpdate::Cancelled });
                    continue;
                }
                post(UiEvent::Job { job_id: job.job_id, key: job.key.clone(), update: JobUpdate::Started });
                let update = run_one(&session, &job, &cancel, post).await;
                tally.count(&update);
                post(UiEvent::Job { job_id: job.job_id, key: job.key, update });
            }
            tally
        });
    }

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

/// One vCenter task within a job. Most jobs are a single step. A revert can be up to three
/// (safety snapshot, revert, power on); each step only runs if the one before it succeeded.
enum Step<'a> {
    Remove { snap_id: &'a str, consolidate: bool },
    Create { name: &'a str, description: &'a str, memory: bool, quiesce: bool },
    Revert { snap_id: &'a str },
    PowerOn,
}

impl Step<'_> {
    /// (what failed to start, default progress text)
    fn text(&self) -> (&'static str, &'static str) {
        match self {
            Step::Remove { .. } => ("removal", "Removing snapshot…"),
            Step::Create { .. } => ("snapshot creation", "Creating snapshot…"),
            Step::Revert { .. } => ("revert", "Reverting to snapshot…"),
            Step::PowerOn => ("power-on", "Powering on…"),
        }
    }

    async fn start(&self, client: &Arc<Client>, vm_id: &str) -> Result<ManagedObjectReference, client::Error> {
        match self {
            Step::Remove { snap_id, consolidate } => {
                VirtualMachineSnapshot::new(client.clone(), snap_id).remove_snapshot_task(false, Some(*consolidate)).await
            }
            Step::Create { name, description, memory, quiesce } => {
                let description = Some(*description).filter(|d| !d.is_empty());
                VirtualMachine::new(client.clone(), vm_id).create_snapshot_task(name, description, *memory, *quiesce).await
            }
            // No host override; the VM returns to the power state recorded in the snapshot.
            Step::Revert { snap_id } => {
                VirtualMachineSnapshot::new(client.clone(), snap_id).revert_to_snapshot_task(None, None).await
            }
            // No host: vCenter (or DRS) places the VM.
            Step::PowerOn => VirtualMachine::new(client.clone(), vm_id).power_on_vm_task(None).await,
        }
    }
}

fn steps(op: &JobOp) -> Vec<Step<'_>> {
    match op {
        JobOp::Remove { snap_id, consolidate, .. } => vec![Step::Remove { snap_id, consolidate: *consolidate }],
        JobOp::Create { name, description, memory, quiesce } => {
            vec![Step::Create { name, description, memory: *memory, quiesce: *quiesce }]
        }
        JobOp::Revert { snap_id, safety, power_on } => {
            let mut v = Vec::new();
            if let Some(s) = safety {
                // Disk only: a memory snapshot would stun the VM and need as much space as its RAM.
                v.push(Step::Create { name: &s.name, description: &s.description, memory: false, quiesce: false });
            }
            v.push(Step::Revert { snap_id });
            if *power_on {
                v.push(Step::PowerOn);
            }
            v
        }
    }
}

/// Explain where a multi-step job stopped: `failed` is the step that didn't succeed.
fn step_context(op: &JobOp, failed: &Step, update: JobUpdate) -> JobUpdate {
    let context = match (op, failed) {
        (JobOp::Revert { .. }, Step::Create { .. }) => "Safety snapshot not taken, so the VM was NOT reverted. ",
        (JobOp::Revert { safety: Some(_), .. }, Step::Revert { .. }) => {
            "Safety snapshot taken, but the revert did not complete. "
        }
        (JobOp::Revert { .. }, Step::PowerOn) => "Reverted, but not powered on. ",
        _ => return update,
    };
    match update {
        JobUpdate::Failed(m) => JobUpdate::Failed(format!("{context}{m}")),
        JobUpdate::Unknown(m) => JobUpdate::Unknown(format!("{context}{m}")),
        other => other,
    }
}

/// Run one job (its steps in order) and follow each task to the end. Returns the final job
/// state.
async fn run_one(session: &Session, job: &JobSpec, cancel: &AtomicBool, post: Post) -> JobUpdate {
    let Some(mut lease) = session.current().await else {
        return JobUpdate::Failed("Not started: disconnected".into());
    };
    let steps = steps(&job.op);
    let n = steps.len();
    for (i, step) in steps.iter().enumerate() {
        let prefix = if n > 1 { format!("Step {}/{n}: ", i + 1) } else { String::new() };
        // Cancelling only stops jobs that haven't started; once the first task is running,
        // the job sees its remaining steps through.
        let update = run_step(session, &mut lease, job, step, &prefix, (i == 0).then_some(cancel), post).await;
        if !matches!(update, JobUpdate::Succeeded) {
            return step_context(&job.op, step, update);
        }
    }
    JobUpdate::Succeeded
}

async fn run_step(
    session: &Session,
    lease: &mut Lease<Conn>,
    job: &JobSpec,
    step: &Step<'_>,
    prefix: &str,
    cancel: Option<&AtomicBool>,
    post: Post,
) -> JobUpdate {
    let report = |percent: Option<i32>, status: String| {
        let status = format!("{prefix}{status}");
        post(UiEvent::Job { job_id: job.job_id, key: job.key.clone(), update: JobUpdate::Progress { percent, status } })
    };
    let (verb, running) = step.text();

    // Start the task. A NotAuthenticated fault means vCenter rejected the call before doing
    // anything, so retrying with a renewed session is safe (and can't run it twice).
    let task_ref = loop {
        match step.start(&lease.client, &job.vm_id).await {
            Ok(t) => break t,
            Err(e) if is_not_authenticated(&e) => {
                report(None, WAITING_FOR_SIGN_IN.into());
                match session.renew_after(lease.generation).await {
                    Some(l) => *lease = l,
                    None => return JobUpdate::Failed("Not started: disconnected".into()),
                }
                // The user may have cancelled the waiting jobs while the prompt was up.
                if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                    return JobUpdate::Cancelled;
                }
            }
            Err(e) => return JobUpdate::Failed(format!("Could not start {verb}: {e}")),
        }
    };
    report(None, running.into());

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
                    Some(l) => *lease = l,
                    None => return JobUpdate::Unknown("Unknown: disconnected while the task was running. Refresh to check".into()),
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
                    .unwrap_or_else(|| running.to_string());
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
    fn normalize_host_strips_scheme_and_path_and_lowercases() {
        assert_eq!(normalize_host(" https://VC.Example.com/ui/ "), "vc.example.com");
        assert_eq!(normalize_host("vc.example.com:8443"), "vc.example.com:8443");
    }

    #[test]
    fn keys_are_unique_across_vcenters() {
        let a = SnapshotEntry::make_key("vc1.example.com", "snapshot-45");
        let b = SnapshotEntry::make_key("vc2.example.com", "snapshot-45");
        assert_ne!(a, b);
    }

    fn job(id: u64, vc: &str, vm: &str, depth: i32) -> JobSpec {
        JobSpec {
            job_id: id,
            vc: vc.into(),
            key: SnapshotEntry::make_key(vc, &format!("snapshot-{id}")),
            vm_id: vm.into(),
            op: JobOp::Remove { snap_id: format!("snapshot-{id}"), depth, consolidate: true },
        }
    }

    #[test]
    fn revert_steps_run_in_order_and_explain_where_they_stopped() {
        let safety = SafetySnapshot { name: "Before revert".into(), description: "d".into() };
        let op = JobOp::Revert { snap_id: "snapshot-7".into(), safety: Some(safety), power_on: true };
        let s = steps(&op);
        assert!(
            matches!(
                s[..],
                [Step::Create { memory: false, quiesce: false, .. }, Step::Revert { snap_id: "snapshot-7" }, Step::PowerOn]
            ),
            "disk-only safety snapshot, then revert, then power on"
        );

        let JobUpdate::Failed(m) = step_context(&op, &s[0], JobUpdate::Failed("no space".into())) else { panic!() };
        assert!(m.contains("NOT reverted") && m.ends_with("no space"), "{m}");
        let JobUpdate::Unknown(m) = step_context(&op, &s[1], JobUpdate::Unknown("lost".into())) else { panic!() };
        assert!(m.starts_with("Safety snapshot taken"), "{m}");
        let JobUpdate::Failed(m) = step_context(&op, &s[2], JobUpdate::Failed("no host".into())) else { panic!() };
        assert!(m.starts_with("Reverted, but not powered on"), "{m}");

        // Plain revert: one step, and its messages pass through unchanged.
        let op = JobOp::Revert { snap_id: "snapshot-7".into(), safety: None, power_on: false };
        let s = steps(&op);
        assert!(matches!(s[..], [Step::Revert { .. }]));
        assert!(matches!(step_context(&op, &s[0], JobUpdate::Failed("x".into())), JobUpdate::Failed(m) if m == "x"));
    }

    #[test]
    fn jobs_group_per_vcenter_and_vm() {
        // vm-1 exists on both vCenters; they are different VMs and must not share a queue.
        let groups = group_jobs(vec![
            job(1, "vc1", "vm-1", 0),
            job(2, "vc2", "vm-1", 0),
            job(3, "vc1", "vm-1", 2),
            job(4, "vc1", "vm-2", 0),
        ]);
        assert_eq!(groups.len(), 3);
        let ids: Vec<u64> = groups[&("vc1".to_string(), "vm-1".to_string())].iter().map(|j| j.job_id).collect();
        assert_eq!(ids, vec![3, 1], "deepest first within a VM");
        assert_eq!(groups[&("vc2".to_string(), "vm-1".to_string())].len(), 1);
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
        let s: Arc<Session<&'static str>> =
            Session::new("vc".into(), "alice".into(), false, None, "first", count_prompts);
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
        let s: Arc<Session<u8>> = Session::new("vc".into(), "u".into(), false, None, 7, ignore);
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
