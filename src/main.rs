// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod selection;
mod settings;
mod tags;
mod vcenter;

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc::UnboundedSender;

use selection::{Filter, Selection};
use vcenter::{Command, JobOp, JobSpec, JobUpdate, SafetySnapshot, SnapshotEntry, UiEvent, VmEntry};

slint::include_modules!();

const STATE_WAITING: i32 = 0;
const STATE_RUNNING: i32 = 1;
const STATE_SUCCEEDED: i32 = 2;
const STATE_FAILED: i32 = 3;
const STATE_CANCELLED: i32 = 4;
const STATE_UNKNOWN: i32 = 5;

const CONN_LOADING: i32 = 0;
const CONN_READY: i32 = 1;
const CONN_FAILED: i32 = 2;

/// Everything the UI thread needs. Lives only on the UI thread (see `UI` below).
struct App {
    window: slint::Weak<AppWindow>,
    cmd: UnboundedSender<Command>,
    list: RefCell<Selection>,
    rows: Rc<VecModel<SnapshotRow>>,
    jobs: Rc<VecModel<JobRow>>,
    job_ids: RefCell<Vec<u64>>,
    next_job_id: Cell<u64>,
    /// Frozen copy of the selection shown in the review dialog. Exactly these snapshots, and
    /// nothing else, are deleted on confirm, even if the selection or inventory changes meanwhile.
    pending: RefCell<Vec<SnapshotEntry>>,
    confirm_rows: Rc<VecModel<ConfirmRow>>,
    connections: Rc<VecModel<ConnectionRow>>,
    /// Hosts from the last Connect click that haven't answered yet, and the failures so far.
    connecting: RefCell<HashSet<String>>,
    connect_errors: RefCell<Vec<(String, String)>>,
    /// The last Connect click: every host typed, which ones connected, and whether it came from
    /// the login page (the typed list replaces the remembered one) or "Add vCenter" (appended).
    connect_batch: RefCell<Vec<String>>,
    connect_succeeded: RefCell<Vec<String>>,
    connect_replaces: Cell<bool>,
    settings: RefCell<settings::Settings>,
    /// vCenters waiting for the user to sign in again, (host, user). The front one is shown.
    reauth_queue: RefCell<VecDeque<(String, String)>>,
    /// Every VM (for "Create snapshots"), with its own search and selection.
    vms: RefCell<Selection<VmEntry>>,
    vm_rows: Rc<VecModel<VmRow>>,
    /// What the running (or last) batch does: one of the ACTION_* constants.
    batch_action: Cell<&'static str>,
}

const ACTION_DELETE: &str = "Delete";
const ACTION_CREATE: &str = "Create";
const ACTION_REVERT: &str = "Revert";
/// Modes of the review dialog (`confirm-mode`).
const REVIEW_DELETE: i32 = 0;
const REVIEW_REVERT: i32 = 1;
/// How `power_text` in vcenter.rs shows power states.
const POWER_ON: &str = "On";
const POWER_OFF: &str = "Off";

thread_local! {
    static UI: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Called from the worker thread; hops onto the UI thread to apply the event.
fn post(ev: UiEvent) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = UI.with(|u| u.borrow().clone()) {
            app.handle(ev);
        }
    });
}

fn to_row(e: &SnapshotEntry, selected: bool) -> SnapshotRow {
    SnapshotRow {
        id: e.key.as_str().into(),
        vc: e.vc.as_str().into(),
        vm: e.vm_name.as_str().into(),
        name: e.name.as_str().into(),
        description: e.description.as_str().into(),
        created: e.created.as_str().into(),
        age_days: e.age_days.min(i32::MAX as i64) as i32,
        depth: e.depth,
        power: e.power.as_str().into(),
        tags: e.tags.join(", ").into(),
        is_current: e.is_current,
        selected,
    }
}

fn to_vm_row(v: &VmEntry, selected: bool) -> VmRow {
    VmRow {
        vc: v.vc.as_str().into(),
        vm: v.name.as_str().into(),
        power: v.power.as_str().into(),
        snapshots: v.snapshot_count.min(i32::MAX as usize) as i32,
        tags: v.tags.join(", ").into(),
        selected,
    }
}

/// Default name offered for new snapshots.
fn default_snapshot_name() -> String {
    chrono::Local::now().format("Snapshot %Y-%m-%d %H:%M").to_string()
}

/// Split the host field on commas, semicolons and whitespace; normalize and de-duplicate.
fn parse_hosts(field: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    field
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(vcenter::normalize_host)
        .filter(|h| !h.is_empty() && seen.insert(h.clone()))
        .collect()
}

impl App {
    fn win(&self) -> AppWindow {
        self.window.upgrade().expect("window gone")
    }

    fn send(&self, c: Command) {
        let _ = self.cmd.send(c);
    }

    // ---- connections ----

    fn conn_index(&self, host: &str) -> Option<usize> {
        self.connections.iter().position(|c| c.host == host)
    }

    fn update_conn(&self, host: &str, f: impl FnOnce(&mut ConnectionRow)) {
        if let Some(i) = self.conn_index(host)
            && let Some(mut row) = self.connections.row_data(i)
        {
            f(&mut row);
            self.connections.set_row_data(i, row);
        }
        self.sync_conn_flags();
    }

