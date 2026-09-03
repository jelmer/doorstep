//! Persisting carrier credentials edited through the settings panel.
//!
//! The settings panel lets a user wire up (or disable) carriers without
//! hand-editing `config.toml`. Persistence goes to the same file the
//! app was started with, via `toml_edit` so comments and formatting the
//! user maintains survive the round-trip. Secrets themselves live in
//! separate files -- the same `*_file` pattern the config uses when it
//! was written by hand -- so the TOML never carries plaintext credentials.
//!
//! Only carrier-credential fields are writeable here. Operational knobs
//! (`parcels_dir`, `listen`, `poll_interval`, ...) stay in the file for
//! the user to edit; the panel is deliberately narrow.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::config::Config;

/// A user's edit to one carrier's settings, as submitted by the form.
///
/// `secret` is `None` when the form left the field blank: the existing
/// secret file (if any) is kept in place. An empty string clears it.
#[derive(Debug, Clone, Default)]
pub struct CarrierUpdate {
    pub enabled: bool,
    /// The credentialed carriers each carry a client id / api key
    /// identifier. `None` means "no change"; `Some("")` clears it.
    pub client_id: Option<String>,
    /// Secret material. `None` means "no change"; `Some("")` clears the
    /// referenced file.
    pub secret: Option<String>,
}

/// The full set of carrier edits from one settings-form submission.
#[derive(Debug, Clone, Default)]
pub struct SettingsForm {
    pub royal_mail: CarrierUpdate,
    pub dhl: CarrierUpdate,
    pub ups: CarrierUpdate,
    pub fedex: CarrierUpdate,
    pub usps: CarrierUpdate,
    pub dpd: CarrierUpdate,
    pub postnl: CarrierUpdate,
}

/// Apply a settings-form submission to the on-disk config and return
/// the reloaded [`Config`].
///
/// This is the whole persistence surface: read the current file,
/// mutate the parsed document, write new secret files as needed, and
/// atomically replace `config.toml`. On the way out, reload from disk
/// so the caller works with the same struct the app started with.
pub fn apply(config: &Config, form: &SettingsForm) -> Result<Config> {
    let path = &config.source;
    if path.as_os_str().is_empty() {
        bail!("cannot save settings: config was not loaded from a file");
    }

    let body =
        fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
    let mut doc: DocumentMut = body
        .parse()
        .with_context(|| format!("parsing config {}", path.display()))?;

    let secrets_dir = config
        .secrets_dir()
        .context("cannot determine a secrets directory; set secrets_dir in config")?;

    apply_credentialed(
        &mut doc,
        "royal_mail",
        &form.royal_mail,
        &secrets_dir,
        "royalmail",
        SecretField::ClientSecretFile,
    )?;
    apply_credentialed(
        &mut doc,
        "dhl",
        &form.dhl,
        &secrets_dir,
        "dhl",
        SecretField::ApiKeyFile,
    )?;
    apply_credentialed(
        &mut doc,
        "ups",
        &form.ups,
        &secrets_dir,
        "ups",
        SecretField::ClientSecretFile,
    )?;
    apply_credentialed(
        &mut doc,
        "fedex",
        &form.fedex,
        &secrets_dir,
        "fedex",
        SecretField::ClientSecretFile,
    )?;
    apply_credentialed(
        &mut doc,
        "usps",
        &form.usps,
        &secrets_dir,
        "usps",
        SecretField::ClientSecretFile,
    )?;

    apply_toggle(&mut doc, "dpd", form.dpd.enabled);
    apply_toggle(&mut doc, "postnl", form.postnl.enabled);

    write_atomic(path, doc.to_string().as_bytes())
        .with_context(|| format!("writing config {}", path.display()))?;

    Config::load(path)
}

/// Which key on a carrier's TOML section carries the path to its secret
/// file. The DHL family uses `api_key_file`; the rest use
/// `client_secret_file`.
#[derive(Debug, Clone, Copy)]
enum SecretField {
    ClientSecretFile,
    ApiKeyFile,
}

impl SecretField {
    fn key(self) -> &'static str {
        match self {
            Self::ClientSecretFile => "client_secret_file",
            Self::ApiKeyFile => "api_key_file",
        }
    }
}

