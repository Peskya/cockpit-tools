use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use uuid::Uuid;

use crate::modules::atomic_write;

const LIST_DIRECTORY: &str = "claude-code-sessions";
const OBSERVED_FILE: &str = ".cockpit-observed-sessions.json";
type Observed = BTreeMap<String, BTreeSet<String>>;

/// Keys bound to the account that created the chat (remote/cloud sessions live on
/// claude.ai under that account), so they must never leak into another account.
const ACCOUNT_BOUND_KEYS: [&str; 3] = [
    "bridgeSessionIds",
    "cloudSessionId",
    "remoteControlKeptServerCopyId",
];

struct Entry {
    bytes: Vec<u8>,
    modified: SystemTime,
    activity: u64,
    cli_session_id: String,
}

fn local_id(file_name: &str) -> &str {
    let name = file_name.strip_suffix(".json").unwrap_or(file_name);
    name.strip_prefix("local_").unwrap_or(name)
}

fn deleted_local_id(file_name: &str) -> Option<&str> {
    let name = file_name.strip_prefix("deleted_")?;
    let name = name.strip_suffix(".json").unwrap_or(name);
    Some(name.strip_prefix("local_").unwrap_or(name))
}

/// Copies the entry into the target account, keeping the target's own account-bound keys.
fn import_bytes(source: &Entry, existing: Option<&Entry>) -> Result<Vec<u8>, String> {
    let mut record: Value =
        serde_json::from_slice(&source.bytes).map_err(|error| error.to_string())?;
    let existing_record =
        existing.and_then(|entry| serde_json::from_slice::<Value>(&entry.bytes).ok());
    let mut changed = false;
    if let Some(object) = record.as_object_mut() {
        for key in ACCOUNT_BOUND_KEYS {
            let replacement = existing_record
                .as_ref()
                .and_then(|value| value.get(key))
                .cloned();
            match replacement {
                Some(value) => {
                    if object.get(key) != Some(&value) {
                        object.insert(key.to_string(), value);
                        changed = true;
                    }
                }
                None => changed |= object.remove(key).is_some(),
            }
        }
    }
    if !changed {
        return Ok(source.bytes.clone());
    }
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"\t");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    serde::Serialize::serialize(&record, &mut serializer).map_err(|error| error.to_string())?;
    Ok(out)
}

fn directory_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err("Claude Code session path is not a directory".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn newest_entry(path: &Path) -> Result<Option<Entry>, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    if !record["cliSessionId"]
        .as_str()
        .is_some_and(|id| !id.trim().is_empty())
    {
        return Ok(None);
    }
    let modified = metadata.modified().map_err(|error| error.to_string())?;
    let modified_ms = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let activity = record["lastActivityAt"]
        .as_u64()
        .unwrap_or_default()
        .max(record["lastFocusedAt"].as_u64().unwrap_or_default())
        .max(u64::try_from(modified_ms).unwrap_or(u64::MAX));
    let cli_session_id = record["cliSessionId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    Ok(Some(Entry {
        bytes,
        modified,
        activity,
        cli_session_id,
    }))
}

fn uuid_subdirectories(path: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut dirs = Vec::new();
    for child in fs::read_dir(path).map_err(|error| error.to_string())? {
        let child = child.map_err(|error| error.to_string())?;
        let Ok(name) = child.file_name().into_string() else {
            continue;
        };
        if Uuid::parse_str(&name).is_ok()
            && child
                .file_type()
                .map_err(|error| error.to_string())?
                .is_dir()
        {
            dirs.push((name, child.path()));
        }
    }
    dirs.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(dirs)
}

fn save_observed(path: &Path, observed: &Observed) -> Result<(), String> {
    let bytes = serde_json::to_vec(observed).map_err(|error| error.to_string())?;
    atomic_write::write_bytes_atomic(path, &bytes)
}

