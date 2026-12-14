use std::{mem::size_of, ptr, sync::Mutex};

use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
    Storage::FileSystem::WRITE_DAC,
    System::{
        LibraryLoader::GetModuleFileNameW,
        Registry::{
            RegCloseKey, RegCopyTreeW, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW,
            RegDeleteValueW, RegOpenKeyExW, RegQueryInfoKeyW, RegQueryValueExW, RegRenameKey,
            RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD,
            REG_OPTION_NON_VOLATILE, REG_SZ,
        },
        SystemInformation::GetTickCount64,
    },
};

use crate::{
    application::{
        execute_commit, recover_pending, CommitGate, CommitOutcome, CommitRequest, DurableStore,
    },
    core::{
        AppSettings, PendingJournal, ResolvedTheme, SettingsRecord, UsageCheckpoint,
        USAGE_CHECKPOINT_MIGRATION_VERSION,
    },
};

const DEFAULT_SETTINGS_KEY: &str = "Software\\RunDog";
/// Sibling of the settings key that receives a copy before the atomic rename.
const STAGING_SUFFIX: &str = ".migrating";
const TEST_HIVE_ROOT: &str = "Software\\RunDogTests";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const PERSONALIZE_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";
const APP_VALUE: &str = "RunDog";
const SETTINGS_RECORD_VALUE: &str = "SettingsRecord";
const PENDING_JOURNAL_VALUE: &str = "PendingJournal";
const USAGE_CHECKPOINT_VALUE: &str = "UsageCheckpoint";
const USAGE_CHECKPOINT_MIGRATION_VALUE: &str = "UsageCheckpointMigration";
const PINNED_FLYOUT_VALUE: &str = "PinnedFlyout";
const LIFECYCLE_VALUE: &str = "Lifecycle";
const LIFECYCLE_ACTIVE: &str = "active";
const LIFECYCLE_TOMBSTONED: &str = "tombstoned";
const LEGACY_THEME_VALUE: &str = "Theme";
const LEGACY_FPS_LIMIT_VALUE: &str = "FpsLimit";
const LEGACY_STARTUP_VALUE: &str = "LaunchAtStartup";
const SYSTEM_THEME_VALUE: &str = "SystemUsesLightTheme";
const MAX_REGISTRY_STRING_BYTES: u32 = 8_192;

static SETTINGS_KEY_OVERRIDE: Mutex<Option<String>> = Mutex::new(None);

/// Production settings key for this process when a legacy migration failed.
/// `None` means `DEFAULT_SETTINGS_KEY`.
static SESSION_SETTINGS_KEY: Mutex<Option<String>> = Mutex::new(None);

