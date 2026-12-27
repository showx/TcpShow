//! All live tabs share one budget, one ID space and the original connection
//! lifecycle. Assign the destination while begin() holds the same mutex.
use super::{slot_cost, summary_of, Session, Store, Summary};

impl Store {
    pub(crate) fn select_tab(&self, tab: u64) {
        self.inner.lock().tab = tab;
    }

    pub(crate) fn archive_bytes(&self) -> usize {
        let inner = self.inner.lock();
        inner.heap_bytes + slot_cost(inner.sessions.capacity())
    }

    pub(crate) fn tab_counts(&self) -> std::collections::HashMap<u64, usize> {
        let mut counts = std::collections::HashMap::new();
        for s in &self.inner.lock().sessions {
            *counts.entry(s.capture.tab).or_default() += 1;
        }
        counts
    }

    pub(crate) fn in_tab(&self, tab: u64, query: &str) -> Vec<Summary> {
        let Ok(filter) = crate::filter::Query::parse(query) else {
            return Vec::new();
        };
        self.inner
            .lock()
            .sessions
            .iter()
            .filter(|s| s.capture.tab == tab && filter.matches(s))
            .map(summary_of)
            .collect()
    }

    pub(crate) fn clear_tab(&self, tab: u64) {
        let mut inner = self.inner.lock();
        let mut removed = std::collections::HashSet::new();
        inner.sessions.retain(|s| {
            if s.capture.tab == tab {
                removed.insert(s.id);
                false
            } else {
                true
            }
        });
        inner.heap_bytes = inner.sessions.iter().map(Session::heap_bytes).sum();
        self.ws.clear_matching(|id| removed.contains(&id));
        self.rpc_breaks.release(|id| removed.contains(&id));
        drop(inner);
        self.bump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::sample;

    #[test]
    fn changing_destination_preserves_inflight_session_ownership_and_global_ids() {
        let store = Store::new();
        let record = || {
            store
                .begin(sample("GET", "example", "/", "http://example/"))
                .unwrap()
        };
        let a = record();
        store.select_tab(2);
        let b = record();
        store.finish(a, |s| s.status = 202);
        let (first, _, _) = store.ws.register(a, "a".into());
        let (second, _, _) = store.ws.register(b, "b".into());
        store.select_tab(0);
        let c = record();
        assert_eq!(store.tab_counts()[&0], 2);
        assert_eq!(store.in_tab(0, "status:202")[0].id, a);
        assert_eq!(store.in_tab(2, "")[0].id, b);
        store.clear_tab(0);
        assert!(store.ws.controls(a).is_none());
        assert!(store.ws.controls(b).is_some());
        assert_eq!(store.len(), 1);
        assert!(store.detail(c).is_none());
        assert!(record() > c);
        drop((first, second));
    }
}
