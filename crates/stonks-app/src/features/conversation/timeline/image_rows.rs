//! Image dependencies of measured timeline rows, keyed by message ID so list
//! splices don't require reindexing history.
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

#[derive(Default)]
pub(super) struct ImageRows {
    by_message: HashMap<String, HashMap<String, bool>>,
    by_url: HashMap<String, UrlRows>,
}

#[derive(Default)]
struct UrlRows {
    readers: usize,
    layout: HashSet<String>,
}

impl ImageRows {
    pub(super) fn record(&mut self, id: &str, reads: HashSet<(String, u32)>) {
        let mut urls = HashMap::new();
        for (url, edge) in reads {
            // Author/reply avatars and role icons reserve fixed geometry.
            // Keep other synchronous readers conservative (embed icons,
            // attachment failures, image aspect ratios, reaction pills).
            let layout = !matches!(edge, 34 | 80);
            *urls.entry(url).or_default() |= layout;
        }
        if self.by_message.get(id) == Some(&urls) {
            return;
        }
        self.remove(id);
        if urls.is_empty() {
            return;
        }
        for (url, &layout) in &urls {
            let rows = self.by_url.entry(url.clone()).or_default();
            rows.readers += 1;
            if layout {
                rows.layout.insert(id.to_owned());
            }
        }
        self.by_message.insert(id.to_owned(), urls);
    }

    pub(super) fn remove(&mut self, id: &str) {
        for (url, layout) in self.by_message.remove(id).into_iter().flatten() {
            let rows = self.by_url.get_mut(&url).expect("indexed image URL");
            if layout {
                rows.layout.remove(id);
            }
            rows.readers -= 1;
            if rows.readers == 0 {
                self.by_url.remove(&url);
            }
        }
    }

    pub(super) fn reads_any(&self, urls: &[String]) -> bool {
        urls.iter().any(|url| self.by_url.contains_key(url))
    }

    pub(super) fn affected(
        &self,
        urls: &[String],
        mut item_for: impl FnMut(&str) -> Option<usize>,
    ) -> (bool, Vec<Range<usize>>) {
        let mut repaint = false;
        let mut ids = HashSet::new();
        for url in urls {
            if let Some(rows) = self.by_url.get(url) {
                repaint = true;
                ids.extend(&rows.layout);
            }
        }
        let mut items: Vec<_> = ids.into_iter().filter_map(|id| item_for(id)).collect();
        items.sort_unstable();
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for item in items {
            match ranges.last_mut() {
                Some(range) if range.end >= item => range.end = range.end.max(item + 1),
                _ => ranges.push(item..item + 1),
            }
        }
        (repaint, ranges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads<const N: usize>(entries: [(&str, u32); N]) -> HashSet<(String, u32)> {
        entries.map(|(url, edge)| (url.to_owned(), edge)).into()
    }

    #[test]
    fn shell_only_and_fixed_size_changes_never_resolve_a_row() {
        let mut index = ImageRows::default();
        for id in 0..2_000 {
            index.record(&id.to_string(), reads([("avatar", 80), ("photo", 1280)]));
        }
        assert!(!index.reads_any(&["shell".into()]));
        assert!(index.reads_any(&["avatar".into()]));
        let no_lookup = |_: &str| panic!("no row should be resolved");
        assert_eq!(
            index.affected(&["shell".into()], no_lookup),
            (false, vec![])
        );
        assert_eq!(
            index.affected(&["avatar".into()], no_lookup),
            (true, vec![])
        );
    }

    #[test]
    fn shared_url_resolves_only_its_rows_at_current_indexes_and_coalesces() {
        let mut index = ImageRows::default();
        for item in 0..2_000 {
            let url = format!("photo-{item}");
            index.record(&item.to_string(), reads([(&url, 1280)]));
        }
        index.record("17", reads([("shared", 32), ("photo-18", 1280)]));
        index.record("18", reads([("shared", 1280), ("photo-18", 1280)]));
        index.record("110", reads([("shared", 1280)]));
        let mut lookups = 0;
        let (repaint, ranges) = index.affected(&["shared".into(), "photo-18".into()], |id| {
            lookups += 1;
            // A prepend moves indices, but not the message IDs we recorded.
            Some(id.parse::<usize>().unwrap() + 51)
        });
        assert!(repaint);
        assert_eq!(lookups, 3);
        assert_eq!(ranges, [68..70, 161..162]);
    }

    #[test]
    fn new_reads_replace_old_dependencies_and_deletion_removes_them() {
        let mut index = ImageRows::default();
        index.record("row", reads([("old", 1280), ("shared", 80)]));
        index.record("row", reads([("shared", 80), ("shared", 32)]));
        assert_eq!(index.affected(&["old".into()], |_| None), (false, vec![]));
        assert_eq!(
            index.affected(&["shared".into()], |_| Some(1)),
            (true, vec![1..2])
        );
        index.remove("row");
        assert_eq!(
            index.affected(&["shared".into()], |_| None),
            (false, vec![])
        );
    }
}