/// Redirects settings persistence to a test-scoped HKCU path. Production code
/// never calls this; integration tests isolate durable state per run.
pub fn set_settings_key_override(path: Option<String>) {
    *SETTINGS_KEY_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

fn settings_key() -> String {
    SETTINGS_KEY_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_else(production_settings_key)
}

fn production_settings_key() -> String {
    SESSION_SETTINGS_KEY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_else(|| DEFAULT_SETTINGS_KEY.to_owned())
}

fn set_session_settings_key(path: Option<String>) {
    *SESSION_SETTINGS_KEY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

/// Where the production settings live after this start's migration check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsKeyMigration {
    /// No legacy key exists; the current key is used as is.
    NothingToMigrate,
    /// The legacy tree was copied and renamed into place as the current key.
    Migrated { legacy_removed: bool },
    /// The current key already existed and stays authoritative over the legacy one.
    CurrentKept { legacy_removed: bool },
    /// Copy or rename failed. The legacy key is untouched and remains the
    /// production key for the rest of this process; the next start retries.
    Failed,
}

impl SettingsKeyMigration {
    #[must_use]
    pub fn legacy_removed(self) -> bool {
        matches!(
            self,
            Self::Migrated {
                legacy_removed: true
            } | Self::CurrentKept {
                legacy_removed: true
            }
        )
    }
}

/// Moves the production settings out of `legacy` once per process. Must run
/// after the single-instance check and before any settings read.
pub(crate) fn migrate_settings_key_from(legacy: &str) -> SettingsKeyMigration {
    let outcome = migrate_settings_key_with(&mut Win32Keys, legacy, DEFAULT_SETTINGS_KEY);
    apply_session_settings_key(outcome, legacy);
    outcome
}

fn apply_session_settings_key(outcome: SettingsKeyMigration, legacy: &str) {
    set_session_settings_key((outcome == SettingsKeyMigration::Failed).then(|| legacy.to_owned()));
}

/// Same algorithm against arbitrary HKCU paths, for live-hive tests. Does not
/// change which key this process uses.
#[doc(hidden)]
#[must_use]
pub fn migrate_settings_key_between(legacy: &str, current: &str) -> SettingsKeyMigration {
    migrate_settings_key_with(&mut Win32Keys, legacy, current)
}

/// Registry operations the migration needs; unit tests inject failures.
trait KeyOps {
    fn exists(&mut self, path: &str) -> bool;
    /// Returns true when `path` is absent afterwards.
    fn delete_tree(&mut self, path: &str) -> bool;
    fn copy_tree(&mut self, from: &str, to: &str) -> bool;
    /// Renames `from` to `to`; both share one parent key.
    fn rename(&mut self, from: &str, to: &str) -> bool;
}

fn migrate_settings_key_with(
    ops: &mut impl KeyOps,
    legacy: &str,
    current: &str,
) -> SettingsKeyMigration {
    let staging = format!("{current}{STAGING_SUFFIX}");
    if !ops.exists(legacy) {
        let _ = ops.delete_tree(&staging);
        return SettingsKeyMigration::NothingToMigrate;
    }
    if ops.exists(current) {
        let _ = ops.delete_tree(&staging);
        return SettingsKeyMigration::CurrentKept {
            legacy_removed: ops.delete_tree(legacy),
        };
    }
    // A staging key left by an interrupted start is never trusted: copy afresh.
    if ops.delete_tree(&staging) && ops.copy_tree(legacy, &staging) && ops.rename(&staging, current)
    {
        return SettingsKeyMigration::Migrated {
            legacy_removed: ops.delete_tree(legacy),
        };
    }
    let _ = ops.delete_tree(&staging);
    SettingsKeyMigration::Failed
}

struct Win32Keys;

impl KeyOps for Win32Keys {
    fn exists(&mut self, path: &str) -> bool {
        key_exists(path)
    }

    fn delete_tree(&mut self, path: &str) -> bool {
        let wide_path = wide(path);
        let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide_path.as_ptr()) };
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide_path.as_ptr()) };
        !key_exists(path)
    }

    fn copy_tree(&mut self, from: &str, to: &str) -> bool {
        let Some(source) = open_key(from, KEY_READ) else {
            return false;
        };
        // RegCopyTreeW also copies each key's security descriptor, so the
        // destination handle needs WRITE_DAC or the copy fails with
        // ERROR_ACCESS_DENIED.
        let copied = create_key_with_access(to, KEY_READ | KEY_WRITE | WRITE_DAC).is_some_and(
            |destination| {
                let result = unsafe { RegCopyTreeW(source, ptr::null(), destination) };
                close_key(destination);
                result == ERROR_SUCCESS
            },
        );
        close_key(source);
        copied
    }

    fn rename(&mut self, from: &str, to: &str) -> bool {
        let (Some((from_parent, _)), Some((to_parent, to_leaf))) =
            (from.rsplit_once('\\'), to.rsplit_once('\\'))
        else {
            return false;
        };
        if !from_parent.eq_ignore_ascii_case(to_parent) {
            return false;
        }
        let from = wide(from);
        let to_leaf = wide(to_leaf);
        (unsafe { RegRenameKey(HKEY_CURRENT_USER, from.as_ptr(), to_leaf.as_ptr()) })
            == ERROR_SUCCESS
    }
}

/// True when the HKCU key at `path` exists and can be opened for reading.
#[doc(hidden)]
#[must_use]
pub fn key_exists(path: &str) -> bool {
    open_key(path, KEY_READ).map(close_key).is_some()
}

/// Deletes the HKCU key at `path` only when it has no subkeys and no values.
/// Shared parents (another product may live there) are otherwise left alone.
/// Refuses a path directly under HKCU.
#[doc(hidden)]
#[must_use]
pub fn remove_key_if_empty(path: &str) -> bool {
    if !path.contains('\\') {
        return false;
    }
    let Some(key) = open_key(path, KEY_READ) else {
        return false;
    };
    let mut subkeys = 0_u32;
    let mut values = 0_u32;
    let result = unsafe {
        RegQueryInfoKeyW(
            key,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
            &mut subkeys,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut values,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    close_key(key);
    if result != ERROR_SUCCESS || subkeys != 0 || values != 0 {
        return false;
    }
    let path = wide(path);
    (unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, path.as_ptr()) }) == ERROR_SUCCESS
}

