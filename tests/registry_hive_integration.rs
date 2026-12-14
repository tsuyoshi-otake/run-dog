//! Live HKCU hive integration tests for the durable settings protocol.
//!
//! Each test uses an isolated key under `Software\RunDogTests\...` and
//! deletes it afterwards; the last test to finish also deletes the shared
//! root, so a run leaves no key behind. These tests exercise real Registry
//! APIs but never touch the production settings key or the user's RunDog Run
//! value.

#![cfg(windows)]

use std::{
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use run_dog::{
    application::{CommitRequest, CommitStatus, DurableStore},
    core::{AppSettings, FpsLimit, PendingJournal, SettingsRecord, ThemePreference},
    windows::registry::{
        key_exists, migrate_settings_key_between, remove_key_if_empty, remove_test_hive,
        remove_test_hive_root_if_empty, test_hive_path, RegistryStore, SettingsKeyMigration,
    },
};

fn unique_suffix(label: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    format!("{label}-{nanos}-{}", std::process::id())
}

/// Hives of this process that are still open. A hive is counted before it
/// writes any key, under the same lock the last close holds while deleting
/// the shared root, so the root is never deleted under a test that is about
/// to write below it.
static OPEN_HIVES: Mutex<usize> = Mutex::new(0);

fn open_hive(suffix: &str) -> String {
    *OPEN_HIVES.lock().unwrap_or_else(PoisonError::into_inner) += 1;
    test_hive_path(suffix)
}

fn close_hive(path: &str) {
    let mut open = OPEN_HIVES.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = remove_test_hive(path);
    *open -= 1;
    if *open == 0 {
        let _ = remove_test_hive_root_if_empty();
    }
}

struct HiveGuard {
    store: RegistryStore,
    path: String,
}

impl HiveGuard {
    fn new(label: &str) -> Self {
        let suffix = unique_suffix(label);
        let path = open_hive(&suffix);
        let run_value = format!("RunDogTest-{suffix}");
        let mut store = RegistryStore::for_test(path.clone(), run_value);
        store.gate_mut().set_now(0);
        Self { store, path }
    }
}

impl Drop for HiveGuard {
    fn drop(&mut self) {
        let _ = self.store.clear_pending();
        let _ = self.store.set_startup(false);
        let _ = self.store.tombstone();
        close_hive(&self.path);
    }
}

/// A test hive that is deleted on drop, for tests that lay out several keys.
struct TreeGuard {
    base: String,
}

impl TreeGuard {
    fn new(label: &str) -> Self {
        Self {
            base: open_hive(&unique_suffix(label)),
        }
    }

    fn key(&self, relative: &str) -> String {
        format!("{}\\{relative}", self.base)
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        close_hive(&self.base);
    }
}

fn store_at(path: &str) -> RegistryStore {
    let mut store = RegistryStore::for_test(path, format!("RunDogTest-{}", std::process::id()));
    store.gate_mut().set_now(0);
    store
}

fn write_settings(path: &str, operation_id: u64, settings: AppSettings) {
    assert!(store_at(path).write_record(SettingsRecord::new(1, operation_id, settings), 0));
}

fn read_settings(path: &str) -> SettingsRecord {
    store_at(path).load_record()
}

/// Gives an HKCU key a DACL that denies everyone read access, as a foreign or
/// damaged ACL would. Drop restores access so the hive can be deleted; the
/// owner keeps WRITE_DAC whatever the DACL says.
struct UnreadableKey {
    path: String,
}

impl UnreadableKey {
    fn deny_read(path: &str) -> Self {
        assert!(set_world_dacl(path, true), "deny read on {path}");
        Self {
            path: path.to_owned(),
        }
    }
}

impl Drop for UnreadableKey {
    fn drop(&mut self) {
        let _ = set_world_dacl(&self.path, false);
    }
}

/// Replaces the DACL of `path` with "everyone: full access", preceded by
/// "everyone: no read" when `deny_read` is set.
fn set_world_dacl(path: &str, deny_read: bool) -> bool {
    use std::{mem::size_of, ptr};

    use windows_sys::Win32::{
        Foundation::ERROR_SUCCESS,
        Security::{
            AddAccessAllowedAce, AddAccessDeniedAce, AllocateAndInitializeSid, FreeSid,
            InitializeAcl, InitializeSecurityDescriptor, SetSecurityDescriptorDacl, ACL,
            ACL_REVISION, DACL_SECURITY_INFORMATION, PSID, SECURITY_DESCRIPTOR,
            SECURITY_WORLD_SID_AUTHORITY,
        },
        Storage::FileSystem::WRITE_DAC,
        System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegSetKeySecurity, HKEY_CURRENT_USER, KEY_ALL_ACCESS,
            KEY_READ,
        },
    };
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const SECURITY_WORLD_RID: u32 = 0;

    let wide_path: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut world: PSID = ptr::null_mut();
    if unsafe {
        AllocateAndInitializeSid(
            &SECURITY_WORLD_SID_AUTHORITY,
            1,
            SECURITY_WORLD_RID,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut world,
        )
    } == 0
    {
        return false;
    }
    let mut acl_storage = [0_u32; 64];
    let acl = acl_storage.as_mut_ptr().cast::<ACL>();
    let acl_bytes = u32::try_from(acl_storage.len() * size_of::<u32>()).expect("ACL size");
    let mut descriptor: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let descriptor_ptr = ptr::from_mut(&mut descriptor).cast();
    let applied = unsafe {
        InitializeAcl(acl, acl_bytes, ACL_REVISION) != 0
            && (!deny_read || AddAccessDeniedAce(acl, ACL_REVISION, KEY_READ, world) != 0)
            && AddAccessAllowedAce(acl, ACL_REVISION, KEY_ALL_ACCESS, world) != 0
            && InitializeSecurityDescriptor(descriptor_ptr, SECURITY_DESCRIPTOR_REVISION) != 0
            && SetSecurityDescriptorDacl(descriptor_ptr, 1, acl, 0) != 0
    } && {
        let mut key = ptr::null_mut();
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide_path.as_ptr(),
                0,
                WRITE_DAC,
                &mut key,
            )
        } == ERROR_SUCCESS;
        opened && {
            let set = unsafe { RegSetKeySecurity(key, DACL_SECURITY_INFORMATION, descriptor_ptr) };
            let _ = unsafe { RegCloseKey(key) };
            set == ERROR_SUCCESS
        }
    };
    let _ = unsafe { FreeSid(world) };
    applied
}

