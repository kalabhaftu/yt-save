use super::*;

#[derive(Clone)]
pub(super) struct Item {
    pub url: String,
    pub metadata: Option<MediaMetadata>,
    pub issue: Option<String>,
    pub selected: bool,
}

#[derive(Default)]
pub(super) struct Preview {
    pub items: Vec<Item>,
    pub created: Option<std::time::Instant>,
    pub filter: String,
}

impl Preview {
    pub fn visible(&self, item: &Item) -> bool {
        let query = self.filter.trim().to_lowercase();
        query.is_empty()
            || item.url.to_lowercase().contains(&query)
            || item.metadata.as_ref().is_some_and(|m| {
                m.title.to_lowercase().contains(&query) || m.source.to_lowercase().contains(&query)
            })
    }

    pub fn cached(&self, url: &str) -> Option<MediaMetadata> {
        if self.created.is_none_or(|time| time.elapsed() > Duration::from_secs(300)) {
            return None;
        }
        self.items.iter().find(|item| item.url == url && item.selected)?.metadata.clone()
    }

    pub fn selected_urls(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| item.selected && item.metadata.is_some() && item.issue.is_none())
            .map(|item| item.url.clone())
            .collect()
    }

    pub fn publish(&self, window: &MainWindow) {
        let rows = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| self.visible(item))
            .map(|(index, item)| {
                let detail = match &item.metadata {
                    Some(media) => format!(
                        "{} · {}",
                        media.source,
                        media.estimated_size_bytes.map_or_else(
                            || "size unknown".to_owned(),
                            |size| format_bytes(Some(size))
                        )
                    ),
                    None => item.issue.clone().unwrap_or_else(|| "Unavailable".to_owned()),
                };
                crate::BatchPreviewRow {
                    row_index: index as i32,
                    title: item
                        .metadata
                        .as_ref()
                        .map_or_else(|| item.url.clone(), |m| m.title.clone())
                        .into(),
                    detail: detail.into(),
                    selectable: item.metadata.is_some() && item.issue.is_none(),
                    selected: item.selected,
                }
            })
            .collect::<Vec<_>>();
        let selected = self.items.iter().filter(|item| item.selected).collect::<Vec<_>>();
        let mut total = Some(0u64);
        for item in &selected {
            total = total
                .and_then(|sum| item.metadata.as_ref()?.estimated_size_bytes?.checked_add(sum));
        }
        let size = total.map_or_else(|| "size unknown".to_owned(), |size| format_bytes(Some(size)));
        window.set_batch_preview_rows(ModelRc::new(VecModel::from(rows)));
        window.set_batch_preview_summary(
            format!("{} selected of {} · {size}", selected.len(), self.items.len()).into(),
        );
        window.set_batch_preview_selected_count(selected.len() as i32);
    }
}

pub(super) async fn inspect(
    engine: DownloadEngine,
    parsed: ParsedBatchUrls,
    shutdown: Arc<AtomicBool>,
) -> Preview {
    let mut items = Vec::new();
    for item in parsed.urls {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let (metadata, issue) = match engine.inspect(&item.url).await {
            Ok(metadata) if metadata.is_playlist => {
                (None, Some("Playlist links require separate entry review.".to_owned()))
            }
            Ok(metadata) => (Some(metadata), None),
            Err(error) => {
                warn!(line = item.line_number, %error, "inspect batch preview link");
                (None, Some("yt-dlp could not read this link.".to_owned()))
            }
        };
        let selected = metadata.is_some();
        items.push(Item { url: item.url, metadata, issue, selected });
    }
    for issue in parsed.issues {
        items.push(Item {
            url: issue.clone(),
            metadata: None,
            issue: Some(issue),
            selected: false,
        });
    }
    Preview { items, created: Some(std::time::Instant::now()), filter: String::new() }
}