/// Windows-backed durable store used by the tray adapter.
pub struct RegistryStore {
    settings_key: String,
    gate: CommitGate,
    run_value_name: String,
    use_system_clock: bool,
}

impl RegistryStore {
    #[must_use]
    pub fn production() -> Self {
        Self {
            settings_key: production_settings_key(),
            gate: CommitGate::with_clock(unsafe { GetTickCount64() }),
            run_value_name: APP_VALUE.to_owned(),
            use_system_clock: true,
        }
    }

    #[must_use]
    pub fn for_test(settings_key: impl Into<String>, run_value_name: impl Into<String>) -> Self {
        Self {
            settings_key: settings_key.into(),
            gate: CommitGate::with_clock(0),
            run_value_name: run_value_name.into(),
            use_system_clock: false,
        }
    }

    fn key(&self) -> &str {
        &self.settings_key
    }

    pub fn gate_mut(&mut self) -> &mut CommitGate {
        &mut self.gate
    }

    pub fn cancel(&mut self, operation_id: u64) {
        self.gate.cancel(operation_id);
    }

    pub fn refresh_clock(&mut self) {
        if self.use_system_clock {
            self.gate.set_now(unsafe { GetTickCount64() });
        }
    }
}

impl DurableStore for RegistryStore {
    fn load_record(&mut self) -> SettingsRecord {
        load_settings_record_at(self.key())
    }

    fn write_record(&mut self, record: SettingsRecord, expected_generation: u64) -> bool {
        write_settings_record_at(self.key(), record, expected_generation)
    }

    fn load_pending(&mut self) -> Option<PendingJournal> {
        load_pending_journal_at(self.key())
    }

    fn write_pending(&mut self, journal: &PendingJournal) -> bool {
        write_pending_journal_at(self.key(), journal)
    }

    fn clear_pending(&mut self) -> bool {
        clear_pending_journal_at(self.key())
    }

    fn is_tombstoned(&mut self) -> bool {
        lifecycle_is_tombstoned_at(self.key())
    }

    fn set_startup(&mut self, enabled: bool) -> bool {
        set_launch_at_startup_named(enabled, &self.run_value_name)
    }

    fn now_millis(&self) -> u64 {
        if self.use_system_clock {
            unsafe { GetTickCount64() }
        } else {
            self.gate.now_millis()
        }
    }

    fn is_cancelled(&self, operation_id: u64) -> bool {
        self.gate.is_cancelled(operation_id)
    }

    fn mark_timed_out(&mut self, operation_id: u64) {
        self.gate.mark_timed_out(operation_id);
    }

    fn mark_cancelled(&mut self, operation_id: u64) {
        self.gate.cancel(operation_id);
    }

    fn is_timed_out(&self, operation_id: u64) -> bool {
        self.gate.is_timed_out(operation_id)
    }
}

impl RegistryStore {
    pub fn execute_commit(&mut self, request: CommitRequest) -> CommitOutcome {
        self.refresh_clock();
        execute_commit(self, request)
    }

    pub fn recover(&mut self) -> CommitOutcome {
        self.refresh_clock();
        recover_pending(self)
    }

    pub fn tombstone(&mut self) -> bool {
        tombstone_settings_key_at(self.key())
    }

    /// Clears an uninstall leftover so a running install can persist again.
    ///
    /// Tombstone is a protocol guard for isolated test hives. If that flag is
    /// left on the production key, every commit fails and Launch at startup
    /// can only roll back to Off.
    pub fn clear_tombstone(&mut self) -> bool {
        clear_tombstone_at(self.key())
    }
}

/// Reads one durable settings generation. Legacy layouts migrate to generation 0.
#[must_use]
pub fn load_settings_record() -> SettingsRecord {
    load_settings_record_at(&settings_key())
}

fn load_settings_record_at(settings_key: &str) -> SettingsRecord {
    if lifecycle_is_tombstoned_at(settings_key) {
        return SettingsRecord::new(0, 0, AppSettings::default());
    }
    let Some(key) = open_key(settings_key, KEY_READ) else {
        return SettingsRecord::new(0, 0, AppSettings::default());
    };

    let record = if let Some(payload) = read_string(key, SETTINGS_RECORD_VALUE) {
        SettingsRecord::decode(&payload)
            .unwrap_or_else(|| SettingsRecord::new(0, 0, AppSettings::default()))
    } else {
        let theme = read_string(key, LEGACY_THEME_VALUE);
        let fps_limit = read_string(key, LEGACY_FPS_LIMIT_VALUE);
        let launch_at_startup = read_dword(key, LEGACY_STARTUP_VALUE).map(|value| value != 0);
        SettingsRecord::new(
            0,
            0,
            AppSettings::from_persisted(
                theme.as_deref(),
                fps_limit.as_deref(),
                launch_at_startup,
                None,
                None,
            ),
        )
    };
    close_key(key);
    record
}