#[test]
fn live_hive_commit_is_atomic_and_survives_reload() {
    let mut guard = HiveGuard::new("atomic");
    let outcome = guard.store.execute_commit(CommitRequest {
        operation_id: 1,
        expected_generation: 0,
        settings: AppSettings {
            theme: ThemePreference::Dark,
            fps_limit: FpsLimit::Fps30,
            launch_at_startup: false,
            display_mode: run_dog::core::TrayDisplayMode::Dog,
            auto_update: true,
        },
        previous: AppSettings::default(),
        sync_run_entry: false,
        deadline_millis: 5_000,
    });
    assert_eq!(outcome.status, CommitStatus::Applied);
    assert_eq!(outcome.generation, 1);

    let reloaded = guard.store.load_record();
    assert_eq!(reloaded.generation, 1);
    assert_eq!(reloaded.last_operation_id, 1);
    assert_eq!(reloaded.settings.theme, ThemePreference::Dark);
    assert_eq!(reloaded.settings.fps_limit, FpsLimit::Fps30);
}

#[test]
fn live_hive_duplicate_operation_id_is_rejected_as_duplicate() {
    let mut guard = HiveGuard::new("dup");
    let settings = AppSettings {
        theme: ThemePreference::Light,
        fps_limit: FpsLimit::Fps10,
        launch_at_startup: false,
        display_mode: run_dog::core::TrayDisplayMode::Dog,
        auto_update: true,
    };
    assert_eq!(
        guard
            .store
            .execute_commit(CommitRequest {
                operation_id: 3,
                expected_generation: 0,
                settings,
                previous: AppSettings::default(),
                sync_run_entry: false,
                deadline_millis: 5_000,
            })
            .status,
        CommitStatus::Applied
    );
    let again = guard.store.execute_commit(CommitRequest {
        operation_id: 3,
        expected_generation: 1,
        settings: AppSettings {
            theme: ThemePreference::Dark,
            ..settings
        },
        previous: settings,
        sync_run_entry: false,
        deadline_millis: 5_000,
    });
    assert_eq!(again.status, CommitStatus::Duplicate);
    assert_eq!(
        guard.store.load_record().settings.theme,
        ThemePreference::Light
    );
}

