//! What the plugin host keeps on disk for a stored instance, which a host deletes when the
//! instance is removed for good.

use std::path::PathBuf;

use doozers_store::InstanceId;
use doozers_types::Kind;
use tracing::warn;

use crate::paths::DataRoot;

/// The directories and files of the `kind` instance `id` that the plugin host keeps: its data
/// directory, pid file, sandbox spec, and `Describe` cache.
fn instance_files(root: &DataRoot, kind: Kind, id: InstanceId) -> Vec<PathBuf> {
    let key = id.to_string();
    let mut files = Vec::new();
    if let Ok(path) = root.plugin_data_dir(kind, &key) {
        files.push(path);
    }
    if let Ok(path) = root.pid_file(kind, &key) {
        files.push(path);
    }
    if let Ok(path) = root.sandbox_spec_file(kind, &key) {
        files.push(path);
    }
    files.push(
        root.cache_dir()
            .join("describe")
            .join(kind.as_str())
            .join(format!("{key}.json")),
    );
    files
}

/// Deletes [`instance_files`] of the `kind` instance `id`. What is already gone is no failure, and
/// one that can't be deleted is logged.
pub(crate) fn remove_instance_files(root: &DataRoot, kind: Kind, id: InstanceId) {
    for path in instance_files(root, kind, id) {
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = removed
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(path = %path.display(), %error, "cannot delete what a removed {kind} instance kept");
        }
    }
}
