// Language: en-GB
//! Path-based selection remains stable when result columns are sorted.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

// ASCII folding avoids false merges from Unicode case expansions. Non-ASCII
// aliases may remain separate UI entries; the engine deduplicates with Windows
// ordinal comparison before admitting any work.
pub fn key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

#[derive(Default, Clone)]
pub struct Selection {
    paths: BTreeSet<String>,
    anchor: Option<String>,
    revision: u64,
}
impl Selection {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn contains_key(&self, key: &str) -> bool {
        self.paths.contains(key)
    }
    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
    pub fn contains(&self, path: &Path) -> bool {
        self.paths.contains(&key(path))
    }
    pub fn clear(&mut self) {
        if !self.paths.is_empty() {
            self.changed();
        }
        self.paths.clear();
        self.anchor = None;
    }
    pub fn all(&mut self, paths: &[PathBuf]) {
        let next = paths.iter().map(|path| key(path)).collect();
        if self.paths != next {
            self.changed();
            self.paths = next;
        }
        self.anchor = paths.first().map(|path| key(path));
    }
    #[cfg(test)]
    pub fn all_selected(&self, paths: &[PathBuf]) -> bool {
        !paths.is_empty() && paths.iter().all(|path| self.contains(path))
    }
    #[cfg(test)]
    pub fn toggle_all(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        if self.all_selected(paths) {
            self.clear();
        } else {
            self.all(paths);
        }
    }
    pub fn selected(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        paths
            .iter()
            .filter(|path| self.contains(path))
            .cloned()
            .collect()
    }
    pub fn retain(&mut self, paths: &[PathBuf]) {
        let valid: BTreeSet<_> = paths.iter().map(|path| key(path)).collect();
        let before = self.paths.len();
        self.paths.retain(|path| valid.contains(path));
        if before != self.paths.len() {
            self.changed();
        }
        if self
            .anchor
            .as_ref()
            .is_some_and(|path| !valid.contains(path))
        {
            self.anchor = None;
        }
    }
    pub fn toggle(&mut self, path: &Path, selected: bool) {
        let key = key(path);
        let changed = if selected {
            self.paths.insert(key.clone())
        } else {
            self.paths.remove(&key)
        };
        if changed {
            self.changed();
        }
        self.anchor = Some(key);
    }
    pub fn deselect(&mut self, path: &Path) {
        let key = key(path);
        if self.paths.remove(&key) {
            self.changed();
        }
        if self.anchor.as_ref() == Some(&key) {
            self.anchor = None;
        }
    }
    pub fn context(&mut self, path: &Path) {
        if self.paths.is_empty() {
            self.toggle(path, true);
        }
    }
    pub fn click(&mut self, path: &Path, ordered: &[PathBuf], control: bool, shift: bool) {
        self.changed();
        let clicked = key(path);
        if shift
            && let Some((a, b)) = self
                .anchor
                .as_ref()
                .and_then(|anchor| ordered.iter().position(|path| key(path) == *anchor))
                .zip(ordered.iter().position(|path| key(path) == clicked))
        {
            if !control {
                self.paths.clear();
            }
            self.paths
                .extend(ordered[a.min(b)..=a.max(b)].iter().map(|path| key(path)));
            return;
        }
        if control {
            if !self.paths.remove(&clicked) {
                self.paths.insert(clicked.clone());
            }
        } else {
            self.paths.clear();
            self.paths.insert(clicked.clone());
        }
        self.anchor = Some(clicked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn paths() -> Vec<PathBuf> {
        [
            "C:\\generated\\a.mkv",
            "C:\\generated\\b.mkv",
            "C:\\generated\\c.mkv",
            "C:\\generated\\d.mkv",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect()
    }
    #[test]
    fn modifiers_follow_display_order_and_context_preserves_multi_selection() {
        let p = paths();
        let mut s = Selection::default();
        s.click(&p[1], &p, false, false);
        s.click(&p[3], &p, true, false);
        assert_eq!(s.selected(&p), vec![p[1].clone(), p[3].clone()]);
        s.context(&p[1]);
        assert_eq!(s.selected(&p).len(), 2);
        s.context(&p[0]);
        assert_eq!(s.selected(&p), vec![p[1].clone(), p[3].clone()]);
        let sorted = vec![p[3].clone(), p[1].clone(), p[2].clone(), p[0].clone()];
        s.click(&p[3], &sorted, false, false);
        s.click(&p[2], &sorted, false, true);
        assert_eq!(s.selected(&sorted), sorted[..3]);
    }
    #[test]
    fn removal_prunes_stale_selection_without_losing_other_rows() {
        let p = paths();
        let mut s = Selection::default();
        s.all(&p);
        s.retain(&p[1..3]);
        assert_eq!(s.selected(&p), p[1..3]);
        s.toggle(&p[1], false);
        assert_eq!(s.selected(&p), vec![p[2].clone()]);
        assert!(s.contains(Path::new("c:/GENERATED/C.MKV")));
        s.clear();
        assert!(s.selected(&p).is_empty());
    }
    #[test]
    fn unicode_case_expansion_never_selects_a_distinct_video() {
        let first = PathBuf::from("C:\\generated\\\u{130}.mkv");
        let second = PathBuf::from("C:\\generated\\i\u{307}.mkv");
        assert_ne!(key(&first), key(&second));
        let mut selection = Selection::default();
        selection.context(&first);
        assert_eq!(selection.selected(&[first.clone(), second]), vec![first]);
    }
    #[test]
    fn toggle_all_handles_empty_partial_and_complete_selections() {
        let p = paths();
        let mut selection = Selection::default();
        assert!(!selection.all_selected(&[]));
        selection.toggle_all(&[]);
        assert!(selection.selected(&p).is_empty());
        selection.toggle(&p[1], true);
        assert!(!selection.all_selected(&p));
        selection.toggle_all(&p);
        assert!(selection.all_selected(&p));
        assert_eq!(selection.selected(&p), p);
        selection.toggle_all(&p);
        assert!(!selection.all_selected(&p));
        assert!(selection.selected(&p).is_empty());
        selection.toggle(&p[0], true);
        selection.toggle_all(&[]);
        assert!(selection.contains(&p[0]));
    }
    #[test]
    fn background_deselection_preserves_the_unrelated_shift_selection_anchor() {
        let p = paths();
        let mut selection = Selection::default();
        selection.all(&p);
        selection.toggle(&p[2], true);
        selection.deselect(&p[0]);
        assert_eq!(selection.anchor, Some(key(&p[2])));
        selection.deselect(&p[2]);
        assert!(selection.anchor.is_none());
        assert!(selection.contains(&p[1]));
    }
}