    fn sync_conn_flags(&self) {
        let w = self.win();
        w.set_loading(self.connections.iter().any(|c| c.state == CONN_LOADING));
        w.set_tags_unavailable(self.connections.iter().any(|c| c.state == CONN_READY && !c.tags_ok));
    }

    /// Save the hosts from the last Connect click, if at least one of them connected (so a
    /// mistyped attempt that reaches nothing doesn't overwrite a good list).
    /// - Login page: the typed list (including hosts that failed this time, e.g. one that is
    ///   temporarily down) replaces the remembered list, so editing the field is how to forget one.
    /// - "Add vCenter": the hosts that connected are added to the list.
    fn remember_hosts(&self) {
        let succeeded = std::mem::take(&mut *self.connect_succeeded.borrow_mut());
        let batch = std::mem::take(&mut *self.connect_batch.borrow_mut());
        if succeeded.is_empty() {
            return;
        }
        let replace = self.connect_replaces.get();
        let hosts = if replace { batch } else { succeeded };
        let mut s = self.settings.borrow_mut();
        if s.remember(&hosts, replace)
            && let Err(e) = s.save()
        {
            log::warn!("could not save settings: {e}");
            self.win().set_status_text(format!("Couldn't save the vCenter list: {e}").into());
        }
    }

    /// A column was resized: remember all the widths.
    fn remember_columns(&self) {
        let widths = column_widths(&self.win());
        let mut s = self.settings.borrow_mut();
        let mut changed = false;
        for (name, w) in widths {
            let w = w.round().max(0.0) as u32;
            if s.columns.insert(name.to_string(), w) != Some(w) {
                changed = true;
            }
        }
        if changed && let Err(e) = s.save() {
            log::warn!("could not save settings: {e}");
            self.win().set_status_text(format!("Couldn't save the column widths: {e}").into());
        }
    }

    /// All hosts from the last Connect click have answered: close the dialog, or show what failed.
    fn finish_connect_if_done(&self) {
        if !self.connecting.borrow().is_empty() {
            return;
        }
        let w = self.win();
        w.set_connecting(false);
        self.remember_hosts();
        let errors = std::mem::take(&mut *self.connect_errors.borrow_mut());
        if errors.is_empty() {
            w.set_password("".into());
            w.set_login_error("".into());
            w.set_host("".into());
            w.set_show_add(false);
            return;
        }
        let text = errors.iter().map(|(h, m)| format!("{h}: {m}")).collect::<Vec<_>>().join("\n\n");
        let failed = errors.iter().map(|(h, _)| h.as_str()).collect::<Vec<_>>().join(", ");
        w.set_login_error(text.into());
        // Leave only the failed hosts in the field, ready to retry.
        w.set_host(failed.into());
        if w.get_page() == 1 {
            w.set_show_add(true);
        }
    }

    /// Show the front of the re-auth queue. `reset` = it's a different vCenter than before.
    fn sync_reauth(&self, reset: bool) {
        let w = self.win();
        let queue = self.reauth_queue.borrow();
        match queue.front() {
            Some((host, user)) => {
                if reset || !w.get_show_reauth() {
                    w.set_reauth_host(host.as_str().into());
                    w.set_reauth_user(user.as_str().into());
                    w.set_reauth_password("".into());
                    w.set_reauth_error("".into());
                    w.set_reauth_busy(false);
                }
                w.set_reauth_queued(queue.len() as i32 - 1);
                w.set_show_reauth(true);
            }
            None => {
                w.set_show_reauth(false);
                w.set_reauth_busy(false);
                w.set_reauth_password("".into());
                w.set_reauth_error("".into());
            }
        }
    }

    fn drop_from_reauth_queue(&self, host: &str) {
        let was_front = self.reauth_queue.borrow().front().is_some_and(|(h, _)| h == host);
        self.reauth_queue.borrow_mut().retain(|(h, _)| h != host);
        self.sync_reauth(was_front);
    }

    // ---- list ----

    /// Re-run the filter and rebuild the visible rows model.
    fn refilter(&self) {
        let w = self.win();
        let search = w.get_search_text();
        {
            let mut list = self.list.borrow_mut();
            list.apply(&Filter {
                search: search.as_str(),
                min_age_days: w.get_min_age_days() as i64,
                only_selected: w.get_only_selected(),
            });
            w.set_tag_hidden_vcs(list.tag_hidden_vcs.join(", ").into());
            w.set_plain_untagged_vcs(list.plain_terms_untagged_vcs.join(", ").into());
            let rows: Vec<SnapshotRow> =
                list.visible.iter().map(|&i| to_row(&list.entries[i], list.is_selected(i))).collect();
            self.rows.set_vec(rows);
        }
        self.update_counts();
    }

    /// Push selection state of the given visible rows into the model without rebuilding it
    /// (keeps the scroll position).
    fn sync_rows(&self, changed: impl IntoIterator<Item = usize>) {
        let list = self.list.borrow();
        for r in changed {
            if let Some(mut row) = self.rows.row_data(r) {
                let sel = list.is_selected(list.visible[r]);
                if row.selected != sel {
                    row.selected = sel;
                    self.rows.set_row_data(r, row);
                }
            }
        }
        drop(list);
        self.update_counts();
    }

