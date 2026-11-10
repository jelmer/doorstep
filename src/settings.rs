//! Persisting carrier credentials edited through the settings panel.
//!
//! The settings panel lets a user wire up (or clear) carriers without
//! hand-editing `config.toml`. Persistence goes to the same file the
//! app was started with, via `toml_edit` so comments and formatting the
//! user maintains survive the round-trip. Secrets themselves live in
//! separate files -- the same `*_file` pattern the config uses when it
//! was written by hand -- so the TOML never carries plaintext credentials.
//!
//! A credentialed carrier is "on" iff its config section is present.
//! There is no separate enable flag: the presence of credentials is
//! the enable signal. To turn one off, use [`CarrierUpdate::remove`],
//! which deletes both the section and the referenced secret file.
//! DPD and PostNL are always on: they hit unauthenticated consumer
//! endpoints, so an idle client costs nothing.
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
/// `remove` is the explicit "turn this off" signal: when set, the
/// section is removed and its secret file deleted. Otherwise, non-empty
/// values overwrite what was there and blank ones mean "no change".
#[derive(Debug, Clone, Default)]
pub struct CarrierUpdate {
    /// Non-empty replaces the stored `client_id`. Ignored on carriers
    /// that don't have one (DHL).
    pub client_id: String,
    /// Non-empty writes a new secret file and points the config at it.
    pub secret: String,
    /// Remove the carrier: drop its config section and delete the
    /// referenced secret file. Wins over `client_id` / `secret`.
    pub remove: bool,
}

impl CarrierUpdate {
    fn is_noop(&self) -> bool {
        !self.remove && self.client_id.is_empty() && self.secret.is_empty()
    }
}

/// The full set of carrier edits from one settings-form submission.
///
/// Aggregators (17track etc.) share the carrier-credential shape: a
/// single API-key secret file, no client id, on-or-off via a config
/// section's presence. They are kept as first-class fields here so a
/// future second aggregator gets its own named slot instead of a
/// generic map.
#[derive(Debug, Clone, Default)]
pub struct SettingsForm {
    pub royal_mail: CarrierUpdate,
    pub dhl: CarrierUpdate,
    pub ups: CarrierUpdate,
    pub fedex: CarrierUpdate,
    pub usps: CarrierUpdate,
    pub postnord: CarrierUpdate,
    pub laposte: CarrierUpdate,
    pub track17: CarrierUpdate,
}

/// Apply a settings-form submission to the on-disk config and return
/// the reloaded [`Config`].
///
/// Reads the current file, mutates the parsed document, writes new
/// secret files as needed, and atomically replaces `config.toml`. On
/// the way out, reload from disk so the caller works with the same
/// struct the app started with.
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
    apply_credentialed(
        &mut doc,
        "postnord",
        &form.postnord,
        &secrets_dir,
        "postnord",
        SecretField::ApiKeyFile,
    )?;
    apply_credentialed(
        &mut doc,
        "laposte",
        &form.laposte,
        &secrets_dir,
        "laposte",
        SecretField::ApiKeyFile,
    )?;
    apply_credentialed(
        &mut doc,
        "track17",
        &form.track17,
        &secrets_dir,
        "track17",
        SecretField::ApiKeyFile,
    )?;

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

