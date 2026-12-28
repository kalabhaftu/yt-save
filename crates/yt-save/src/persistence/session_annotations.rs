use super::*;

/// Local notes and tags attached to a named download session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionAnnotation {
    pub session_id: String,
    pub notes: String,
    pub tags: String,
    pub updated_at: i64,
}

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_annotations (
            session_id TEXT PRIMARY KEY NOT NULL REFERENCES download_sessions(id) ON DELETE CASCADE,
            notes TEXT NOT NULL DEFAULT '', tags TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

impl Store {
    pub async fn session_annotation(
        &self,
        session_id: String,
    ) -> Result<Option<SessionAnnotation>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            Ok(connection.query_row(
                "SELECT s.id, coalesce(a.notes, ''), coalesce(a.tags, ''), coalesce(a.updated_at, s.updated_at)
                 FROM download_sessions s LEFT JOIN session_annotations a ON a.session_id = s.id WHERE s.id = ?1",
                [session_id],
                |row| Ok(SessionAnnotation { session_id: row.get(0)?, notes: row.get(1)?, tags: row.get(2)?, updated_at: row.get(3)? }),
            ).optional()?)
        })).await.context("join session annotation read")?
    }

    /// Return false for a missing session or an older write. Session deletion cascades to annotations.
    pub async fn set_session_annotation(&self, annotation: SessionAnnotation) -> Result<bool> {
        let (notes, tags) =
            crate::model::normalize_download_annotations(&annotation.notes, &annotation.tags)
                .map_err(anyhow::Error::msg)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            let count = connection.execute(
                "INSERT INTO session_annotations (session_id, notes, tags, updated_at)
                 SELECT id, ?2, ?3, ?4 FROM download_sessions WHERE id = ?1
                 ON CONFLICT(session_id) DO UPDATE SET notes = excluded.notes, tags = excluded.tags,
                   updated_at = excluded.updated_at WHERE session_annotations.updated_at <= excluded.updated_at",
                rusqlite::params![annotation.session_id, notes, tags, annotation.updated_at],
            )?;
            Ok(count == 1)
        })).await.context("join session annotation write")?
    }

    /// Load annotations in one query for the session list and its local search.
    pub async fn list_session_annotations(&self) -> Result<HashMap<String, SessionAnnotation>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT session_id, notes, tags, updated_at FROM session_annotations",
                )?;
                let rows = statement.query_map([], |row| {
                    Ok(SessionAnnotation {
                        session_id: row.get(0)?,
                        notes: row.get(1)?,
                        tags: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                })?;
                let mut annotations = HashMap::new();
                for row in rows {
                    let annotation = row?;
                    annotations.insert(annotation.session_id.clone(), annotation);
                }
                Ok(annotations)
            })
        })
        .await
        .context("join session annotation search")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn annotations_validate_search_and_cascade() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-session-notes-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        store.with_connection(|connection| {
            connection.execute("INSERT INTO download_sessions (id, name, settings, created_at, updated_at) VALUES ('s', 'Study', '{}', 1, 1)", [])?;
            Ok(())
        }).unwrap();
        let annotation = SessionAnnotation {
            session_id: "s".into(),
            notes: "  Café notes ".into(),
            tags: "École, école".into(),
            updated_at: 5,
        };
        assert!(store.set_session_annotation(annotation.clone()).await.unwrap());
        assert!(
            !store
                .set_session_annotation(SessionAnnotation { updated_at: 4, ..annotation.clone() })
                .await
                .unwrap()
        );
        assert!(
            !store
                .set_session_annotation(SessionAnnotation {
                    session_id: "missing".into(),
                    ..annotation.clone()
                })
                .await
                .unwrap()
        );
        assert!(
            store
                .set_session_annotation(SessionAnnotation { notes: "x".repeat(4001), ..annotation })
                .await
                .is_err()
        );
        let saved = store.session_annotation("s".into()).await.unwrap().unwrap();
        assert_eq!(saved.notes, "Café notes");
        assert_eq!(saved.tags, "École");
        assert_eq!(store.list_session_annotations().await.unwrap().get("s"), Some(&saved));
        assert!(store.delete_download_session("s".into()).await.unwrap());
        assert!(store.session_annotation("s".into()).await.unwrap().is_none());
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