    fn sync_all_rows(&self) {
        let n = self.rows.row_count();
        self.sync_rows(0..n);
    }

    fn update_counts(&self) {
        let w = self.win();
        let list = self.list.borrow();
        w.set_total_count(list.entries.len() as i32);
        w.set_visible_count(list.visible.len() as i32);
        w.set_selected_count(list.selected.len() as i32);
        w.set_selected_visible_count(list.selected_visible_count() as i32);
        w.set_selected_vm_count(list.selected_vm_count() as i32);
        w.set_tag_blocked_selected(list.tag_blocked_selected() as i32);
        w.set_revert_conflict_vms(list.revert_conflict_vms() as i32);
    }

    fn update_jobs_summary(&self) {
        let (mut waiting, mut running, mut ok, mut failed, mut unknown, mut cancelled) = (0, 0, 0, 0, 0, 0);
        for j in self.jobs.iter() {
            match j.state {
                STATE_WAITING => waiting += 1,
                STATE_RUNNING => running += 1,
                STATE_SUCCEEDED => ok += 1,
                STATE_FAILED => failed += 1,
                STATE_UNKNOWN => unknown += 1,
                _ => cancelled += 1,
            }
        }
        let mut parts = vec![format!("{running} running"), format!("{waiting} waiting"), format!("{ok} done")];
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        if unknown > 0 {
            parts.push(format!("{unknown} unknown"));
        }
        if cancelled > 0 {
            parts.push(format!("{cancelled} cancelled"));
        }
        self.win().set_jobs_summary(parts.join(" • ").into());
    }

    // ---- deleting and reverting (both reviewed first) ----

    /// Freeze the current selection and open the review dialog for `mode` (delete or revert).
    fn prepare_confirm(&self, mode: i32) {
        // The buttons are disabled in these states; enforce them here too.
        {
            let list = self.list.borrow();
            if list.tag_blocked_selected() > 0 || (mode == REVIEW_REVERT && list.revert_conflict_vms() > 0) {
                return;
            }
        }
        let review = self.list.borrow().selected_for_review();
        if review.is_empty() {
            return;
        }
        let hidden = review.iter().filter(|(_, h)| *h).count();
        let vms = review.iter().map(|(e, _)| (e.vc.as_str(), e.vm_id.as_str())).collect::<HashSet<_>>().len();
        let vcs = review.iter().map(|(e, _)| e.vc.as_str()).collect::<HashSet<_>>().len();
        let power_off = review.iter().filter(|(e, _)| e.power == POWER_ON && e.snapshot_power != POWER_ON).count();
        let disk_only = review.iter().filter(|(e, _)| e.snapshot_power == POWER_OFF).count();
        let power_off_disk_only =
            review.iter().filter(|(e, _)| e.power == POWER_ON && e.snapshot_power == POWER_OFF).count();
        let rows: Vec<ConfirmRow> = review
            .iter()
            .map(|(e, hidden)| ConfirmRow {
                vc: e.vc.as_str().into(),
                vm: e.vm_name.as_str().into(),
                name: e.name.as_str().into(),
                created: e.created.as_str().into(),
                age_days: e.age_days.min(i32::MAX as i64) as i32,
                is_current: e.is_current,
                hidden: *hidden,
                power: e.power.as_str().into(),
                after: e.snapshot_power.as_str().into(),
            })
            .collect();

        let w = self.win();
        w.set_confirm_mode(mode);
        w.set_confirm_count(review.len() as i32);
        w.set_confirm_vm_count(vms as i32);
        w.set_confirm_vc_count(vcs as i32);
        w.set_confirm_hidden_count(hidden as i32);
        w.set_confirm_power_off_count(power_off as i32);
        w.set_confirm_power_off_disk_only_count(power_off_disk_only as i32);
        w.set_confirm_disk_only_count(disk_only as i32);
        w.set_revert_safety(false);
        w.set_revert_power_on(false);
        w.set_confirm_reviewed(false);
        self.confirm_rows.set_vec(rows);
        *self.pending.borrow_mut() = review.into_iter().map(|(e, _)| e).collect();
        w.set_show_confirm(true);
    }

    fn close_confirm(&self) {
        let w = self.win();
        w.set_show_confirm(false);
        w.set_confirm_reviewed(false);
        self.pending.borrow_mut().clear();
        self.confirm_rows.set_vec(Vec::new());
    }

    /// The review dialog was confirmed: run exactly the frozen list it showed.
    fn start_reviewed(&self) {
        let w = self.win();
        // The button is disabled until the box is ticked; check again here regardless.
        if !w.get_confirm_reviewed() {
            return;
        }
        let mode = w.get_confirm_mode();
        let pending = std::mem::take(&mut *self.pending.borrow_mut());
        self.close_confirm();
        if mode == REVIEW_REVERT {
            self.start_revert(pending, w.get_revert_safety(), w.get_revert_power_on());
            return;
        }
        let consolidate = w.get_consolidate();
        let jobs = pending
            .iter()
            .map(|e| {
                let op = JobOp::Remove { snap_id: e.snap_id.clone(), depth: e.depth, consolidate };
                (e.vc.clone(), e.key.clone(), e.vm_id.clone(), e.vm_name.clone(), e.name.clone(), op)
            })
            .collect();
        self.run_jobs(ACTION_DELETE, jobs);
    }

