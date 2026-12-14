// Language: en-GB
//! Queue formatting and sorting are rebuilt on data changes, never on repaint.
use crate::{
    backend,
    model::{MediaItem, Settings},
    queue_selection::{self, Selection},
};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

pub(crate) const AUXILIARY_DATA_SKIP: &str = "AuxiliaryDataSkip";

pub(crate) fn finished_compression_status(status: &str) -> bool {
    matches!(
        status,
        "Kept" | "Replaced" | "Skipped" | AUXILIARY_DATA_SKIP
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Compression,
    Integrity,
    MediaTools,
}

#[derive(Clone)]
pub struct Row {
    pub kind: Kind,
    pub index: Option<usize>,
    pub path: PathBuf,
    pub key: String,
    pub size: u64,
    pub duration: f64,
    pub fields: Vec<String>,
    pub complete: bool,
}

impl Row {
    pub fn is_active_compression(&self, active_key: Option<&str>) -> bool {
        self.kind == Kind::Compression && !self.complete && active_key == Some(self.key.as_str())
    }
}

#[derive(Default)]
pub struct CompressionRows {
    pub rows: Arc<Vec<Row>>,
    pub pending: Vec<PathBuf>,
    pub all: Vec<PathBuf>,
}

/// Lightweight, queue-scoped successful results. Building the formatted
/// table is not required to update the Completed tab or its badge.
#[derive(Default)]
pub struct CompletedIndex {
    positions: BTreeMap<String, usize>,
    completed: Vec<usize>,
}
impl CompletedIndex {
    pub fn new(items: &[MediaItem], statuses: &BTreeMap<String, String>) -> Self {
        let mut index = Self::default();
        for (position, item) in items.iter().enumerate() {
            let key = queue_selection::key(&item.path);
            if index.positions.contains_key(&key) {
                continue;
            }
            if statuses
                .get(&key)
                .is_some_and(|status| matches!(status.as_str(), "Kept" | "Replaced"))
            {
                index.completed.push(position);
            }
            index.positions.insert(key, position);
        }
        index
    }
    pub fn record(&mut self, key: &str, status: &str) {
        let Some(&position) = self.positions.get(key) else {
            return;
        };
        match (
            self.completed.binary_search(&position),
            matches!(status, "Kept" | "Replaced"),
        ) {
            (Err(index), true) => self.completed.insert(index, position),
            (Ok(index), false) => {
                self.completed.remove(index);
            }
            _ => {}
        }
    }
    pub fn rows(&self) -> &[usize] {
        &self.completed
    }
}

pub struct UndoRemoval {
    source: String,
    rows: Vec<(usize, MediaItem, bool)>,
}
impl UndoRemoval {
    pub fn capture(
        source: &str,
        items: &[MediaItem],
        removed: &[PathBuf],
        selection: &Selection,
    ) -> Option<Self> {
        let keys: std::collections::BTreeSet<_> = removed
            .iter()
            .map(|path| queue_selection::key(path))
            .collect();
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        for (index, item) in items
            .iter()
            .enumerate()
            .filter(|(_, item)| keys.contains(&queue_selection::key(&item.path)))
        {
            bytes = bytes.saturating_add(serde_json::to_vec(item).ok()?.len());
            if rows.len() >= 10_000 || bytes > 8 * 1024 * 1024 {
                return None;
            }
            rows.push((index, item.clone(), selection.contains(&item.path)));
        }
        (!rows.is_empty()).then(|| Self {
            source: queue_selection::key(std::path::Path::new(source)),
            rows,
        })
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn restore(
        self,
        source: &str,
        queue: &mut Vec<MediaItem>,
        selection: &mut Selection,
    ) -> usize {
        if self.source != queue_selection::key(std::path::Path::new(source)) {
            return 0;
        }
        let mut existing: std::collections::BTreeSet<_> = queue
            .iter()
            .map(|item| queue_selection::key(&item.path))
            .collect();
        let mut restored = 0;
        for (index, item, selected) in self.rows {
            if existing.insert(queue_selection::key(&item.path)) {
                if selected {
                    selection.toggle(&item.path, true);
                }
                queue.insert(index.min(queue.len()), item);
                restored += 1;
            }
        }
        restored
    }
}

struct SelectedRows {
    data: Arc<CompressionRows>,
    revision: u64,
    paths: Arc<Vec<PathBuf>>,
    review_paths: Arc<Vec<PathBuf>>,
}
struct CombinedRows {
    compression: Arc<CompressionRows>,
    revisions: (u64, u64),
    rows: Arc<Vec<Row>>,
}
struct OrderedRows {
    rows: Arc<Vec<Row>>,
    sort: Option<(usize, bool)>,
    selection_revision: u64,
    media_selection: Option<HashSet<String>>,
    order: Arc<Vec<usize>>,
    pending_order: Arc<Vec<PathBuf>>,
}

#[derive(Default)]
pub struct Cache {
    revision: Option<u64>,
    compression: Arc<CompressionRows>,
    selected: Option<SelectedRows>,
    combined: Option<CombinedRows>,
    menu_open: bool,
    ordered: Option<OrderedRows>,
}

impl Cache {
    pub fn compression(
        &mut self,
        revision: u64,
        items: &[MediaItem],
        settings: &Settings,
        statuses: &BTreeMap<String, String>,
    ) -> Arc<CompressionRows> {
        if self.revision == Some(revision) && self.compression.all.len() == items.len() {
            return self.compression.clone();
        }
        let mut data = CompressionRows::default();
        let excluded: std::collections::BTreeSet<_> = settings
            .excluded_paths
            .iter()
            .map(|path| queue_selection::key(std::path::Path::new(path)))
            .collect();
        let mut rows = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let key = queue_selection::key(&item.path);
            let recorded = statuses.get(&key).map(String::as_str);
            let retry_data_skip =
                recorded == Some(AUXILIARY_DATA_SKIP) && settings.omit_auxiliary_data_tracks;
            let status = if excluded.contains(&key) {
                "Avoided".into()
            } else {
                match recorded {
                    Some(AUXILIARY_DATA_SKIP) if retry_data_skip => "Ready to Retry".into(),
                    Some(AUXILIARY_DATA_SKIP) => "Skipped".into(),
                    Some(status) => status.into(),
                    None => backend::candidate_status(item, settings),
                }
            };
            let complete = recorded.is_some_and(finished_compression_status) && !retry_data_skip;
            data.all.push(item.path.clone());
            if !complete && recorded != Some("Failed") {
                data.pending.push(item.path.clone());
            }
            rows.push(Row {
                kind: Kind::Compression,
                index: Some(index),
                path: item.path.clone(),
                key,
                size: item.size_bytes,
                duration: item.duration_seconds,
                complete,
                fields: vec![
                    item.path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    "Compression".into(),
                    crate::app::format_bytes(item.size_bytes),
                    crate::app::format_duration(item.duration_seconds),
                    format!(
                        "{} {}×{} {:.2} fps",
                        item.codec.to_uppercase(),
                        item.width,
                        item.height,
                        item.fps
                    ),
                    item.audio.clone(),
                    item.colour.clone(),
                    status,
                ],
            });
        }
        data.rows = Arc::new(rows);
        self.compression = Arc::new(data);
        self.revision = Some(revision);
        self.selected = None;
        self.compression.clone()
    }

    pub fn selected(
        &mut self,
        data: &Arc<CompressionRows>,
        selection: &Selection,
    ) -> Arc<Vec<PathBuf>> {
        if let Some(cached) = &self.selected
            && Arc::ptr_eq(&cached.data, data)
            && cached.revision == selection.revision()
        {
            return cached.paths.clone();
        }
        let actionable: std::collections::BTreeSet<_> = data
            .pending
            .iter()
            .map(|path| queue_selection::key(path))
            .collect();
        let paths = Arc::new(
            data.rows
                .iter()
                .filter(|row| actionable.contains(&row.key) && selection.contains_key(&row.key))
                .map(|row| row.path.clone())
                .collect(),
        );
        let review_paths = Arc::new(
            data.rows
                .iter()
                .filter(|row| selection.contains_key(&row.key))
                .map(|row| row.path.clone())
                .collect(),
        );
        self.selected = Some(SelectedRows {
            data: data.clone(),
            revision: selection.revision(),
            paths,
            review_paths,
        });
        self.selected.as_ref().unwrap().paths.clone()
    }

    pub fn selected_for_review(
        &mut self,
        data: &Arc<CompressionRows>,
        selection: &Selection,
    ) -> Arc<Vec<PathBuf>> {
        self.selected(data, selection);
        self.selected.as_ref().unwrap().review_paths.clone()
    }

    pub fn combined(
        &mut self,
        compression: &Arc<CompressionRows>,
        revisions: (u64, u64),
        extra: impl FnOnce() -> Vec<Row>,
    ) -> Arc<Vec<Row>> {
        if let Some(cached) = &self.combined
            && Arc::ptr_eq(&cached.compression, compression)
            && cached.revisions == revisions
        {
            return cached.rows.clone();
        }
        let mut rows = compression.rows.as_ref().clone();
        rows.extend(extra());
        let rows = Arc::new(rows);
        self.combined = Some(CombinedRows {
            compression: compression.clone(),
            revisions,
            rows: rows.clone(),
        });
        rows
    }

    /// A context click can itself change the Select sort. Keep the anchor
    /// in the viewport until dismissal, but never reuse a changed snapshot.
    pub fn keep_menu_order(&mut self) {
        self.menu_open = true;
    }
    pub fn ordered(
        &mut self,
        rows: &Arc<Vec<Row>>,
        sort: Option<(usize, bool)>,
        selection: &Selection,
        media_selection: Option<&HashSet<String>>,
    ) -> (Arc<Vec<usize>>, Arc<Vec<PathBuf>>) {
        let keep_order = std::mem::take(&mut self.menu_open);
        let media_selection =
            media_selection.filter(|_| sort.is_some_and(|(column, _)| column == 0));
        let revision = if sort.is_some_and(|(column, _)| column == 0) {
            selection.revision()
        } else {
            0
        };
        if let Some(cached) = &self.ordered
            && Arc::ptr_eq(&cached.rows, rows)
            && cached.sort == sort
            && (keep_order
                || (cached.selection_revision == revision
                    && cached.media_selection.as_ref() == media_selection))
        {
            return (cached.order.clone(), cached.pending_order.clone());
        }
        let mut order: Vec<_> = (0..rows.len()).collect();
        if let Some((column, ascending)) = sort {
            let text: Vec<String> = if matches!(column, 0 | 3 | 4) {
                Vec::new()
            } else {
                rows.iter()
                    .map(|row| row.fields[column.saturating_sub(1).min(7)].to_lowercase())
                    .collect()
            };
            let checked = |row: &Row| match row.kind {
                Kind::Compression => selection.contains_key(&row.key),
                Kind::MediaTools => {
                    media_selection.is_some_and(|checked| checked.contains(&row.key))
                }
                Kind::Integrity => false,
            };
            order.sort_by(|a, b| {
                let comparison = match column {
                    0 => checked(&rows[*a]).cmp(&checked(&rows[*b])),
                    3 => rows[*a].size.cmp(&rows[*b].size),
                    4 => rows[*a].duration.total_cmp(&rows[*b].duration),
                    _ => text[*a].cmp(&text[*b]),
                };
                if ascending {
                    comparison
                } else {
                    comparison.reverse()
                }
            });
        }
        let pending_order: Arc<Vec<PathBuf>> = Arc::new(
            order
                .iter()
                .filter_map(|index| {
                    let row = &rows[*index];
                    (row.kind == Kind::Compression).then(|| row.path.clone())
                })
                .collect(),
        );
        let order = Arc::new(order);
        self.ordered = Some(OrderedRows {
            rows: rows.clone(),
            sort,
            selection_revision: revision,
            media_selection: media_selection.cloned(),
            order: order.clone(),
            pending_order: pending_order.clone(),
        });
        (order, pending_order)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn items() -> Vec<MediaItem> {
        (0..3)
            .map(|i| MediaItem {
                path: format!("C:\\generated\\video-{i}.mkv").into(),
                size_bytes: (3 - i) * 100,
                codec: "h264".into(),
                ..Default::default()
            })
            .collect()
    }
    #[test]
    fn combined_selection_sort_tracks_checked_operations_in_their_own_queue() {
        let mut cache = Cache::default();
        let inputs = items();
        let data = cache.compression(1, &inputs, &Settings::default(), &BTreeMap::new());
        let mut operations = data.rows.as_ref().clone();
        operations[1].kind = Kind::MediaTools;
        operations[2].kind = Kind::Integrity;
        let rows = Arc::new(operations);
        let mut selected = Selection::default();
        selected.all(&[inputs[0].path.clone(), inputs[2].path.clone()]);
        let mut media = HashSet::new();
        let sort = Some((0, true));
        assert_eq!(
            *cache.ordered(&rows, sort, &selected, Some(&media)).0,
            vec![1, 2, 0]
        );
        media.insert(rows[1].key.clone());
        assert_eq!(
            *cache.ordered(&rows, sort, &selected, Some(&media)).0,
            vec![2, 0, 1]
        );
    }
    #[test]
    fn failed_rows_are_reviewable_but_excluded_from_actionable_counts() {
        let mut cache = Cache::default();
        let items = items();
        let key = queue_selection::key(&items[0].path);
        let statuses = BTreeMap::from([(key, "Failed".into())]);
        let mut selection = Selection::default();
        selection.all(
            &items
                .iter()
                .map(|item| item.path.clone())
                .collect::<Vec<_>>(),
        );
        let data = cache.compression(1, &items, &Settings::default(), &statuses);
        assert_eq!(data.pending.len(), items.len() - 1);
        assert_eq!(cache.selected(&data, &selection).len(), items.len() - 1);
        assert_eq!(
            cache.selected_for_review(&data, &selection).len(),
            items.len()
        );
        assert!(!data.rows[0].complete);
        let cleared = cache.compression(2, &items, &Settings::default(), &BTreeMap::new());
        assert_eq!(cleared.pending.len(), items.len());
    }
    #[test]
    fn clearing_then_loading_another_source_drops_stale_projection_and_order() {
        let mut cache = Cache::default();
        let settings = Settings::default();
        let mut selection = Selection::default();
        let first = items();
        selection.all(
            &first
                .iter()
                .map(|item| item.path.clone())
                .collect::<Vec<_>>(),
        );
        let old = cache.compression(1, &first, &settings, &BTreeMap::new());
        let (old_order, _) = cache.ordered(&old.rows, Some((3, true)), &selection, None);
        selection.clear();
        let empty = cache.compression(2, &[], &settings, &BTreeMap::new());
        assert!(
            cache
                .ordered(&empty.rows, Some((3, true)), &selection, None)
                .0
                .is_empty()
        );
        let next = vec![first[0].clone()];
        let new = cache.compression(3, &next, &settings, &BTreeMap::new());
        assert_eq!(
            *cache
                .ordered(&new.rows, Some((3, true)), &selection, None)
                .0,
            vec![0]
        );
        assert!(cache.selected(&new, &selection).is_empty());
        assert_eq!(old_order.len(), 3);
        assert_eq!(old.rows.len(), 3);
    }
    #[test]
    fn repaints_reuse_projection_sort_and_selection_until_the_relevant_state_changes() {
        let mut cache = Cache::default();
        let items = items();
        let mut statuses = BTreeMap::new();
        let settings = Settings::default();
        let mut selection = Selection::default();
        let first = cache.compression(1, &items, &settings, &statuses);
        assert!(Arc::ptr_eq(
            &first,
            &cache.compression(1, &items, &settings, &statuses)
        ));
        let selected = cache.selected(&first, &selection);
        assert!(Arc::ptr_eq(&selected, &cache.selected(&first, &selection)));
        let (order, _) = cache.ordered(&first.rows, Some((3, true)), &selection, None);
        assert_eq!(order.as_ref(), &vec![2, 1, 0]);
        assert!(Arc::ptr_eq(
            &order,
            &cache
                .ordered(&first.rows, Some((3, true)), &selection, None)
                .0
        ));
        selection.toggle(&items[1].path, true);
        assert_eq!(
            cache.selected(&first, &selection).as_ref(),
            &vec![items[1].path.clone()]
        );
        assert!(Arc::ptr_eq(
            &order,
            &cache
                .ordered(&first.rows, Some((3, true)), &selection, None)
                .0
        ));
        statuses.insert(queue_selection::key(&items[1].path), "Kept".into());
        let updated = cache.compression(2, &items, &settings, &statuses);
        assert!(!Arc::ptr_eq(&first, &updated));
        assert_eq!(updated.pending.len(), 2);
        assert!(cache.selected(&updated, &selection).is_empty());
        assert_eq!(
            cache.selected_for_review(&updated, &selection).as_ref(),
            &vec![items[1].path.clone()]
        );
    }
    #[test]
    fn unrelated_repaints_do_not_rebuild_mixed_operation_rows() {
        let mut cache = Cache::default();
        let data = cache.compression(1, &items(), &Settings::default(), &BTreeMap::new());
        let first = cache.combined(&data, (2, 3), Vec::new);
        assert!(Arc::ptr_eq(
            &first,
            &cache.combined(&data, (2, 3), || panic!("A repaint rebuilt the queue"))
        ));
        assert!(!Arc::ptr_eq(
            &first,
            &cache.combined(&data, (2, 4), Vec::new)
        ));
    }
    #[test]
    fn undo_restores_removed_rows_and_selection_without_duplicating_readded_rows() {
        let original = items();
        let mut queue = original.clone();
        let mut selection = Selection::default();
        selection.all(
            &queue
                .iter()
                .map(|item| item.path.clone())
                .collect::<Vec<_>>(),
        );
        let removed = vec![queue[0].path.clone(), queue[2].path.clone()];
        let undo = UndoRemoval::capture("C:\\generated", &queue, &removed, &selection).unwrap();
        queue.remove(2);
        queue.remove(0);
        selection.clear();
        queue.push(original[2].clone());
        assert_eq!(undo.restore("C:\\generated", &mut queue, &mut selection), 1);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue[0].path, original[0].path);
        assert!(selection.contains(&original[0].path));
        let undo = UndoRemoval::capture("C:\\generated", &queue, &removed, &selection).unwrap();
        assert_eq!(undo.restore("C:\\different", &mut queue, &mut selection), 0);
    }
}
