//! Search, sort and multi-selection over a list of items from one or more vCenters. Pure logic,
//! no UI types.
//!
//! The same logic drives the snapshot table ([`SnapshotEntry`]) and the VM picker used when
//! creating snapshots ([`VmEntry`]). Entries from several vCenters live side by side, and
//! everything is keyed by [`Item::key`] (vCenter + managed object id), never by the bare id,
//! which is only unique within one vCenter.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::vcenter::{SnapshotEntry, VmEntry};

/// Something the list can search, sort and select.
pub trait Item: Clone {
    /// Unique across vCenters.
    fn key(&self) -> &str;
    fn vc(&self) -> &str;
    /// The VM this item belongs to, as (vCenter, VM id).
    fn vm(&self) -> (&str, &str);
    /// Lower-cased text matched by plain search terms (includes the tag keys).
    fn haystack(&self) -> &str;
    /// Lower-cased `category/name` of each tag, matched by `tag:` terms.
    fn tag_keys(&self) -> &[String];
    /// False when the item's vCenter could not supply tags.
    fn tags_loaded(&self) -> bool;
    /// For the "older than" filter; items without an age always pass it.
    fn age_days(&self) -> Option<i64> {
        None
    }
    /// Order by the given sort column.
    fn compare(&self, other: &Self, column: i32) -> Ordering;
}

fn lower_cmp(a: &str, b: &str) -> Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
}

impl Item for SnapshotEntry {
    fn key(&self) -> &str {
        &self.key
    }
    fn vc(&self) -> &str {
        &self.vc
    }
    fn vm(&self) -> (&str, &str) {
        (&self.vc, &self.vm_id)
    }
    fn haystack(&self) -> &str {
        &self.haystack
    }
    fn tag_keys(&self) -> &[String] {
        &self.tag_keys
    }
    fn tags_loaded(&self) -> bool {
        self.tags_loaded
    }
    fn age_days(&self) -> Option<i64> {
        Some(self.age_days)
    }
    fn compare(&self, b: &Self, column: i32) -> Ordering {
        match column {
            0 => lower_cmp(&self.vm_name, &b.vm_name),
            1 => lower_cmp(&self.name, &b.name),
            2 => self.created_ts.cmp(&b.created_ts),
            // "Age" ascending = newest first, the inverse of "Created".
            3 => b.created_ts.cmp(&self.created_ts),
            4 => self.power.cmp(&b.power),
            6 => self.tag_keys.cmp(&b.tag_keys),
            7 => self.vc.cmp(&b.vc).then_with(|| lower_cmp(&self.vm_name, &b.vm_name)),
            _ => lower_cmp(&self.description, &b.description),
        }
    }
}

impl Item for VmEntry {
    fn key(&self) -> &str {
        &self.key
    }
    fn vc(&self) -> &str {
        &self.vc
    }
    fn vm(&self) -> (&str, &str) {
        (&self.vc, &self.vm_id)
    }
    fn haystack(&self) -> &str {
        &self.haystack
    }
    fn tag_keys(&self) -> &[String] {
        &self.tag_keys
    }
    fn tags_loaded(&self) -> bool {
        self.tags_loaded
    }
    /// Columns: 0 name, 4 power, 6 tags, 7 vCenter, 8 snapshot count.
    fn compare(&self, b: &Self, column: i32) -> Ordering {
        let by_name = || lower_cmp(&self.name, &b.name).then_with(|| self.vm_id.cmp(&b.vm_id));
        match column {
            4 => self.power.cmp(&b.power).then_with(by_name),
            6 => self.tag_keys.cmp(&b.tag_keys).then_with(by_name),
            7 => self.vc.cmp(&b.vc).then_with(by_name),
            8 => self.snapshot_count.cmp(&b.snapshot_count).then_with(by_name),
            _ => by_name(),
        }
    }
}