#[test]
fn live_hive_tombstone_blocks_recreate_after_delete() {
    let mut guard = HiveGuard::new("tombstone");
    assert_eq!(
        guard
            .store
            .execute_commit(CommitRequest {
                operation_id: 1,
                expected_generation: 0,
                settings: AppSettings::default(),
                previous: AppSettings::default(),
                sync_run_entry: false,
                deadline_millis: 5_000,
            })
            .status,
        CommitStatus::Applied
    );
    assert!(guard.store.tombstone());
    let blocked = guard.store.execute_commit(CommitRequest {
        operation_id: 2,
        expected_generation: 1,
        settings: AppSettings {
            theme: ThemePreference::Dark,
            ..AppSettings::default()
        },
        previous: AppSettings::default(),
        sync_run_entry: false,
        deadline_millis: 5_000,
    });
    assert_eq!(blocked.status, CommitStatus::Tombstoned);
}

#[test]
fn live_hive_crash_recovery_finishes_pending_run_sync() {
    let mut guard = HiveGuard::new("recover");
    let desired = AppSettings {
        theme: ThemePreference::System,
        fps_limit: FpsLimit::Fps20,
        launch_at_startup: true,
        display_mode: run_dog::core::TrayDisplayMode::Dog,
        auto_update: true,
    };
    let written = SettingsRecord::new(1, 8, desired);
    assert!(guard.store.write_record(written, 0));
    assert!(guard.store.write_pending(&PendingJournal {
        operation_id: 8,
        base_generation: 0,
        desired,
        previous: AppSettings::default(),
        sync_run_entry: true,
        deadline_millis: 60_000,
    }));

    let recovered = guard.store.recover();
    assert_eq!(recovered.status, CommitStatus::Applied);
    assert!(guard.store.load_pending().is_none());
}

#[test]
fn live_hive_startup_run_entry_round_trips_on_and_off() {
    let mut guard = HiveGuard::new("startup-roundtrip");
    let off = AppSettings::default();
    let on = AppSettings {
        launch_at_startup: true,
        ..off
    };

    let enabled = guard.store.execute_commit(CommitRequest {
        operation_id: 1,
        expected_generation: 0,
        settings: on,
        previous: off,
        sync_run_entry: true,
        deadline_millis: 5_000,
    });
    assert_eq!(enabled.status, CommitStatus::Applied);
    assert!(guard.store.load_record().settings.launch_at_startup);

    let disabled = guard.store.execute_commit(CommitRequest {
        operation_id: 2,
        expected_generation: 1,
        settings: off,
        previous: on,
        sync_run_entry: true,
        deadline_millis: 5_000,
    });
    assert_eq!(disabled.status, CommitStatus::Applied);
    assert!(!guard.store.load_record().settings.launch_at_startup);

    let enabled_again = guard.store.execute_commit(CommitRequest {
        operation_id: 3,
        expected_generation: 2,
        settings: on,
        previous: off,
        sync_run_entry: true,
        deadline_millis: 5_000,
    });
    assert_eq!(enabled_again.status, CommitStatus::Applied);
    assert!(guard.store.load_record().settings.launch_at_startup);
}

