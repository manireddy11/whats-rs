//! The runtime embedded in single-file release builds.
//!
//! Release packaging sets `WHATS_RS_BUNDLE_ZIP` before compiling, and `build.rs`
//! embeds a compressed archive of Node, the bundled bridge and its WASM helpers.
//! On first launch the archive is unpacked under the user's data folder, so the
//! app runs without a separate installer or a system Node.
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use zip::ZipArchive;

include!(concat!(env!("OUT_DIR"), "/bundle.rs"));

pub struct Runtime {
    pub node: PathBuf,
    pub bridge: PathBuf,
}

fn node_name() -> &'static str {
    if cfg!(windows) { "node.exe" } else { "node" }
}

fn complete(root: &Path) -> bool {
    root.join("bundle.ok").is_file()
        && fs::metadata(root.join(node_name())).is_ok_and(|m| m.len() > 0)
        && root.join("bridge").join("bridge.mjs").is_file()
}

fn extract(root: &Path, zip: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(root)?;
    let mut archive = ZipArchive::new(Cursor::new(zip))?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let Some(rel) = file.enclosed_name() else { continue };
        let path = root.join(&rel);
        if file.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&path)?;
        io::copy(&mut file, &mut out)?;
        #[cfg(unix)]
        if rel == Path::new(node_name()) {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    fs::write(root.join("bundle.ok"), BUNDLE_ID)?;
    Ok(())
}

fn remove_bundle_dir(path: &Path) -> io::Result<()> {
    fs::remove_dir_all(path)
}

/// Removes superseded `<data>/bundles/<id>` directories best-effort.
///
/// The active bundle and any `.tmp-*` extraction directory (possibly in use by
/// another process) are left alone. Symlinks and non-directories are skipped
/// without following them, and removal errors are ignored so cleanup can never
/// block startup.
fn cleanup_bundles(
    bundles: &Path,
    active: &str,
    remove_dir: &dyn Fn(&Path) -> io::Result<()>,
) {
    let Ok(entries) = fs::read_dir(bundles) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == active || name.starts_with(".tmp-") {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let file_type = metadata.file_type();
        if file_type.is_dir() && !file_type.is_symlink() {
            let _ = remove_dir(&path);
        }
    }
}

fn materialize_impl(
    data: &Path,
    bundle_id: &str,
    zip: &[u8],
    remove_dir: &dyn Fn(&Path) -> io::Result<()>,
) -> Option<Runtime> {
    if zip.is_empty() || bundle_id.is_empty() {
        return None;
    }
    let bundles = data.join("bundles");
    let root = bundles.join(bundle_id);
    let runtime = Runtime {
        node: root.join(node_name()),
        bridge: root.join("bridge").join("bridge.mjs"),
    };
    if !complete(&root) {
        fs::create_dir_all(&bundles).ok()?;
        let temp = bundles.join(format!(".tmp-{}-{}", bundle_id, std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        if extract(&temp, zip).is_err() {
            let _ = fs::remove_dir_all(&temp);
            return None;
        }
        if fs::rename(&temp, &root).is_err() {
            // A concurrent launch (or a partial earlier extraction) may already
            // have populated the destination. Keep it only if every file is whole.
            if complete(&root) {
                let _ = fs::remove_dir_all(&temp);
            } else {
                let _ = fs::remove_dir_all(&root);
                if fs::rename(&temp, &root).is_err() {
                    let _ = fs::remove_dir_all(&temp);
                    return None;
                }
            }
        }
        if !complete(&root) {
            return None;
        }
    }
    cleanup_bundles(&bundles, bundle_id, remove_dir);
    Some(runtime)
}

/// Unpacks the embedded runtime once per build and returns the paths to use.
/// `None` in development builds, where the bridge runs from the source tree.
pub fn materialize(data: &Path) -> Option<Runtime> {
    materialize_impl(data, BUNDLE_ID, BUNDLE_ZIP, &remove_bundle_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn synthetic_zip() -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let files: [(&str, &[u8]); 3] = [
            ("bundle.ok", b"synthetic-bundle"),
            (node_name(), b"synthetic node binary"),
            ("bridge/bridge.mjs", b"console.log('synthetic bridge');"),
        ];
        for (name, data) in files {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            archive.start_file(name, options).unwrap();
            archive.write_all(data).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn materialize_prunes_stale_bundles_and_preserves_active_and_temp() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let bundles = data.join("bundles");
        fs::create_dir_all(bundles.join("old-one")).unwrap();
        fs::write(bundles.join("old-one").join("node.exe"), b"stale").unwrap();
        fs::create_dir_all(bundles.join("old-two")).unwrap();
        fs::create_dir_all(bundles.join(".tmp-other-999")).unwrap();

        let zip = synthetic_zip();
        let runtime = materialize_impl(data, "active-id", &zip, &remove_bundle_dir)
            .expect("bundle should materialize");

        assert!(complete(&bundles.join("active-id")));
        assert!(runtime.node.is_file());
        assert!(runtime.bridge.is_file());
        assert!(!bundles.join("old-one").exists());
        assert!(!bundles.join("old-two").exists());
        assert!(bundles.join("active-id").is_dir());
        assert!(bundles.join(".tmp-other-999").is_dir());

        fs::create_dir_all(bundles.join("old-three")).unwrap();
        let again = materialize_impl(data, "active-id", &zip, &remove_bundle_dir)
            .expect("existing active bundle should be reused");
        assert_eq!(again.node, runtime.node);
        assert!(bundles.join("active-id").is_dir());
        assert!(!bundles.join("old-three").exists());
    }

    #[test]
    fn cleanup_failure_does_not_fail_materialize() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let bundles = data.join("bundles");
        fs::create_dir_all(bundles.join("locked-old")).unwrap();

        let deny_removal = |_: &Path| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "synthetic locked bundle",
            ))
        };
        let zip = synthetic_zip();
        let runtime = materialize_impl(data, "active-id", &zip, &deny_removal)
            .expect("cleanup failure must not prevent materialize");

        assert!(complete(&bundles.join("active-id")));
        assert!(runtime.node.is_file());
        assert!(runtime.bridge.is_file());
        assert!(bundles.join("locked-old").is_dir());
    }
}