fn apply_credentialed(
    doc: &mut DocumentMut,
    section: &str,
    update: &CarrierUpdate,
    secrets_dir: &Path,
    secret_stem: &str,
    field: SecretField,
) -> Result<()> {
    let existing_secret_path = doc
        .get(section)
        .and_then(Item::as_table)
        .and_then(|t| t.get(field.key()))
        .and_then(|i| i.as_str())
        .map(PathBuf::from);

    if update.remove {
        doc.remove(section);
        if let Some(path) = existing_secret_path {
            // Missing is fine -- may have been deleted by hand.
            if let Err(e) = fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e).with_context(|| format!("deleting secret {}", path.display()));
            }
        }
        return Ok(());
    }

    if update.is_noop() {
        return Ok(());
    }

    let existing_client_id = doc
        .get(section)
        .and_then(Item::as_table)
        .and_then(|t| t.get("client_id"))
        .and_then(|i| i.as_str())
        .map(str::to_string);

    let needs_client_id = matches!(field, SecretField::ClientSecretFile);
    let client_id = if update.client_id.trim().is_empty() {
        existing_client_id
    } else {
        Some(update.client_id.trim().to_string())
    };

    let secret_path = if !update.secret.is_empty() {
        fs::create_dir_all(secrets_dir)
            .with_context(|| format!("creating secrets dir {}", secrets_dir.display()))?;
        let path = secrets_dir.join(format!("{secret_stem}.secret"));
        write_secret(&path, &update.secret)?;
        Some(path)
    } else {
        existing_secret_path
    };

    if secret_path.is_none() {
        bail!(
            "cannot save {section}: no secret provided and none on file (use Remove to clear the carrier)"
        );
    }
    if needs_client_id && client_id.is_none() {
        bail!("cannot save {section} without a client id");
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
        .prefix(".doorstep-secret-")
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
        .prefix(".doorstep-config-")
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
/// the form uses it to show whether one is already saved without ever
/// exposing the material.
#[derive(Debug, Clone, Default)]
pub struct CarrierState {
    pub configured: bool,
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
        postnord: snapshot_key_only(config.postnord.as_ref().map(|c| &c.api_key_file)),
        laposte: snapshot_key_only(config.laposte.as_ref().map(|c| &c.api_key_file)),
        track17: snapshot_key_only(config.track17.as_ref().map(|c| &c.api_key_file)),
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
    pub postnord: CarrierState,
    pub laposte: CarrierState,
    pub track17: CarrierState,
    pub secrets_dir: Option<PathBuf>,
}

fn snapshot_credentialed(section: Option<(&String, &PathBuf)>) -> CarrierState {
    match section {
        Some((client_id, secret_file)) => CarrierState {
            configured: true,
            client_id: Some(client_id.clone()),
            secret_present: secret_file.is_file(),
        },
        None => CarrierState::default(),
    }
}

fn snapshot_key_only(secret_file: Option<&PathBuf>) -> CarrierState {
    match secret_file {
        Some(path) => CarrierState {
            configured: true,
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
    fn saving_a_track17_api_key_writes_the_file_and_adds_the_section() {
        // 17track is an aggregator but goes through the same
        // single-secret code path as DHL; this test exists to catch a
        // future refactor that forgets the track17 wiring.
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
            track17: CarrierUpdate {
                secret: "t17-key".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();

        let track17 = updated.track17.unwrap();
        assert!(track17.api_key_file.is_file());
        assert_eq!(
            fs::read_to_string(&track17.api_key_file).unwrap().trim(),
            "t17-key"
        );
        let reloaded = fs::read_to_string(&config.source).unwrap();
        assert!(reloaded.contains("[track17]"), "got: {reloaded}");
    }

    #[test]
    fn saving_a_postnord_api_key_writes_the_file_and_adds_the_section() {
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
            postnord: CarrierUpdate {
                secret: "pn-key".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();

        let postnord = updated.postnord.as_ref().unwrap();
        assert_eq!(postnord.api_key_file, secrets.join("postnord.secret"));
        assert_eq!(
            fs::read_to_string(&postnord.api_key_file).unwrap(),
            "pn-key\n"
        );
        assert!(snapshot(&updated).postnord.secret_present);
    }

    #[test]
    fn saving_a_dhl_secret_writes_the_file_and_adds_the_section() {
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
                secret: "new-key".into(),
                ..Default::default()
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
    fn saving_a_laposte_api_key_writes_the_file_and_adds_the_section() {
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
            laposte: CarrierUpdate {
                secret: "okapi-key".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();

        let laposte = updated.laposte.as_ref().unwrap();
        assert_eq!(laposte.api_key_file, secrets.join("laposte.secret"));
        assert_eq!(
            fs::read_to_string(&laposte.api_key_file).unwrap(),
            "okapi-key\n"
        );
        assert!(snapshot(&updated).laposte.secret_present);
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
                secret: "k".into(),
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
    fn removing_a_carrier_drops_its_section_and_secret() {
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

        let form = SettingsForm {
            dhl: CarrierUpdate {
                remove: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();
        assert!(updated.dhl.is_none());
        assert!(!fs::read_to_string(&path).unwrap().contains("[dhl]"));
        assert!(!secret.exists(), "secret file must be deleted");
    }

    #[test]
    fn removing_a_carrier_missing_a_secret_file_is_fine() {
        // A secret that was deleted by hand shouldn't stop the remove.
        let tmp = tempfile::tempdir().unwrap();
        let path = write_config(
            tmp.path(),
            "parcels_dir = \"PARCELS_DIR\"\n[dhl]\napi_key_file = \"/nonexistent/gone\"\n",
        );
        let config = Config::load(&path).unwrap();
        let form = SettingsForm {
            dhl: CarrierUpdate {
                remove: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = apply(&config, &form).unwrap();
        assert!(updated.dhl.is_none());
    }

    #[test]
    fn a_noop_update_leaves_an_existing_carrier_untouched() {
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

        let form = SettingsForm::default();
        let updated = apply(&config, &form).unwrap();
        assert_eq!(updated.royal_mail.as_ref().unwrap().client_id, "rm-id");
        assert_eq!(updated.royal_mail.unwrap().client_secret_file, secret);
    }

    #[test]
    fn saving_a_credentialed_carrier_without_credentials_is_refused() {
        // Neither a secret on file nor one being submitted -- the panel
        // can't invent one.
        let tmp = tempfile::tempdir().unwrap();
        let path = write_config(tmp.path(), "parcels_dir = \"PARCELS_DIR\"\n");
        let config = Config::load(&path).unwrap();
        let form = SettingsForm {
            dhl: CarrierUpdate {
                client_id: "some-id".into(),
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
        assert!(snap.dhl.configured);
        assert!(snap.dhl.secret_present);
        assert!(!snap.royal_mail.configured);
    }
}