    /// `power_on`: start the VMs whose snapshot leaves them powered off (disk-only snapshots).
    fn start_revert(&self, pending: Vec<SnapshotEntry>, safety: bool, power_on: bool) {
        // One snapshot per VM was enforced before the review; a frozen list can't change, but
        // never send two reverts for the same VM.
        let mut seen = HashSet::new();
        if !pending.iter().all(|e| seen.insert((e.vc.as_str(), e.vm_id.as_str()))) {
            self.win().set_status_text("Not reverted: a VM had more than one snapshot selected.".into());
            return;
        }
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
        let jobs = pending
            .iter()
            .map(|e| {
                let safety = safety.then(|| SafetySnapshot {
                    name: format!("Before revert {stamp}"),
                    description: format!("State before reverting to \"{}\" (taken by Snapshot Manager).", e.name),
                });
                let power_on = power_on && e.snapshot_power == POWER_OFF;
                let op = JobOp::Revert { snap_id: e.snap_id.clone(), safety, power_on };
                (e.vc.clone(), e.key.clone(), e.vm_id.clone(), e.vm_name.clone(), e.name.clone(), op)
            })
            .collect();
        self.run_jobs(ACTION_REVERT, jobs);
    }

    /// Add the jobs to the progress list and start them as one batch.
    /// Each job is (vc, key, vm_id, vm_name, snapshot name, op).
    fn run_jobs(&self, action: &'static str, jobs: Vec<(String, String, String, String, String, JobOp)>) {
        if jobs.is_empty() {
            return;
        }
        let w = self.win();
        let count = jobs.len();
        let mut specs = Vec::with_capacity(count);
        for (vc, key, vm_id, vm_name, name, op) in jobs {
            let job_id = self.next_job_id.get();
            self.next_job_id.set(job_id + 1);
            self.job_ids.borrow_mut().push(job_id);
            self.jobs.push(JobRow {
                action: action.into(),
                vc: vc.as_str().into(),
                vm: vm_name.into(),
                name: name.into(),
                progress: 0.0,
                indeterminate: false,
                status: "Waiting".into(),
                state: STATE_WAITING,
            });
            specs.push(JobSpec { job_id, vc, key, vm_id, op });
        }
        self.batch_action.set(action);
        let status = match action {
            ACTION_CREATE => format!("Creating {count} snapshot(s)…"),
            ACTION_REVERT => format!("Reverting {count} VM(s)…"),
            _ => format!("Deleting {count} snapshot(s)…"),
        };
        w.set_jobs_running(true);
        w.set_status_text(status.into());
        self.update_jobs_summary();
        self.send(Command::RunJobs { jobs: specs, parallel_per_vc: w.get_parallel_vms().max(1) as usize });
    }

    // ---- creating snapshots ----

    fn open_create(&self) {
        let w = self.win();
        if w.get_create_name().trim().is_empty() {
            w.set_create_name(default_snapshot_name().into());
        }
        w.set_create_error("".into());
        w.set_show_create(true);
        self.refilter_vms();
    }

    fn close_create(&self) {
        let w = self.win();
        w.set_show_create(false);
        w.set_create_error("".into());
    }

    fn refilter_vms(&self) {
        let w = self.win();
        let search = w.get_vm_search();
        {
            let mut vms = self.vms.borrow_mut();
            vms.apply(&Filter { search: search.as_str(), min_age_days: 0, only_selected: w.get_vm_only_selected() });
            w.set_vm_tag_hidden_vcs(vms.tag_hidden_vcs.join(", ").into());
            w.set_vm_plain_untagged_vcs(vms.plain_terms_untagged_vcs.join(", ").into());
            let rows: Vec<VmRow> = vms.visible.iter().map(|&i| to_vm_row(&vms.entries[i], vms.is_selected(i))).collect();
            self.vm_rows.set_vec(rows);
        }
        self.update_vm_counts();
    }

    fn sync_vm_rows(&self, changed: impl IntoIterator<Item = usize>) {
        let vms = self.vms.borrow();
        for r in changed {
            if let Some(mut row) = self.vm_rows.row_data(r) {
                let sel = vms.is_selected(vms.visible[r]);
                if row.selected != sel {
                    row.selected = sel;
                    self.vm_rows.set_row_data(r, row);
                }
            }
        }
        drop(vms);
        self.update_vm_counts();
    }

    /// After a bulk selection change: re-filter if "Selected only" hides rows, else just sync.
    fn vm_selection_changed(&self) {
        if self.win().get_vm_only_selected() {
            self.refilter_vms();
        } else {
            let n = self.vm_rows.row_count();
            self.sync_vm_rows(0..n);
        }
    }