#[test]
fn live_hive_auto_update_round_trips_on_and_off() {
    let mut guard = HiveGuard::new("auto-update-roundtrip");
    let on = AppSettings::default();
    let off = AppSettings {
        auto_update: false,
        ..on
    };

    let disabled = guard.store.execute_commit(CommitRequest {
        operation_id: 1,
        expected_generation: 0,
        settings: off,
        previous: on,
        sync_run_entry: false,
        deadline_millis: 5_000,
    });
    assert_eq!(disabled.status, CommitStatus::Applied);
    assert!(!guard.store.load_record().settings.auto_update);

    let enabled = guard.store.execute_commit(CommitRequest {
        operation_id: 2,
        expected_generation: 1,
        settings: on,
        previous: off,
        sync_run_entry: false,
        deadline_millis: 5_000,
    });
    assert_eq!(enabled.status, CommitStatus::Applied);
    assert!(guard.store.load_record().settings.auto_update);
}

#[test]
fn live_hive_clear_tombstone_allows_startup_commit_again() {
    let mut guard = HiveGuard::new("startup-tombstone");
    let on = AppSettings {
        launch_at_startup: true,
        ..AppSettings::default()
    };
    assert_eq!(
        guard
            .store
            .execute_commit(CommitRequest {
                operation_id: 1,
                expected_generation: 0,
                settings: on,
                previous: AppSettings::default(),
                sync_run_entry: true,
                deadline_millis: 5_000,
            })
            .status,
        CommitStatus::Applied
    );
    assert!(guard.store.tombstone());
    assert_eq!(
        guard
            .store
            .execute_commit(CommitRequest {
                operation_id: 2,
                expected_generation: 1,
                settings: AppSettings::default(),
                previous: on,
                sync_run_entry: true,
                deadline_millis: 5_000,
            })
            .status,
        CommitStatus::Tombstoned
    );

    assert!(guard.store.clear_tombstone());
    let restored = guard.store.execute_commit(CommitRequest {
        operation_id: 1,
        expected_generation: 0,
        settings: on,
        previous: AppSettings::default(),
        sync_run_entry: true,
        deadline_millis: 5_000,
    });
    assert_eq!(restored.status, CommitStatus::Applied);
    assert!(guard.store.load_record().settings.launch_at_startup);
}

#[test]
fn live_hive_usage_checkpoint_migration_invalidates_stale_versions() {
    use run_dog::{
        core::{ProviderUsage, UsageCheckpoint, UsageSnapshot, USAGE_CHECKPOINT_MIGRATION_VERSION},
        windows::registry::{
            clear_usage_checkpoint, load_usage_checkpoint, save_usage_checkpoint,
            set_settings_key_override, set_usage_checkpoint_migration_for_test,
        },
    };

    /// Restores the production key and deletes the hive even when an assert fails.
    struct OverrideGuard {
        _hive: TreeGuard,
    }

    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            let _ = clear_usage_checkpoint();
            set_settings_key_override(None);
        }
    }

    let tree = TreeGuard::new("usage-checkpoint");
    set_settings_key_override(Some(tree.base.clone()));
    let _restore = OverrideGuard { _hive: tree };

    let checkpoint = UsageCheckpoint {
        month_start: 20_260_801,
        today: 20_260_823,
        last_collected_ms: 0,
        catch_up_done: true,
        snapshot: UsageSnapshot {
            claude: ProviderUsage {
                month_cents: 12_345,
                month_cost_nanos: 12_345 * run_dog::core::NANOS_PER_CENT,
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        },
        files: Default::default(),
    };
    assert!(save_usage_checkpoint(&checkpoint));
    assert_eq!(
        load_usage_checkpoint()
            .expect("checkpoint")
            .snapshot
            .claude
            .month_cents,
        12_345
    );

    assert!(set_usage_checkpoint_migration_for_test(
        USAGE_CHECKPOINT_MIGRATION_VERSION - 1
    ));
    assert!(load_usage_checkpoint().is_none());

    assert!(save_usage_checkpoint(&checkpoint));
    assert_eq!(
        load_usage_checkpoint()
            .expect("checkpoint")
            .snapshot
            .claude
            .month_cents,
        12_345
    );
}