pub struct Selection<T: Item = SnapshotEntry> {
    pub entries: Vec<T>,
    /// Selected keys. Kept independently of the filter so selection survives searching.
    pub selected: HashSet<String>,
    /// Indices into `entries` that are currently visible, in display order.
    pub visible: Vec<usize>,
    /// Visible-row index of the last plain click, for Shift+click range selection.
    pub anchor: Option<usize>,
    pub sort_column: i32,
    pub sort_ascending: bool,
    /// Set by `apply`: the search has `tag:` terms. Entries whose vCenter could not supply tags
    /// can't be evaluated against them, so they are hidden (fail closed).
    tag_terms_active: bool,
    /// Set by `apply`: vCenters whose entries are hidden because the search has `tag:` terms
    /// but their tags are unavailable.
    pub tag_hidden_vcs: Vec<String>,
    /// Set by `apply`: vCenters without tags while the search has plain terms, so those terms
    /// can't match tags there (they still match names and descriptions).
    pub plain_terms_untagged_vcs: Vec<String>,
}

impl<T: Item> Default for Selection<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            selected: HashSet::new(),
            visible: Vec::new(),
            anchor: None,
            sort_column: 0,
            sort_ascending: true,
            tag_terms_active: false,
            tag_hidden_vcs: Vec::new(),
            plain_terms_untagged_vcs: Vec::new(),
        }
    }
}

/// One search term (already lower-cased).
enum Term {
    /// Substring of the item's search text (names, description, power state, tags).
    Text(String),
    /// `tag:x`: substring of a tag's `category/name`. A bare `tag:` matches any tagged VM.
    Tag(String),
    /// `vc:x`: substring of the vCenter host name.
    Vc(String),
}

impl Term {
    fn matches(&self, e: &impl Item) -> bool {
        match self {
            Term::Text(t) => e.haystack().contains(t.as_str()),
            Term::Tag(t) if t.is_empty() => !e.tag_keys().is_empty(),
            Term::Tag(t) => e.tag_keys().iter().any(|k| k.contains(t.as_str())),
            Term::Vc(t) => e.vc().contains(t.as_str()),
        }
    }
}

/// Split on whitespace, except inside double quotes (which are removed), so
/// `tag:"lab linux" -"pre patch"` gives `tag:lab linux` and `-pre patch`.
fn tokenize(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in input.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

pub struct Filter<'a> {
    pub search: &'a str,
    pub min_age_days: i64,
    pub only_selected: bool,
}