fn write_settings_record_at(
    settings_key: &str,
    record: SettingsRecord,
    expected_generation: u64,
) -> bool {
    if lifecycle_is_tombstoned_at(settings_key) {
        return false;
    }
    let current = load_settings_record_at(settings_key);
    if current.generation != expected_generation {
        return false;
    }
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let wrote = write_string(key, SETTINGS_RECORD_VALUE, &record.encode());
    if wrote {
        let _ = write_string(key, LIFECYCLE_VALUE, LIFECYCLE_ACTIVE);
        delete_value(key, LEGACY_THEME_VALUE);
        delete_value(key, LEGACY_FPS_LIMIT_VALUE);
        delete_value(key, LEGACY_STARTUP_VALUE);
    }
    close_key(key);
    wrote
}

/// Best-effort save used during process exit.
pub fn save_settings(settings: AppSettings) {
    let key = settings_key();
    let current = load_settings_record_at(&key);
    let next = SettingsRecord::new(
        current.generation.saturating_add(1),
        current.last_operation_id,
        settings,
    );
    let _ = write_settings_record_at(&key, next, current.generation);
}

#[must_use]
pub fn load_pinned_flyout() -> bool {
    load_pinned_flyout_at(&settings_key())
}

pub fn save_pinned_flyout(pinned: bool) -> bool {
    save_pinned_flyout_at(&settings_key(), pinned)
}

#[must_use]
pub fn load_usage_checkpoint() -> Option<UsageCheckpoint> {
    load_usage_checkpoint_at(&settings_key())
}

pub fn save_usage_checkpoint(checkpoint: &UsageCheckpoint) -> bool {
    save_usage_checkpoint_at(&settings_key(), checkpoint)
}

pub fn clear_usage_checkpoint() -> bool {
    clear_usage_checkpoint_at(&settings_key())
}

fn load_usage_checkpoint_at(settings_key: &str) -> Option<UsageCheckpoint> {
    if lifecycle_is_tombstoned_at(settings_key) {
        return None;
    }
    if load_usage_checkpoint_migration_at(settings_key) != USAGE_CHECKPOINT_MIGRATION_VERSION {
        let _ = clear_usage_checkpoint_payload_at(settings_key);
        return None;
    }
    let key = open_key(settings_key, KEY_READ)?;
    let payload = read_string(key, USAGE_CHECKPOINT_VALUE);
    close_key(key);
    if let Some(checkpoint) = UsageCheckpoint::decode(&payload?) {
        return Some(checkpoint);
    }
    let _ = clear_usage_checkpoint_payload_at(settings_key);
    None
}

fn save_usage_checkpoint_at(settings_key: &str, checkpoint: &UsageCheckpoint) -> bool {
    if lifecycle_is_tombstoned_at(settings_key) {
        return false;
    }
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let wrote = write_string(key, USAGE_CHECKPOINT_VALUE, &checkpoint.encode())
        && write_dword(
            key,
            USAGE_CHECKPOINT_MIGRATION_VALUE,
            USAGE_CHECKPOINT_MIGRATION_VERSION,
        );
    close_key(key);
    wrote
}

fn clear_usage_checkpoint_at(settings_key: &str) -> bool {
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let cleared = delete_value(key, USAGE_CHECKPOINT_VALUE)
        && delete_value(key, USAGE_CHECKPOINT_MIGRATION_VALUE);
    close_key(key);
    cleared
}

fn clear_usage_checkpoint_payload_at(settings_key: &str) -> bool {
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let cleared = delete_value(key, USAGE_CHECKPOINT_VALUE);
    close_key(key);
    cleared
}

fn load_usage_checkpoint_migration_at(settings_key: &str) -> u32 {
    let Some(key) = open_key(settings_key, KEY_READ) else {
        return 0;
    };
    let version = read_dword(key, USAGE_CHECKPOINT_MIGRATION_VALUE).unwrap_or(0);
    close_key(key);
    version
}