#[test]
fn production_settings_key_cannot_be_tombstoned() {
    let mut store = RegistryStore::production();
    assert!(!store.tombstone());
}

#[test]
fn live_hive_migration_moves_the_whole_legacy_tree_into_the_current_key() {
    let tree = TreeGuard::new("migrate");
    let legacy = tree.key("Former\\RunDog");
    let current = tree.key("RunDog");
    let dark = AppSettings {
        theme: ThemePreference::Dark,
        auto_update: false,
        ..AppSettings::default()
    };
    let light = AppSettings {
        theme: ThemePreference::Light,
        ..AppSettings::default()
    };
    write_settings(&legacy, 7, dark);
    write_settings(&format!("{legacy}\\Nested"), 9, light);

    let outcome = migrate_settings_key_between(&legacy, &current);

    assert_eq!(
        outcome,
        SettingsKeyMigration::Migrated {
            legacy_removed: true
        }
    );
    let moved = read_settings(&current);
    assert_eq!(moved.last_operation_id, 7);
    assert_eq!(moved.settings, dark);
    let nested = read_settings(&format!("{current}\\Nested"));
    assert_eq!(nested.last_operation_id, 9);
    assert_eq!(nested.settings, light);
    assert!(!key_exists(&legacy));
    assert!(!key_exists(&format!("{current}.migrating")));
    assert!(
        key_exists(&tree.key("Former")),
        "the shared parent is not the migration's to delete"
    );
}

#[test]
fn live_hive_migration_never_overwrites_an_existing_current_key() {
    let tree = TreeGuard::new("current-wins");
    let legacy = tree.key("Former\\RunDog");
    let current = tree.key("RunDog");
    let stale = AppSettings {
        theme: ThemePreference::Light,
        ..AppSettings::default()
    };
    let newer = AppSettings {
        theme: ThemePreference::Dark,
        ..AppSettings::default()
    };
    write_settings(&legacy, 1, stale);
    write_settings(&current, 2, newer);

    let outcome = migrate_settings_key_between(&legacy, &current);

    assert_eq!(
        outcome,
        SettingsKeyMigration::CurrentKept {
            legacy_removed: true
        }
    );
    let kept = read_settings(&current);
    assert_eq!(kept.last_operation_id, 2);
    assert_eq!(kept.settings, newer);
    assert!(!key_exists(&legacy));
}

#[test]
fn live_hive_migration_discards_a_staging_key_left_by_an_interrupted_start() {
    let tree = TreeGuard::new("staging");
    let legacy = tree.key("Former\\RunDog");
    let current = tree.key("RunDog");
    let staging = format!("{current}.migrating");
    let wanted = AppSettings {
        theme: ThemePreference::Dark,
        ..AppSettings::default()
    };
    write_settings(&legacy, 4, wanted);
    write_settings(&format!("{staging}\\Partial"), 99, AppSettings::default());

    let outcome = migrate_settings_key_between(&legacy, &current);

    assert_eq!(
        outcome,
        SettingsKeyMigration::Migrated {
            legacy_removed: true
        }
    );
    assert_eq!(read_settings(&current).settings, wanted);
    assert!(
        !key_exists(&format!("{current}\\Partial")),
        "half-copied staging content must not leak into the current key"
    );
    assert!(!key_exists(&staging));
}