    fn update_vm_counts(&self) {
        let w = self.win();
        let vms = self.vms.borrow();
        w.set_vm_total_count(vms.entries.len() as i32);
        w.set_vm_visible_count(vms.visible.len() as i32);
        w.set_vm_selected_count(vms.selected.len() as i32);
        w.set_vm_selected_visible_count(vms.selected_visible_count() as i32);
        w.set_vm_selected_off_count(vms.selected_entries().filter(|v| v.power != POWER_ON).count() as i32);
        w.set_vm_selected_vc_count(vms.selected_entries().map(|v| v.vc.as_str()).collect::<HashSet<_>>().len() as i32);
        w.set_vm_tag_blocked(vms.tag_blocked_selected() as i32);
    }

    fn start_create(&self) {
        let w = self.win();
        // The button enforces these too; check again here regardless.
        if w.get_jobs_running() || self.vms.borrow().tag_blocked_selected() > 0 {
            return;
        }
        let name = w.get_create_name().trim().to_string();
        if name.is_empty() {
            w.set_create_error("Enter a name for the snapshots.".into());
            return;
        }
        let description = w.get_create_description().trim().to_string();
        let (memory, quiesce) = (w.get_create_memory(), w.get_create_quiesce());
        let mut selected: Vec<VmEntry> = self.vms.borrow().selected_entries().cloned().collect();
        if selected.is_empty() {
            return;
        }
        selected.sort_by(|a, b| a.vc.cmp(&b.vc).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        let jobs = selected
            .into_iter()
            .map(|v| {
                // Memory and quiescing only apply to a running VM; ask for neither otherwise so
                // vCenter doesn't reject (or have to second-guess) the request.
                let on = v.power == POWER_ON;
                let op = JobOp::Create {
                    name: name.clone(),
                    description: description.clone(),
                    memory: memory && on,
                    quiesce: quiesce && !memory && on,
                };
                (v.vc, v.key, v.vm_id, v.name, name.clone(), op)
            })
            .collect();
        self.close_create();
        self.run_jobs(ACTION_CREATE, jobs);
        // Start fresh next time: new default name, nothing selected.
        self.vms.borrow_mut().clear();
        w.set_create_name("".into());
        w.set_create_description("".into());
        w.set_vm_only_selected(false);
    }

    fn update_job(&self, job_id: u64, f: impl FnOnce(&mut JobRow)) {
        let idx = self.job_ids.borrow().iter().position(|&id| id == job_id);
        if let Some(idx) = idx
            && let Some(mut row) = self.jobs.row_data(idx)
        {
            f(&mut row);
            self.jobs.set_row_data(idx, row);
        }
    }

    /// Back to the login page with everything cleared (last vCenter disconnected).
    fn reset_all(&self) {
        let w = self.win();
        self.close_confirm();
        self.close_create();
        self.vms.borrow_mut().reset();
        self.vm_rows.set_vec(Vec::new());
        self.reauth_queue.borrow_mut().clear();
        self.sync_reauth(true);
        w.set_show_add(false);
        w.set_tag_hidden_vcs("".into());
        w.set_plain_untagged_vcs("".into());
        w.set_tag_blocked_selected(0);
        w.set_page(0);
        w.set_jobs_running(false);
        w.set_status_text("".into());
        // Offer the remembered vCenters again for the next sign-in.
        w.set_host(self.settings.borrow().hosts_field().into());
        self.list.borrow_mut().entries.clear();
        self.list.borrow_mut().selected.clear();
        self.rows.set_vec(Vec::new());
        self.jobs.set_vec(Vec::new());
        self.job_ids.borrow_mut().clear();
        self.sync_conn_flags();
        self.update_counts();
    }

    fn handle(&self, ev: UiEvent) {
        let w = self.win();
        match ev {
            UiEvent::Connected { host, insecure } => {
                self.connecting.borrow_mut().remove(&host);
                self.connect_succeeded.borrow_mut().push(host.clone());
                if self.conn_index(&host).is_none() {
                    self.connections.push(ConnectionRow {
                        host: host.as_str().into(),
                        state: CONN_LOADING,
                        expired: false,
                        unverified: insecure,
                        tags_ok: true,
                        count: 0,
                        message: "".into(),
                    });
                }
                self.sync_conn_flags();
                w.set_page(1);
                self.finish_connect_if_done();
            }
            UiEvent::ConnectFailed { host, message } => {
                self.connecting.borrow_mut().remove(&host);
                self.connect_errors.borrow_mut().push((host, message));
                self.finish_connect_if_done();
            }
            UiEvent::ReauthRequired { host, user } => {
                {
                    let mut q = self.reauth_queue.borrow_mut();
                    if !q.iter().any(|(h, _)| *h == host) {
                        q.push_back((host.clone(), user));
                    }
                }
                self.update_conn(&host, |c| c.expired = true);
                w.set_status_text(format!("{host}: session expired, sign in again to continue").into());
                self.sync_reauth(false);
            }
            UiEvent::ReauthFailed { host, message } => {
                if self.reauth_queue.borrow().front().is_some_and(|(h, _)| *h == host) {
                    w.set_reauth_busy(false);
                    w.set_reauth_error(message.into());
                }
            }
            UiEvent::Reauthenticated { host } => {
                self.update_conn(&host, |c| c.expired = false);
                w.set_status_text(format!("{host}: signed in again; continuing").into());
                self.drop_from_reauth_queue(&host);
            }
            UiEvent::Loading { host } => {
                self.update_conn(&host, |c| c.state = CONN_LOADING);
                w.set_status_text(format!("{host}: loading snapshots…").into());
            }
            UiEvent::Snapshots { host, list, vms: vm_list, tag_warning } => {
                if self.conn_index(&host).is_none() {
                    return; // disconnected meanwhile
                }
                let vms = list.iter().map(|e| e.vm_id.as_str()).collect::<HashSet<_>>().len();
                let mut status = format!("{host}: loaded {} snapshot(s) on {} VM(s)", list.len(), vms);
                if let Some(warn) = &tag_warning {
                    status = format!("{status} • {warn}");
                }
                let count = list.len() as i32;
                self.update_conn(&host, |c| {
                    c.state = CONN_READY;
                    c.count = count;
                    c.tags_ok = tag_warning.is_none();
                    c.message = tag_warning.clone().unwrap_or_default().into();
                });
                w.set_status_text(status.into());
                self.list.borrow_mut().set_entries_for(&host, list);
                self.refilter();
                self.vms.borrow_mut().set_entries_for(&host, vm_list);
                if w.get_show_create() {
                    self.refilter_vms();
                }
            }
            UiEvent::LoadFailed { host, message } => {
                self.update_conn(&host, |c| {
                    c.state = CONN_FAILED;
                    c.message = message.as_str().into();
                });
                w.set_status_text(format!("{host}: {message}").into());
            }
            UiEvent::Disconnected { host } => {
                let Some(i) = self.conn_index(&host) else { return };
                self.connections.remove(i);
                self.drop_from_reauth_queue(&host);
                if self.pending.borrow().iter().any(|e| e.vc == host) {
                    self.close_confirm();
                }
                if self.connections.row_count() == 0 {
                    self.reset_all();
                    return;
                }
                self.list.borrow_mut().remove_vcenter(&host);
                self.vms.borrow_mut().remove_vcenter(&host);
                self.sync_conn_flags();
                w.set_status_text(format!("Disconnected from {host}").into());
                self.refilter();
                if w.get_show_create() {
                    self.refilter_vms();
                }
            }
            UiEvent::Job { job_id, key, update } => {
                let mut removed = false;
                self.update_job(job_id, |row| match update {
                    JobUpdate::Started => {
                        row.state = STATE_RUNNING;
                        row.indeterminate = true;
                        row.status = "Starting…".into();
                    }
                    JobUpdate::Progress { percent, status } => {
                        row.state = STATE_RUNNING;
                        match percent {
                            Some(p) if p > 0 => {
                                row.indeterminate = false;
                                row.progress = (p.clamp(0, 100) as f32) / 100.0;
                            }
                            _ => row.indeterminate = true,
                        }
                        row.status = status.into();
                    }
                    JobUpdate::Succeeded => {
                        row.state = STATE_SUCCEEDED;
                        row.indeterminate = false;
                        row.progress = 1.0;
                        removed = row.action == ACTION_DELETE;
                        row.status = match row.action.as_str() {
                            ACTION_DELETE => "Deleted",
                            ACTION_REVERT => "Reverted",
                            _ => "Created",
                        }
                        .into();
                    }
                    JobUpdate::Failed(msg) => {
                        row.state = STATE_FAILED;
                        row.indeterminate = false;
                        row.status = SharedString::from(msg);
                    }
                    JobUpdate::Unknown(msg) => {
                        row.state = STATE_UNKNOWN;
                        row.indeterminate = false;
                        row.status = SharedString::from(msg);
                    }
                    JobUpdate::Cancelled => {
                        row.state = STATE_CANCELLED;
                        row.indeterminate = false;
                        row.status = "Cancelled".into();
                    }
                });
                if removed {
                    // Drop it from the table immediately so the list reflects reality. (New
                    // snapshots appear with the refresh at the end of the batch.)
                    self.list.borrow_mut().remove_key(&key);
                    self.refilter();
                }
                self.update_jobs_summary();
            }
            UiEvent::BatchFinished { succeeded, failed, unknown, cancelled } => {
                w.set_jobs_running(false);
                let done = match self.batch_action.get() {
                    ACTION_CREATE => "created",
                    ACTION_REVERT => "reverted",
                    _ => "deleted",
                };
                let mut msg = format!("Finished: {succeeded} {done}");
                if failed > 0 {
                    msg += &format!(", {failed} failed");
                }
                if unknown > 0 {
                    msg += &format!(", {unknown} unknown (see refreshed list)");
                }
                if cancelled > 0 {
                    msg += &format!(", {cancelled} cancelled");
                }
                w.set_status_text(msg.into());
                self.update_jobs_summary();
                // Re-read the inventory: removing a snapshot re-parents its children, and new
                // snapshots need to be listed.
                self.send(Command::Refresh { host: None });
            }
        }
    }
}

/// e.g. `0.1.1-8c3564f` (`-dirty` appended when built with uncommitted changes).
const BUILD_ID: &str = concat!(env!("CARGO_PKG_VERSION"), "-", env!("GIT_HASH"));

/// The snapshot table's resizable columns, by the names used in the settings file.
fn column_widths(w: &AppWindow) -> [(&'static str, f32); 7] {
    [
        ("vcenter", w.get_col_vc()),
        ("vm", w.get_col_vm()),
        ("snapshot", w.get_col_snap()),
        ("created", w.get_col_created()),
        ("age", w.get_col_age()),
        ("power", w.get_col_power()),
        ("tags", w.get_col_tags()),
    ]
}

/// Restore remembered column widths; columns with no saved width keep their defaults.
fn apply_column_widths(w: &AppWindow, s: &settings::Settings) {
    for (name, &px) in &s.columns {
        let px = px as f32;
        match name.as_str() {
            "vcenter" => w.set_col_vc(px),
            "vm" => w.set_col_vm(px),
            "snapshot" => w.set_col_snap(px),
            "created" => w.set_col_created(px),
            "age" => w.set_col_age(px),
            "power" => w.set_col_power(px),
            "tags" => w.set_col_tags(px),
            _ => {} // unknown (e.g. from a newer version): kept in the file, ignored here
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Used by build-debug.ps1 to name the copied executable.
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{BUILD_ID}");
        return Ok(());
    }

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    // Force the CPU software renderer: VMware guests often have no (usable) 3D acceleration.
    // Only this renderer is compiled in (see Cargo.toml), but be explicit anyway.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()?;

    let window = AppWindow::new()?;
    // Show which build this is in debug builds; release builds keep the plain title.
    if cfg!(debug_assertions) {
        window.set_title_suffix(format!(" — {BUILD_ID} (debug)").into());
    }
    let (cmd, worker) = vcenter::spawn_worker(post);

    let rows = Rc::new(VecModel::<SnapshotRow>::default());
    let jobs = Rc::new(VecModel::<JobRow>::default());
    let confirm_rows = Rc::new(VecModel::<ConfirmRow>::default());
    let connections = Rc::new(VecModel::<ConnectionRow>::default());
    window.set_rows(ModelRc::from(rows.clone()));
    window.set_jobs(ModelRc::from(jobs.clone()));
    window.set_confirm_rows(ModelRc::from(confirm_rows.clone()));
    window.set_connections(ModelRc::from(connections.clone()));
    let vm_rows = Rc::new(VecModel::<VmRow>::default());
    window.set_vm_rows(ModelRc::from(vm_rows.clone()));

    // Pre-fill the remembered vCenters; VCENTER_HOST still overrides them when set.
    let settings = settings::Settings::load();
    window.set_host(settings.hosts_field().into());
    apply_column_widths(&window, &settings);
    if let Ok(h) = std::env::var("VCENTER_HOST") {
        window.set_host(h.into());
    }
    if let Ok(u) = std::env::var("VCENTER_USER") {
        window.set_username(u.into());
    }

    let app = Rc::new(App {
        window: window.as_weak(),
        cmd: cmd.clone(),
        list: RefCell::new(Selection::new()),
        rows,
        jobs,
        job_ids: RefCell::new(Vec::new()),
        next_job_id: Cell::new(1),
        pending: RefCell::new(Vec::new()),
        confirm_rows,
        connections,
        connecting: RefCell::new(HashSet::new()),
        connect_errors: RefCell::new(Vec::new()),
        connect_batch: RefCell::new(Vec::new()),
        connect_succeeded: RefCell::new(Vec::new()),
        connect_replaces: Cell::new(false),
        settings: RefCell::new(settings),
        reauth_queue: RefCell::new(VecDeque::new()),
        vms: RefCell::new(Selection::new()),
        vm_rows,
        batch_action: Cell::new(ACTION_DELETE),
    });
    UI.with(|u| *u.borrow_mut() = Some(app.clone()));

    // Wire up callbacks. Each closure holds a Weak to avoid a reference cycle with the window.
    macro_rules! on {
        ($setter:ident, |$a:ident $(, $arg:ident)*| $body:expr) => {{
            let weak = Rc::downgrade(&app);
            window.$setter(move |$($arg),*| {
                if let Some($a) = weak.upgrade() {
                    $body
                }
            });
        }};
    }

    on!(on_connect, |a| {
        let w = a.win();
        let hosts = parse_hosts(&w.get_host());
        if hosts.is_empty() {
            return;
        }
        w.set_connecting(true);
        w.set_login_error("".into());
        a.connect_errors.borrow_mut().clear();
        a.connect_succeeded.borrow_mut().clear();
        *a.connect_batch.borrow_mut() = hosts.clone();
        a.connect_replaces.set(w.get_page() == 0);
        *a.connecting.borrow_mut() = hosts.iter().cloned().collect();
        let (user, password, insecure) = (w.get_username().to_string(), w.get_password().to_string(), w.get_insecure());
        for host in hosts {
            a.send(Command::Connect { host, user: user.clone(), password: password.clone(), insecure });
        }
    });
    on!(on_add_vcenter, |a| {
        let w = a.win();
        w.set_host("".into());
        w.set_password("".into());
        w.set_login_error("".into());
        w.set_show_add(true);
    });
    on!(on_cancel_add, |a| {
        let w = a.win();
        w.set_show_add(false);
        w.set_password("".into());
        w.set_login_error("".into());
    });
    on!(on_reauth, |a| {
        let w = a.win();
        let password = w.get_reauth_password().to_string();
        // Don't keep the password in the UI any longer than needed; retype it on failure.
        w.set_reauth_password("".into());
        w.set_reauth_busy(true);
        w.set_reauth_error("".into());
        a.send(Command::Reauth {
            host: w.get_reauth_host().to_string(),
            user: w.get_reauth_user().to_string(),
            password,
        });
    });
    on!(on_reauth_disconnect, |a| a.send(Command::Disconnect { host: a.win().get_reauth_host().to_string() }));
    on!(on_disconnect_host, |a, host| a.send(Command::Disconnect { host: host.to_string() }));
    on!(on_refresh_host, |a, host| a.send(Command::Refresh { host: Some(host.to_string()) }));
    on!(on_disconnect_all, |a| a.send(Command::DisconnectAll));
    on!(on_refresh, |a| a.send(Command::Refresh { host: None }));
    on!(on_filter_changed, |a| a.refilter());
    on!(on_sort_by, |a, col| {
        a.list.borrow_mut().toggle_sort(col);
        let l = a.list.borrow();
        let w = a.win();
        w.set_sort_column(l.sort_column);
        w.set_sort_ascending(l.sort_ascending);
        drop(l);
        a.refilter();
    });
    on!(on_columns_resized, |a| a.remember_columns());
    on!(on_row_clicked, |a, row, shift| {
        let changed = a.list.borrow_mut().click(row as usize, shift);
        a.sync_rows(changed);
    });
    on!(on_select_visible, |a| {
        a.list.borrow_mut().select_visible();
        a.sync_all_rows();
    });
    on!(on_deselect_visible, |a| {
        a.list.borrow_mut().deselect_visible();
        if a.win().get_only_selected() { a.refilter() } else { a.sync_all_rows() }
    });
    on!(on_invert_visible, |a| {
        a.list.borrow_mut().invert_visible();
        if a.win().get_only_selected() { a.refilter() } else { a.sync_all_rows() }
    });
    on!(on_clear_selection, |a| {
        a.list.borrow_mut().clear();
        if a.win().get_only_selected() { a.refilter() } else { a.sync_all_rows() }
    });
    on!(on_request_delete, |a| a.prepare_confirm(REVIEW_DELETE));
    on!(on_request_revert, |a| a.prepare_confirm(REVIEW_REVERT));
    on!(on_confirm_review, |a| a.start_reviewed());
    on!(on_cancel_review, |a| a.close_confirm());
    on!(on_open_create, |a| a.open_create());
    on!(on_cancel_create, |a| a.close_create());
    on!(on_confirm_create, |a| a.start_create());
    on!(on_vm_filter_changed, |a| a.refilter_vms());
    on!(on_vm_row_clicked, |a, row, shift| {
        let changed = a.vms.borrow_mut().click(row as usize, shift);
        a.sync_vm_rows(changed);
    });
    on!(on_vm_sort_by, |a, col| {
        a.vms.borrow_mut().toggle_sort(col);
        let (c, asc) = {
            let v = a.vms.borrow();
            (v.sort_column, v.sort_ascending)
        };
        let w = a.win();
        w.set_vm_sort_column(c);
        w.set_vm_sort_ascending(asc);
        a.refilter_vms();
    });
    on!(on_vm_select_visible, |a| {
        a.vms.borrow_mut().select_visible();
        a.vm_selection_changed();
    });
    on!(on_vm_deselect_visible, |a| {
        a.vms.borrow_mut().deselect_visible();
        a.vm_selection_changed();
    });
    on!(on_vm_clear_selection, |a| {
        a.vms.borrow_mut().clear();
        a.vm_selection_changed();
    });
    on!(on_cancel_pending, |a| {
        a.send(Command::CancelPending);
        a.win().set_status_text("Cancelling waiting snapshot tasks (running ones will finish)…".into());
    });
    on!(on_clear_finished, |a| {
        let mut ids = a.job_ids.borrow_mut();
        let mut keep_rows = Vec::new();
        let mut keep_ids = Vec::new();
        for (row, id) in a.jobs.iter().zip(ids.iter()) {
            if row.state == STATE_WAITING || row.state == STATE_RUNNING {
                keep_rows.push(row);
                keep_ids.push(*id);
            }
        }
        *ids = keep_ids;
        drop(ids);
        a.jobs.set_vec(keep_rows);
        a.update_jobs_summary();
    });

    window.run()?;

    UI.with(|u| u.borrow_mut().take());
    let _ = cmd.send(Command::Shutdown);
    let _ = worker.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_hosts;

    #[test]
    fn parses_host_list() {
        assert_eq!(
            parse_hosts(" VC1.example.com, https://vc2.example.com/ui ;vc1.example.com\nvc3 "),
            ["vc1.example.com", "vc2.example.com", "vc3"]
        );
        assert!(parse_hosts(" , ").is_empty());
    }
}
