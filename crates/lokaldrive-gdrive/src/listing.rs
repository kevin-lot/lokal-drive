//! Parallel listing of a whole Drive.
//!
//! The API only paginates sequentially (each page token comes from the previous page): a
//! large Drive takes minutes to list. The listing is therefore split into windows of
//! `modifiedTime`, each listed in time order. When a window has more than one page, the last
//! item of its first page tells how far that page went, and the rest of the window is split
//! in two halves listed in parallel. Dense periods (a folder of thousands of files uploaded in
//! one day) are split as finely as needed; items read twice at a boundary are deduplicated.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use lokaldrive_core::RemoteItem;

/// Narrower windows are paginated instead of split (all their items share about the same
/// timestamp).
const MIN_SPLIT: Duration = Duration::from_secs(2);

/// One page of a window, items in increasing `modified` order.
pub struct Page {
    pub items: Vec<RemoteItem>,
    pub next_page_token: Option<String>,
}

/// A window `[from, to)` of modification times, possibly continued by a page token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub from: SystemTime,
    pub page_token: Option<String>,
    pub to: SystemTime,
}

/// Lists everything with up to `parallel` requests in flight.
pub async fn list_parallel<F, Fut, E>(
    fetch: F,
    now: SystemTime,
    parallel: usize,
) -> Result<Vec<RemoteItem>, E>
where
    F: Fn(Window) -> Fut,
    Fut: Future<Output = Result<Page, E>>,
{
    // Start with as many equal windows as requests in flight, from the epoch (clients may
    // set old modification times) to slightly in the future (clock skew).
    let end = now + Duration::from_hours(24);
    let span = end.duration_since(UNIX_EPOCH).unwrap_or_default();
    let parallel = parallel.max(1);
    let slices = u32::try_from(parallel).unwrap_or(u32::MAX);
    let mut queue: VecDeque<Window> = (0..slices)
        .map(|i| Window {
            from: UNIX_EPOCH + span / slices * i,
            page_token: None,
            to: window_end(end, i, slices, span),
        })
        .collect();

    let mut items: HashMap<String, RemoteItem> = HashMap::new();
    let mut in_flight = FuturesUnordered::new();
    loop {
        while in_flight.len() < parallel
            && let Some(window) = queue.pop_front()
        {
            let page = fetch(window.clone());
            in_flight.push(async move { (window, page.await) });
        }
        let (window, page) = match in_flight.next().await {
            Some((window, page)) => (window, page),
            _ => break,
        };
        let page = page?;
        let last_modified = page.items.last().map(|i| i.modified);
        for item in page.items {
            items.insert(item.id.clone(), item);
        }
        let token = match page.next_page_token {
            None => continue,
            Some(token) => token,
        };
        match last_modified {
            // Progress was made and the rest is wide enough: split it.
            Some(reached)
                if reached > window.from
                    && window.to.duration_since(reached).unwrap_or_default() > MIN_SPLIT =>
            {
                let mid = reached + window.to.duration_since(reached).unwrap_or_default() / 2;
                queue.push_back(Window {
                    from: reached,
                    page_token: None,
                    to: mid,
                });
                queue.push_back(Window {
                    from: mid,
                    page_token: None,
                    to: window.to,
                });
            }
            // A dense instant: keep paginating this window.
            _ => queue.push_back(Window {
                page_token: Some(token),
                ..window
            }),
        }
    }
    Ok(items.into_values().collect())
}

/// End of the `i`th of `slices` equal windows over `span`: the last one ends exactly at `end`,
/// whatever the rounding.
fn window_end(end: SystemTime, i: u32, slices: u32, span: Duration) -> SystemTime {
    if i + 1 == slices {
        return end;
    }
    UNIX_EPOCH + span / slices * (i + 1)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use lokaldrive_core::testing::item;

    fn drive(timestamps: impl IntoIterator<Item = u64>) -> Vec<RemoteItem> {
        timestamps
            .into_iter()
            .enumerate()
            .map(|(n, secs)| {
                let mut i = item(&format!("id{n}"), "text/plain", &format!("f{n}"), "root", 0);
                i.modified = UNIX_EPOCH + Duration::from_secs(secs);
                i
            })
            .collect()
    }

    #[tokio::test]
    async fn empty_and_tiny_drives() {
        assert_eq!(list(vec![], 100).await.0.len(), 0);
        let one = drive([1_600_000_000]);
        assert_eq!(ids(&list(one.clone(), 100).await.0), ids(&one));
    }

    #[tokio::test]
    async fn every_item_is_listed_once_despite_clusters() {
        // A spread-out history, a dense day of 3000 uploads, and 500 items sharing one instant.
        let mut timestamps: Vec<u64> = (0..2000).map(|n| 1_000_000_000 + n * 86_400).collect();
        timestamps.extend((0..3000).map(|n| 1_700_000_000 + n * 7));
        timestamps.extend(std::iter::repeat_n(1_750_000_000, 500));
        let all = drive(timestamps);
        let (listed, requests, max_in_flight) = list(all.clone(), 100).await;
        assert_eq!(listed.len(), all.len(), "no duplicates, nothing missing");
        assert_eq!(ids(&listed), ids(&all));
        assert!(max_in_flight > 1, "requests ran in parallel");
        // 5500 items, 100 per page: at least 55 requests, not wildly more.
        assert!(requests < 140, "{requests} requests");
    }

    fn ids(items: &[RemoteItem]) -> Vec<String> {
        let mut ids: Vec<_> = items.iter().map(|i| i.id.clone()).collect();
        ids.sort();
        ids
    }

    async fn list(items: Vec<RemoteItem>, page_size: usize) -> (Vec<RemoteItem>, usize, usize) {
        let items = Arc::new(items);
        let stats = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0), Mutex::new(0)));
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let listed = list_parallel(
            |w| serve(Arc::clone(&items), page_size, Arc::clone(&stats), w),
            now,
            8,
        )
        .await
        .unwrap();
        let requests = stats.1.load(Ordering::SeqCst);
        let max = *stats.2.lock().unwrap();
        (listed, requests, max)
    }

    /// A Drive of `items`, served like the API: filtered by window, sorted by modification
    /// time, `page_size` per page.
    async fn serve(
        items: Arc<Vec<RemoteItem>>,
        page_size: usize,
        stats: Arc<(AtomicUsize, AtomicUsize, Mutex<usize>)>,
        window: Window,
    ) -> Result<Page, String> {
        let current = stats.0.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut max = stats.2.lock().unwrap();
            *max = (*max).max(current);
        }
        stats.1.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        let mut matching: Vec<_> = items
            .iter()
            .filter(|i| i.modified >= window.from && i.modified < window.to)
            .cloned()
            .collect();
        matching.sort_by(|a, b| a.modified.cmp(&b.modified).then(a.id.cmp(&b.id)));
        let start: usize = window
            .page_token
            .as_deref()
            .map_or(0, |t| t.parse().unwrap());
        let end = (start + page_size).min(matching.len());
        stats.0.fetch_sub(1, Ordering::SeqCst);
        Ok(Page {
            items: matching[start..end].to_vec(),
            next_page_token: (end < matching.len()).then(|| end.to_string()),
        })
    }
}