fn sync_lists(
    root: &Path,
    account_uuid: Uuid,
    organization_uuid: Uuid,
    make_backup: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if !directory_exists(root)? {
        return Ok(());
    }
    let target_account_dir = root.join(account_uuid.to_string());
    let target_dir = target_account_dir.join(organization_uuid.to_string());
    let target_key = format!("{account_uuid}/{organization_uuid}");
    let mut target_exists =
        directory_exists(&target_account_dir)? && directory_exists(&target_dir)?;
    let state_path = root.join(OBSERVED_FILE);
    let mut observed: Observed = match fs::symlink_metadata(&state_path) {
        Ok(metadata) if metadata.is_file() => {
            let bytes = fs::read(&state_path).map_err(|error| error.to_string())?;
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?
        }
        Ok(_) => return Err("Claude Code sync state is not a regular file".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.to_string()),
    };
    let previously_seen = observed.get(&target_key).cloned().unwrap_or_default();
    let mut newest = BTreeMap::<String, Entry>::new();
    let mut destination = BTreeMap::new();
    let mut newly_observed = false;
    let mut deleted_ids = BTreeSet::<String>::new();
    let mut cli_by_local = BTreeMap::<String, BTreeSet<String>>::new();
    for (account, account_dir) in uuid_subdirectories(root)? {
        for (org, org_dir) in uuid_subdirectories(&account_dir)? {
            let key = format!("{account}/{org}");
            let seen = observed.entry(key.clone()).or_default();
            for file in fs::read_dir(org_dir).map_err(|error| error.to_string())? {
                let file = file.map_err(|error| error.to_string())?;
                let Ok(name) = file.file_name().into_string() else {
                    continue;
                };
                if let Some(id) = deleted_local_id(&name) {
                    deleted_ids.insert(id.to_string());
                    continue;
                }
                if !name.starts_with("local_") || !name.ends_with(".json") {
                    continue;
                }
                let entry = newest_entry(&file.path())?;
                if let Some(entry) = &entry {
                    cli_by_local
                        .entry(local_id(&name).to_string())
                        .or_default()
                        .insert(entry.cli_session_id.clone());
                }
                if entry.is_some() {
                    newly_observed |= seen.insert(name.clone());
                }
                if key == target_key {
                    destination.insert(name, entry);
                } else if let Some(entry) = entry {
                    if newest
                        .get(&name)
                        .is_none_or(|current| entry.activity > current.activity)
                    {
                        newest.insert(name, entry);
                    }
                }
            }
        }
    }
    if newly_observed {
        save_observed(&state_path, &observed)?;
    }

    // A deletion tombstone for any alias removes every alias of the same conversation.
    let deleted_cli: BTreeSet<String> = deleted_ids
        .iter()
        .filter_map(|id| cli_by_local.get(id))
        .flatten()
        .cloned()
        .collect();
    let target_identities: BTreeMap<String, String> = destination
        .iter()
        .filter_map(|(name, entry)| {
            entry
                .as_ref()
                .map(|entry| (entry.cli_session_id.clone(), name.clone()))
        })
        .collect();

    let mut backup = None;
    let mut make_backup = Some(make_backup);
    let mut copied_new_entry = false;
    let writes = (|| {
        for (name, entry) in newest {
            if deleted_ids.contains(local_id(&name)) || deleted_cli.contains(&entry.cli_session_id)
            {
                continue;
            }
            if target_identities
                .get(&entry.cli_session_id)
                .is_some_and(|existing_name| existing_name != &name)
            {
                continue;
            }
            if let Some(existing) = destination.get(&name) {
                let Some(existing) = existing else { continue };
                if existing.activity >= entry.activity || existing.bytes == entry.bytes {
                    continue;
                }
                if let Some(make_backup) = make_backup.take() {
                    backup = Some(make_backup()?);
                }
                let backup_file = backup.as_ref().unwrap().join(&name);
                atomic_write::write_bytes_atomic(&backup_file, &existing.bytes)?;
            } else if previously_seen.contains(&name) {
                // The user removed this entry from this account and organization.
                continue;
            }
            if !target_exists {
                fs::create_dir_all(&target_dir).map_err(|error| error.to_string())?;
                target_exists = true;
            }
            let path = target_dir.join(&name);
            let existing_entry = destination.get(&name).and_then(|value| value.as_ref());
            let bytes = import_bytes(&entry, existing_entry)?;
            atomic_write::write_bytes_atomic(&path, &bytes)?;
            copied_new_entry |= observed.entry(target_key.clone()).or_default().insert(name);
            // Preserve source mtime so copying cannot make an older entry win the next sync.
            // Windows requires a write handle to change file times.
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(entry.modified))
                .map_err(|error| error.to_string())?;
        }
        Ok::<(), String>(())
    })();
    let state_saved = if copied_new_entry {
        save_observed(&state_path, &observed)
    } else {
        Ok(())
    };
    writes.and(state_saved)
}

