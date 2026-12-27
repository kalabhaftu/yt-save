use super::*;
use crate::command_palette::PaletteShortcut;

impl Store {
    pub async fn load_palette_shortcut(&self) -> Result<PaletteShortcut> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let Some(json) = setting_value(connection, "palette_shortcut")? else {
                    return Ok(PaletteShortcut::default());
                };
                let shortcut: PaletteShortcut =
                    serde_json::from_str(&json).context("decode palette shortcut")?;
                shortcut.validate().map_err(anyhow::Error::msg)?;
                Ok(shortcut)
            })
        })
        .await
        .context("join palette shortcut read")?
    }

    pub async fn set_palette_shortcut(
        &self,
        shortcut: PaletteShortcut,
        updated_at: i64,
    ) -> Result<()> {
        shortcut.validate().map_err(anyhow::Error::msg)?;
        let json = serde_json::to_string(&shortcut).context("encode palette shortcut")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            connection.execute(
                "INSERT INTO app_settings (key, value, updated_at) VALUES ('palette_shortcut', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                 WHERE app_settings.updated_at <= excluded.updated_at",
                rusqlite::params![json, updated_at],
            )?;
            Ok(())
        }))
        .await
        .context("join palette shortcut write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shortcut_persists_and_rejects_invalid_and_stale_writes() {
        let dir = std::env::temp_dir().join(format!("yt-save-shortcut-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.sqlite")).unwrap();
        assert_eq!(store.load_palette_shortcut().await.unwrap(), PaletteShortcut::default());
        let shortcut = PaletteShortcut { key: 'P', ..Default::default() };
        store.set_palette_shortcut(shortcut.clone(), 20).await.unwrap();
        store.set_palette_shortcut(PaletteShortcut::default(), 10).await.unwrap();
        assert!(
            store
                .set_palette_shortcut(PaletteShortcut { key: 'C', ..Default::default() }, 30)
                .await
                .is_err()
        );
        assert_eq!(store.load_palette_shortcut().await.unwrap(), shortcut);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
