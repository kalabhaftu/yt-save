use super::*;

impl Store {
    /// Current subtitle choices for new jobs and automatically queued subscriptions.
    pub async fn load_subtitle_preferences(&self) -> Result<(String, SubtitleFormat, bool)> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let languages = setting_value(connection, "new_download_subtitle_languages")?
                    .as_deref()
                    .and_then(crate::model::normalize_subtitle_languages)
                    .unwrap_or_else(|| "en".to_owned());
                let format = setting_value(connection, "new_download_subtitle_format")?
                    .as_deref()
                    .and_then(SubtitleFormat::from_database_value)
                    .unwrap_or_default();
                let include_auto = setting_value(connection, "new_download_auto_subtitles")?
                    .as_deref()
                    == Some("true");
                Ok((languages, format, include_auto))
            })
        })
        .await
        .context("join subtitle preferences read")?
    }

    pub async fn set_subtitle_preferences(
        &self,
        languages: String,
        format: SubtitleFormat,
        include_auto: bool,
        updated_at: i64,
    ) -> Result<()> {
        let languages = crate::model::normalize_subtitle_languages(&languages)
            .context("invalid subtitle languages")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                for (key, value) in [
                    ("new_download_subtitle_languages", languages),
                    ("new_download_subtitle_format", format.as_database_value().to_owned()),
                    ("new_download_auto_subtitles", include_auto.to_string()),
                ] {
                    transaction.execute(
                        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                         WHERE app_settings.updated_at <= excluded.updated_at",
                        rusqlite::params![key, value, updated_at],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
        })
        .await
        .context("join subtitle preferences write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn subtitle_choices_are_validated_and_persisted() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(
            store.load_subtitle_preferences().await.unwrap(),
            ("en".to_owned(), SubtitleFormat::Vtt, false)
        );
        store
            .set_subtitle_preferences("en, fr".to_owned(), SubtitleFormat::Srt, true, 1)
            .await
            .unwrap();
        assert!(
            store
                .set_subtitle_preferences("en;bad".to_owned(), SubtitleFormat::Vtt, false, 2)
                .await
                .is_err()
        );
        assert_eq!(
            store.load_subtitle_preferences().await.unwrap(),
            ("en,fr".to_owned(), SubtitleFormat::Srt, true)
        );
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