pub(super) fn sync_before_launch(
    profile: &Path,
    account: &crate::models::claude::ClaudeAccount,
) -> Result<(), String> {
    let account_uuid = account
        .account_uuid
        .as_deref()
        .and_then(|value| Uuid::parse_str(value.trim()).ok());
    let org_uuid = account
        .organization_uuid
        .as_deref()
        .and_then(|value| Uuid::parse_str(value.trim()).ok());
    let (Some(account_uuid), Some(org_uuid)) = (account_uuid, org_uuid) else {
        return Err("Claude Desktop account or organization ID unavailable".into());
    };
    sync_lists(
        &profile.join(LIST_DIRECTORY),
        account_uuid,
        org_uuid,
        || {
            crate::modules::backup_storage::behavior_backup_dir(
                "claude",
                "desktop-code-sessions",
                &Uuid::new_v4().to_string(),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn write_entry(dir: &Path, name: &str, title: &str, activity: u64, mtime: u64) -> Vec<u8> {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let bytes = serde_json::to_vec(&json!({
            "cliSessionId": format!("cli-{name}"),
            "title": title,
            "lastActivityAt": activity,
        }))
        .unwrap();
        fs::write(&path, &bytes).unwrap();
        // Windows requires write access to change file times.
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(mtime))
            .unwrap();
        bytes
    }

    #[test]
    fn claude_code_session_sync_uses_the_newest_source_and_keeps_deletions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(LIST_DIRECTORY);
        let backup = temp.path().join("backup");
        let account = Uuid::new_v4();
        let org = Uuid::new_v4();
        let source = root.join(Uuid::new_v4().to_string()).join(org.to_string());
        let other = root.join(Uuid::new_v4().to_string()).join(org.to_string());
        let target = root.join(account.to_string()).join(org.to_string());
        let name = "local_session.json";
        write_entry(&source, name, "less recent", 20, 1_000);
        let latest = write_entry(&other, name, "best by modification", 20, 5_000);
        let new_entry = write_entry(&source, "local_new.json", "new", 120, 1_000);
        fs::write(source.join("local_incomplete.json"), b"{").unwrap();

        sync_lists(&root, account, org, || {
            panic!("no replacement should need a backup")
        })
        .unwrap();
        assert_eq!(fs::read(target.join(name)).unwrap(), latest);
        assert_eq!(fs::read(target.join("local_new.json")).unwrap(), new_entry);
        assert!(!target.join("local_incomplete.json").exists());
        assert_eq!(
            fs::metadata(target.join(name)).unwrap().modified().unwrap(),
            fs::metadata(other.join(name)).unwrap().modified().unwrap()
        );

        fs::remove_file(target.join("local_new.json")).unwrap();
        let next = write_entry(&source, name, "best by activity", 9_000, 1_000);
        sync_lists(&root, account, org, || Ok(backup.clone())).unwrap();
        assert_eq!(fs::read(backup.join(name)).unwrap(), latest);
        assert_eq!(fs::read(target.join(name)).unwrap(), next);
        assert!(!target.join("local_new.json").exists());
        assert!(source.join("local_new.json").is_file());
    }

    #[test]
    fn claude_code_session_sync_honours_tombstones_and_keeps_account_bound_keys() {
        let root = tempfile::tempdir().unwrap();
        let account = Uuid::new_v4();
        let org = Uuid::new_v4();
        let source = root
            .path()
            .join(Uuid::new_v4().to_string())
            .join(org.to_string());
        let target = root.path().join(account.to_string()).join(org.to_string());
        write_entry(&source, "local_gone.json", "deleted elsewhere", 50, 1_000);
        fs::write(source.join("deleted_gone"), b"").unwrap();
        fs::write(
            source.join("local_keep.json"),
            serde_json::to_vec(&json!({
                "cliSessionId": "cli-keep",
                "lastActivityAt": 10,
                "cloudSessionId": "cloud-of-source",
            }))
            .unwrap(),
        )
        .unwrap();

        sync_lists(root.path(), account, org, || panic!("no backup expected")).unwrap();
        assert!(!target.join("local_gone.json").exists());
        let copied: Value =
            serde_json::from_slice(&fs::read(target.join("local_keep.json")).unwrap()).unwrap();
        assert_eq!(copied["cliSessionId"], "cli-keep");
        assert!(copied.get("cloudSessionId").is_none());
    }

    #[test]
    fn claude_code_session_sync_does_not_overwrite_if_backup_fails() {
        let root = tempfile::tempdir().unwrap();
        let account = Uuid::new_v4();
        let org = Uuid::new_v4();
        let source = root
            .path()
            .join(Uuid::new_v4().to_string())
            .join(org.to_string());
        let target = root.path().join(account.to_string()).join(org.to_string());
        let name = "local_existing.json";
        let original = write_entry(&target, name, "existing", 20, 1_000);
        write_entry(&source, name, "newer", 2_000, 1_000);
        assert!(sync_lists(root.path(), account, org, || Err(
            "backup directory unavailable".into()
        ))
        .is_err());
        assert_eq!(fs::read(target.join(name)).unwrap(), original);
    }
}