/// Apply a form update for a carrier that needs credentials. Enabling
/// with no credentials on file is refused: an incomplete section would
/// fail `Config::load`, leaving the panel useless until fixed by hand.
fn apply_credentialed(
    doc: &mut DocumentMut,
    section: &str,
    update: &CarrierUpdate,
    secrets_dir: &Path,
    secret_stem: &str,
    field: SecretField,
) -> Result<()> {
    let existing_client_id = doc
        .get(section)
        .and_then(Item::as_table)
        .and_then(|t| t.get("client_id"))
        .and_then(|i| i.as_str())
        .map(str::to_string);
    let existing_secret_path = doc
        .get(section)
        .and_then(Item::as_table)
        .and_then(|t| t.get(field.key()))
        .and_then(|i| i.as_str())
        .map(PathBuf::from);

    if !update.enabled {
        doc.remove(section);
        return Ok(());
    }

    let client_id = match (update.client_id.as_deref(), existing_client_id.as_deref()) {
        (Some(id), _) if !id.trim().is_empty() => Some(id.trim().to_string()),
        (Some(_), _) => None,
        (None, Some(existing)) => Some(existing.to_string()),
        (None, None) => None,
    };

    let secret_path = match (update.secret.as_deref(), existing_secret_path.as_deref()) {
        (Some(s), _) if !s.is_empty() => {
            fs::create_dir_all(secrets_dir)
                .with_context(|| format!("creating secrets dir {}", secrets_dir.display()))?;
            let path = secrets_dir.join(format!("{secret_stem}.secret"));
            write_secret(&path, s)?;
            Some(path)
        }
        (Some(_), _) => None,
        (None, Some(existing)) => Some(existing.to_path_buf()),
        (None, None) => None,
    };

    // DHL only needs api_key_file; the others also need client_id.
    let needs_client_id = matches!(field, SecretField::ClientSecretFile);
    if secret_path.is_none() {
        bail!("cannot enable {section} without a secret; upload one before enabling");
    }
    if needs_client_id && client_id.is_none() {
        bail!("cannot enable {section} without a client id");
    }

    let table = doc
        .entry(section)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .with_context(|| format!("config key `{section}` is not a table"))?;
    table.set_implicit(false);
    if let Some(id) = client_id {
        table.insert("client_id", value(id));
    } else {
        table.remove("client_id");
    }
    if let Some(path) = secret_path {
        table.insert(field.key(), value(path.to_string_lossy().into_owned()));
    }
    Ok(())
}

/// Set or clear a boolean toggle (DPD / PostNL). Written at the top
/// level, matching the shape `Config` deserialises.
fn apply_toggle(doc: &mut DocumentMut, key: &str, enabled: bool) {
    if enabled {
        doc.insert(key, value(true));
    } else {
        doc.remove(key);
    }
}

/// Write a secret to disk with `0600` perms, replacing any existing
/// file atomically. Trims the trailing newline convention `read_secret`
/// expects on the way in.
fn write_secret(path: &Path, secret: &str) -> Result<()> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        bail!("refusing to write empty secret to {}", path.display());
    }
    let parent = path
        .parent()
        .with_context(|| format!("secret path {} has no parent", path.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".mailroom-secret-")
        .tempfile_in(parent)
        .with_context(|| format!("creating temp secret in {}", parent.display()))?;
    tmp.as_file_mut()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod secret in {}", parent.display()))?;
    tmp.write_all(trimmed.as_bytes())
        .with_context(|| format!("writing temp secret in {}", parent.display()))?;
    tmp.write_all(b"\n")
        .with_context(|| format!("writing temp secret in {}", parent.display()))?;
    tmp.as_file_mut()
        .sync_all()
        .with_context(|| format!("fsync temp secret in {}", parent.display()))?;
    tmp.persist(path)
        .with_context(|| format!("replacing secret {}", path.display()))?;
    Ok(())
}

