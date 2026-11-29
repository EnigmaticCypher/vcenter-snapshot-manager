//! Search, sort and multi-selection over the flattened snapshot list. Pure logic, no UI types.

use std::collections::HashSet;

use crate::vcenter::SnapshotEntry;

#[derive(Default)]
pub struct Selection {
    pub entries: Vec<SnapshotEntry>,
    /// Selected snapshot ids. Kept independently of the filter so selection survives searching.
    pub selected: HashSet<String>,
    /// Indices into `entries` that are currently visible, in display order.
    pub visible: Vec<usize>,
    /// Visible-row index of the last plain click, for Shift+click range selection.
    pub anchor: Option<usize>,
    pub sort_column: i32,
    pub sort_ascending: bool,
    /// Set by `apply`: the search has `tag:` terms but tags are unavailable, so the filter
    /// cannot be evaluated. Nothing is shown and deletion must be blocked (fail closed).
    pub tag_filter_blocked: bool,
    /// Set by `apply`: the search has plain terms while tags are unavailable, so those terms
    /// cannot match tags (they still match names and descriptions).
    pub plain_terms_without_tags: bool,
}

/// One search term (already lower-cased).
enum Term {
    /// Substring of VM name, snapshot name, description, power state or any tag.
    Text(String),
    /// `tag:x`: substring of a tag's `category/name`. A bare `tag:` matches any tagged VM.
    Tag(String),
}

impl Term {
    fn matches(&self, e: &SnapshotEntry) -> bool {
        match self {
            Term::Text(t) => e.haystack.contains(t.as_str()),
            Term::Tag(t) if t.is_empty() => !e.tag_keys.is_empty(),
            Term::Tag(t) => e.tag_keys.iter().any(|k| k.contains(t.as_str())),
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
    /// False when the last load could not fetch tags.
    pub tags_available: bool,
}

impl Selection {
    pub fn new() -> Self {
        Self { sort_ascending: true, ..Default::default() }
    }

    /// Replace the entries (after a refresh), dropping selections for snapshots that vanished.
    pub fn set_entries(&mut self, entries: Vec<SnapshotEntry>) {
        let ids: HashSet<&str> = entries.iter().map(|e| e.snap_id.as_str()).collect();
        self.selected.retain(|id| ids.contains(id.as_str()));
        self.entries = entries;
        self.anchor = None;
    }

    pub fn remove_snapshot(&mut self, snap_id: &str) {
        self.entries.retain(|e| e.snap_id != snap_id);
        self.selected.remove(snap_id);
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
            let term = match body.strip_prefix("tag:") {
                Some(tag) => Term::Tag(tag.to_string()),
                None if body.is_empty() => continue,
                None => Term::Text(body.to_string()),
            };
            if negated { exclude.push(term) } else { include.push(term) }
        }

        let has_tag_terms = include.iter().chain(&exclude).any(|t| matches!(t, Term::Tag(_)));
        let has_plain_terms = include.iter().chain(&exclude).any(|t| matches!(t, Term::Text(_)));
        self.tag_filter_blocked = has_tag_terms && !f.tags_available;
        self.plain_terms_without_tags = has_plain_terms && !f.tags_available;
        self.anchor = None;
        if self.tag_filter_blocked {
            // Without tag data, `tag:x` would match nothing and `-tag:x` would exclude nothing;
            // either way the list would not be what the user asked for.
            self.visible.clear();
            return;
        }

        self.visible = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                include.iter().all(|t| t.matches(e))
                    && !exclude.iter().any(|t| t.matches(e))
                    && e.age_days >= f.min_age_days
                    && (!f.only_selected || self.selected.contains(&e.snap_id))
            })
            .map(|(i, _)| i)
            .collect();