#[doc(hidden)]
pub fn set_usage_checkpoint_migration_for_test(version: u32) -> bool {
    set_usage_checkpoint_migration_at(&settings_key(), version)
}

fn set_usage_checkpoint_migration_at(settings_key: &str, version: u32) -> bool {
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let wrote = write_dword(key, USAGE_CHECKPOINT_MIGRATION_VALUE, version);
    close_key(key);
    wrote
}

fn load_pinned_flyout_at(settings_key: &str) -> bool {
    if lifecycle_is_tombstoned_at(settings_key) {
        return false;
    }
    let Some(key) = open_key(settings_key, KEY_READ) else {
        return false;
    };
    let pinned = read_dword(key, PINNED_FLYOUT_VALUE).is_some_and(|value| value != 0);
    close_key(key);
    pinned
}

fn save_pinned_flyout_at(settings_key: &str, pinned: bool) -> bool {
    if lifecycle_is_tombstoned_at(settings_key) {
        return false;
    }
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let wrote = write_dword(key, PINNED_FLYOUT_VALUE, u32::from(pinned));
    close_key(key);
    wrote
}

fn load_pending_journal_at(settings_key: &str) -> Option<PendingJournal> {
    let key = open_key(settings_key, KEY_READ)?;
    let payload = read_string(key, PENDING_JOURNAL_VALUE);
    close_key(key);
    payload.as_deref().and_then(PendingJournal::decode)
}

fn write_pending_journal_at(settings_key: &str, journal: &PendingJournal) -> bool {
    if lifecycle_is_tombstoned_at(settings_key) {
        return false;
    }
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let wrote = write_string(key, PENDING_JOURNAL_VALUE, &journal.encode());
    close_key(key);
    wrote
}

fn clear_pending_journal_at(settings_key: &str) -> bool {
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let cleared = delete_value(key, PENDING_JOURNAL_VALUE);
    close_key(key);
    cleared
}

fn lifecycle_is_tombstoned_at(settings_key: &str) -> bool {
    let Some(key) = open_key(settings_key, KEY_READ) else {
        return false;
    };
    let value = read_string(key, LIFECYCLE_VALUE);
    close_key(key);
    value.as_deref() == Some(LIFECYCLE_TOMBSTONED)
}

fn is_production_settings_key(path: &str) -> bool {
    path.eq_ignore_ascii_case(DEFAULT_SETTINGS_KEY)
        || path.eq_ignore_ascii_case(&production_settings_key())
}

fn clear_tombstone_at(settings_key: &str) -> bool {
    let Some(key) = open_key(settings_key, KEY_READ | KEY_WRITE) else {
        return true;
    };
    let cleared = if read_string(key, LIFECYCLE_VALUE).as_deref() == Some(LIFECYCLE_TOMBSTONED) {
        delete_value(key, LIFECYCLE_VALUE)
    } else {
        true
    };
    close_key(key);
    cleared
}

/// Marks the settings key deleted for protocol purposes. Subsequent writes
/// refuse to recreate durable settings state.
pub fn tombstone_settings_key() -> bool {
    tombstone_settings_key_at(&settings_key())
}

fn tombstone_settings_key_at(settings_key: &str) -> bool {
    if is_production_settings_key(settings_key) {
        return false;
    }
    let Some(key) = open_writable_settings_key_at(settings_key) else {
        return false;
    };
    let wrote = write_string(key, LIFECYCLE_VALUE, LIFECYCLE_TOMBSTONED);
    delete_value(key, SETTINGS_RECORD_VALUE);
    delete_value(key, PENDING_JOURNAL_VALUE);
    close_key(key);
    wrote
}

/// Opens an existing settings key, or creates it only when no tombstone exists.
fn open_writable_settings_key_at(settings_key: &str) -> Option<HKEY> {
    if lifecycle_is_tombstoned_at(settings_key) {
        return None;
    }
    if let Some(key) = open_key(settings_key, KEY_READ | KEY_WRITE) {
        return Some(key);
    }
    create_key(settings_key)
}

/// Reads the current Windows system theme without installing a notification
/// object. `WM_SETTINGCHANGE` triggers this only when the OS reports a change.
#[must_use]
pub fn system_theme() -> ResolvedTheme {
    let Some(key) = open_key(PERSONALIZE_KEY, KEY_READ) else {
        return ResolvedTheme::Dark;
    };
    let value = read_dword(key, SYSTEM_THEME_VALUE);
    close_key(key);
    if value.unwrap_or(0) == 0 {
        ResolvedTheme::Dark
    } else {
        ResolvedTheme::Light
    }
}

