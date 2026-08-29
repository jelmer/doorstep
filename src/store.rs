//! Reading and writing the parcels directory.
//!
//! The directory is scanned per request rather than cached: a personal
//! inbox produces hundreds of parcels at most, and mailsift writes to
//! the same directory while we run, so a rescan is how we notice new
//! parcels at all.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use tracing::warn;

use crate::parcel::Parcel;

/// The parcels directory mailsift files into.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Load every parcel in the directory, newest activity first.
    ///
    /// A file that fails to parse is logged and skipped: one parcel
    /// mailsift wrote badly, or a half-written file we caught mid-copy,
    /// shouldn't take the whole dashboard down.
    pub fn load_all(&self) -> Result<Vec<Parcel>> {
        let entries = fs::read_dir(&self.dir)
            .with_context(|| format!("reading parcels dir {}", self.dir.display()))?;

        let mut parcels = Vec::new();
        for entry in entries {
            let entry =
                entry.with_context(|| format!("iterating parcels dir {}", self.dir.display()))?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            if !entry.file_type()?.is_file() {
                continue;
            }
            match Parcel::load(&path) {
                Ok(parcel) => parcels.push(parcel),
                Err(e) => warn!(path = %path.display(), error = %e, "skipping unreadable parcel"),
            }
        }

        parcels.sort_by(|a, b| {
            b.last_activity()
                .cmp(&a.last_activity())
                .then_with(|| a.tracking_number.cmp(&b.tracking_number))
        });
        Ok(parcels)
    }

    /// Load one parcel by tracking number.
    pub fn load(&self, tracking_number: &str) -> Result<Option<Parcel>> {
        let path = self.path_for(tracking_number)?;
        if !path.exists() {
            return Ok(None);
        }
        Parcel::load(&path).map(Some)
    }

    /// Write a parcel document back, atomically: write a sibling
    /// temporary file and rename over the target, so a reader (mailsift
    /// or our own web handlers) never sees a half-written record.
    pub fn write(&self, path: &Path, document: &Value) -> Result<()> {
        let body = serde_json::to_vec_pretty(document).context("serialising parcel")?;
        let parent = path
            .parent()
            .with_context(|| format!("parcel path {} has no parent", path.display()))?;

        let tmp = parent.join(format!(
            ".{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("parcel.json")
        ));
        let mut file =
            fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(&body)
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", tmp.display()))?;
        drop(file);

        fs::rename(&tmp, path)
            .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
        Ok(())
    }

    /// Resolve a tracking number to its file, rejecting anything that
    /// would escape the parcels directory. Tracking numbers reach us
    /// from URL paths, so this is a traversal guard, not a formality.
    fn path_for(&self, tracking_number: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            !tracking_number.is_empty()
                && tracking_number
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "invalid tracking number {tracking_number:?}"
        );
        Ok(self.dir.join(format!("{tracking_number}.json")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store_with(files: &[(&str, Value)]) -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        for (name, body) in files {
            fs::write(
                tmp.path().join(name),
                serde_json::to_vec_pretty(body).unwrap(),
            )
            .unwrap();
        }
        let store = Store::new(tmp.path().to_path_buf());
        (tmp, store)
    }

    #[test]
    fn loads_and_sorts_by_activity() {
        let (_tmp, store) = store_with(&[
            (
                "OLD.json",
                json!({"trackingNumber": "OLD", "receivedAt": "2026-08-01T09:00:00Z"}),
            ),
            (
                "NEW.json",
                json!({"trackingNumber": "NEW", "receivedAt": "2026-08-09T09:00:00Z"}),
            ),
        ]);
        let parcels = store.load_all().unwrap();
        assert_eq!(parcels.len(), 2);
        assert_eq!(parcels[0].tracking_number, "NEW");
        assert_eq!(parcels[1].tracking_number, "OLD");
    }

    #[test]
    fn skips_non_json_and_unparseable_files() {
        let (tmp, store) = store_with(&[("GOOD.json", json!({"trackingNumber": "GOOD"}))]);
        fs::write(tmp.path().join("notes.txt"), "ignore me").unwrap();
        fs::write(tmp.path().join("BAD.json"), "{not json").unwrap();
        // A record with no tracking number is unusable, not fatal.
        fs::write(tmp.path().join("EMPTY.json"), "{}").unwrap();

        let parcels = store.load_all().unwrap();
        assert_eq!(parcels.len(), 1);
        assert_eq!(parcels[0].tracking_number, "GOOD");
    }

    #[test]
    fn missing_dir_is_an_error() {
        let store = Store::new(PathBuf::from("/nonexistent/parcels"));
        assert!(store.load_all().is_err());
    }

    #[test]
    fn load_by_tracking_number() {
        let (_tmp, store) = store_with(&[("TQ1.json", json!({"trackingNumber": "TQ1"}))]);
        assert_eq!(store.load("TQ1").unwrap().unwrap().tracking_number, "TQ1");
        assert!(store.load("NOPE").unwrap().is_none());
    }

    #[test]
    fn traversal_attempts_are_rejected() {
        let (_tmp, store) = store_with(&[]);
        for evil in ["../secret", "a/b", "..", "", "x/../../y", "a.json"] {
            assert!(
                store.load(evil).is_err(),
                "expected {evil:?} to be rejected"
            );
        }
    }

    #[test]
    fn write_replaces_atomically_and_leaves_no_temp_file() {
        let (tmp, store) = store_with(&[("TQ1.json", json!({"trackingNumber": "TQ1"}))]);
        let path = tmp.path().join("TQ1.json");
        store
            .write(
                &path,
                &json!({"trackingNumber": "TQ1", "deliveryStatus": "Delivered"}),
            )
            .unwrap();

        let reloaded = store.load("TQ1").unwrap().unwrap();
        assert_eq!(reloaded.status, crate::parcel::DeliveryStatus::Delivered);

        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert_eq!(leftovers, Vec::<String>::new());
    }
}
