use db::{
    query,
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use workspace::{ItemId, WorkspaceDb, WorkspaceId};

/// The address of each open browser tab, to reopen it after a restart. Only the
/// address is kept: no history, form contents or scroll position.
pub struct BrowserDb(ThreadSafeConnection);

impl Domain for BrowserDb {
    const NAME: &str = stringify!(BrowserDb);

    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE browser_tabs (
            workspace_id INTEGER,
            item_id INTEGER UNIQUE,

            url TEXT,

            PRIMARY KEY(workspace_id, item_id),
            FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
            ON DELETE CASCADE
        ) STRICT;
    ),
    // Tabs an agent opened keep the agents' browsing data after a restart.
    sql!(
        ALTER TABLE browser_tabs ADD COLUMN agent_profile INTEGER NOT NULL DEFAULT 0;
    )];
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
}