        self.sort_visible();
        self.anchor = None;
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
        let asc = self.sort_ascending;
        let col = self.sort_column;
        // Stable sort on top of tree order, so snapshots of a VM keep their hierarchy when
        // sorting by VM.
        self.visible.sort_by(|&a, &b| {
            let (a, b) = (&entries[a], &entries[b]);
            let ord = match col {
                0 => a.vm_name.to_lowercase().cmp(&b.vm_name.to_lowercase()),
                1 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                2 | 3 => a.created_ts.cmp(&b.created_ts),
                4 => a.power.cmp(&b.power),
                6 => a.tag_keys.cmp(&b.tag_keys),
                _ => a.description.to_lowercase().cmp(&b.description.to_lowercase()),
            };
            // "Age" ascending = newest first, the inverse of "Created".
            let ord = if col == 3 { ord.reverse() } else { ord };
            if asc { ord } else { ord.reverse() }
        });
    }

    pub fn is_selected(&self, entry_idx: usize) -> bool {
        self.selected.contains(&self.entries[entry_idx].snap_id)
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
        let id = &self.entries[self.visible[row]].snap_id;
        if selected { self.selected.insert(id.clone()) } else { self.selected.remove(id) }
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

    pub fn selected_entries(&self) -> impl Iterator<Item = &SnapshotEntry> {
        self.entries.iter().filter(|e| self.selected.contains(&e.snap_id))
    }

    pub fn selected_vm_count(&self) -> usize {
        self.selected_entries().map(|e| e.vm_id.as_str()).collect::<HashSet<_>>().len()
    }

    pub fn selected_visible_count(&self) -> usize {
        self.visible.iter().filter(|&&i| self.is_selected(i)).count()
    }

    /// A snapshot (copy) of everything that is selected, for the pre-deletion review. Each item
    /// is flagged `true` when the current filter hides it. Ordered by VM name, then tree order,
    /// so a VM's snapshots appear together.
    pub fn selected_for_review(&self) -> Vec<(SnapshotEntry, bool)> {
        let visible: HashSet<usize> = self.visible.iter().copied().collect();
        let mut out: Vec<(SnapshotEntry, bool)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| self.selected.contains(&e.snap_id))
            .map(|(i, e)| (e.clone(), !visible.contains(&i)))
            .collect();
        // Stable sort keeps tree order within a VM; vm_id breaks ties between same-named VMs.
        out.sort_by(|(a, _), (b, _)| {
            a.vm_name.to_lowercase().cmp(&b.vm_name.to_lowercase()).then_with(|| a.vm_id.cmp(&b.vm_id))
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::VmTag;

    fn entry(vm: &str, name: &str, age: i64) -> SnapshotEntry {
        SnapshotEntry {
            vm_id: format!("vm-{vm}"),
            vm_name: vm.into(),
            snap_id: format!("snap-{vm}-{name}"),
            name: name.into(),
            description: String::new(),
            created: String::new(),
            created_ts: -age,
            age_days: age,
            depth: 0,
            power: "On".into(),
            is_current: false,
            tags: Vec::new(),
            tag_keys: Vec::new(),
            haystack: format!("{vm} {name}").to_lowercase(),
        }
    }

    fn tagged(vm: &str, name: &str, tags: &[(&str, &str)]) -> SnapshotEntry {
        let mut e = entry(vm, name, 0);
        let tags: Vec<VmTag> =
            tags.iter().map(|(c, n)| VmTag { category: c.to_string(), name: n.to_string() }).collect();
        e.set_tags(&tags);
        e
    }

    fn names(s: &Selection) -> Vec<String> {
        let mut v: Vec<String> = s.visible.iter().map(|&i| s.entries[i].vm_name.clone()).collect();
        v.sort();
        v
    }

    #[test]
    fn tag_search() {
        let mut s = Selection::new();
        s.set_entries(vec![
            tagged("linux01", "a", &[("Lab", "lab.linux")]),
            tagged("linux02", "a", &[("Lab", "lab.linux"), ("Owner", "Team Blue")]),
            tagged("win01", "a", &[("Lab", "lab.windows")]),
            tagged("plain", "a", &[]),
        ]);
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
        s.set_entries(vec![
            entry("web01", "pre-patch", 40),
            entry("web02", "pre-patch", 3),
            entry("db01", "backup", 10),
            entry("db01", "pre-patch", 1),
        ]);
        s
    }

    fn filter(search: &str) -> Filter<'_> {
        Filter { search, min_age_days: 0, only_selected: false, tags_available: true }
    }

    fn filter_no_tags(search: &str) -> Filter<'_> {
        Filter { tags_available: false, ..filter(search) }
    }

    #[test]
    fn tag_terms_fail_closed_when_tags_unavailable() {
        let mut s = Selection::new();
        s.set_entries(vec![tagged("keepme", "a", &[]), tagged("other", "a", &[])]);
        // Tags failed to load: `-tag:keep` must NOT silently show everything.
        for q in ["-tag:keep", "tag:lab", "tag:", "web -tag:keep"] {
            s.apply(&filter_no_tags(q));
            assert!(s.tag_filter_blocked, "{q} should be blocked");
            assert!(s.visible.is_empty(), "{q} must show nothing");
        }
        // Select-all on a blocked view selects nothing.
        s.select_visible();
        assert!(s.selected.is_empty());
        // Plain terms still work, flagged as not matching tags.
        s.apply(&filter_no_tags("keep"));
        assert!(!s.tag_filter_blocked);
        assert!(s.plain_terms_without_tags);
        assert_eq!(names(&s), ["keepme"]);
        // No search terms at all: no warnings.
        s.apply(&filter_no_tags(""));
        assert!(!s.tag_filter_blocked && !s.plain_terms_without_tags);
        assert_eq!(s.visible.len(), 2);
        // Tags back: unblocked.
        s.apply(&filter("-tag:keep"));
        assert!(!s.tag_filter_blocked);
        assert_eq!(s.visible.len(), 2);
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
        s.set_entries(vec![entry("web01", "pre-patch", 40)]);
        assert_eq!(s.selected.len(), 1);
    }
}
