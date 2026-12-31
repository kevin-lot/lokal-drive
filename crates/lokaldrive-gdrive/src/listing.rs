//! Parallel listing of a whole Drive: the API pages one after the other, which takes minutes.
//! Windows of `modifiedTime` with more pages are split in two halves, listed in parallel.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use futures_util::stream::FuturesUnordered;
use futures_util::stream::StreamExt as _;
use lokaldrive_core::api::RemoteItem;
use lokaldrive_core::values::FileId;
use lokaldrive_core::values::PageToken;
use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;

/// Narrower windows are paginated instead of split (all their items share about the same
/// timestamp).
const MIN_SPLIT: Duration = Duration::from_secs(2);

/// One page of a window, items in increasing `modified` order.
pub struct Page {
    pub items: Vec<RemoteItem>,
    pub next_page_token: Option<PageToken>,
}

/// A window `[from, to)` of modification times, possibly continued by a page token.
/// `None`: no limit on this side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub from: Option<SystemTime>,
    pub page_token: Option<PageToken>,
    pub to: Option<SystemTime>,
}

/// Lists everything with up to `parallel` requests in flight.
///
/// # Errors
/// Gives the first error of `fetch`.
pub async fn list_parallel<F, Fut, E>(
    fetch: F,
    now: SystemTime,
    parallel: usize,
) -> Result<Vec<RemoteItem>, E>
where
    F: Fn(Window) -> Fut,
    Fut: Future<Output = Result<Page, E>>,
{
    // They end a little in the future, for clock skew.
    let end = now.checked_add(Duration::from_hours(24)).unwrap_or(now);
    let parallel = parallel.max(1);
    let mut queue = first_windows(end, parallel);

    let mut items: HashMap<FileId, RemoteItem> = HashMap::new();
    let mut in_flight = FuturesUnordered::new();
    loop {
        while in_flight.len() < parallel {
            let window = match queue.pop_front() {
                None => break,
                Some(window) => window,
            };
            let page = fetch(window.clone());
            in_flight.push(async move { return (window, page.await) });
        }
        let (window, page) = match in_flight.next().await {
            None => break,
            Some(done) => done,
        };
        let page = page.or_error()?;
        let last_modified = page.items.last().map(|i| return i.modified);
        for item in page.items {
            items.insert(item.id.clone(), item);
        }
        let token = match page.next_page_token {
            None => continue,
            Some(token) => token,
        };
        match last_modified.and_then(|reached| return split(reached, &window)) {
            // A dense instant: keep paginating this window.
            None => queue.push_back(Window {
                page_token: Some(token),
                ..window
            }),
            Some(halves) => queue.extend(halves),
        }
    }
    return Ok(items.into_values().collect());
}

/// As many equal windows as requests in flight, from the epoch to `end`, and one after `end`.
/// They touch each other and have no outer limit: a client can set any modification time.
fn first_windows(
    end: SystemTime,
    parallel: usize,
) -> VecDeque<Window> {
    let slices = u32::try_from(parallel).unwrap_or(u32::MAX);
    let slice = end
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .checked_div(slices)
        .unwrap_or_default();
    let mut from = None;
    let mut windows = VecDeque::new();
    for index in 1..slices {
        match slice
            .checked_mul(index)
            .and_then(|start| return UNIX_EPOCH.checked_add(start))
        {
            None => {}
            Some(edge) => {
                windows.push_back(Window {
                    from,
                    page_token: None,
                    to: Some(edge),
                });
                from = Some(edge);
            }
        }
    }
    // The last one ends exactly at `end`, whatever the rounding.
    windows.push_back(Window {
        from,
        page_token: None,
        to: Some(end),
    });
    windows.push_back(Window {
        from: Some(end),
        page_token: None,
        to: None,
    });
    return windows;
}

/// The two halves of `window` after `reached`, if progress was made and the rest is wide enough.
/// A window without an end has no half.
fn split(
    reached: SystemTime,
    window: &Window,
) -> Option<[Window; 2]> {
    let to = window.to.or_none()?;
    let rest = to.duration_since(reached).unwrap_or_default();
    if window.from.is_some_and(|from| return reached <= from) || rest <= MIN_SPLIT {
        return None;
    }
    let mid = rest
        .checked_div(2)
        .and_then(|half| return reached.checked_add(half))
        .or_none()?;
    return Some([
        Window {
            from: Some(reached),
            page_token: None,
            to: Some(mid),
        },
        Window {
            from: Some(mid),
            page_token: None,
            to: Some(to),
        },
    ]);
}

#[cfg(test)]
mod tests {
    use std::iter;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use lokaldrive_core::testing::item;
    use tokio::task;

    use super::*;

    struct Listed {
        items: Vec<RemoteItem>,
        max_in_flight: usize,
        requests: usize,
    }

    /// The requests that the served Drive counts.
    #[derive(Default)]
    struct Stats {
        in_flight: AtomicUsize,
        max_in_flight: Mutex<usize>,
        requests: AtomicUsize,
    }