impl<T: Item> Selection<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the entries of one vCenter (after a refresh), dropping selections for its
    /// entries that vanished. Other vCenters' entries and selections are untouched.
    pub fn set_entries_for(&mut self, vc: &str, entries: Vec<T>) {
        debug_assert!(entries.iter().all(|e| e.vc() == vc));
        let keys: HashSet<&str> = entries.iter().map(|e| e.key()).collect();
        let old_keys: HashSet<String> =
            self.entries.iter().filter(|e| e.vc() == vc).map(|e| e.key().to_string()).collect();
        self.selected.retain(|k| !old_keys.contains(k) || keys.contains(k.as_str()));
        self.entries.retain(|e| e.vc() != vc);
        self.entries.extend(entries);
        self.anchor = None;
    }

    /// Forget a disconnected vCenter's entries and selections.
    pub fn remove_vcenter(&mut self, vc: &str) {
        let gone: HashSet<String> =
            self.entries.iter().filter(|e| e.vc() == vc).map(|e| e.key().to_string()).collect();
        self.selected.retain(|k| !gone.contains(k));
        self.entries.retain(|e| e.vc() != vc);
        self.anchor = None;
    }

    /// Forget everything (last vCenter disconnected).
    pub fn reset(&mut self) {
        self.entries.clear();
        self.selected.clear();
        self.visible.clear();
        self.anchor = None;
    }

    pub fn remove_key(&mut self, key: &str) {
        self.entries.retain(|e| e.key() != key);
        self.selected.remove(key);
        self.anchor = None;
    }

    pub fn apply(&mut self, f: &Filter) {
        let mut include: Vec<Term> = Vec::new();
        let mut exclude: Vec<Term> = Vec::new();
        for token in tokenize(f.search) {
            let token = token.to_lowercase();
            let (negated, body) = match token.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, token.as_str()),
            };
            let term = if let Some(tag) = body.strip_prefix("tag:") {
                Term::Tag(tag.to_string())
            } else if let Some(vc) = body.strip_prefix("vc:") {
                Term::Vc(vc.to_string())
            } else if body.is_empty() {
                continue;
            } else {
                Term::Text(body.to_string())
            };
            if negated { exclude.push(term) } else { include.push(term) }
        }

        let has_tag_terms = include.iter().chain(&exclude).any(|t| matches!(t, Term::Tag(_)));
        let has_plain_terms = include.iter().chain(&exclude).any(|t| matches!(t, Term::Text(_)));
        self.tag_terms_active = has_tag_terms;
        let untagged: BTreeSet<&str> = self.entries.iter().filter(|e| !e.tags_loaded()).map(|e| e.vc()).collect();
        self.tag_hidden_vcs =
            if has_tag_terms { untagged.iter().map(|s| s.to_string()).collect() } else { Vec::new() };
        self.plain_terms_untagged_vcs =
            if has_plain_terms { untagged.iter().map(|s| s.to_string()).collect() } else { Vec::new() };

        self.visible = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                // Without tag data, `tag:x` would match nothing and `-tag:x` would exclude
                // nothing; either way the result would not be what the user asked for.
                !(has_tag_terms && !e.tags_loaded())
                    && include.iter().all(|t| t.matches(*e))
                    && !exclude.iter().any(|t| t.matches(*e))
                    && e.age_days().is_none_or(|age| age >= f.min_age_days)
                    && (!f.only_selected || self.selected.contains(e.key()))
            })
            .map(|(i, _)| i)
            .collect();

        self.sort_visible();
        self.anchor = None;
    }

    /// Selected entries that the current `tag:` terms can't be evaluated against (their vCenter
    /// has no tags). While non-zero, acting on the selection must be blocked: we can't tell
    /// whether the user's tag filter was meant to exclude them.
    pub fn tag_blocked_selected(&self) -> usize {
        if !self.tag_terms_active {
            return 0;
        }
        self.selected_entries().filter(|e| !e.tags_loaded()).count()
    }

    /// Clicking the active column flips direction; a new column starts ascending.
    pub fn toggle_sort(&mut self, column: i32) {
        if self.sort_column == column {
            self.sort_ascending = !self.sort_ascending;
        } else {
            self.sort_column = column;
            self.sort_ascending = true;
        }
    }

    fn sort_visible(&mut self) {
        let entries = &self.entries;
        let (asc, col) = (self.sort_ascending, self.sort_column);
        // Stable sort on top of load order, so snapshots of a VM keep their tree order when
        // sorting by VM.
        self.visible.sort_by(|&a, &b| {
            let ord = entries[a].compare(&entries[b], col);
            if asc { ord } else { ord.reverse() }
        });
    }

    pub fn is_selected(&self, entry_idx: usize) -> bool {
        self.selected.contains(self.entries[entry_idx].key())
    }

    /// Handle a click on visible row `row`. Returns the visible rows whose state changed.
    pub fn click(&mut self, row: usize, shift: bool) -> Vec<usize> {
        if row >= self.visible.len() {
            return vec![];
        }
        match (shift, self.anchor) {
            (true, Some(anchor)) if anchor < self.visible.len() => {
                // Range takes the anchor row's state (select or deselect), like a file manager.
                let target = self.is_selected(self.visible[anchor]);
                let (lo, hi) = (anchor.min(row), anchor.max(row));
                (lo..=hi).filter(|&r| self.set_row(r, target)).collect()
            }
            _ => {
                let target = !self.is_selected(self.visible[row]);
                self.set_row(row, target);
                self.anchor = Some(row);
                vec![row]
            }
        }
    }

    /// Returns true if the row's state changed.
    fn set_row(&mut self, row: usize, selected: bool) -> bool {
        let key = self.entries[self.visible[row]].key();
        if selected { self.selected.insert(key.to_string()) } else { self.selected.remove(key) }
    }

    pub fn select_visible(&mut self) {
        for r in 0..self.visible.len() {
            self.set_row(r, true);
        }
    }

    pub fn deselect_visible(&mut self) {
        for r in 0..self.visible.len() {
            self.set_row(r, false);
        }
    }

    pub fn invert_visible(&mut self) {
        for r in 0..self.visible.len() {
            let s = self.is_selected(self.visible[r]);
            self.set_row(r, !s);
        }
    }

    pub fn clear(&mut self) {
        self.selected.clear();
    }

    pub fn selected_entries(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().filter(|e| self.selected.contains(e.key()))
    }

    /// VMs are identified by (vCenter, VM id): `vm-12` on two vCenters is two VMs.
    pub fn selected_vm_count(&self) -> usize {
        self.selected_entries().map(|e| e.vm()).collect::<HashSet<_>>().len()
    }

    pub fn selected_visible_count(&self) -> usize {
        self.visible.iter().filter(|&&i| self.is_selected(i)).count()
    }
}

