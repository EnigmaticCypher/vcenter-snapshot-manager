// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod selection;
mod tags;
mod vcenter;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc::UnboundedSender;

use selection::{Filter, Selection};
use vcenter::{Command, JobSpec, JobUpdate, SnapshotEntry, UiEvent};

slint::include_modules!();

const STATE_WAITING: i32 = 0;
const STATE_RUNNING: i32 = 1;
const STATE_SUCCEEDED: i32 = 2;
const STATE_FAILED: i32 = 3;
const STATE_CANCELLED: i32 = 4;
const STATE_UNKNOWN: i32 = 5;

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
}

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
        id: e.snap_id.as_str().into(),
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

impl App {
    fn win(&self) -> AppWindow {
        self.window.upgrade().expect("window gone")
    }

    fn send(&self, c: Command) {
        let _ = self.cmd.send(c);
    }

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
                tags_available: !w.get_tags_unavailable(),
            });
            w.set_tag_filter_blocked(list.tag_filter_blocked);
            w.set_plain_terms_without_tags(list.plain_terms_without_tags);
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

    /// Freeze the current selection and open the review dialog.
    fn prepare_confirm(&self) {
        // The button is disabled in this state; enforce it here too.
        if self.list.borrow().tag_filter_blocked {
            return;
        }
        let review = self.list.borrow().selected_for_review();
        if review.is_empty() {
            return;
        }
        let hidden = review.iter().filter(|(_, h)| *h).count();
        let vms = review.iter().map(|(e, _)| e.vm_id.as_str()).collect::<std::collections::HashSet<_>>().len();
        let rows: Vec<ConfirmRow> = review
            .iter()
            .map(|(e, hidden)| ConfirmRow {
                vm: e.vm_name.as_str().into(),
                name: e.name.as_str().into(),
                created: e.created.as_str().into(),
                age_days: e.age_days.min(i32::MAX as i64) as i32,
                is_current: e.is_current,
                hidden: *hidden,
            })
            .collect();

        let w = self.win();
        w.set_confirm_count(review.len() as i32);
        w.set_confirm_vm_count(vms as i32);
        w.set_confirm_hidden_count(hidden as i32);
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

    fn start_delete(&self) {
        let w = self.win();
        // The button is disabled until the box is ticked; check again here regardless.
        if !w.get_confirm_reviewed() {
            return;
        }
        let pending = std::mem::take(&mut *self.pending.borrow_mut());
        self.close_confirm();
        let mut specs = Vec::new();
        let mut new_rows = Vec::new();
        for e in &pending {
            let job_id = self.next_job_id.get();
            self.next_job_id.set(job_id + 1);
            specs.push(JobSpec { job_id, vm_id: e.vm_id.clone(), snap_id: e.snap_id.clone(), depth: e.depth });
            new_rows.push((
                job_id,
                JobRow {
                    vm: e.vm_name.as_str().into(),
                    name: e.name.as_str().into(),
                    progress: 0.0,
                    indeterminate: false,
                    status: "Waiting".into(),
                    state: STATE_WAITING,
                },
            ));
        }
        if specs.is_empty() {
            return;
        }
        {
            let mut ids = self.job_ids.borrow_mut();
            for (id, row) in new_rows {
                ids.push(id);
                self.jobs.push(row);
            }
        }
        w.set_deleting(true);
        w.set_status_text(format!("Deleting {} snapshot(s)…", specs.len()).into());
        self.update_jobs_summary();
        self.send(Command::Delete {
            jobs: specs,
            consolidate: w.get_consolidate(),
            parallel: w.get_parallel_vms().max(1) as usize,
        });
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

    fn handle(&self, ev: UiEvent) {
        let w = self.win();
        match ev {
            UiEvent::Connected { host, insecure } => {
                w.set_connecting(false);
                w.set_login_error("".into());
                w.set_password("".into());
                w.set_connected_to(host.into());
                w.set_connection_unverified(insecure);
                w.set_page(1);
            }
            UiEvent::ConnectFailed(msg) => {
                w.set_connecting(false);
                w.set_login_error(msg.into());
            }
            UiEvent::ReauthRequired { user } => {
                w.set_reauth_user(user.into());
                w.set_reauth_password("".into());
                w.set_reauth_error("".into());
                w.set_reauth_busy(false);
                w.set_show_reauth(true);
                w.set_status_text("vCenter session expired: sign in again to continue".into());
            }
            UiEvent::ReauthFailed(msg) => {
                w.set_reauth_busy(false);
                w.set_reauth_error(msg.into());
            }
            UiEvent::Reauthenticated => {
                w.set_reauth_busy(false);
                w.set_show_reauth(false);
                w.set_reauth_error("".into());
                w.set_status_text("Signed in again; continuing".into());
            }
            UiEvent::Loading => {
                w.set_loading(true);
                w.set_status_text("Loading snapshots…".into());
            }
            UiEvent::Snapshots { list, tag_warning } => {
                w.set_loading(false);
                let vms = list.iter().map(|e| e.vm_id.as_str()).collect::<std::collections::HashSet<_>>().len();
                let mut status = format!("Loaded {} snapshot(s) on {} VM(s)", list.len(), vms);
                if let Some(warn) = &tag_warning {
                    status = format!("{status} • {warn}");
                }
                w.set_status_text(status.into());
                w.set_tags_unavailable(tag_warning.is_some());
                self.list.borrow_mut().set_entries(list);
                self.refilter();
            }
            UiEvent::LoadFailed(msg) => {
                w.set_loading(false);
                w.set_status_text(msg.into());
            }
            UiEvent::Disconnected => {
                self.close_confirm();
                w.set_show_reauth(false);
                w.set_reauth_busy(false);
                w.set_reauth_password("".into());
                w.set_reauth_error("".into());
                w.set_connection_unverified(false);
                w.set_tags_unavailable(false);
                w.set_tag_filter_blocked(false);
                w.set_plain_terms_without_tags(false);
                w.set_page(0);
                w.set_loading(false);
                w.set_deleting(false);
                w.set_connected_to("".into());
                self.list.borrow_mut().set_entries(Vec::new());
                self.rows.set_vec(Vec::new());
                self.jobs.set_vec(Vec::new());
                self.job_ids.borrow_mut().clear();
                self.update_counts();
            }
            UiEvent::Job { job_id, snap_id, update } => {
                let succeeded = matches!(update, JobUpdate::Succeeded);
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
                        row.status = "Deleted".into();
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
                if succeeded {
                    // Drop it from the table immediately so the list reflects reality.
                    self.list.borrow_mut().remove_snapshot(&snap_id);
                    self.refilter();
                }
                self.update_jobs_summary();
            }
            UiEvent::BatchFinished { succeeded, failed, unknown, cancelled } => {
                w.set_deleting(false);
                let mut msg = format!("Finished: {succeeded} deleted");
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
                // Re-read the inventory: removing a snapshot re-parents its children.
                self.send(Command::Refresh);
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    // Force the CPU software renderer: VMware guests often have no (usable) 3D acceleration.
    // Only this renderer is compiled in (see Cargo.toml), but be explicit anyway.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()?;

    let window = AppWindow::new()?;
    let (cmd, worker) = vcenter::spawn_worker(post);

    let rows = Rc::new(VecModel::<SnapshotRow>::default());
    let jobs = Rc::new(VecModel::<JobRow>::default());
    let confirm_rows = Rc::new(VecModel::<ConfirmRow>::default());
    window.set_rows(ModelRc::from(rows.clone()));
    window.set_jobs(ModelRc::from(jobs.clone()));
    window.set_confirm_rows(ModelRc::from(confirm_rows.clone()));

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
        w.set_connecting(true);
        w.set_login_error("".into());
        a.send(Command::Connect {
            host: w.get_host().to_string(),
            user: w.get_username().to_string(),
            password: w.get_password().to_string(),
            insecure: w.get_insecure(),
        });
    });
    on!(on_reauth, |a| {
        let w = a.win();
        let password = w.get_reauth_password().to_string();
        // Don't keep the password in the UI any longer than needed; retype it on failure.
        w.set_reauth_password("".into());
        w.set_reauth_busy(true);
        w.set_reauth_error("".into());
        a.send(Command::Reauth { user: w.get_reauth_user().to_string(), password });
    });
    on!(on_reauth_disconnect, |a| a.send(Command::Disconnect));
    on!(on_disconnect, |a| a.send(Command::Disconnect));
    on!(on_refresh, |a| a.send(Command::Refresh));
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
    on!(on_request_delete, |a| a.prepare_confirm());
    on!(on_confirm_delete, |a| a.start_delete());
    on!(on_cancel_delete, |a| a.close_confirm());
    on!(on_cancel_pending, |a| {
        a.send(Command::CancelPending);
        a.win().set_status_text("Cancelling waiting deletions (running ones will finish)…".into());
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
