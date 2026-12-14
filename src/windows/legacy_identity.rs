//! Names RunDog used up to 1.1.56, under its former publisher's namespace.
//!
//! This module is the only code that knows them. Once per start, `retire`
//! moves the settings out of them and removes what RunDog left there; the
//! single-instance check uses `MUTEX_NAME` to see a still-running older
//! RunDog, and the usage store asks `data_root` where legacy usage lives.
//! Dropping legacy support means deleting this module and those call sites.

use std::{
    fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use super::{
    registry::{self, SettingsKeyMigration},
    update,
};

const PUBLISHER: &str = "SystemExe";
const PRODUCT: &str = "RunDog";
const UPDATES: &str = "updates";
/// HKCU settings key of RunDog 1.1.56 and earlier.
const SETTINGS_KEY: &str = "Software\\SystemExe\\RunDog";
/// Shared with other products of the former publisher: removed only when empty.
const SETTINGS_PARENT_KEY: &str = "Software\\SystemExe";
/// Single-instance mutex of RunDog 1.1.56 and earlier.
pub(super) const MUTEX_NAME: &str = "Local\\SystemExe.RunDog";

/// `<local app data>\<former publisher>\RunDog`, which held usage state (moved
/// by the usage store) and the update cache (removed by `retire`).
#[must_use]
pub(super) fn data_root(local_app_data: &Path) -> PathBuf {
    local_app_data.join(PUBLISHER).join(PRODUCT)
}

/// Retires the legacy names for this start. Must run after the
/// single-instance check and before the first settings read. Every step is
/// idempotent, so a step that fails now is retried on the next start.
pub(super) fn retire() -> SettingsKeyMigration {
    let settings = registry::migrate_settings_key_from(SETTINGS_KEY);
    if !registry::key_exists(SETTINGS_KEY) {
        let _ = registry::remove_key_if_empty(SETTINGS_PARENT_KEY);
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        remove_legacy_data(Path::new(&local_app_data));
    }
    settings
}

/// Removes RunDog installers from the legacy update cache, then each legacy
/// directory that is empty. Other products' folders keep the publisher folder
/// alive, and `usage` keeps `data_root` alive until the usage store has moved
/// it. Nothing is done through a junction or symbolic link.
fn remove_legacy_data(local_app_data: &Path) {
    let parent = local_app_data.join(PUBLISHER);
    let root = data_root(local_app_data);
    let updates = root.join(UPDATES);
    if [&parent, &root, &updates]
        .into_iter()
        .any(|path| is_reparse_point(path))
    {
        return;
    }
    if updates.is_dir() {
        update::remove_cached_installers(&updates);
    }
    for directory in [&updates, &root, &parent] {
        let _ = fs::remove_dir(directory);
    }
}

fn is_reparse_point(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::{data_root, remove_legacy_data, PUBLISHER};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rundog-legacy-{label}-{nanos}-{}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("test directory");
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path) {
        fs::create_dir_all(path.parent().expect("parent")).expect("parent dirs");
        fs::write(path, b"x").expect("write");
    }

    #[test]
    fn component_legacy_cache_and_empty_folders_go_but_other_products_stay() {
        let local = TestDirectory::new("other-product");
        let updates = data_root(&local.0).join("updates");
        write(&updates.join("RunDog-Setup-1.1.56.exe"));
        write(&updates.join("RunDog-Setup-1.1.57.exe.part"));
        let other = local
            .0
            .join(PUBLISHER)
            .join("OtherProduct")
            .join("keep.txt");
        write(&other);

        remove_legacy_data(&local.0);

        assert!(!data_root(&local.0).exists(), "RunDog's legacy folder goes");
        assert!(other.is_file(), "another product's data stays");
        assert!(local.0.join(PUBLISHER).is_dir(), "the shared folder stays");
    }

    #[test]
    fn component_publisher_folder_goes_once_rundog_was_its_only_content() {
        let local = TestDirectory::new("only-rundog");
        write(
            &data_root(&local.0)
                .join("updates")
                .join("RunDog-Setup-1.1.56.exe"),
        );

        remove_legacy_data(&local.0);

        assert!(!local.0.join(PUBLISHER).exists());
    }

    #[test]
    fn component_unknown_files_and_unmoved_usage_keep_their_folders() {
        let local = TestDirectory::new("unknown");
        let root = data_root(&local.0);
        write(&root.join("updates").join("notes.txt"));
        write(&root.join("updates").join("RunDog-Setup-1.1.56.exe"));
        write(&root.join("usage").join("state"));

        remove_legacy_data(&local.0);

        assert!(!root
            .join("updates")
            .join("RunDog-Setup-1.1.56.exe")
            .exists());
        assert!(root.join("updates").join("notes.txt").is_file());
        assert!(root.join("usage").join("state").is_file());
    }

    #[test]
    fn component_missing_legacy_folders_are_a_no_op() {
        let local = TestDirectory::new("missing");
        remove_legacy_data(&local.0);
        assert!(local.0.is_dir());
        assert!(!local.0.join(PUBLISHER).exists());
    }

    #[test]
    fn component_a_junction_in_place_of_the_publisher_folder_is_left_alone() {
        let local = TestDirectory::new("junction");
        let target = local.0.join("elsewhere");
        let installer = target
            .join(super::PRODUCT)
            .join("updates")
            .join("RunDog-Setup-1.1.56.exe");
        write(&installer);
        let link = local.0.join(PUBLISHER);
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .expect("mklink");
        assert!(
            status.status.success(),
            "junction creation failed: {status:?}"
        );

        remove_legacy_data(&local.0);

        assert!(installer.is_file(), "nothing is deleted through a junction");
        assert!(link.exists(), "the junction itself stays");
    }
}