#[test]
fn live_hive_migration_without_a_legacy_key_changes_nothing_but_stale_staging() {
    let tree = TreeGuard::new("nothing");
    let legacy = tree.key("Former\\RunDog");
    let current = tree.key("RunDog");
    let staging = format!("{current}.migrating");
    write_settings(&staging, 1, AppSettings::default());

    let outcome = migrate_settings_key_between(&legacy, &current);

    assert_eq!(outcome, SettingsKeyMigration::NothingToMigrate);
    assert!(!key_exists(&current));
    assert!(!key_exists(&staging));
}

#[test]
fn live_hive_shared_parent_is_removed_only_when_empty() {
    let tree = TreeGuard::new("parent");
    let with_sibling = tree.key("WithSibling");
    let with_value = tree.key("WithValue");
    let empty = tree.key("Empty");
    write_settings(
        &format!("{with_sibling}\\OtherProduct"),
        1,
        AppSettings::default(),
    );
    write_settings(&with_value, 1, AppSettings::default());
    write_settings(&format!("{empty}\\RunDog"), 1, AppSettings::default());
    assert!(remove_test_hive_child(&tree, "Empty\\RunDog"));

    assert!(!remove_key_if_empty(&with_sibling));
    assert!(key_exists(&format!("{with_sibling}\\OtherProduct")));
    assert!(!remove_key_if_empty(&with_value));
    assert_eq!(read_settings(&with_value).last_operation_id, 1);
    assert!(remove_key_if_empty(&empty));
    assert!(!key_exists(&empty));
    assert!(
        !remove_key_if_empty(&empty),
        "an absent key is not removed twice"
    );
    assert!(
        !remove_key_if_empty("Software"),
        "refuses a key directly under HKCU"
    );
}

fn remove_test_hive_child(tree: &TreeGuard, relative: &str) -> bool {
    remove_test_hive(&tree.key(relative))
}

#[test]
fn live_hive_failed_copy_keeps_the_legacy_tree_and_leaves_no_partial_key() {
    let tree = TreeGuard::new("copy-fails");
    let legacy = tree.key("Former\\RunDog");
    let current = tree.key("RunDog");
    let unreadable = format!("{legacy}\\Unreadable");
    let kept = AppSettings {
        theme: ThemePreference::Dark,
        ..AppSettings::default()
    };
    write_settings(&legacy, 5, kept);
    write_settings(&unreadable, 6, AppSettings::default());

    let outcome = {
        let _deny = UnreadableKey::deny_read(&unreadable);
        migrate_settings_key_between(&legacy, &current)
    };

    assert_eq!(outcome, SettingsKeyMigration::Failed);
    assert!(!key_exists(&current), "no partial current key");
    assert!(
        !key_exists(&format!("{current}.migrating")),
        "no staging key"
    );
    assert_eq!(read_settings(&legacy).settings, kept);
    assert_eq!(read_settings(&unreadable).last_operation_id, 6);
}

/// CI proves the cleanup above on a clean profile: the step right after
/// `cargo test`, before anything installs RunDog, fails on any RunDog key or
/// Run value left behind.
#[test]
fn ci_fails_a_test_run_that_leaves_registry_state() {
    let workflow = include_str!("../.github/workflows/verify.yml");
    let test = workflow
        .find("run: cargo test --locked --all-targets")
        .expect("cargo test step");
    let guard = workflow
        .find("name: test leaves no registry state")
        .expect("registry leftover guard step");
    let next = workflow.find("name: release build").expect("next step");
    assert!(
        test < guard && guard < next,
        "the guard must run right after cargo test"
    );
    let step = &workflow[guard..next];
    for leftover in [
        "'HKCU:\\Software\\RunDogTests'",
        "'HKCU:\\Software\\RunDog'",
        "'HKCU:\\Software\\RunDog.migrating'",
        "$_ -like 'RunDog*'",
        "throw ",
    ] {
        assert!(step.contains(leftover), "guard step lacks {leftover}");
    }
}