    fn at(secs: u64) -> SystemTime {
        return UNIX_EPOCH.checked_add(Duration::from_secs(secs)).unwrap();
    }

    fn drive(timestamps: impl IntoIterator<Item = u64>) -> Vec<RemoteItem> {
        return timestamps
            .into_iter()
            .enumerate()
            .map(|(n, secs)| {
                let mut i = item(
                    &format!("id{n}"),
                    "text/plain",
                    &format!("f{n}"),
                    "root",
                    0,
                );
                i.modified = at(secs);
                return i;
            })
            .collect();
    }

    #[tokio::test]
    async fn empty_and_tiny_drives() {
        assert_eq!(list(vec![], 100).await.items.len(), 0);
        let one = drive([1_600_000_000]);
        assert_eq!(
            ids(&list(one.clone(), 100).await.items),
            ids(&one)
        );
    }

    #[tokio::test]
    async fn every_item_is_listed_once_despite_clusters() {
        // A spread-out history, a dense day of 3000 uploads, and 500 items sharing one instant.
        let mut timestamps: Vec<u64> = (0..2000).map(|n| return 1_000_000_000 + n * 86_400).collect();
        timestamps.extend((0..3000).map(|n| return 1_700_000_000 + n * 7));
        timestamps.extend(iter::repeat_n(1_750_000_000, 500));
        let all = drive(timestamps);
        let Listed {
            items: listed,
            max_in_flight,
            requests,
        } = list(all.clone(), 100).await;
        assert_eq!(
            listed.len(),
            all.len(),
            "no duplicates, nothing missing"
        );
        assert_eq!(ids(&listed), ids(&all));
        assert!(
            max_in_flight > 1,
            "requests ran in parallel"
        );
        // 5500 items, 100 per page: at least 55 requests, not wildly more.
        assert!(requests < 140, "{requests} requests");
    }

    fn ids(items: &[RemoteItem]) -> Vec<FileId> {
        let mut ids: Vec<_> = items.iter().map(|i| return i.id.clone()).collect();
        ids.sort();
        return ids;
    }

    #[tokio::test]
    async fn items_with_a_date_out_of_range_are_listed() {
        // A wrong clock: 1900, and the year 2100. More than one page of each.
        let mut all = drive([
            1_600_000_000,
            4_102_444_800,
            4_102_444_801,
            4_102_444_801,
        ]);
        for index in 0_u8..3 {
            let mut old = item(
                &format!("old{index}"),
                "text/plain",
                "old",
                "root",
                0,
            );
            old.modified = UNIX_EPOCH.checked_sub(Duration::from_hours(613_608)).unwrap();
            all.push(old);
        }
        assert_eq!(
            ids(&list(all.clone(), 100).await.items),
            ids(&all)
        );
        assert_eq!(
            ids(&list(all.clone(), 2).await.items),
            ids(&all)
        );
    }

    async fn list(
        items: Vec<RemoteItem>,
        page_size: usize,
    ) -> Listed {
        let items: Arc<[RemoteItem]> = Arc::from(items);
        let stats = Arc::new(Stats::default());
        let now = at(2_000_000_000);
        let listed = list_parallel(
            |w| {
                return serve(
                    Arc::clone(&items),
                    page_size,
                    Arc::clone(&stats),
                    w,
                );
            },
            now,
            8,
        )
        .await
        .unwrap();
        let max_in_flight = *stats.max_in_flight.lock().unwrap();
        return Listed {
            items: listed,
            max_in_flight,
            requests: stats.requests.load(Ordering::SeqCst),
        };
    }

    /// A Drive of `items`, served like the API: filtered by window, sorted by modification
    /// time, `page_size` per page.
    async fn serve(
        items: Arc<[RemoteItem]>,
        page_size: usize,
        stats: Arc<Stats>,
        window: Window,
    ) -> Result<Page, String> {
        let current = stats.in_flight.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        {
            let mut max = stats.max_in_flight.lock().unwrap();
            *max = (*max).max(current);
        }
        stats.requests.fetch_add(1, Ordering::SeqCst);
        task::yield_now().await;
        let mut matching: Vec<_> = items
            .iter()
            .filter(|i| {
                return window.from.is_none_or(|from| return i.modified >= from)
                    && window.to.is_none_or(|to| return i.modified < to);
            })
            .cloned()
            .collect();
        matching.sort_by(|first, second| {
            return first.modified.cmp(&second.modified).then(first.id.cmp(&second.id));
        });
        let start: usize = window.page_token.as_ref().map_or(0, |token| {
            return token.as_str().parse().unwrap();
        });
        let end = start.saturating_add(page_size).min(matching.len());
        stats.in_flight.fetch_sub(1, Ordering::SeqCst);
        return Ok(Page {
            items: matching[start..end].to_vec(),
            next_page_token: (end < matching.len()).then(|| return PageToken::at(end)),
        });
    }
}
