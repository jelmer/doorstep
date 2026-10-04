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

/// Whether a save call created a new record or replaced an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    Created,
    Replaced,
}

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

    /// Save a parcel document under the given tracking number, returning
    /// whether it created a new file or replaced an existing one.
    pub fn save(&self, tracking_number: &str, document: &Value) -> Result<SaveOutcome> {
        let path = self.path_for(tracking_number)?;
        let existed = path.exists();
        self.write(&path, document)?;
        Ok(if existed {
            SaveOutcome::Replaced
        } else {
            SaveOutcome::Created
        })
    }

    /// Save a parcel document only if there is no record under that
    /// tracking number yet, returning whether it was written.
    ///
    /// The check and the write are a single step: the new file is
    /// hard-linked into place, which fails when the name is taken.
    /// mailsift files into the same directory while we run, so looking
    /// first and saving second could replace a record it had only just
    /// created.
    pub fn create(&self, tracking_number: &str, document: &Value) -> Result<bool> {
        let path = self.path_for(tracking_number)?;
        let tmp = self.write_temp(&path, document)?;
        let linked = fs::hard_link(&tmp, &path);
        fs::remove_file(&tmp).with_context(|| format!("removing {}", tmp.display()))?;
        match linked {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => {
                Err(e).with_context(|| format!("linking {} to {}", tmp.display(), path.display()))
            }
        }
    }

    /// Remove a parcel file, returning whether one was actually there.
    pub fn delete(&self, tracking_number: &str) -> Result<bool> {
        let path = self.path_for(tracking_number)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }

    /// Write a parcel document back, atomically: write a sibling
    /// temporary file and rename over the target, so a reader (mailsift
    /// or our own web handlers) never sees a half-written record.
    pub fn write(&self, path: &Path, document: &Value) -> Result<()> {
        let tmp = self.write_temp(path, document)?;
        fs::rename(&tmp, path)
            .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
        Ok(())
    }

    /// Write a parcel document to a temporary file next to its target,
    /// returning where it went.
    fn write_temp(&self, path: &Path, document: &Value) -> Result<PathBuf> {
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
        Ok(tmp)
    }

    /// Whether a tracking number is safe to use as a filename: same
    /// check `path_for` enforces, exposed for callers that want to
    /// reject bad input before touching the store.
    pub fn is_valid_tracking_number(tracking_number: &str) -> bool {
        !tracking_number.is_empty()
            && tracking_number
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }

    /// Resolve a tracking number to its file, rejecting anything that
    /// would escape the parcels directory. Tracking numbers reach us
    /// from URL paths, so this is a traversal guard, not a formality.
    fn path_for(&self, tracking_number: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            Self::is_valid_tracking_number(tracking_number),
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

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn create_writes_a_new_record() {
        let (tmp, store) = store_with(&[]);
        assert!(
            store
                .create("NEW1", &json!({"trackingNumber": "NEW1"}))
                .unwrap()
        );
        assert_eq!(store.load("NEW1").unwrap().unwrap().tracking_number, "NEW1");
        assert_eq!(file_names(tmp.path()), vec!["NEW1.json".to_string()]);
    }

    #[test]
    fn create_leaves_an_existing_record_alone() {
        let (tmp, store) = store_with(&[(
            "TQ1.json",
            json!({"trackingNumber": "TQ1", "description": "Paperback"}),
        )]);
        assert!(
            !store
                .create("TQ1", &json!({"trackingNumber": "TQ1"}))
                .unwrap()
        );
        assert_eq!(
            store.load("TQ1").unwrap().unwrap().description.as_deref(),
            Some("Paperback")
        );
        assert_eq!(file_names(tmp.path()), vec!["TQ1.json".to_string()]);
    }

    #[test]
    fn create_rejects_traversal_attempts() {
        let (_tmp, store) = store_with(&[]);
        assert!(store.create("../secret", &json!({})).is_err());
    }

    #[test]
    fn save_reports_created_versus_replaced() {
        let (_tmp, store) = store_with(&[]);
        assert_eq!(
            store
                .save("NEW1", &json!({"trackingNumber": "NEW1"}))
                .unwrap(),
            SaveOutcome::Created
        );
        assert_eq!(
            store
                .save(
                    "NEW1",
                    &json!({"trackingNumber": "NEW1", "deliveryStatus": "Delivered"})
                )
                .unwrap(),
            SaveOutcome::Replaced
        );
        assert_eq!(
            store.load("NEW1").unwrap().unwrap().status,
            crate::parcel::DeliveryStatus::Delivered
        );
    }

    #[test]
    fn delete_reports_whether_a_file_was_there() {
        let (_tmp, store) = store_with(&[("TQ1.json", json!({"trackingNumber": "TQ1"}))]);
        assert!(store.delete("TQ1").unwrap());
        assert!(store.load("TQ1").unwrap().is_none());
        assert!(!store.delete("TQ1").unwrap());
    }

    #[test]
    fn save_and_delete_reject_traversal_attempts() {
        let (_tmp, store) = store_with(&[]);
        assert!(store.save("../evil", &json!({})).is_err());
        assert!(store.delete("../evil").is_err());
    }
}
