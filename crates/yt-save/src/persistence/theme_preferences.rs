use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMode {
    #[default]
    Dark,
    Light,
}

impl ColorMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
        }
    }

    pub fn from_label(value: &str) -> Option<Self> {
        match value {
            "Dark" => Some(Self::Dark),
            "Light" => Some(Self::Light),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccentColor {
    #[default]
    Violet,
    Blue,
    Teal,
    Rose,
}

impl AccentColor {
    pub fn label(self) -> &'static str {
        match self {
            Self::Violet => "Violet",
            Self::Blue => "Blue",
            Self::Teal => "Teal",
            Self::Rose => "Rose",
        }
    }

    pub fn from_label(value: &str) -> Option<Self> {
        match value {
            "Violet" => Some(Self::Violet),
            "Blue" => Some(Self::Blue),
            "Teal" => Some(Self::Teal),
            "Rose" => Some(Self::Rose),
            _ => None,
        }
    }
}

impl Store {
    pub async fn load_theme_preferences(&self) -> Result<(ColorMode, AccentColor)> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mode = setting_value(connection, "color_mode")?;
                let accent = setting_value(connection, "accent_color")?;
                Ok((
                    mode.as_deref().and_then(ColorMode::from_label).unwrap_or_default(),
                    accent.as_deref().and_then(AccentColor::from_label).unwrap_or_default(),
                ))
            })
        })
        .await
        .context("join theme preference read")?
    }

    pub async fn set_theme_preferences(
        &self,
        mode: ColorMode,
        accent: AccentColor,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                for (key, value) in [("color_mode", mode.label()), ("accent_color", accent.label())] {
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
        .context("join theme preference write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_round_trip_and_reject_unknown_values() {
        for mode in [ColorMode::Dark, ColorMode::Light] {
            assert_eq!(ColorMode::from_label(mode.label()), Some(mode));
        }
        for accent in [AccentColor::Violet, AccentColor::Blue, AccentColor::Teal, AccentColor::Rose]
        {
            assert_eq!(AccentColor::from_label(accent.label()), Some(accent));
        }
        assert_eq!(ColorMode::from_label("unknown"), None);
        assert_eq!(AccentColor::from_label("unknown"), None);
    }

    #[tokio::test]
    async fn theme_preferences_persist_and_reject_older_writes() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-theme-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(
            store.load_theme_preferences().await.unwrap(),
            (ColorMode::Dark, AccentColor::Violet)
        );
        store.set_theme_preferences(ColorMode::Light, AccentColor::Teal, 20).await.unwrap();
        store.set_theme_preferences(ColorMode::Dark, AccentColor::Rose, 10).await.unwrap();
        assert_eq!(
            store.load_theme_preferences().await.unwrap(),
            (ColorMode::Light, AccentColor::Teal)
        );
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
