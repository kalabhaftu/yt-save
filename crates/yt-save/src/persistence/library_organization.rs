//! Library favorites and collections reference completed downloads without moving files.
use super::*;

const MAX_COLLECTIONS: i64 = 100;

#[derive(Clone, Debug)]
pub struct LibraryCollection {
    pub id: String,
    pub name: String,
    pub member_count: usize,
    pub notes: String,
    pub tags: String,
}

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS library_favorites (
            download_id TEXT PRIMARY KEY REFERENCES downloads(id) ON DELETE CASCADE
         );
         CREATE TABLE IF NOT EXISTS library_collections (
            id TEXT PRIMARY KEY, name TEXT NOT NULL COLLATE NOCASE UNIQUE
         );
         CREATE TABLE IF NOT EXISTS library_collection_members (
            collection_id TEXT NOT NULL REFERENCES library_collections(id) ON DELETE CASCADE,
            download_id TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
            PRIMARY KEY (collection_id, download_id)
         );
         CREATE TABLE IF NOT EXISTS library_collection_annotations (
            collection_id TEXT PRIMARY KEY REFERENCES library_collections(id) ON DELETE CASCADE,
            notes TEXT NOT NULL DEFAULT '', tags TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

fn collection_name(name: &str) -> Result<String> {
    let name = name.trim();
    anyhow::ensure!(
        !name.is_empty()
            && name.chars().count() <= 80
            && !name.chars().any(char::is_control)
            && !name.eq_ignore_ascii_case("All collections"),
        "Collection names must contain 1–80 visible characters."
    );
    Ok(name.to_owned())
}

impl Store {
    pub async fn library_favorite_ids(&self) -> Result<HashSet<String>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement =
                    connection.prepare("SELECT download_id FROM library_favorites")?;
                let ids =
                    statement.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
        })
        .await
        .context("Join favorite read")?
    }

    pub async fn set_library_favorite(&self, id: String, favorite: bool) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                if favorite {
                    let changed = connection.execute(
                        "INSERT OR IGNORE INTO library_favorites (download_id)
                     SELECT id FROM downloads WHERE id = ?1 AND status = 'Completed'",
                        [&id],
                    )?;
                    let exists: bool = connection.query_row(
                        "SELECT EXISTS(SELECT 1 FROM library_favorites WHERE download_id = ?1)",
                        [&id],
                        |row| row.get(0),
                    )?;
                    anyhow::ensure!(
                        changed == 1 || exists,
                        "Only completed downloads can be favorited."
                    );
                } else {
                    connection
                        .execute("DELETE FROM library_favorites WHERE download_id = ?1", [&id])?;
                }
                Ok(())
            })
        })
        .await
        .context("Join favorite write")?
    }

    pub async fn library_collections(&self) -> Result<Vec<LibraryCollection>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT c.id, c.name, count(m.download_id), coalesce(a.notes, ''), coalesce(a.tags, '')
                 FROM library_collections c
                 LEFT JOIN library_collection_members m ON m.collection_id = c.id
                 LEFT JOIN library_collection_annotations a ON a.collection_id = c.id
                 GROUP BY c.id, c.name, a.notes, a.tags ORDER BY c.name COLLATE NOCASE, c.id",
                )?;
                let collections = statement
                    .query_map([], |row| {
                        Ok(LibraryCollection {
                            id: row.get(0)?,
                            name: row.get(1)?,
                            member_count: row.get::<_, i64>(2)? as usize,
                            notes: row.get(3)?,
                            tags: row.get(4)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(collections)
            })
        })
        .await
        .context("Join collection read")?
    }

    pub async fn create_library_collection(&self, name: String) -> Result<String> {
        let name = collection_name(&name)?;
        let id = uuid::Uuid::new_v4().to_string();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let count: i64 =
                    tx.query_row("SELECT count(*) FROM library_collections", [], |row| row.get(0))?;
                anyhow::ensure!(count < MAX_COLLECTIONS, "At most 100 collections are supported.");
                tx.execute(
                    "INSERT INTO library_collections (id, name) VALUES (?1, ?2)",
                    rusqlite::params![id, name],
                )?;
                tx.commit()?;
                Ok(id)
            })
        })
        .await
        .context("Join collection creation")?
    }

    pub async fn delete_library_collection(&self, id: String) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute("DELETE FROM library_collections WHERE id = ?1", [&id])?;
                Ok(())
            })
        })
        .await
        .context("Join collection removal")?
    }

    /// Returns false if the collection was deleted or a newer write already exists.
    pub async fn set_library_collection_annotations(
        &self,
        id: String,
        notes: String,
        tags: String,
        updated_at: i64,
    ) -> Result<bool> {
        let (notes, tags) = crate::model::normalize_download_annotations(&notes, &tags)
            .map_err(anyhow::Error::msg)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let changed = connection.execute(
                    "INSERT INTO library_collection_annotations (collection_id, notes, tags, updated_at)
                     SELECT id, ?2, ?3, ?4 FROM library_collections WHERE id = ?1
                     ON CONFLICT(collection_id) DO UPDATE SET notes = excluded.notes,
                         tags = excluded.tags, updated_at = excluded.updated_at
                     WHERE library_collection_annotations.updated_at <= excluded.updated_at",
                    rusqlite::params![id, notes, tags, updated_at],
                )?;
                Ok(changed > 0)
            })
        })
        .await
        .context("Join collection annotation write")?
    }

    pub async fn library_collection_members(&self, collection: String) -> Result<HashSet<String>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT download_id FROM library_collection_members WHERE collection_id = ?1",
                )?;
                let ids = statement
                    .query_map([collection], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
        })
        .await
        .context("Join collection members read")?
    }

    pub async fn library_memberships_for(&self, download: String) -> Result<HashSet<String>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT collection_id FROM library_collection_members WHERE download_id = ?1",
                )?;
                let ids = statement
                    .query_map([download], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
        })
        .await
        .context("Join download memberships read")?
    }

    pub async fn set_library_collection_member(
        &self,
        collection: String,
        download: String,
        member: bool,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            if member {
                connection.execute(
                    "INSERT OR IGNORE INTO library_collection_members (collection_id, download_id)
                     SELECT c.id, d.id FROM library_collections c CROSS JOIN downloads d
                     WHERE c.id = ?1 AND d.id = ?2 AND d.status = 'Completed'",
                    rusqlite::params![collection, download],
                )?;
                let exists: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM library_collection_members WHERE collection_id = ?1 AND download_id = ?2)",
                    rusqlite::params![collection, download], |row| row.get(0),
                )?;
                anyhow::ensure!(exists, "Collection or completed download was not found.");
            } else {
                connection.execute("DELETE FROM library_collection_members WHERE collection_id = ?1 AND download_id = ?2", rusqlite::params![collection, download])?;
            }
            Ok(())
        })).await.context("Join collection membership write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn organization_preserves_files_and_cascades_membership() {
        let dir = std::env::temp_dir().join(format!("yt-save-library-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.sqlite")).unwrap();
        assert!(store.create_library_collection(" ALL Collections ".into()).await.is_err());
        let mut record =
            DownloadRecord::queued("item".into(), "https://example.test/item".into(), 1);
        record.status = "Completed".into();
        store.save_download(record).await.unwrap();
        store.set_library_favorite("item".into(), true).await.unwrap();
        let collection = store.create_library_collection(" Music ".into()).await.unwrap();
        assert!(store.create_library_collection("music".into()).await.is_err());
        store.set_library_collection_member(collection.clone(), "item".into(), true).await.unwrap();
        assert!(store.library_favorite_ids().await.unwrap().contains("item"));
        assert_eq!(store.library_collections().await.unwrap()[0].member_count, 1);
        store.delete_library_collection(collection.clone()).await.unwrap();
        assert!(store.library_collection_members(collection).await.unwrap().is_empty());
        assert!(store.library_favorite_ids().await.unwrap().contains("item"));
        assert!(store.set_library_favorite("missing".into(), true).await.is_err());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn collection_annotations_are_validated_persisted_and_cascaded() {
        let dir =
            std::env::temp_dir().join(format!("yt-save-collection-notes-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.sqlite")).unwrap();
        let id = store.create_library_collection("Music".into()).await.unwrap();
        assert!(
            store
                .set_library_collection_annotations(
                    id.clone(),
                    "  Live recordings  ".into(),
                    "Jazz, jazz, Live".into(),
                    20,
                )
                .await
                .unwrap()
        );
        assert!(
            !store
                .set_library_collection_annotations(id.clone(), "old".into(), "".into(), 10,)
                .await
                .unwrap()
        );
        assert!(
            store
                .set_library_collection_annotations(id.clone(), "x".repeat(4001), "".into(), 30,)
                .await
                .is_err()
        );
        assert!(
            !store
                .set_library_collection_annotations("missing".into(), "".into(), "".into(), 30,)
                .await
                .unwrap()
        );
        let collections = store.library_collections().await.unwrap();
        assert_eq!(collections[0].notes, "Live recordings");
        assert_eq!(collections[0].tags, "Jazz, Live");
        store.delete_library_collection(id.clone()).await.unwrap();
        store
            .with_connection(|connection| {
                let count: i64 = connection.query_row(
                    "SELECT count(*) FROM library_collection_annotations WHERE collection_id = ?1",
                    [&id],
                    |row| row.get(0),
                )?;
                assert_eq!(count, 0);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