impl Selection<SnapshotEntry> {
    /// VMs with more than one selected snapshot. A VM can only be reverted to one snapshot, so
    /// reverting is blocked while this is non-zero.
    pub fn revert_conflict_vms(&self) -> usize {
        let mut per_vm: HashMap<(&str, &str), usize> = HashMap::new();
        for e in self.selected_entries() {
            *per_vm.entry(e.vm()).or_default() += 1;
        }
        per_vm.values().filter(|&&n| n > 1).count()
    }

    /// A snapshot (copy) of everything that is selected, for the pre-deletion review. Each item
    /// is flagged `true` when the current filter hides it. Ordered by vCenter, then VM name, then
    /// tree order, so a VM's snapshots appear together.
    pub fn selected_for_review(&self) -> Vec<(SnapshotEntry, bool)> {
        let visible: HashSet<usize> = self.visible.iter().copied().collect();
        let mut out: Vec<(SnapshotEntry, bool)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| self.selected.contains(&e.key))
            .map(|(i, e)| (e.clone(), !visible.contains(&i)))
            .collect();
        // Stable sort keeps tree order within a VM; vm_id breaks ties between same-named VMs.
        out.sort_by(|(a, _), (b, _)| {
            a.vc.cmp(&b.vc)
                .then_with(|| a.vm_name.to_lowercase().cmp(&b.vm_name.to_lowercase()))
                .then_with(|| a.vm_id.cmp(&b.vm_id))
        });
        out
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::VmTag;

    fn entry_on(vc: &str, vm: &str, name: &str, age: i64) -> SnapshotEntry {
        let snap_id = format!("snap-{vm}-{name}");
        SnapshotEntry {
            vc: vc.into(),
            key: SnapshotEntry::make_key(vc, &snap_id),
            vm_id: format!("vm-{vm}"),
            vm_name: vm.into(),
            snap_id,
            name: name.into(),
            description: String::new(),
            created: String::new(),
            created_ts: -age,
            age_days: age,
            depth: 0,
            power: "On".into(),
            snapshot_power: "Off".into(),
            is_current: false,
            tags_loaded: true,
            tags: Vec::new(),
            tag_keys: Vec::new(),
            haystack: format!("{vm} {name}").to_lowercase(),
        }
    }

    fn entry(vm: &str, name: &str, age: i64) -> SnapshotEntry {
        entry_on("vc1", vm, name, age)
    }

    fn tagged_on(vc: &str, vm: &str, name: &str, tags: &[(&str, &str)]) -> SnapshotEntry {
        let mut e = entry_on(vc, vm, name, 0);
        let tags: Vec<VmTag> =
            tags.iter().map(|(c, n)| VmTag { category: c.to_string(), name: n.to_string() }).collect();
        e.set_tags(&tags);
        e
    }

    fn tagged(vm: &str, name: &str, tags: &[(&str, &str)]) -> SnapshotEntry {
        tagged_on("vc1", vm, name, tags)
    }

    fn untagged_on(vc: &str, vm: &str) -> SnapshotEntry {
        SnapshotEntry { tags_loaded: false, ..entry_on(vc, vm, "a", 0) }
    }

    fn names(s: &Selection) -> Vec<String> {
        let mut v: Vec<String> = s.visible.iter().map(|&i| s.entries[i].vm_name.clone()).collect();
        v.sort();
        v
    }

