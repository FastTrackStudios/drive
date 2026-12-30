//! The node keeps display data outside the synced rights document. A grant
//! points at an immutable snapshot so a concurrent publish cannot mix versions.
use super::*;
use std::{path::PathBuf, sync::Arc};

#[derive(Clone)]
pub(crate) struct Store {
    root: PathBuf,
    pub(super) key: ring::hmac::Key,
    writes: Arc<tokio::sync::Mutex<()>>,
    warned: Arc<std::sync::Once>,
}

#[derive(Serialize, Deserialize)]
struct Display {
    artwork: Option<String>,
    waves: Vec<Vec<f32>>,
}

impl Store {
    pub(crate) fn new(data: &std::path::Path, key: ring::hmac::Key) -> Self {
        Self {
            root: data.join("review-display"),
            key,
            writes: Default::default(),
            warned: Arc::new(std::sync::Once::new()),
        }
    }

    pub(super) async fn save(&self, a: &mut Album) -> Result<Option<String>> {
        let display = Display {
            artwork: a.artwork.take(),
            waves: a
                .songs
                .iter_mut()
                .flat_map(|s| &mut s.versions)
                .map(|v| std::mem::take(&mut v.waveform))
                .collect(),
        };
        if display.artwork.is_none() && display.waves.iter().all(Vec::is_empty) {
            return Ok(None);
        }
        let root = self.root.clone();
        let writes = self.writes.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&display).map_err(|_| SAVE)?;
            let name = blake3::hash(&bytes).to_hex().to_string();
            let path = root.join(&name);
            let _guard = writes.blocking_lock();
            if std::fs::read(&path).as_deref().ok() != Some(bytes.as_slice()) {
                std::fs::create_dir_all(root).map_err(|_| SAVE)?;
                crate::write_atomic(&path, &bytes).map_err(|_| SAVE)?;
            }
            Ok(Some(name))
        })
        .await
        .map_err(|_| SAVE)?
    }

    async fn read_display(&self, name: &str) -> Option<Display> {
        if !drive_files::blob::valid_hash(name) {
            return None;
        }
        let bytes = tokio::fs::read(self.root.join(name)).await.ok()?;
        if blake3::hash(&bytes).to_hex().as_str() != name {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }

    pub(super) async fn fill(&self, g: &mut Grant) {
        let Some(name) = &g.display else { return };
        // Restoring documents alone still restores the selection and notes.
        // Check all columns before attaching anything to a version.
        let count: usize = g.selection.songs.iter().map(|s| s.versions.len()).sum();
        let Some(data) = self
            .read_display(name)
            .await
            .filter(|d| d.waves.len() == count)
        else {
            self.warned.call_once(||tracing::warn!("Review display data unavailable. Serving reviews without missing artwork and waveforms."));
            return;
        };
        g.selection.artwork = data.artwork;
        let versions = g.selection.songs.iter_mut().flat_map(|s| &mut s.versions);
        for (v, wave) in versions.zip(data.waves) {
            v.waveform = wave;
        }
    }
}