/// Write bytes to `path` via a same-directory temp file + rename, so a
/// crash mid-write can't leave a truncated config on disk.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("config path {} has no parent", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".mailroom-config-")
        .tempfile_in(parent)
        .with_context(|| format!("creating temp config in {}", parent.display()))?;
    // `tempfile` opens 0600; the on-disk config is world-readable by
    // convention (secrets live elsewhere), so widen to 0644 to match.
    tmp.as_file_mut()
        .set_permissions(fs::Permissions::from_mode(0o644))
        .ok();
    tmp.write_all(bytes)
        .with_context(|| format!("writing temp config in {}", parent.display()))?;
    tmp.as_file_mut()
        .sync_all()
        .with_context(|| format!("fsync temp config in {}", parent.display()))?;
    tmp.persist(path)
        .with_context(|| format!("replacing config {}", path.display()))?;
    Ok(())
}

/// Snapshot the current state of each carrier's config, for the form to
/// render. `secret_present` is true when a secret file exists on disk;
/// the form uses it to show `••• (set)` vs `not set` without ever
/// exposing the material.
#[derive(Debug, Clone, Default)]
pub struct CarrierState {
    pub enabled: bool,
    pub client_id: Option<String>,
    pub secret_present: bool,
}

pub fn snapshot(config: &Config) -> Snapshot {
    Snapshot {
        royal_mail: snapshot_credentialed(
            config
                .royal_mail
                .as_ref()
                .map(|c| (&c.client_id, &c.client_secret_file)),
        ),
        dhl: snapshot_key_only(config.dhl.as_ref().map(|c| &c.api_key_file)),
        ups: snapshot_credentialed(
            config
                .ups
                .as_ref()
                .map(|c| (&c.client_id, &c.client_secret_file)),
        ),
        fedex: snapshot_credentialed(
            config
                .fedex
                .as_ref()
                .map(|c| (&c.client_id, &c.client_secret_file)),
        ),
        usps: snapshot_credentialed(
            config
                .usps
                .as_ref()
                .map(|c| (&c.client_id, &c.client_secret_file)),
        ),
        dpd: CarrierState {
            enabled: config.dpd,
            ..Default::default()
        },
        postnl: CarrierState {
            enabled: config.postnl,
            ..Default::default()
        },
        secrets_dir: config.secrets_dir(),
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub royal_mail: CarrierState,
    pub dhl: CarrierState,
    pub ups: CarrierState,
    pub fedex: CarrierState,
    pub usps: CarrierState,
    pub dpd: CarrierState,
    pub postnl: CarrierState,
    pub secrets_dir: Option<PathBuf>,
}

fn snapshot_credentialed(section: Option<(&String, &PathBuf)>) -> CarrierState {
    match section {
        Some((client_id, secret_file)) => CarrierState {
            enabled: true,
            client_id: Some(client_id.clone()),
            secret_present: secret_file.is_file(),
        },
        None => CarrierState::default(),
    }
}

fn snapshot_key_only(secret_file: Option<&PathBuf>) -> CarrierState {
    match secret_file {
        Some(path) => CarrierState {
            enabled: true,
            client_id: None,
            secret_present: path.is_file(),
        },
        None => CarrierState::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_config(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("config.toml");
        let parcels = dir.join("parcels");
        fs::create_dir_all(&parcels).unwrap();
        let body = body.replace("PARCELS_DIR", parcels.to_str().unwrap());
        fs::write(&path, body).unwrap();
        path
    }

    fn config_from(dir: &Path, body: &str) -> Config {
        let path = write_config(dir, body);
        Config::load(&path).unwrap()
    }

    #[test]
    fn enabling_dhl_writes_a_secret_file_and_adds_the_section() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        let config = config_from(
            tmp.path(),
            &format!(
                "parcels_dir = \"PARCELS_DIR\"\nsecrets_dir = \"{}\"\n",
                secrets.display()
            ),
        );

        let form = SettingsForm {
            dhl: CarrierUpdate {
                enabled: true,
                client_id: None,
                secret: Some("new-key".into()),
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();

        let dhl = updated.dhl.unwrap();
        assert!(dhl.api_key_file.is_file());
        assert_eq!(
            fs::read_to_string(&dhl.api_key_file).unwrap().trim(),
            "new-key"
        );

        // The written toml keeps the section and the reference.
        let reloaded = fs::read_to_string(&config.source).unwrap();
        assert!(reloaded.contains("[dhl]"), "got: {reloaded}");
        assert!(reloaded.contains("api_key_file"), "got: {reloaded}");

        // Secret file is 0600.
        let mode = fs::metadata(&dhl.api_key_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn comments_and_unrelated_keys_are_preserved() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        let path = write_config(
            tmp.path(),
            &format!(
                "# top comment\nparcels_dir = \"PARCELS_DIR\"\n# poll comment\npoll_interval = 900\nsecrets_dir = \"{}\"\n",
                secrets.display()
            ),
        );
        let config = Config::load(&path).unwrap();
        let form = SettingsForm {
            dhl: CarrierUpdate {
                enabled: true,
                secret: Some("k".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        apply(&config, &form).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("# top comment"), "got: {written}");
        assert!(written.contains("# poll comment"), "got: {written}");
        assert!(written.contains("poll_interval = 900"), "got: {written}");
    }

    #[test]
    fn disabling_a_carrier_removes_its_section() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("dhl.key");
        fs::write(&secret, "k\n").unwrap();
        let path = write_config(
            tmp.path(),
            &format!(
                "parcels_dir = \"PARCELS_DIR\"\n[dhl]\napi_key_file = \"{}\"\n",
                secret.display()
            ),
        );
        let config = Config::load(&path).unwrap();
        assert!(config.dhl.is_some());

        let form = SettingsForm::default();
        let updated = apply(&config, &form).unwrap();
        assert!(updated.dhl.is_none());
        assert!(!fs::read_to_string(&path).unwrap().contains("[dhl]"));
    }

    #[test]
    fn dpd_toggle_flips_the_top_level_boolean() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_config(tmp.path(), "parcels_dir = \"PARCELS_DIR\"\n");
        let config = Config::load(&path).unwrap();
        assert!(!config.dpd);

        let form = SettingsForm {
            dpd: CarrierUpdate {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();
        assert!(updated.dpd);

        // And a subsequent turn-off removes the key entirely.
        let off = apply(&updated, &SettingsForm::default()).unwrap();
        assert!(!off.dpd);
        assert!(!fs::read_to_string(&path).unwrap().contains("dpd"));
    }

    #[test]
    fn empty_client_id_is_kept_at_existing_when_no_change() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = tmp.path().join("secrets");
        let secret = tmp.path().join("rm.secret");
        fs::write(&secret, "s\n").unwrap();
        let path = write_config(
            tmp.path(),
            &format!(
                "parcels_dir = \"PARCELS_DIR\"\nsecrets_dir = \"{}\"\n\n[royal_mail]\nclient_id = \"rm-id\"\nclient_secret_file = \"{}\"\n",
                secrets.display(),
                secret.display(),
            ),
        );
        let config = Config::load(&path).unwrap();

        // Enabled with no client_id or secret change: existing values
        // must survive.
        let form = SettingsForm {
            royal_mail: CarrierUpdate {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();
        assert_eq!(updated.royal_mail.as_ref().unwrap().client_id, "rm-id");
        assert_eq!(updated.royal_mail.unwrap().client_secret_file, secret);
    }

    #[test]
    fn enabling_a_credentialed_carrier_without_credentials_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_config(tmp.path(), "parcels_dir = \"PARCELS_DIR\"\n");
        let config = Config::load(&path).unwrap();
        let form = SettingsForm {
            dhl: CarrierUpdate {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let err = apply(&config, &form).unwrap_err();
        assert!(err.to_string().contains("secret"), "got: {err}");
    }

    #[test]
    fn snapshot_reports_secret_presence_and_client_id() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("dhl.key");
        fs::write(&secret, "k\n").unwrap();
        let path = write_config(
            tmp.path(),
            &format!(
                "parcels_dir = \"PARCELS_DIR\"\n[dhl]\napi_key_file = \"{}\"\n",
                secret.display()
            ),
        );
        let config = Config::load(&path).unwrap();
        let snap = snapshot(&config);
        assert!(snap.dhl.enabled);
        assert!(snap.dhl.secret_present);
        assert!(!snap.royal_mail.enabled);
    }
}