    fn filter(search: &str) -> Filter<'_> {
        Filter { search, min_age_days: 0, only_selected: false }
    }

    #[test]
    fn tag_search() {
        let mut s = Selection::new();
        s.set_entries_for(
            "vc1",
            vec![
                tagged("linux01", "a", &[("Lab", "lab.linux")]),
                tagged("linux02", "a", &[("Lab", "lab.linux"), ("Owner", "Team Blue")]),
                tagged("win01", "a", &[("Lab", "lab.windows")]),
                tagged("plain", "a", &[]),
            ],
        );
        s.apply(&filter("tag:lab.linux"));
        assert_eq!(names(&s), ["linux01", "linux02"]);
        // Quoted tag names with spaces, case-insensitive.
        s.apply(&filter("tag:\"team blue\""));
        assert_eq!(names(&s), ["linux02"]);
        // Category prefix, exclusion, and bare `tag:` / `-tag:`.
        s.apply(&filter("tag:lab/ -tag:windows"));
        assert_eq!(names(&s), ["linux01", "linux02"]);
        s.apply(&filter("-tag:"));
        assert_eq!(names(&s), ["plain"]);
        s.apply(&filter("tag:"));
        assert_eq!(s.visible.len(), 3);
        // Plain terms also match tags; `tag:` does not match VM names.
        s.apply(&filter("lab.windows"));
        assert_eq!(names(&s), ["win01"]);
        s.apply(&filter("tag:plain"));
        assert!(s.visible.is_empty());
    }

    #[test]
    fn tokenize_quotes() {
        assert_eq!(tokenize(r#"a  tag:"x y" -"p q""#), ["a", "tag:x y", "-p q"]);
    }

    fn sample() -> Selection {
        let mut s = Selection::new();
        s.set_entries_for(
            "vc1",
            vec![
                entry("web01", "pre-patch", 40),
                entry("web02", "pre-patch", 3),
                entry("db01", "backup", 10),
                entry("db01", "pre-patch", 1),
            ],
        );
        s
    }

    #[test]
    fn tag_terms_fail_closed_when_tags_unavailable() {
        let mut s = Selection::new();
        s.set_entries_for("vc1", vec![untagged_on("vc1", "keepme"), untagged_on("vc1", "other")]);
        // Tags failed to load: `-tag:keep` must NOT silently show everything.
        for q in ["-tag:keep", "tag:lab", "tag:", "web -tag:keep"] {
            s.apply(&filter(q));
            assert_eq!(s.tag_hidden_vcs, ["vc1"], "{q} should be blocked");
            assert!(s.visible.is_empty(), "{q} must show nothing");
        }
        // Select-all on a blocked view selects nothing.
        s.select_visible();
        assert!(s.selected.is_empty());
        // Plain terms still work, flagged as not matching tags.
        s.apply(&filter("keep"));
        assert!(s.tag_hidden_vcs.is_empty());
        assert_eq!(s.plain_terms_untagged_vcs, ["vc1"]);
        assert_eq!(names(&s), ["keepme"]);
        // Selected while no tag terms were active; adding a tag term blocks deletion.
        s.select_visible();
        assert_eq!(s.tag_blocked_selected(), 0);
        s.apply(&filter("-tag:keep"));
        assert_eq!(s.tag_blocked_selected(), 1);
        // No search terms at all: no warnings.
        s.apply(&filter(""));
        assert!(s.tag_hidden_vcs.is_empty() && s.plain_terms_untagged_vcs.is_empty());
        assert_eq!(s.visible.len(), 2);
        assert_eq!(s.tag_blocked_selected(), 0);
    }

    #[test]
    fn tag_blocking_is_per_vcenter() {
        let mut s = Selection::new();
        s.set_entries_for("vc1", vec![tagged_on("vc1", "a1", "a", &[("Lab", "keep")]), tagged_on("vc1", "a2", "a", &[])]);
        s.set_entries_for("vc2", vec![untagged_on("vc2", "b1")]);
        s.apply(&filter("-tag:keep"));
        // vc1 is evaluated normally; vc2 can't be, so it's hidden rather than shown unfiltered.
        assert_eq!(names(&s), ["a2"]);
        assert_eq!(s.tag_hidden_vcs, ["vc2"]);
        s.select_visible();
        assert_eq!(s.tag_blocked_selected(), 0, "a selection only from tagged vCenters can be deleted");
        // A vc2 snapshot selected earlier (without tag terms) blocks deletion under tag terms.
        s.apply(&filter(""));
        s.select_visible();
        s.apply(&filter("-tag:keep"));
        assert_eq!(s.tag_blocked_selected(), 1);
    }

    #[test]
    fn same_snapshot_id_on_two_vcenters_is_independent() {
        let mut s = Selection::new();
        // Identical VM and snapshot ids on both vCenters.
        s.set_entries_for("vc1", vec![entry_on("vc1", "web", "pre", 0)]);
        s.set_entries_for("vc2", vec![entry_on("vc2", "web", "pre", 0)]);
        assert_eq!(s.entries[0].snap_id, s.entries[1].snap_id);
        s.apply(&filter("vc:vc1"));
        assert_eq!(s.visible.len(), 1);
        s.select_visible();
        s.apply(&filter(""));
        // Only vc1's copy is selected.
        let review = s.selected_for_review();
        assert_eq!(review.len(), 1);
        assert_eq!(review[0].0.vc, "vc1");
        assert_eq!(s.selected_vm_count(), 1);
        // Removing vc1's snapshot leaves vc2's alone.
        let key = review[0].0.key.clone();
        s.remove_key(&key);
        assert_eq!(s.entries.len(), 1);
        assert_eq!(s.entries[0].vc, "vc2");
        assert!(s.selected.is_empty());
    }

    #[test]
    fn per_vcenter_refresh_and_disconnect() {
        let mut s = Selection::new();
        s.set_entries_for("vc1", vec![entry_on("vc1", "a", "x", 0), entry_on("vc1", "b", "x", 0)]);
        s.set_entries_for("vc2", vec![entry_on("vc2", "c", "x", 0)]);
        s.apply(&filter(""));
        s.select_visible();
        assert_eq!(s.selected.len(), 3);
        // vc1 refreshes and snapshot "b" is gone; vc2's selection is untouched.
        s.set_entries_for("vc1", vec![entry_on("vc1", "a", "x", 0)]);
        assert_eq!(s.entries.len(), 2);
        assert_eq!(s.selected.len(), 2);
        // Excluding by vCenter.
        s.apply(&filter("-vc:vc1"));
        assert_eq!(names(&s), ["c"]);
        // Disconnecting vc2 drops its entries and selections.
        s.remove_vcenter("vc2");
        assert_eq!(s.entries.len(), 1);
        assert_eq!(s.selected.len(), 1);
    }

    #[test]
    fn search_include_exclude_and_age() {
        let mut s = sample();
        s.apply(&filter("pre-patch -db"));
        assert_eq!(s.visible.len(), 2);
        s.apply(&Filter { min_age_days: 5, ..filter("") });
        assert_eq!(s.visible.len(), 2);
    }

    #[test]
    fn selection_survives_filter_and_shift_range() {
        let mut s = sample();
        s.apply(&filter(""));
        // Default sort is by VM name: db01, db01, web01, web02.
        s.click(0, false);
        s.click(2, true);
        assert_eq!(s.selected.len(), 3);
        assert_eq!(s.selected_vm_count(), 2);
        s.apply(&filter("db01"));
        assert_eq!(s.selected_visible_count(), 2);
        s.deselect_visible();
        assert_eq!(s.selected.len(), 1); // web01 is hidden but stays selected
        s.apply(&filter(""));
        s.invert_visible();
        assert_eq!(s.selected.len(), 3);
        s.select_visible();
        assert_eq!(s.selected.len(), 4);
        assert_eq!(s.selected_vm_count(), 3);
    }

    #[test]
    fn review_list_includes_hidden_selections() {
        let mut s = sample();
        s.apply(&filter(""));
        s.select_visible(); // all 4 selected
        s.apply(&filter("web")); // only web01/web02 shown now
        let review = s.selected_for_review();
        assert_eq!(review.len(), 4, "hidden selections must still be listed");
        let hidden: Vec<&str> =
            review.iter().filter(|(_, h)| *h).map(|(e, _)| e.vm_name.as_str()).collect();
        assert_eq!(hidden, vec!["db01", "db01"]);
        // Grouped by VM name.
        let vms: Vec<&str> = review.iter().map(|(e, _)| e.vm_name.as_str()).collect();
        assert_eq!(vms, vec!["db01", "db01", "web01", "web02"]);
    }

    #[test]
    fn refresh_drops_missing_selection() {
        let mut s = sample();
        s.apply(&filter(""));
        s.select_visible();
        s.set_entries_for("vc1", vec![entry("web01", "pre-patch", 40)]);
        assert_eq!(s.selected.len(), 1);
    }

    fn vm(vc: &str, name: &str, power: &str, snapshots: usize, tags: Option<&[(&str, &str)]>) -> VmEntry {
        let vm_id = format!("vm-{name}");
        let mut v = VmEntry {
            vc: vc.into(),
            key: SnapshotEntry::make_key(vc, &vm_id),
            vm_id,
            name: name.into(),
            power: power.into(),
            snapshot_count: snapshots,
            tags_loaded: tags.is_some(),
            tags: Vec::new(),
            tag_keys: Vec::new(),
            haystack: format!("{name} {power}").to_lowercase(),
        };
        if let Some(t) = tags {
            let t: Vec<VmTag> = t.iter().map(|(c, n)| VmTag { category: c.to_string(), name: n.to_string() }).collect();
            // Same tag handling as snapshots, via the shared search.
            v.tags = t.iter().map(|t| t.name.clone()).collect();
            v.tag_keys = t.iter().map(|t| format!("{}/{}", t.category, t.name).to_lowercase()).collect();
            for k in &v.tag_keys {
                v.haystack.push(' ');
                v.haystack.push_str(k);
            }
        }
        v
    }

    fn vm_names(s: &Selection<VmEntry>) -> Vec<&str> {
        s.visible.iter().map(|&i| s.entries[i].name.as_str()).collect()
    }

    #[test]
    fn vm_picker_search_sort_and_selection() {
        let mut s: Selection<VmEntry> = Selection::new();
        s.set_entries_for(
            "vc1",
            vec![
                vm("vc1", "web02", "On", 3, Some(&[("Env", "prod")])),
                vm("vc1", "Web01", "Off", 0, Some(&[("Env", "prod")])),
                vm("vc1", "db01", "On", 1, Some(&[("Env", "test")])),
            ],
        );
        s.set_entries_for("vc2", vec![vm("vc2", "web03", "On", 0, Some(&[]))]);
        // Name sort is case-insensitive; same-id VMs on two vCenters are distinct.
        s.apply(&filter(""));
        assert_eq!(vm_names(&s), ["db01", "Web01", "web02", "web03"]);
        s.apply(&filter("tag:prod"));
        assert_eq!(vm_names(&s), ["Web01", "web02"]);
        s.select_visible();
        // Sort by snapshot count, descending.
        s.toggle_sort(8);
        s.toggle_sort(8);
        s.apply(&filter("web"));
        // Descending reverses the name tie-break too.
        assert_eq!(vm_names(&s), ["web02", "web03", "Web01"]);
        assert_eq!(s.selected_vm_count(), 2);
        assert_eq!(s.selected_visible_count(), 2);
        // A refresh keeps selections of VMs that still exist.
        s.set_entries_for("vc1", vec![vm("vc1", "web02", "On", 4, Some(&[]))]);
        assert_eq!(s.selected.len(), 1);
        s.remove_vcenter("vc1");
        assert!(s.selected.is_empty());
    }

    #[test]
    fn vm_picker_fails_closed_without_tags() {
        let mut s: Selection<VmEntry> = Selection::new();
        s.set_entries_for("vc1", vec![vm("vc1", "a", "On", 0, Some(&[("Env", "prod")]))]);
        s.set_entries_for("vc2", vec![vm("vc2", "b", "On", 0, None)]);
        s.apply(&filter(""));
        s.select_visible();
        s.apply(&filter("-tag:prod"));
        assert!(vm_names(&s).is_empty(), "vc2 can't be checked against the tag term");
        assert_eq!(s.tag_hidden_vcs, ["vc2"]);
        assert_eq!(s.tag_blocked_selected(), 1, "creating must be blocked");
    }

    #[test]
    fn revert_needs_one_snapshot_per_vm() {
        let mut s = sample(); // db01 has two snapshots
        s.apply(&filter("pre-patch"));
        s.select_visible(); // one per VM: web01, web02, db01
        assert_eq!(s.revert_conflict_vms(), 0);
        s.apply(&filter("backup"));
        s.select_visible(); // db01's second snapshot
        assert_eq!(s.revert_conflict_vms(), 1);
        // Same VM id on another vCenter is a different VM.
        s.clear();
        s.set_entries_for("vc2", vec![entry_on("vc2", "db01", "x", 0)]);
        s.apply(&filter("db01 -backup"));
        s.select_visible();
        assert_eq!(s.selected.len(), 2);
        assert_eq!(s.revert_conflict_vms(), 0);
    }
}