pub fn set_launch_at_startup(enabled: bool) -> bool {
    set_launch_at_startup_named(enabled, APP_VALUE)
}

fn set_launch_at_startup_named(enabled: bool, value_name: &str) -> bool {
    let Some(key) = create_key(RUN_KEY) else {
        return false;
    };
    let succeeded = if enabled {
        current_executable_command().is_some_and(|command| write_string(key, value_name, &command))
    } else {
        delete_value(key, value_name)
    };
    close_key(key);
    succeeded
}

/// Makes the Run entry agree with the durable settings flag.
pub fn reconcile_launch_at_startup(settings: AppSettings) {
    let _ = set_launch_at_startup(settings.launch_at_startup);
}

fn open_key(path: &str, access: u32) -> Option<HKEY> {
    let path = wide(path);
    let mut key = ptr::null_mut();
    let result = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &mut key) };
    (result == ERROR_SUCCESS).then_some(key)
}

fn create_key(path: &str) -> Option<HKEY> {
    create_key_with_access(path, KEY_WRITE | KEY_READ)
}

fn create_key_with_access(path: &str, access: u32) -> Option<HKEY> {
    let path = wide(path);
    let mut key = ptr::null_mut();
    let mut disposition = 0;
    let result = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            access,
            ptr::null(),
            &mut key,
            &mut disposition,
        )
    };
    (result == ERROR_SUCCESS).then_some(key)
}

fn close_key(key: HKEY) {
    let _ = unsafe { RegCloseKey(key) };
}

fn delete_value(key: HKEY, name: &str) -> bool {
    let name = wide(name);
    let result = unsafe { RegDeleteValueW(key, name.as_ptr()) };
    result == ERROR_SUCCESS || result == ERROR_FILE_NOT_FOUND
}

fn read_string(key: HKEY, name: &str) -> Option<String> {
    let name = wide(name);
    let mut value_type = 0;
    let mut length = 0;
    let result = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            ptr::null(),
            &mut value_type,
            ptr::null_mut(),
            &mut length,
        )
    };
    if result != ERROR_SUCCESS
        || value_type != REG_SZ
        || length == 0
        || length > MAX_REGISTRY_STRING_BYTES
        || length % 2 != 0
    {
        return None;
    }

    let mut utf16 = vec![0_u16; (length / 2) as usize];
    let result = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            ptr::null(),
            &mut value_type,
            utf16.as_mut_ptr().cast::<u8>(),
            &mut length,
        )
    };
    if result != ERROR_SUCCESS || value_type != REG_SZ {
        return None;
    }
    let terminator = utf16
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(utf16.len());
    String::from_utf16(&utf16[..terminator]).ok()
}

fn read_dword(key: HKEY, name: &str) -> Option<u32> {
    let name = wide(name);
    let mut value_type = 0;
    let mut length = size_of::<u32>() as u32;
    let mut value = 0_u32;
    let result = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            ptr::null(),
            &mut value_type,
            (&mut value as *mut u32).cast::<u8>(),
            &mut length,
        )
    };
    (result == ERROR_SUCCESS && value_type == REG_DWORD && length == size_of::<u32>() as u32)
        .then_some(value)
}

fn write_string(key: HKEY, name: &str, value: &str) -> bool {
    let name = wide(name);
    let value = wide(value);
    let byte_length = (value.len() * size_of::<u16>()) as u32;
    (unsafe {
        RegSetValueExW(
            key,
            name.as_ptr(),
            0,
            REG_SZ,
            value.as_ptr().cast::<u8>(),
            byte_length,
        )
    }) == ERROR_SUCCESS
}

fn write_dword(key: HKEY, name: &str, value: u32) -> bool {
    let name = wide(name);
    (unsafe {
        RegSetValueExW(
            key,
            name.as_ptr(),
            0,
            REG_DWORD,
            (&raw const value).cast::<u8>(),
            size_of::<u32>() as u32,
        )
    }) == ERROR_SUCCESS
}

fn current_executable_command() -> Option<String> {
    const MAX_PATH_UNITS: usize = 32_768;
    let mut buffer = vec![0_u16; MAX_PATH_UNITS];
    let length =
        unsafe { GetModuleFileNameW(ptr::null_mut(), buffer.as_mut_ptr(), buffer.len() as u32) }
            as usize;
    if length == 0 || length >= buffer.len() - 1 {
        return None;
    }
    String::from_utf16(&buffer[..length])
        .ok()
        .map(|path| format!("\"{path}\""))
}

