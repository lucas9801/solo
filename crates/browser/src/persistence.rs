use db::{
    query,
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use gpui::{App, AppContext as _, Global, Task};
use std::collections::HashMap;
use util::ResultExt as _;
use workspace::{ItemId, WorkspaceDb, WorkspaceId};

use crate::address::{HistoryEntry, history_title, history_url};

/// The address of each open browser tab, to reopen it after a restart, the
/// pages visited (for the address bar's suggestions) and the zoom chosen for
/// each site. No form contents or scroll position.
pub struct BrowserDb(ThreadSafeConnection);

impl Domain for BrowserDb {
    const NAME: &str = stringify!(BrowserDb);

    const MIGRATIONS: &[&str] = &[
        sql!(
            CREATE TABLE browser_tabs (
                workspace_id INTEGER,
                item_id INTEGER UNIQUE,

                url TEXT,

                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        ),
        sql!(
            CREATE TABLE browser_history (
                url TEXT PRIMARY KEY,
                title TEXT,
                visits INTEGER NOT NULL,
                last_visited INTEGER NOT NULL
            ) STRICT;

            CREATE TABLE browser_zoom (
                host TEXT PRIMARY KEY,
                percent INTEGER NOT NULL
            ) STRICT;
        ),
        // Tabs an agent opened keep the agents' browsing data after a restart.
        sql!(
            ALTER TABLE browser_tabs ADD COLUMN agent_profile INTEGER NOT NULL DEFAULT 0;
        ),
    ];
}

db::static_connection!(BrowserDb, [WorkspaceDb]);

impl BrowserDb {
    query! {
        pub async fn save_tab(
            item_id: ItemId,
            workspace_id: WorkspaceId,
            url: String,
            agent_profile: bool
        ) -> Result<()> {
            INSERT OR REPLACE INTO browser_tabs(item_id, workspace_id, url, agent_profile)
            VALUES (?, ?, ?, ?)
        }
    }

    query! {
        pub fn get_tab(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<(String, bool)>> {
            SELECT url, agent_profile
            FROM browser_tabs
            WHERE item_id = ? AND workspace_id = ?
        }
    }

    // `delta` is how many visits to add when the page is already there.
    query! {
        pub async fn record_visit(
            url: String,
            title: Option<String>,
            now: i64,
            delta: i64
        ) -> Result<()> {
            INSERT INTO browser_history(url, title, visits, last_visited)
            VALUES (?, ?, 1, ?)
            ON CONFLICT(url) DO UPDATE SET
                visits = visits + ?,
                last_visited = excluded.last_visited,
                title = COALESCE(excluded.title, title)
        }
    }

    query! {
        pub async fn set_history_title(title: String, url: String) -> Result<()> {
            UPDATE browser_history SET title = ? WHERE url = ?
        }
    }

    query! {
        pub fn visited(limit: i64) -> Result<Vec<(String, Option<String>, i64, i64)>> {
            SELECT url, title, visits, last_visited
            FROM browser_history
            ORDER BY visits DESC, last_visited DESC
            LIMIT ?
        }
    }

    query! {
        pub async fn clear_history() -> Result<()> {
            DELETE FROM browser_history
        }
    }

    // Keeps the `keep` pages visited most recently.
    query! {
        pub async fn prune_history(keep: i64) -> Result<()> {
            DELETE FROM browser_history
            WHERE url NOT IN (
                SELECT url FROM browser_history ORDER BY last_visited DESC LIMIT ?
            )
        }
    }

    query! {
        pub async fn save_zoom(host: String, percent: i64) -> Result<()> {
            INSERT OR REPLACE INTO browser_zoom(host, percent) VALUES (?, ?)
        }
    }

    query! {
        pub async fn forget_zoom(host: String) -> Result<()> {
            DELETE FROM browser_zoom WHERE host = ?
        }
    }

    query! {
        pub fn zoom_levels() -> Result<Vec<(String, i64)>> {
            SELECT host, percent FROM browser_zoom
        }
    }

    /// Up to `limit` pages, the ones visited most first.
    pub fn history_entries(&self, limit: usize) -> Vec<HistoryEntry> {
        self.visited(limit as i64)
            .log_err()
            .unwrap_or_default()
            .into_iter()
            .map(|(url, title, visits, last_visited)| HistoryEntry {
                url,
                title: title.unwrap_or_default(),
                visits: visits.max(0) as u32,
                last_visited,
            })
            .collect()
    }
}

/// The most pages the history keeps. The whole table is read at start and
/// searched in memory for each key typed in the address bar.
pub const MAX_HISTORY_ROWS: usize = 5000;
/// How many are left when the limit is passed, so that the clean-up is not
/// needed again at the next page.
const HISTORY_ROWS_AFTER_CLEAN_UP: usize = 4500;

/// The pages visited, shared by all tabs: what the database has, kept in
/// memory so the address bar can search it without waiting for the database.
pub struct BrowsingHistory {
    entries: Vec<HistoryEntry>,
    max_rows: usize,
    rows_after_clean_up: usize,
}

impl Global for BrowsingHistory {}

impl Default for BrowsingHistory {
    fn default() -> Self {
        Self::with_limits(MAX_HISTORY_ROWS, HISTORY_ROWS_AFTER_CLEAN_UP)
    }
}

impl BrowsingHistory {
    pub fn with_limits(max_rows: usize, rows_after_clean_up: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_rows,
            rows_after_clean_up,
        }
    }

    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// The shared history, empty until the database has been read in the
    /// background.
    pub fn ensure_global(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }
        cx.set_global(Self::default());
        let db = BrowserDb::global(cx);
        cx.spawn(async move |cx| {
            let loaded = cx
                .background_spawn(async move { db.history_entries(MAX_HISTORY_ROWS) })
                .await;
            cx.update(|cx| cx.global_mut::<Self>().merge_loaded(loaded));
        })
        .detach();
    }

    /// Adds what the database had to what was visited since Solo started.
    pub(crate) fn merge_loaded(&mut self, loaded: Vec<HistoryEntry>) {
        for entry in loaded {
            match self.entries.iter_mut().find(|known| known.url == entry.url) {
                Some(known) => known.visits = known.visits.max(entry.visits),
                None => self.entries.push(entry),
            }
        }
    }

    /// Records that `url` finished loading. A page that is not counted as a
    /// visit (a reload, a tab restored at start) is still listed. Does nothing
    /// for pages the history leaves out (see `history_url`).
    pub fn record(
        &mut self,
        url: &str,
        title: Option<&str>,
        count_visit: bool,
        db: &BrowserDb,
        cx: &App,
    ) {
        let Some(url) = history_url(url) else {
            return;
        };
        let title = title.and_then(|title| history_title(title, &url));
        let now = unix_seconds();
        let delta = match self.entries.iter_mut().find(|entry| entry.url == url) {
            Some(entry) => {
                entry.visits += u32::from(count_visit);
                entry.last_visited = now;
                if let Some(title) = &title {
                    entry.title = title.clone();
                }
                i64::from(count_visit)
            }
            None => {
                self.entries.push(HistoryEntry {
                    url: url.clone(),
                    title: title.clone().unwrap_or_default(),
                    visits: 1,
                    last_visited: now,
                });
                0
            }
        };
        // Past the limit, the oldest go in the same task, after this page is written.
        let keep = (self.entries.len() > self.max_rows).then(|| self.clean_up());
        let db = db.clone();
        cx.background_spawn(async move {
            db.record_visit(url, title, now, delta).await.log_err();
            if let Some(keep) = keep {
                db.prune_history(keep).await.log_err();
            }
        })
        .detach();
    }

    /// The page at `url` has another title now. Pages not in the history stay out.
    pub fn set_title(&mut self, url: &str, title: &str, db: &BrowserDb, cx: &App) {
        let Some(url) = history_url(url) else {
            return;
        };
        let Some(title) = history_title(title, &url) else {
            return;
        };
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.url == url) else {
            return;
        };
        if entry.title == title {
            return;
        }
        entry.title = title.clone();
        let db = db.clone();
        cx.background_spawn(async move {
            db.set_history_title(title, url).await.log_err();
        })
        .detach();
    }

    pub fn clear(&mut self, db: &BrowserDb, cx: &App) {
        self.entries.clear();
        let db = db.clone();
        cx.background_spawn(async move {
            db.clear_history().await.log_err();
        })
        .detach();
    }

    /// Drops the pages visited longest ago from memory; returns how many are kept.
    fn clean_up(&mut self) -> i64 {
        self.entries
            .sort_by_key(|entry| std::cmp::Reverse(entry.last_visited));
        self.entries.truncate(self.rows_after_clean_up);
        self.rows_after_clean_up as i64
    }
}

fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

/// The zoom chosen for each site, shared by all tabs.
#[derive(Default)]
pub struct SiteZoom {
    percents: HashMap<String, u32>,
}

impl Global for SiteZoom {}

impl SiteZoom {
    pub fn load(db: &BrowserDb) -> Self {
        Self {
            percents: db
                .zoom_levels()
                .log_err()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(host, percent)| Some((host, u32::try_from(percent).ok()?)))
                .collect(),
        }
    }

    /// The store the app shares, read from the database on first use.
    pub fn ensure_global(cx: &mut App) {
        if !cx.has_global::<Self>() {
            let store = Self::load(&BrowserDb::global(cx));
            cx.set_global(store);
        }
    }

    pub fn percent(&self, host: &str) -> u32 {
        self.percents.get(host).copied().unwrap_or(100)
    }

    /// Remembers `percent` for `host` (100 forgets it) and saves it in the
    /// background. The task finishes when the database has it.
    pub fn remember(&mut self, host: &str, percent: u32, db: BrowserDb, cx: &App) -> Task<()> {
        let host = host.to_string();
        if percent == 100 {
            self.percents.remove(&host);
            cx.background_spawn(
                async move { db.forget_zoom(host).await.log_err().unwrap_or_default() },
            )
        } else {
            self.percents.insert(host.clone(), percent);
            cx.background_spawn(async move {
                db.save_zoom(host, i64::from(percent))
                    .await
                    .log_err()
                    .unwrap_or_default()
            })
        }
    }
}