#[must_use]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

/// Test helper: unique HKCU path outside the production settings subtree.
#[must_use]
pub fn test_hive_path(suffix: &str) -> String {
    format!("{TEST_HIVE_ROOT}\\{suffix}")
}

/// Test helper: deletes a hive made by `test_hive_path`, including subkeys.
/// Refuses every other path, so a test can never delete production state.
#[must_use]
pub fn remove_test_hive(path: &str) -> bool {
    let Some(suffix) = path.strip_prefix(&format!("{TEST_HIVE_ROOT}\\")) else {
        return false;
    };
    if suffix.is_empty() || suffix.starts_with('\\') {
        return false;
    }
    Win32Keys.delete_tree(path)
}

/// Test helper: deletes the shared root of the test hives once no hive is
/// left under it, so a finished test run leaves no key behind. A root that
/// still holds a hive is kept.
#[must_use]
pub fn remove_test_hive_root_if_empty() -> bool {
    remove_key_if_empty(TEST_HIVE_ROOT)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        apply_session_settings_key, is_production_settings_key, migrate_settings_key_with,
        production_settings_key, remove_test_hive, set_session_settings_key, test_hive_path, wide,
        KeyOps, SettingsKeyMigration, DEFAULT_SETTINGS_KEY,
    };

    const LEGACY: &str = "Software\\Former\\RunDog";
    const CURRENT: &str = "Software\\RunDog";
    const STAGING: &str = "Software\\RunDog.migrating";

    /// In-memory key set: copy and rename move the legacy "contents" marker.
    #[derive(Default)]
    struct FakeKeys {
        keys: BTreeSet<String>,
        undeletable: BTreeSet<String>,
        fail_copy: bool,
        fail_rename: bool,
        calls: Vec<String>,
    }

    impl FakeKeys {
        fn with(keys: &[&str]) -> Self {
            Self {
                keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                ..Self::default()
            }
        }

        fn has(&self, key: &str) -> bool {
            self.keys.contains(key)
        }
    }

    impl KeyOps for FakeKeys {
        fn exists(&mut self, path: &str) -> bool {
            self.has(path)
        }

        fn delete_tree(&mut self, path: &str) -> bool {
            self.calls.push(format!("delete {path}"));
            if self.undeletable.contains(path) {
                return false;
            }
            self.keys.remove(path);
            true
        }

        fn copy_tree(&mut self, from: &str, to: &str) -> bool {
            self.calls.push(format!("copy {from} -> {to}"));
            if self.fail_copy || !self.has(from) {
                return false;
            }
            self.keys.insert(to.to_owned());
            true
        }

        fn rename(&mut self, from: &str, to: &str) -> bool {
            self.calls.push(format!("rename {from} -> {to}"));
            if self.fail_rename || !self.has(from) || self.has(to) {
                return false;
            }
            self.keys.remove(from);
            self.keys.insert(to.to_owned());
            true
        }
    }

    #[test]
    fn component_live_test_hive_is_outside_production_settings() {
        let path = test_hive_path("isolated");
        assert_ne!(path, DEFAULT_SETTINGS_KEY);
        assert!(!path.starts_with(&format!("{DEFAULT_SETTINGS_KEY}\\")));
    }

    #[test]
    fn component_test_hive_removal_refuses_paths_outside_the_test_root() {
        assert!(!remove_test_hive(DEFAULT_SETTINGS_KEY));
        assert!(!remove_test_hive("Software\\RunDogTests"));
        assert!(!remove_test_hive("Software\\RunDogTests\\"));
        assert!(!remove_test_hive("Software\\RunDogTests\\\\x"));
        assert!(!remove_test_hive("Software\\RunDogTestsX\\x"));
    }

    #[test]
    fn component_legacy_settings_are_copied_then_renamed_into_place() {
        let mut keys = FakeKeys::with(&[LEGACY]);
        let outcome = migrate_settings_key_with(&mut keys, LEGACY, CURRENT);
        assert_eq!(
            outcome,
            SettingsKeyMigration::Migrated {
                legacy_removed: true
            }
        );
        assert!(keys.has(CURRENT));
        assert!(!keys.has(LEGACY));
        assert!(!keys.has(STAGING));
        let copy = keys.calls.iter().position(|call| call.starts_with("copy"));
        let rename = keys
            .calls
            .iter()
            .position(|call| call.starts_with("rename"));
        assert!(copy < rename, "copy must finish before the atomic rename");
        assert_eq!(
            keys.calls
                .iter()
                .filter(|call| call.starts_with("copy"))
                .count(),
            1
        );
        assert!(keys.calls.contains(&format!("copy {LEGACY} -> {STAGING}")));
    }

    #[test]
    fn component_existing_current_key_wins_over_legacy() {
        let mut keys = FakeKeys::with(&[LEGACY, CURRENT]);
        let outcome = migrate_settings_key_with(&mut keys, LEGACY, CURRENT);
        assert_eq!(
            outcome,
            SettingsKeyMigration::CurrentKept {
                legacy_removed: true
            }
        );
        assert!(keys.has(CURRENT));
        assert!(!keys.has(LEGACY));
        assert!(!keys.calls.iter().any(|call| call.starts_with("copy")));
    }

    #[test]
    fn component_without_legacy_key_nothing_moves_and_stale_staging_goes() {
        let mut keys = FakeKeys::with(&[STAGING]);
        assert_eq!(
            migrate_settings_key_with(&mut keys, LEGACY, CURRENT),
            SettingsKeyMigration::NothingToMigrate
        );
        assert!(!keys.has(STAGING));
        assert!(!keys.has(CURRENT));
    }

    #[test]
    fn component_interrupted_staging_is_discarded_before_copying_again() {
        let mut keys = FakeKeys::with(&[LEGACY, STAGING]);
        let outcome = migrate_settings_key_with(&mut keys, LEGACY, CURRENT);
        assert!(matches!(outcome, SettingsKeyMigration::Migrated { .. }));
        let delete = keys
            .calls
            .iter()
            .position(|call| call == &format!("delete {STAGING}"));
        let copy = keys.calls.iter().position(|call| call.starts_with("copy"));
        assert!(delete.is_some() && delete < copy);
    }

    #[test]
    fn component_failed_copy_or_rename_keeps_legacy_and_reports_failure() {
        for (fail_copy, fail_rename) in [(true, false), (false, true)] {
            let mut keys = FakeKeys::with(&[LEGACY]);
            keys.fail_copy = fail_copy;
            keys.fail_rename = fail_rename;
            assert_eq!(
                migrate_settings_key_with(&mut keys, LEGACY, CURRENT),
                SettingsKeyMigration::Failed
            );
            assert!(keys.has(LEGACY), "legacy settings must survive a failure");
            assert!(!keys.has(CURRENT));
            assert!(!keys.has(STAGING), "a failed attempt leaves no staging key");
        }
    }

    #[test]
    fn component_undeletable_staging_fails_instead_of_merging_into_it() {
        let mut keys = FakeKeys::with(&[LEGACY, STAGING]);
        keys.undeletable.insert(STAGING.to_owned());
        assert_eq!(
            migrate_settings_key_with(&mut keys, LEGACY, CURRENT),
            SettingsKeyMigration::Failed
        );
        assert!(!keys.calls.iter().any(|call| call.starts_with("copy")));
        assert!(keys.has(LEGACY));
    }

    #[test]
    fn component_undeletable_legacy_after_rename_is_still_migrated() {
        let mut keys = FakeKeys::with(&[LEGACY]);
        keys.undeletable.insert(LEGACY.to_owned());
        let outcome = migrate_settings_key_with(&mut keys, LEGACY, CURRENT);
        assert_eq!(
            outcome,
            SettingsKeyMigration::Migrated {
                legacy_removed: false
            }
        );
        assert!(!outcome.legacy_removed());
        assert!(keys.has(CURRENT));
    }

    #[test]
    fn component_failed_migration_keeps_the_legacy_key_for_this_session() {
        apply_session_settings_key(SettingsKeyMigration::Failed, LEGACY);
        assert_eq!(production_settings_key(), LEGACY);
        assert!(
            is_production_settings_key(LEGACY),
            "the session key must be protected like the default key"
        );
        apply_session_settings_key(
            SettingsKeyMigration::Migrated {
                legacy_removed: true,
            },
            LEGACY,
        );
        assert_eq!(production_settings_key(), DEFAULT_SETTINGS_KEY);
        set_session_settings_key(None);
    }

    #[test]
    fn component_utf16_encoder_is_nul_terminated_and_preserves_non_ascii() {
        let encoded = wide("RunDog 犬");
        assert_eq!(encoded.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&encoded[..encoded.len() - 1]).ok(),
            Some("RunDog 犬".to_owned())
        );
    }
}
