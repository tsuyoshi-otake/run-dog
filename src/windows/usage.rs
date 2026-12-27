//! Incremental Claude Code / Codex CLI usage collector.
//!
//! Designed so antivirus realtime scanners barely see it:
//! - never spawns `claude` / `codex` / Node
//! - never spawns `claude` / `codex` / Node
//! - OAuth refresh rewrites `.credentials.json` only via `ReplaceFileW` after a
//!   reparse-point-safe open; it never follows credential symlinks
//! - metadata and bounded identity probes precede incremental reads
//! - read only newly appended JSONL bytes, incomplete trailing lines left unread
//! - directory listings cached until the directory mtime moves
//! - work is budgeted per timer tick so the tray message loop stays idle

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    hash::{Hash, Hasher},
    io::{Read, Seek, SeekFrom},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, HWND, INVALID_HANDLE_VALUE,
        SYSTEMTIME,
    },
    Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, GetFileInformationByHandle, ReadFile, ReplaceFileW,
        WriteFile, BY_HANDLE_FILE_INFORMATION, CREATE_NEW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        REPLACEFILE_WRITE_THROUGH,
    },
    System::Time::{
        FileTimeToSystemTime, GetDynamicTimeZoneInformation, GetTimeZoneInformation,
        SystemTimeToTzSpecificLocalTime, SystemTimeToTzSpecificLocalTimeEx,
        DYNAMIC_TIME_ZONE_INFORMATION, TIME_ZONE_INFORMATION,
    },
    UI::WindowsAndMessaging::PostMessageW,
};

use crate::core::{
    cancel_fetch, claude_anonymous_dedupe_digest, claude_dedupe_digest, claude_pricing_model,
    codex_dedupe_digest, cost_nanos, fetch_result_code, finish_fetch, is_long_context_request,
    local_ymd, parse_rfc3339_ms, persist_result_code, persist_result_detail, rebuild_reason_code,
    record_spawn_failure, reject_late_result, should_start_fetch, start_fetch,
    windows_tz_bias_minutes, ymd_iso, ymd_key, CheckpointSource, ClaudePendingUsage,
    CodexTokenTotals, CountedRequests, CountedShare, CursorKind, CursorRebuildReason,
    DiagnosticEvent, DiagnosticKind, DiagnosticRing, DiagnosticSnapshot, FetchErrorKind,
    FetchOutcome, FileCheckpointKey, FileDayContrib, FileDedupeWindow, LimitWindow, LoadStatus,
    PersistStatus, ProviderFetchKind, ProviderFetchState, ProviderUsage, RebuildState,
    RescanReason, RestoreResult, StartupMode, TokenUsage, UsageCursor, UsageDedupeKey,
    UsageSnapshot, UsageState, PENDING_RETENTION_MS, PRICING_REVISION, SEEN_CAP_CODEX,
    USAGE_STATE_SCHEMA_VERSION,
};

#[cfg(test)]
use crate::core::UsageCheckpoint;

use super::otak_snapshot::{
    read_usage_snapshot, OtakSnapshot, ProviderSnapshot, SnapshotRejection,
};
use super::usage_store::FileUsageStore;

pub const USAGE_TIMER_ID: usize = 4;
pub use super::messages::USAGE_READY_MESSAGE;
/// One-shot delay before the first JSONL ingest after the tray starts.
pub const USAGE_FIRST_INTERVAL_MS: u32 = 8_000;
/// Steady-state JSONL discover / read / ingest interval.
pub const USAGE_IDLE_INTERVAL_MS: u32 = 60_000;
/// Discovery and registration work keeps the steady-state polling floor.
pub const USAGE_CONTINUE_INTERVAL_MS: u32 = USAGE_IDLE_INTERVAL_MS;
/// Historical catch-up, and any known unread bytes left after a tick (#106),
/// advance bounded local JSONL work without waiting a minute for each batch.
/// Network fetch, hot-file restat and failed-path retries have independent
/// wall-clock cooldowns below, so this cadence never polls a caught-up file
/// or spends a retry attempt faster.
pub const USAGE_CATCH_UP_INTERVAL_MS: u32 = 50;
const CATCH_UP_CHECKPOINT_INTERVAL_MS: u64 = 5_000;

const MAX_FILES_PER_TICK: usize = 3;
const MAX_STAT_PER_TICK: usize = 12;
/// Metadata-only retirement, independent of the bounded JSONL read budget.
const MAX_RETIRE_PER_TICK: usize = 4;
const MAX_BYTES_PER_TICK: u64 = 96 * 1_024;
const TODAY_RECOVERY_TICKS: u8 = 16;
const TODAY_RECOVERY_BYTES_PER_TICK: u64 = 16 * 1_024 * 1_024;
const MAX_DIRS_PER_TICK: usize = 6;
const CATCH_UP_FILES_PER_TICK: usize = 12;
const CATCH_UP_BYTES_PER_TICK: u64 = 512 * 1_024;
const CATCH_UP_DIRS_PER_TICK: usize = 24;
/// Known unread bytes above this are shown as "scanning": the month total is
/// visibly incomplete. Smaller remainders (a normal minute of appends) drain
/// in a few catch-up ticks, and flagging them would make the flyout flicker.
const SCANNING_BACKLOG_BYTES: u64 = 16 * 1_024 * 1_024;
/// Assistant / token_count records are small. Larger lines are skipped so a
/// single 300KiB+ user blob cannot stall the jsonl cursor.
const MAX_PARSE_LINE: usize = 256 * 1_024;
const MAX_SKIP_PER_READ: u64 = 512 * 1_024;
const CODEX_LIMITS_TAIL: u64 = 256 * 1_024;
const CODEX_LIMITS_FILES: usize = 5;
const CLAUDE_LIMITS_PERIOD_MS: u64 = 5 * 60 * 1_000;
const CODEX_LIMITS_PERIOD_MS: u64 = 60 * 1_000;
/// Hot files are restatted at most this often. Kept ≥ idle so even an
/// early caller cannot read tokens more than once a minute.
const STAT_COOLDOWN_MS: u64 = USAGE_IDLE_INTERVAL_MS as u64;
/// Known files that are not hot are still restatted this often. Cached
/// mtime/size must not freeze a cursor forever.
const COLD_RESTAT_MS: u64 = 10 * 60 * 1_000;
const HOT_AGE_MS: u64 = 48 * 60 * 60 * 1_000;
const REDISCOVER_MS: u64 = USAGE_IDLE_INTERVAL_MS as u64;
/// Codex keeps a session in the day directory of its start date and appends
/// there for as long as it is resumed, so neither that directory's mtime nor
/// its month's says the session is active. Only a walk that looks at the
/// files finds one that has no cursor. It runs when discovery starts with no
/// cursors to rely on (process start, month rescan) and then at most this
/// often, so a session resumed after its cursor retired is counted again.
const CODEX_HISTORY_WALK_MS: u64 = 60 * 60 * 1_000;
/// An unreadable registration/probe gets a small number of retry turns.
/// Once exhausted, the path has an explicit terminal outcome for the
/// current catch-up; it is revisited only after the cooldown below.
const MAX_PATH_RETRIES: u8 = 3;
/// The first retry of a failed path waits this long, doubling per further
/// failure. The retry budget exists to ride out a transient antivirus or share
/// race, so it must span wall-clock time rather than ticks: the 50 ms catch-up
/// cadence (#106) would otherwise spend every attempt within a fraction of a
/// second and park a fresh session for the whole terminal cooldown.
const PATH_RETRY_MS: u64 = 1_000;
const TERMINAL_PATH_RETRY_MS: u64 = 10 * 60 * 1_000;
const MAX_HEADER_VALUE_BYTES: usize = 8 * 1_024;
const MAX_CREDENTIAL_FILE_BYTES: usize = 256 * 1_024;
const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const HTTP_UNAUTHORIZED: u32 = 401;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsageTick {
    Idle,
    MoreWork,
}

struct FileCursor {
    active_month: u32,
    size: u64,
    mtime_ms: u64,
    offset: u64,
    /// Transient read head within an oversized record; never checkpointed.
    discard_offset: Option<u64>,
    last_stat_ms: u64,
    last_model: Option<String>,
    dedupe: FileDedupeWindow,
    last_prefix: Option<u64>,
    last_file_id: Option<FileId>,
    waiting_incomplete: bool,
    kind: SourceKind,
    /// Per-day cost and token shares this file contributed to the aggregate.
    /// A rebuild subtracts this contribution before replaying the file, so a
    /// rewritten transcript replaces its share instead of billing retained
    /// events again when the dedupe window cannot span the replay.
    contrib_days: HashMap<u32, FileDayContrib>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum SourceKind {
    Claude,
    Codex,
}

struct DirListing {
    mtime_ms: u64,
    dirs: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug)]
struct PathRetryState {
    attempts: u8,
    terminal: bool,
    retry_after_ms: u64,
}

#[derive(Clone, Copy)]
struct DayWindow {
    time_zone: DYNAMIC_TIME_ZONE_INFORMATION,
    #[cfg(test)]
    bias_minutes: i32,
    today: u32,
    month_start: u32,
}

impl DayWindow {
    fn local_date(self, unix_ms: u64) -> (i32, u8, u8) {
        local_date_in_zone(unix_ms, &self.time_zone).unwrap_or_else(|| local_ymd(unix_ms, 0))
    }

    fn day(self, unix_ms: u64) -> u32 {
        let (year, month, day) = self.local_date(unix_ms);
        ymd_key(year, month, day)
    }

    fn contains_month_day(self, day: u32) -> bool {
        let year = (self.month_start / 10_000) as i32;
        let month = ((self.month_start / 100) % 100) as u8;
        let next = if month == 12 {
            ymd_key(year + 1, 1, 1)
        } else {
            ymd_key(year, month + 1, 1)
        };
        (self.month_start..next).contains(&day)
    }
}

pub struct UsageCollector {
    claude_dir: PathBuf,
    codex_home: PathBuf,
    files: HashMap<PathBuf, FileCursor>,
    dirs: HashMap<PathBuf, DirListing>,
    discover: VecDeque<PathBuf>,
    registrations: VecDeque<(PathBuf, bool)>,
    registration_today_count: usize,
    registration_recent_count: usize,
    registration_paths: HashSet<PathBuf>,
    path_retries: HashMap<PathBuf, PathRetryState>,
    file_work_remaining: usize,
    #[cfg(test)]
    fail_file_id: bool,
    #[cfg(test)]
    fail_file_id_path: Option<PathBuf>,
    pending: VecDeque<PathBuf>,
    /// Unread bytes of pending files that are readable now (not waiting out a
    /// failed attempt) after the last tick. Non-zero
    /// keeps catch-up budgets and cadence until every known file is read to
    /// its end; a long-lived session can grow faster than one steady read a
    /// minute (#106).
    backlog_bytes: u64,
    next_hot_provider: SourceKind,
    today_recovery_ticks: u8,
    snapshot: UsageSnapshot,
    month_key: u32,
    day_key: u32,
    last_collected_ms: u64,
    file_checkpoint: HashMap<FileCheckpointKey, UsageCursor>,
    /// Covers the dedupe windows of all Claude cursors, live or stored.
    counted_requests: CountedRequests,
    retirement: VecDeque<(PathBuf, SourceKind)>,
    retired_paths: HashSet<PathBuf>,
    last_discover_ms: u64,
    /// 0 until the first Codex history walk of this discovery run.
    last_history_walk_ms: u64,
    last_codex_limits_ms: u64,
    catch_up: bool,
    deferred: VecDeque<PathBuf>,
    read_buf: Vec<u8>,
    codex_from_remote: bool,
    claude_fetch: ProviderRemoteSlot,
    codex_fetch: ProviderRemoteSlot,
    diagnostics: DiagnosticRing,
    startup_mode: StartupMode,
    dirs_enumerated: u64,
    files_stated: u64,
    files_opened: u64,
    usage_parse_bytes: u64,
    integrity_probe_bytes: u64,
    limits_tail_bytes: u64,
    cursor_reset_count: u64,
    cancelled: bool,
    checkpoint_dirty: bool,
    otak_cache_floor: Option<OtakSnapshot>,
    otak_cache_status: CacheSnapshotStatus,
    last_otak_cache_attempt_ms: u64,
    last_checkpoint_attempt_ms: u64,
    persist_checkpoint: bool,
    month_rescan_notify: bool,
    store: Option<FileUsageStore>,
    last_rebuild_reason: Option<CursorRebuildReason>,
}

/// Inputs used to explain the exact usage snapshot sent to the tray.
/// The cached floor is kept separate from local JSONL accounting.
pub(super) struct UsageDiagnosticSource {
    pub local: UsageSnapshot,
    pub cache_floor: Option<OtakSnapshot>,
    pub cache_snapshot: CacheSnapshotStatus,
    pub day: u32,
    pub month: u32,
    pub last_collected_ms: u64,
    pub pending_files: usize,
    /// Known unread bytes left after the last tick (#106).
    pub unread_bytes: u64,
}

/// Outcome of the latest otak-usage snapshot read. Diagnostics only: the
/// floor itself stays whatever was last accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CacheSnapshotStatus {
    /// No read attempted yet, or this collector does not use the production
    /// store.
    Unchecked,
    /// The read replaced the floor with a newer snapshot.
    Accepted,
    /// The read succeeded but was no newer than the floor held.
    Unchanged,
    /// The read failed; the previous floor, if any, is kept.
    Rejected(SnapshotRejection),
}

impl CacheSnapshotStatus {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Unchecked => "unchecked",
            Self::Accepted => "accepted",
            Self::Unchanged => "unchanged",
            Self::Rejected(_) => "rejected",
        }
    }

    pub(super) fn reason(self) -> Option<&'static str> {
        match self {
            Self::Rejected(reason) => Some(reason.as_str()),
            _ => None,
        }
    }
}

struct SlotOutcome {
    generation: u64,
    usage: Option<ProviderUsage>,
    error: Option<FetchErrorKind>,
    observed_at_ms: u64,
}

struct ProviderRemoteSlot {
    in_flight: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    latest: Arc<Mutex<Option<SlotOutcome>>>,
    state: ProviderFetchState,
}

impl ProviderRemoteSlot {
    fn new() -> Self {
        Self {
            in_flight: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            latest: Arc::new(Mutex::new(None)),
            state: ProviderFetchState::default(),
        }
    }

    fn take(&mut self) -> Option<SlotOutcome> {
        self.latest.lock().ok().and_then(|mut guard| guard.take())
    }

    fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        cancel_fetch(&mut self.state);
        self.generation
            .store(self.state.request_generation, Ordering::SeqCst);
    }
}

fn apply_cache_floor(usage: &mut ProviderUsage, floor: ProviderSnapshot) {
    usage.add_month_nanos(
        floor
            .month_cost_nanos
            .saturating_sub(usage.month_cost_nanos),
    );
    usage.add_today_nanos(
        floor
            .today_cost_nanos
            .saturating_sub(usage.today_cost_nanos),
    );
    usage.month_input_tokens = usage.month_input_tokens.max(floor.month_input_tokens);
    usage.month_output_tokens = usage.month_output_tokens.max(floor.month_output_tokens);
}

impl UsageCollector {
    #[must_use]
    pub fn new() -> Self {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_default();
        let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let codex_home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        Self::with_dirs(claude_dir, codex_home, true)
    }

    #[must_use]
    fn with_dirs(claude_dir: PathBuf, codex_home: PathBuf, persist_checkpoint: bool) -> Self {
        let store = persist_checkpoint
            .then(|| FileUsageStore::production(&claude_dir, &codex_home))
            .flatten();
        Self::with_dirs_and_store(claude_dir, codex_home, store)
    }

    #[must_use]
    fn with_dirs_and_store(
        claude_dir: PathBuf,
        codex_home: PathBuf,
        store: Option<FileUsageStore>,
    ) -> Self {
        let store = store.map(|store| store.with_provider_roots(&claude_dir, &codex_home));
        let persist_checkpoint = store.is_some();
        let mut collector = Self {
            claude_dir,
            codex_home,
            files: HashMap::new(),
            dirs: HashMap::new(),
            discover: VecDeque::new(),
            registrations: VecDeque::new(),
            registration_today_count: 0,
            registration_recent_count: 0,
            registration_paths: HashSet::new(),
            path_retries: HashMap::new(),
            file_work_remaining: CATCH_UP_FILES_PER_TICK,
            #[cfg(test)]
            fail_file_id: false,
            #[cfg(test)]
            fail_file_id_path: None,
            pending: VecDeque::new(),
            backlog_bytes: 0,
            next_hot_provider: SourceKind::Codex,
            today_recovery_ticks: 0,
            snapshot: UsageSnapshot::default(),
            month_key: 0,
            day_key: 0,
            last_collected_ms: 0,
            file_checkpoint: HashMap::new(),
            counted_requests: CountedRequests::default(),
            retirement: VecDeque::new(),
            retired_paths: HashSet::new(),
            last_discover_ms: 0,
            last_history_walk_ms: 0,
            last_codex_limits_ms: 0,
            catch_up: true,
            deferred: VecDeque::new(),
            read_buf: Vec::new(),
            codex_from_remote: false,
            claude_fetch: ProviderRemoteSlot::new(),
            codex_fetch: ProviderRemoteSlot::new(),
            diagnostics: DiagnosticRing::new(),
            startup_mode: StartupMode::Test,
            dirs_enumerated: 0,
            files_stated: 0,
            files_opened: 0,
            usage_parse_bytes: 0,
            integrity_probe_bytes: 0,
            limits_tail_bytes: 0,
            cursor_reset_count: 0,
            cancelled: false,
            checkpoint_dirty: false,
            otak_cache_floor: None,
            otak_cache_status: CacheSnapshotStatus::Unchecked,
            last_otak_cache_attempt_ms: 0,
            last_checkpoint_attempt_ms: 0,
            persist_checkpoint,
            month_rescan_notify: false,
            store,
            last_rebuild_reason: None,
        };
        collector.startup_mode = if persist_checkpoint && collector.store_is_production() {
            StartupMode::Production
        } else {
            StartupMode::Test
        };
        collector.record_diag(
            DiagnosticKind::StartupMode,
            collector.startup_mode as u64,
            0,
        );
        collector.record_diag(
            DiagnosticKind::CheckpointSchema,
            u64::from(USAGE_STATE_SCHEMA_VERSION),
            0,
        );
        collector.record_diag(DiagnosticKind::ClaudeFetch, 0, 0);
        collector.record_diag(DiagnosticKind::CodexFetch, 0, 0);
        collector.record_diag(DiagnosticKind::RescanReason, RescanReason::None as u64, 0);
        if persist_checkpoint {
            collector.restore_checkpoint(day_window(unix_now_ms()));
        } else {
            collector.record_diag(
                DiagnosticKind::RestoreResult,
                RestoreResult::Missing as u64,
                0,
            );
            collector.record_diag(
                DiagnosticKind::CheckpointSource,
                CheckpointSource::Missing as u64,
                0,
            );
        }
        collector
    }

    pub fn flush_checkpoint(&mut self) {
        if !self.persist_checkpoint {
            return;
        }
        let window = day_window(unix_now_ms());
        self.persist_checkpoint_if_needed(window);
    }

    #[must_use]
    pub fn snapshot(&self) -> UsageSnapshot {
        let mut snapshot = UsageSnapshot {
            month_scan_in_progress: self.catch_up || self.backlog_bytes >= SCANNING_BACKLOG_BYTES,
            ..self.snapshot
        };
        if let Some(cache) = self.otak_cache_floor {
            if let Some(claude) = cache.claude {
                apply_cache_floor(&mut snapshot.claude, claude);
            }
            if let Some(codex) = cache.codex {
                apply_cache_floor(&mut snapshot.codex, codex);
            }
        }
        snapshot
    }

    #[must_use]
    pub(super) fn diagnostic_source(&self) -> UsageDiagnosticSource {
        UsageDiagnosticSource {
            local: self.snapshot,
            cache_floor: self.otak_cache_floor,
            cache_snapshot: self.otak_cache_status,
            day: self.day_key,
            month: self.month_key,
            last_collected_ms: self.last_collected_ms,
            pending_files: self.pending.len() + self.registrations.len(),
            unread_bytes: self.backlog_bytes,
        }
    }

    /// True while bounded local reads should run at the catch-up cadence:
    /// the month scan itself, or known unread bytes left by the last tick.
    #[must_use]
    pub fn catching_up(&self) -> bool {
        self.catch_up || self.backlog_bytes > 0
    }

    #[must_use]
    pub fn take_month_rescan_finished(&mut self) -> bool {
        if self.month_rescan_notify && !self.catch_up {
            self.month_rescan_notify = false;
            return true;
        }
        false
    }

    pub fn take_claude_limits(&mut self) -> bool {
        let now_ms = unix_now_ms();
        let claude = self.claude_fetch.take();
        let codex = self.codex_fetch.take();
        let mut changed = false;
        if let Some(outcome) = claude {
            changed |= self.apply_remote_outcome(ProviderFetchKind::Claude, outcome, now_ms);
        }
        if let Some(outcome) = codex {
            changed |= self.apply_remote_outcome(ProviderFetchKind::Codex, outcome, now_ms);
        }
        changed
    }

    /// Reject in-flight results after shutdown. Generation/cancel is the
    /// contract; dropping the worker thread is not.
    pub fn cancel_remote_fetches(&mut self) {
        self.cancelled = true;
        self.claude_fetch.cancel();
        self.codex_fetch.cancel();
        self.record_diag(
            DiagnosticKind::ClaudeFetch,
            u64::from(FetchErrorKind::Cancelled.as_u32()),
            0,
        );
        self.record_diag(
            DiagnosticKind::CodexFetch,
            u64::from(FetchErrorKind::Cancelled.as_u32()),
            0,
        );
    }

    #[must_use]
    pub fn diagnostics(&self) -> DiagnosticSnapshot {
        let mut snapshot = DiagnosticSnapshot::from_ring(&self.diagnostics);
        snapshot.startup_mode = self.startup_mode as u64;
        snapshot.known_files = self.files.len() as u64;
        snapshot.dirs_enumerated = self.dirs_enumerated;
        snapshot.files_stated = self.files_stated;
        snapshot.files_opened = self.files_opened;
        snapshot.usage_parse_bytes = self.usage_parse_bytes;
        snapshot.integrity_probe_bytes = self.integrity_probe_bytes;
        snapshot.limits_tail_bytes = self.limits_tail_bytes;
        snapshot.cursor_reset_count = self.cursor_reset_count;
        if let Some(reason) = self.last_rebuild_reason {
            snapshot.cursor_reset_reason = rebuild_reason_code(reason);
        }
        snapshot.catch_up = u64::from(self.catch_up);
        snapshot.rebuild_state = if self.month_rescan_notify {
            RebuildState::Rescan as u64
        } else if self.catch_up {
            RebuildState::CatchUp as u64
        } else {
            RebuildState::Idle as u64
        };
        snapshot.pending_files = (self.pending.len() + self.registrations.len()) as u64;
        snapshot.oldest_pending_age_ms = oldest_pending_age_ms(&self.pending, &self.files);
        snapshot.retained_dirs = self.dirs.len() as u64;
        snapshot.queued_discover_dirs = self.discover.len() as u64;
        snapshot.queued_pending_files = self.pending.len() as u64;
        snapshot.queued_registrations = self.registrations.len() as u64;
        snapshot.queued_deferred_files = self.deferred.len() as u64;
        snapshot.queued_retirements = self.retirement.len() as u64;
        snapshot.deduped_registration_paths = self.registration_paths.len() as u64;
        snapshot.deduped_retired_paths = self.retired_paths.len() as u64;
        snapshot.tracked_path_retries = self.path_retries.len() as u64;
        snapshot.stored_file_checkpoints = self.file_checkpoint.len() as u64;
        snapshot.claude_fetch_in_flight =
            u64::from(self.claude_fetch.in_flight.load(Ordering::SeqCst));
        snapshot.codex_fetch_in_flight =
            u64::from(self.codex_fetch.in_flight.load(Ordering::SeqCst));
        snapshot.claude_fetch = fetch_result_code(
            self.claude_fetch.state.last_error,
            self.claude_fetch.state.freshness,
        );
        snapshot.codex_fetch = fetch_result_code(
            self.codex_fetch.state.last_error,
            self.codex_fetch.state.freshness,
        );
        snapshot
    }

    #[must_use]
    pub fn tick(&mut self, hwnd: HWND) -> UsageTick {
        self.tick_at(hwnd, unix_now_ms())
    }

    fn tick_at(&mut self, hwnd: HWND, now_ms: u64) -> UsageTick {
        let window = day_window(now_ms);
        self.file_work_remaining = self.file_budget();
        self.reset_if_month_changed(window);
        self.reset_if_day_changed(window);
        self.retire_obsolete_paths(window);
        let _ = self.take_claude_limits();

        if self.last_discover_ms == 0
            || (!self.catch_up && now_ms.saturating_sub(self.last_discover_ms) >= REDISCOVER_MS)
        {
            self.queue_hot_roots(now_ms);
            self.last_discover_ms = now_ms;
        }

        let mut dirs = 0;
        let dir_budget = self.dir_budget();
        while dirs < dir_budget {
            let Some(dir) = self.discover.pop_front() else {
                break;
            };
            self.discover_dir(&dir, window, now_ms);
            dirs += 1;
        }
        self.process_registrations(window, now_ms);
        if self.catch_up {
            self.prioritize_newest_pending();
        }

        let (opens, unread_remaining, readable_bytes) = self.scan_pending_and_hot(window, now_ms);
        self.backlog_bytes = readable_bytes;
        if !self.codex_from_remote {
            let has_codex = self
                .files
                .values()
                .any(|cursor| cursor.kind == SourceKind::Codex);
            if has_codex
                && (self.snapshot.codex.primary.is_none()
                    || now_ms.saturating_sub(self.last_codex_limits_ms) >= CODEX_LIMITS_PERIOD_MS)
            {
                self.apply_codex_limits(now_ms);
                self.last_codex_limits_ms = now_ms;
            }
        }
        self.maybe_fetch_remote_limits(hwnd, now_ms);
        self.record_tick_gauges();

        if self.catch_up
            && self.discover.is_empty()
            && self.registrations.is_empty()
            && !unread_remaining
        {
            self.finish_catch_up(window);
        }

        // Keep the extension's complete month as a display floor. The local
        // aggregate and cursors remain independent, so rediscovered files
        // cannot count an already cached record twice.
        if self.last_otak_cache_attempt_ms == 0
            || now_ms.saturating_sub(self.last_otak_cache_attempt_ms) >= 60_000
        {
            self.last_otak_cache_attempt_ms = now_ms;
            self.try_reconcile_otak_cache(window);
        }

        let tick = if self.discover.is_empty()
            && self.registrations.is_empty()
            && !unread_remaining
            && opens < self.file_budget()
        {
            self.release_scratch();
            UsageTick::Idle
        } else {
            UsageTick::MoreWork
        };
        // Keep crash recovery while avoiding one full-state rewrite per
        // bounded catch-up batch. A failed save is retried after the same
        // interval; shutdown and catch-up completion always flush directly.
        if self.checkpoint_dirty
            && (!self.catching_up()
                || self.startup_mode != StartupMode::Production
                || self.last_checkpoint_attempt_ms == 0
                || now_ms.saturating_sub(self.last_checkpoint_attempt_ms)
                    >= CATCH_UP_CHECKPOINT_INTERVAL_MS)
        {
            self.last_checkpoint_attempt_ms = now_ms;
            self.persist_checkpoint_if_needed(window);
        }
        self.today_recovery_ticks = self.today_recovery_ticks.saturating_sub(1);
        tick
    }

    fn restore_checkpoint(&mut self, window: DayWindow) {
        self.record_diag(
            DiagnosticKind::CheckpointSchema,
            u64::from(USAGE_STATE_SCHEMA_VERSION),
            0,
        );
        if let Some(store) = self.store.as_ref() {
            if store.refuses_provider_roots(&self.claude_dir, &self.codex_home) {
                self.store = None;
                self.persist_checkpoint = false;
                self.record_diag(
                    DiagnosticKind::RestoreResult,
                    RestoreResult::Refused as u64,
                    0,
                );
                self.record_diag(
                    DiagnosticKind::CheckpointSource,
                    CheckpointSource::Missing as u64,
                    0,
                );
                return;
            }
            match store.load() {
                LoadStatus::Loaded(state) => {
                    let bytes = state.encode().len() as u64;
                    self.record_diag(
                        DiagnosticKind::CheckpointSource,
                        CheckpointSource::FileStore as u64,
                        0,
                    );
                    self.record_diag(
                        DiagnosticKind::RestoreResult,
                        RestoreResult::Loaded as u64,
                        0,
                    );
                    self.record_diag(DiagnosticKind::CheckpointBytes, bytes, 0);
                    self.apply_state(window, state);
                    return;
                }
                LoadStatus::RecoveredPrior { state, .. } => {
                    let bytes = state.encode().len() as u64;
                    self.record_diag(
                        DiagnosticKind::CheckpointSource,
                        CheckpointSource::RecoveredPrior as u64,
                        0,
                    );
                    self.record_diag(
                        DiagnosticKind::RestoreResult,
                        RestoreResult::Recovered as u64,
                        0,
                    );
                    self.record_diag(DiagnosticKind::CheckpointBytes, bytes, 0);
                    self.apply_state(window, state);
                    return;
                }
                LoadStatus::Missing => {}
            }
        }
        if !self.store_is_production() {
            self.record_diag(
                DiagnosticKind::RestoreResult,
                RestoreResult::Missing as u64,
                0,
            );
            self.record_diag(
                DiagnosticKind::CheckpointSource,
                CheckpointSource::Missing as u64,
                0,
            );
            return;
        }
        let Some(checkpoint) = super::registry::load_usage_checkpoint() else {
            self.record_diag(
                DiagnosticKind::RestoreResult,
                RestoreResult::Missing as u64,
                0,
            );
            self.record_diag(
                DiagnosticKind::CheckpointSource,
                CheckpointSource::Missing as u64,
                0,
            );
            return;
        };
        let migrated = UsageState::from_registry_checkpoint(&checkpoint, 0);
        self.record_diag(
            DiagnosticKind::CheckpointSource,
            CheckpointSource::Registry as u64,
            0,
        );
        self.record_diag(
            DiagnosticKind::RestoreResult,
            RestoreResult::Loaded as u64,
            0,
        );
        self.record_diag(
            DiagnosticKind::CheckpointBytes,
            migrated.encode().len() as u64,
            0,
        );
        self.apply_state(window, migrated);
        self.checkpoint_dirty = true;
        self.persist_checkpoint_if_needed(window);
    }

    fn store_is_production(&self) -> bool {
        match (self.store.as_ref(), FileUsageStore::production_root()) {
            (Some(store), Some(production)) => store.root() == production,
            _ => false,
        }
    }

    #[cfg(test)]
    fn apply_checkpoint(&mut self, window: DayWindow, checkpoint: UsageCheckpoint) {
        self.apply_state(window, UsageState::from_registry_checkpoint(&checkpoint, 0));
    }

    fn apply_state(&mut self, window: DayWindow, state: UsageState) {
        let legacy_identity = state.schema_version < 3
            && state
                .cursors
                .iter()
                .any(|cursor| cursor.offset > 0 && cursor.file_id.is_none());
        if legacy_identity {
            // Legacy checkpoints cannot distinguish replacement from append.
            // Reset aggregate and cursors together to avoid double counting.
            self.record_diag(
                DiagnosticKind::RestoreResult,
                RestoreResult::Rebuilding as u64,
                0,
            );
            self.record_diag(
                DiagnosticKind::RescanReason,
                RescanReason::LegacyIdentity as u64,
                0,
            );
            self.begin_month_rescan(window, unix_now_ms());
            return;
        }
        if state.schema_version < USAGE_STATE_SCHEMA_VERSION {
            // Schemas before 7 lack per-file contributions, and schema 7 counted
            // a Claude request once per transcript that contains it (#131).
            // Rebuild once instead of restoring totals with copies in them.
            self.record_diag(
                DiagnosticKind::RestoreResult,
                RestoreResult::Rebuilding as u64,
                0,
            );
            self.record_diag(
                DiagnosticKind::RescanReason,
                RescanReason::UsageAccountingSchema as u64,
                0,
            );
            self.rescan_keeping_deleted_logs(window, state.cursors);
            return;
        }
        if state.pricing_revision != PRICING_REVISION {
            // The restored totals and per-file contributions are nanodollars
            // priced by another table. Restoring them would keep the old rates
            // for the rest of the month, so replay the month at current rates.
            self.record_diag(
                DiagnosticKind::RestoreResult,
                RestoreResult::Rebuilding as u64,
                0,
            );
            self.record_diag(
                DiagnosticKind::RescanReason,
                RescanReason::PricingRevision as u64,
                0,
            );
            self.rescan_keeping_deleted_logs(window, state.cursors);
            return;
        }
        self.snapshot = state.aggregate.snapshot;
        // A marker means an older release may have mixed cached dollars into
        // the local aggregate. Its cursors cannot recover the local-only sum.
        if state.aggregate.codex_cache_reconciled_month == Some(window.month_start) {
            // Older releases added cached history into the local aggregate.
            // Rebuild the local-only value before using an independent floor.
            self.record_diag(
                DiagnosticKind::RescanReason,
                RescanReason::UsageAccountingSchema as u64,
                0,
            );
            self.begin_month_rescan(window, unix_now_ms());
            return;
        }
        self.checkpoint_dirty = false;
        self.snapshot.month_scan_in_progress = !state.aggregate.catch_up_done;
        if state.aggregate.month_start != window.month_start {
            self.snapshot.claude.clear_month_cost();
            self.snapshot.claude.month_input_tokens = 0;
            self.snapshot.claude.month_output_tokens = 0;
            self.snapshot.codex.clear_month_cost();
            self.snapshot.codex.month_input_tokens = 0;
            self.snapshot.codex.month_output_tokens = 0;
        }
        if state.aggregate.today != window.today {
            self.snapshot.claude.clear_today_cost();
            self.snapshot.codex.clear_today_cost();
        }
        self.last_collected_ms = state.aggregate.last_collected_ms;
        if state.aggregate.today == window.today
            && state.aggregate.last_collected_ms > 0
            && window.day(state.aggregate.last_collected_ms) < window.today
        {
            self.today_recovery_ticks = TODAY_RECOVERY_TICKS;
        }
        self.month_key = window.month_start;
        self.day_key = window.today;
        self.file_checkpoint = HashMap::with_capacity(state.cursors.len());
        for mut cursor in state.cursors {
            cursor
                .active_month
                .get_or_insert(state.aggregate.month_start);
            self.restore_stored_cursor(cursor);
        }
        self.catch_up = !state.aggregate.catch_up_done;
        self.last_discover_ms = 0;
        self.queue_retirement();
    }

    fn restore_stored_cursor(&mut self, cursor: UsageCursor) {
        let key = match cursor.kind {
            CursorKind::Claude => {
                for key in &cursor.seen_keys {
                    self.counted_requests.record(*key, None);
                }
                for event in &cursor.claude_pending {
                    let share = counted_share(event.day, &event.model, event.usage);
                    self.counted_requests.record(event.key, Some(share));
                }
                FileCheckpointKey::Claude(cursor.logical_id.clone())
            }
            CursorKind::Codex => FileCheckpointKey::Codex(cursor.logical_id.clone()),
        };
        self.file_checkpoint.insert(key, cursor);
    }

    /// Replays this month from the logs on disk, for a change in how events are
    /// counted or priced. A log deleted since cannot be replayed, so its stored
    /// share stays, at the rates it was counted at (#131).
    fn rescan_keeping_deleted_logs(&mut self, window: DayWindow, cursors: Vec<UsageCursor>) {
        self.begin_month_rescan(window, unix_now_ms());
        for mut cursor in cursors {
            cursor
                .contrib_days
                .retain(|(day, _)| window.contains_month_day(*day));
            if cursor.contrib_days.is_empty() {
                continue;
            }
            let (key, target) = match cursor.kind {
                CursorKind::Claude => (
                    FileCheckpointKey::Claude(cursor.logical_id.clone()),
                    &mut self.snapshot.claude,
                ),
                CursorKind::Codex => (
                    FileCheckpointKey::Codex(cursor.logical_id.clone()),
                    &mut self.snapshot.codex,
                ),
            };
            let path = checkpoint_disk_path(&self.claude_dir, &self.codex_home, &key);
            // Any other error can be temporary: that log is read again later.
            let deleted = fs::symlink_metadata(&path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            if !deleted {
                continue;
            }
            add_file_contrib(target, window.today, &cursor.contrib_days);
            cursor
                .seen_keys
                .retain(|key| key.month >= window.month_start);
            // The revisions in progress were priced by the old rules.
            cursor.claude_pending.clear();
            self.restore_stored_cursor(cursor);
        }
    }

    /// Takes a request away from the transcript that counted it, because another
    /// transcript holds a later revision. False when no transcript owns it.
    fn withdraw_request(&mut self, key: UsageDedupeKey, share: CountedShare, today: u32) -> bool {
        let live = self.files.values_mut().find_map(|cursor| {
            (cursor.kind == SourceKind::Claude && cursor.dedupe.forget(key))
                .then(|| cursor.contrib_days.get_mut(&share.day))
        });
        let day = if let Some(day) = live {
            day
        } else {
            let (claude_dir, codex_home, files) = (&self.claude_dir, &self.codex_home, &self.files);
            // Not registered yet, or deleted. The stored cursor of a live file
            // is out of date and must not be mistaken for the owner.
            let stored = self.file_checkpoint.iter_mut().find(|(id, cursor)| {
                matches!(id, FileCheckpointKey::Claude(_))
                    && cursor.seen_keys.contains(&key)
                    && !files.contains_key(&checkpoint_disk_path(claude_dir, codex_home, id))
            });
            let Some((_, cursor)) = stored else {
                return false;
            };
            cursor.seen_keys.retain(|seen| *seen != key);
            cursor.claude_pending.retain(|event| event.key != key);
            cursor
                .contrib_days
                .iter_mut()
                .find_map(|(day, contrib)| (*day == share.day).then_some(contrib))
        };
        if let Some(contrib) = day {
            contrib.nanos = contrib.nanos.saturating_sub(share.contrib.nanos);
            contrib.input = contrib.input.saturating_sub(share.contrib.input);
            contrib.output = contrib.output.saturating_sub(share.contrib.output);
        }
        subtract_file_contrib(
            &mut self.snapshot.claude,
            today,
            [(share.day, share.contrib)],
        );
        true
    }

    fn build_state(&self, window: DayWindow) -> UsageState {
        let mut cursors = Vec::new();
        let mut seen = HashSet::new();
        for (path, cursor) in &self.files {
            let Some(logical_id) =
                file_logical_id(path, &self.claude_dir, &self.codex_home, cursor.kind)
            else {
                continue;
            };
            seen.insert((cursor.kind, logical_id.clone()));
            cursors.push(UsageCursor {
                active_month: Some(cursor.active_month),
                kind: match cursor.kind {
                    SourceKind::Claude => CursorKind::Claude,
                    SourceKind::Codex => CursorKind::Codex,
                },
                logical_id,
                offset: cursor.offset,
                size: cursor.size,
                file_id: cursor.last_file_id.map(FileId::durable),
                prefix: cursor.last_prefix,
                last_model: cursor.last_model.clone(),
                seen_keys: cursor.dedupe.seen_keys(),
                claude_pending: cursor.dedupe.pending_values(),
                contrib_days: {
                    let mut days: Vec<_> =
                        cursor.contrib_days.iter().map(|(d, c)| (*d, *c)).collect();
                    days.sort_unstable_by_key(|(day, _)| *day);
                    days
                },
            });
        }
        for (key, cursor) in &self.file_checkpoint {
            let kind = match key {
                FileCheckpointKey::Claude(_) => SourceKind::Claude,
                FileCheckpointKey::Codex(_) => SourceKind::Codex,
            };
            if seen.contains(&(kind, cursor.logical_id.clone())) {
                continue;
            }
            cursors.push(cursor.clone());
        }
        UsageState {
            generation: 0,
            schema_version: crate::core::USAGE_STATE_SCHEMA_VERSION,
            pricing_revision: crate::core::PRICING_REVISION,
            aggregate: crate::core::UsageAggregate {
                month_start: window.month_start,
                today: window.today,
                last_collected_ms: self.last_collected_ms,
                catch_up_done: !self.catch_up,
                codex_cache_reconciled_month: None,
                snapshot: UsageSnapshot {
                    claude: self.snapshot.claude,
                    codex: self.snapshot.codex,
                    month_scan_in_progress: false,
                },
            },
            cursors,
        }
    }

    fn persist_checkpoint_if_needed(&mut self, window: DayWindow) {
        if !self.persist_checkpoint || !self.checkpoint_dirty {
            return;
        }
        if self
            .store
            .as_ref()
            .is_some_and(|store| store.refuses_provider_roots(&self.claude_dir, &self.codex_home))
        {
            return;
        }
        let state = self.build_state(window);
        let write_bytes = state.encode().len() as u64;
        let Some(store) = self.store.as_mut() else {
            return;
        };
        let status = store.persist(&state);
        self.record_diag(DiagnosticKind::CheckpointWriteBytes, write_bytes, 0);
        self.record_diag(
            DiagnosticKind::CheckpointSaveResult,
            persist_result_code(status),
            persist_result_detail(status),
        );
        match status {
            PersistStatus::Applied { .. } => {
                self.file_checkpoint = state
                    .cursors
                    .into_iter()
                    .map(|cursor| {
                        let key = match cursor.kind {
                            CursorKind::Claude => {
                                FileCheckpointKey::Claude(cursor.logical_id.clone())
                            }
                            CursorKind::Codex => {
                                FileCheckpointKey::Codex(cursor.logical_id.clone())
                            }
                        };
                        (key, cursor)
                    })
                    .collect();
                self.checkpoint_dirty = false;
            }
            PersistStatus::Failed => {}
        }
    }

    fn reset_if_day_changed(&mut self, window: DayWindow) {
        if self.day_key == 0 {
            self.day_key = window.today;
            return;
        }
        if self.day_key == window.today {
            return;
        }
        self.day_key = window.today;
        self.otak_cache_floor = None;
        self.snapshot.claude.clear_today_cost();
        self.snapshot.codex.clear_today_cost();
        self.checkpoint_dirty = true;
    }

    fn reset_if_month_changed(&mut self, window: DayWindow) {
        if self.month_key == 0 {
            self.month_key = window.month_start;
            return;
        }
        if self.month_key == window.month_start {
            return;
        }
        self.month_key = window.month_start;
        self.otak_cache_floor = None;
        self.snapshot.claude.clear_today_cost();
        self.snapshot.claude.clear_month_cost();
        self.snapshot.claude.month_input_tokens = 0;
        self.snapshot.claude.month_output_tokens = 0;
        self.snapshot.codex.clear_today_cost();
        self.snapshot.codex.clear_month_cost();
        self.snapshot.codex.month_input_tokens = 0;
        self.snapshot.codex.month_output_tokens = 0;
        for cursor in self.files.values_mut() {
            cursor.dedupe.retain_month(window.month_start);
            cursor
                .contrib_days
                .retain(|day, _| *day >= window.month_start);
        }
        for cursor in self.file_checkpoint.values_mut() {
            cursor
                .seen_keys
                .retain(|key| key.month >= window.month_start);
            cursor
                .claude_pending
                .retain(|event| event.key.month >= window.month_start);
            cursor
                .contrib_days
                .retain(|(day, _)| *day >= window.month_start);
        }
        self.counted_requests.retain_month(window.month_start);
        // Cached directory listings and failed discovery paths must not outlive
        // their month indefinitely. Discovery repopulates these lazily.
        self.dirs = HashMap::new();
        self.path_retries = HashMap::new();
        self.queue_retirement();
        self.checkpoint_dirty = true;
    }

    fn queue_retirement(&mut self) {
        self.retired_paths = HashSet::new();
        // Keep the recorded provider: canonicalizing a deleted path cannot
        // recover it, and cleanup must not follow a new filesystem alias.
        let mut paths: HashMap<PathBuf, SourceKind> = self
            .file_checkpoint
            .keys()
            .map(|key| {
                let kind = match key {
                    FileCheckpointKey::Claude(_) => SourceKind::Claude,
                    FileCheckpointKey::Codex(_) => SourceKind::Codex,
                };
                (
                    checkpoint_disk_path(&self.claude_dir, &self.codex_home, key),
                    kind,
                )
            })
            .collect();
        paths.extend(
            self.files
                .iter()
                .map(|(path, cursor)| (path.clone(), cursor.kind)),
        );
        self.retirement = paths.into_iter().collect();
    }

    fn retire_obsolete_paths(&mut self, window: DayWindow) {
        if self.retirement.is_empty() {
            return;
        }
        for _ in 0..MAX_RETIRE_PER_TICK {
            let Some((path, kind)) = self.retirement.pop_front() else {
                break;
            };
            let Some(key) = file_checkpoint_key(&path, &self.claude_dir, &self.codex_home, kind)
            else {
                continue;
            };
            let progress = self
                .files
                .get(&path)
                .map(|cursor| (cursor.active_month, cursor.offset, cursor.size))
                .or_else(|| {
                    self.file_checkpoint.get(&key).map(|cursor| {
                        (
                            cursor.active_month.unwrap_or(window.month_start),
                            cursor.offset,
                            cursor.size,
                        )
                    })
                });
            let Some((active_month, offset, size)) = progress else {
                continue;
            };
            // Even a deleted current-month file needs its cursor if it returns:
            // otherwise Codex events could be counted twice after reappearance.
            if active_month >= window.month_start {
                continue;
            }
            let obsolete = match fs::symlink_metadata(&path) {
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                Ok(metadata) => {
                    self.files_stated = self.files_stated.saturating_add(1);
                    metadata.is_file()
                        && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                        && metadata.len() == size
                        && offset == size
                        && metadata
                            .modified()
                            .ok()
                            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                            .is_some_and(|time| {
                                window.day(time.as_millis() as u64) < previous_month_start(window)
                            })
                }
            };
            if obsolete {
                self.files.remove(&path);
                self.file_checkpoint.remove(&key);
                self.path_retries.remove(&path);
                self.retired_paths.insert(path);
                self.checkpoint_dirty = true;
            }
        }
        // Sweep queues once, at the end: filtering N queued registrations after
        // each small batch would make a full retirement pass O(N squared).
        if self.retirement.is_empty() && !self.retired_paths.is_empty() {
            let retired = std::mem::take(&mut self.retired_paths);
            self.pending.retain(|path| !retired.contains(path));
            self.deferred.retain(|path| !retired.contains(path));
            let mut index = 0;
            let mut today = 0;
            let mut recent = 0;
            self.registrations.retain(|(path, _)| {
                let keep = !retired.contains(path);
                if keep {
                    today += usize::from(index < self.registration_today_count);
                    recent += usize::from(index < self.registration_recent_count);
                }
                index += 1;
                keep
            });
            self.registration_today_count = today;
            self.registration_recent_count = recent;
            for path in &retired {
                self.registration_paths.remove(path);
            }
        }
        if self.retirement.is_empty() {
            self.retirement.shrink_to_fit();
            self.files.shrink_to_fit();
            self.file_checkpoint.shrink_to_fit();
            self.path_retries.shrink_to_fit();
            self.pending.shrink_to_fit();
            self.deferred.shrink_to_fit();
        }
    }

    /// Clears the durable checkpoint and rescans every JSONL file for the
    /// current month. Use when Month totals look stale after a bad checkpoint.
    pub fn rescan_current_month(&mut self) {
        let window = day_window(unix_now_ms());
        if self.month_key == 0 {
            self.month_key = window.month_start;
        }
        self.month_rescan_notify = true;
        self.record_diag(DiagnosticKind::RescanReason, RescanReason::User as u64, 0);
        self.begin_month_rescan(window, unix_now_ms());
    }

    fn begin_month_rescan(&mut self, window: DayWindow, now_ms: u64) {
        // Preserve the independent cache floor while rebuilding local files.
        self.day_key = window.today;
        self.last_collected_ms = 0;
        self.file_checkpoint.clear();
        self.counted_requests.clear();
        self.retirement.clear();
        self.retired_paths.clear();
        self.files.clear();
        self.dirs.clear();
        self.pending.clear();
        self.backlog_bytes = 0;
        self.registrations.clear();
        self.registration_today_count = 0;
        self.registration_recent_count = 0;
        self.registration_paths.clear();
        self.path_retries.clear();
        self.deferred.clear();
        self.catch_up = true;
        self.snapshot.claude.clear_today_cost();
        self.snapshot.claude.clear_month_cost();
        self.snapshot.claude.month_input_tokens = 0;
        self.snapshot.claude.month_output_tokens = 0;
        self.snapshot.codex.clear_today_cost();
        self.snapshot.codex.clear_month_cost();
        self.snapshot.codex.month_input_tokens = 0;
        self.snapshot.codex.month_output_tokens = 0;
        self.checkpoint_dirty = true;
        self.last_discover_ms = 0;
        // The cursors are gone, so every session has to be found again.
        self.last_history_walk_ms = 0;
        self.queue_roots(now_ms);
    }

    fn queue_roots(&mut self, now_ms: u64) {
        self.discover.clear();
        let window = day_window(now_ms);
        let (year, month, _) = window.local_date(now_ms);
        let current = codex_month_dir(&self.codex_home, year, month);
        let (prev_year, prev_month) = previous_month(year, month);
        let previous = codex_month_dir(&self.codex_home, prev_year, prev_month);
        self.discover.push_back(current.clone());
        self.discover.push_back(self.claude_dir.join("projects"));
        self.discover.push_back(previous.clone());
        let history_walk = self.last_history_walk_ms == 0
            || now_ms.saturating_sub(self.last_history_walk_ms) >= CODEX_HISTORY_WALK_MS;
        if history_walk {
            self.last_history_walk_ms = now_ms;
            // A cached listing skips a day directory whose mtime is unchanged,
            // and an append never changes it. Forget the older months so the
            // walk looks at their files; every file of the two recent months
            // already has a cursor.
            let sessions = self.codex_home.join("sessions");
            self.dirs.retain(|dir, _| {
                !dir.starts_with(&sessions)
                    || dir.starts_with(&current)
                    || dir.starts_with(&previous)
            });
        }
        queue_codex_month_dirs(
            &mut self.discover,
            &self.codex_home,
            year,
            now_ms,
            (!history_walk).then_some(HOT_AGE_MS),
        );
        self.reconcile_known_paths(window, now_ms);
    }

    fn queue_hot_roots(&mut self, now_ms: u64) {
        if self.discover.is_empty() {
            self.queue_roots(now_ms);
        }
        let window = day_window(now_ms);
        let (year, month, day) = window.local_date(now_ms);
        let codex_today = codex_month_dir(&self.codex_home, year, month).join(format!("{day:02}"));
        let claude_projects = self.claude_dir.join("projects");
        for root in [&claude_projects, &codex_today] {
            self.discover.retain(|queued| queued != root);
            self.discover.push_front(root.clone());
        }
    }

    fn discover_dir(&mut self, dir: &Path, window: DayWindow, now_ms: u64) {
        let mtime_ms = path_mtime_ms(dir).unwrap_or(0);
        let current_codex_month = codex_month_dir(
            &self.codex_home,
            (window.month_start / 10_000) as i32,
            ((window.month_start / 100) % 100) as u8,
        );
        let claude_projects = self.claude_dir.join("projects");
        if dir != current_codex_month && dir != claude_projects {
            if let Some(cached) = self.dirs.get(dir) {
                if cached.mtime_ms == mtime_ms {
                    let children = cached.dirs.clone();
                    self.queue_discovered_dirs(&children, now_ms);
                    return;
                }
            }
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        self.dirs_enumerated = self.dirs_enumerated.saturating_add(1);
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if path_is_under(&path, &self.claude_dir) || path_is_under(&path, &self.codex_home)
                {
                    dirs.push(path);
                }
            } else if file_type.is_file() && is_jsonl(&path) {
                files.push(path);
            }
        }
        self.queue_discovered_dirs(&dirs, now_ms);
        for path in &files {
            if self.files.contains_key(path) {
                // A changed directory is a precise hint that one of its files
                // may have been appended. Queue known files directly so a hot
                // session cannot wait behind the global cold-file rotation.
                if !self.pending.contains(path) && self.path_retry_due(path, now_ms) {
                    self.pending.push_back(path.clone());
                }
            } else {
                self.queue_registration(path.clone(), true, now_ms);
            }
        }
        self.dirs
            .insert(dir.to_path_buf(), DirListing { mtime_ms, dirs });
    }

    /// Queues the folders that changed since they were listed, at any depth. A
    /// new file changes the time of its own folder only, so an unchanged folder
    /// is not listed again but the known folders below it are still checked.
    fn queue_discovered_dirs(&mut self, dirs: &[PathBuf], now_ms: u64) {
        let mut recent = Vec::new();
        let mut queued: HashSet<PathBuf> = self.discover.iter().cloned().collect();
        let mut unchecked = dirs.to_vec();
        while let Some(dir) = unchecked.pop() {
            let mtime = path_mtime_ms(&dir).unwrap_or(0);
            if let Some(known) = self.dirs.get(&dir) {
                if known.mtime_ms == mtime {
                    unchecked.extend(known.dirs.iter().cloned());
                    continue;
                }
            }
            if now_ms.saturating_sub(mtime) <= HOT_AGE_MS {
                recent.push((mtime, dir));
            } else if queued.insert(dir.clone()) {
                self.discover.push_back(dir);
            }
        }
        recent.sort_by_key(|(mtime, _)| *mtime);
        if self.catch_up || self.today_recovery_ticks > 0 {
            // A long backlog: the newest folders hold today's usage.
            recent.reverse();
        }
        // Otherwise the oldest change goes first, so that folders which change
        // every minute cannot keep one that changed once waiting.
        for (_, dir) in recent.into_iter().rev() {
            self.discover.retain(|queued| queued != &dir);
            self.discover.push_front(dir);
        }
    }

    fn reconcile_known_paths(&mut self, _window: DayWindow, now_ms: u64) {
        let keys: Vec<FileCheckpointKey> = self.file_checkpoint.keys().cloned().collect();
        for key in keys {
            let path = checkpoint_disk_path(&self.claude_dir, &self.codex_home, &key);
            if self.files.contains_key(&path) {
                continue;
            }
            self.queue_registration(path, false, now_ms);
        }
    }

    fn queue_registration(&mut self, path: PathBuf, recent: bool, now_ms: u64) {
        if self.files.contains_key(&path) {
            return;
        }
        let window = day_window(now_ms);
        let mtime_ms = if recent { path_mtime_ms(&path) } else { None };
        // Discovery offers every file of an enumerated directory. One that
        // registration would drop for its age must not take a queue slot:
        // a history walk offers years of them.
        if mtime_ms.is_some_and(|mtime| window.day(mtime) < previous_month_start(window)) {
            return;
        }
        let today = mtime_ms.is_some_and(|mtime| window.day(mtime) == window.today);
        if self.registration_paths.contains(&path) {
            if recent {
                if let Some(index) = self
                    .registrations
                    .iter()
                    .position(|(queued, _)| queued == &path)
                {
                    self.registrations.remove(index);
                    if index < self.registration_today_count {
                        self.registration_today_count -= 1;
                    }
                    if index < self.registration_recent_count {
                        self.registration_recent_count -= 1;
                    }
                    self.insert_recent_registration(path, today);
                }
            }
            return;
        }
        // Rediscovery must not revive a terminal path before its cooldown. A
        // non-terminal path stays queued; registration waits for its retry.
        if self.path_retry_terminal(&path) && !self.path_retry_due(&path, now_ms) {
            return;
        }
        self.registration_paths.insert(path.clone());
        if recent {
            self.insert_recent_registration(path, today);
        } else {
            self.registrations.push_back((path, false));
        }
    }

    fn insert_recent_registration(&mut self, path: PathBuf, today: bool) {
        let index = if today {
            self.registration_today_count
        } else {
            self.registration_recent_count
        };
        self.registrations.insert(index, (path, true));
        if today {
            self.registration_today_count += 1;
        }
        self.registration_recent_count += 1;
    }

    /// Record one failed metadata/identity/read attempt.  The first failures
    /// are retried after a short wall-clock delay, but a path that cannot be read forever is
    /// terminal for this catch-up.  A cooldown leaves a path recoverable if
    /// permissions or an antivirus lock are later cleared.
    fn record_path_failure(&mut self, path: &Path, now_ms: u64) -> bool {
        let state = self
            .path_retries
            .entry(path.to_path_buf())
            .or_insert(PathRetryState {
                attempts: 0,
                terminal: false,
                retry_after_ms: now_ms,
            });
        if state.terminal {
            state.retry_after_ms = now_ms.saturating_add(TERMINAL_PATH_RETRY_MS);
            return true;
        }
        state.attempts = state.attempts.saturating_add(1);
        state.terminal = state.attempts >= MAX_PATH_RETRIES;
        state.retry_after_ms = if state.terminal {
            now_ms.saturating_add(TERMINAL_PATH_RETRY_MS)
        } else {
            // Non-terminal means 1 <= attempts < MAX_PATH_RETRIES: 1 s, then 2 s.
            now_ms.saturating_add(PATH_RETRY_MS << (state.attempts - 1))
        };
        state.terminal
    }

    fn clear_path_failure(&mut self, path: &Path) {
        self.path_retries.remove(path);
    }

    fn path_retry_due(&self, path: &Path, now_ms: u64) -> bool {
        self.path_retries
            .get(path)
            .is_none_or(|state| now_ms >= state.retry_after_ms)
    }

    fn path_retry_terminal(&self, path: &Path) -> bool {
        self.path_retries
            .get(path)
            .is_some_and(|state| state.terminal)
    }

    fn process_registrations(&mut self, window: DayWindow, now_ms: u64) {
        // A newly registered hot file can be read in the same tick, even
        // when registration was the only work queued at the start of it.
        let budget = if self.pending.is_empty() && self.registration_recent_count == 0 {
            self.file_work_remaining
        } else {
            self.file_work_remaining.div_ceil(2)
        };
        let count = self.registrations.len().min(budget);
        let mut waiting = Vec::new();
        for _ in 0..count {
            let (path, recent) = self.registrations.pop_front().unwrap();
            self.registration_today_count = self.registration_today_count.saturating_sub(1);
            self.registration_recent_count = self.registration_recent_count.saturating_sub(1);
            self.registration_paths.remove(&path);
            // A failed path waits for its wall-clock retry without spending
            // an attempt or this tick's file budget.
            if !self.path_retry_due(&path, now_ms) {
                waiting.push((path, recent));
                continue;
            }
            self.file_work_remaining -= 1;
            self.register_jsonl_file(&path, window, recent, now_ms);
        }
        for (path, recent) in waiting {
            self.queue_registration(path, recent, now_ms);
        }
    }

    fn probe_identity(&mut self, path: &Path) -> (Option<u64>, Option<FileId>) {
        let mut prefix = None;
        if let Ok(mut file) = File::open(path) {
            self.files_opened += 1;
            let mut buf = [0_u8; 64];
            if let Ok(n) = file.read(&mut buf) {
                self.integrity_probe_bytes += n as u64;
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                n.hash(&mut hasher);
                buf[..n].hash(&mut hasher);
                prefix = Some(hasher.finish());
            }
        }
        let file_id = open_existing_without_following_reparse(path).and_then(|handle| {
            let owned = OwnedHandle(handle);
            self.files_opened += 1;
            regular_file_id(owned.0)
        });
        #[cfg(test)]
        let file_id = if self.fail_file_id
            || self
                .fail_file_id_path
                .as_ref()
                .is_some_and(|failed| failed == path)
        {
            None
        } else {
            file_id
        };
        (prefix, file_id)
    }

    fn register_jsonl_file(
        &mut self,
        path: &Path,
        window: DayWindow,
        require_recent_mtime: bool,
        now_ms: u64,
    ) {
        let Some((size, mtime_ms)) = path_size_mtime(path) else {
            if !self.record_path_failure(path, now_ms) {
                self.queue_registration(path.to_path_buf(), require_recent_mtime, now_ms);
            }
            return;
        };
        self.files_stated = self.files_stated.saturating_add(1);
        if (require_recent_mtime || self.retired_paths.contains(path))
            && window.day(mtime_ms) < previous_month_start(window)
        {
            return;
        }
        // A retired old session may receive new bytes before the sweep ends.
        self.retired_paths.remove(path);
        let kind = if path_is_under(path, &self.codex_home) {
            SourceKind::Codex
        } else if path_is_under(path, &self.claude_dir) {
            SourceKind::Claude
        } else {
            return;
        };
        if self.files.contains_key(path) {
            return;
        }
        let (prefix, file_id) = self.probe_identity(path);
        if file_id.is_none() || prefix.is_none() {
            if !self.record_path_failure(path, now_ms) {
                self.queue_registration(path.to_path_buf(), require_recent_mtime, now_ms);
            }
            return;
        }
        self.clear_path_failure(path);
        let mut registered_rebuild = None;
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.files.entry(path.to_path_buf())
        {
            let (offset, rebuild) = restored_cursor_offset(
                &self.file_checkpoint,
                path,
                &self.claude_dir,
                &self.codex_home,
                kind,
                size,
                (prefix, file_id),
            );
            let stored = file_checkpoint_key(path, &self.claude_dir, &self.codex_home, kind)
                .and_then(|key| self.file_checkpoint.get(&key));
            if let Some(reason) = rebuild {
                self.last_rebuild_reason = Some(reason);
                self.cursor_reset_count = self.cursor_reset_count.saturating_add(1);
                registered_rebuild = Some(reason);
                self.checkpoint_dirty = true;
                if let Some(cursor) = stored {
                    // The file changed while no cursor watched it. The stored
                    // contribution is stale now; remove it so the full replay
                    // below rebuilds exactly what the file still contains.
                    let target = match kind {
                        SourceKind::Claude => {
                            self.counted_requests.release(&cursor.seen_keys);
                            &mut self.snapshot.claude
                        }
                        SourceKind::Codex => &mut self.snapshot.codex,
                    };
                    subtract_file_contrib(
                        target,
                        window.today,
                        cursor.contrib_days.iter().copied(),
                    );
                }
            }
            self.checkpoint_dirty |= stored.is_none_or(|cursor| {
                cursor.file_id != file_id.map(FileId::durable)
                    || cursor.prefix != prefix
                    || cursor.size != size
            });
            let last_model = if rebuild.is_some() {
                None
            } else {
                stored.and_then(|cursor| cursor.last_model.clone())
            };
            // A replayed file dedupes within its own fresh window.
            let mut dedupe = if rebuild.is_some() {
                FileDedupeWindow::default()
            } else {
                stored.map_or_else(FileDedupeWindow::default, |cursor| {
                    FileDedupeWindow::from_parts(
                        cursor.seen_keys.clone(),
                        cursor.claude_pending.clone(),
                    )
                })
            };
            if now_ms.saturating_sub(mtime_ms) > PENDING_RETENTION_MS
                && offset == size
                && dedupe.clear_pending()
            {
                self.checkpoint_dirty = true;
            }
            entry.insert(FileCursor {
                active_month: stored
                    .and_then(|cursor| cursor.active_month)
                    .unwrap_or(window.month_start),
                size,
                mtime_ms,
                offset,
                discard_offset: None,
                last_stat_ms: 0,
                last_model,
                dedupe,
                last_prefix: prefix,
                last_file_id: file_id,
                waiting_incomplete: false,
                kind,
                contrib_days: if rebuild.is_some() {
                    HashMap::new()
                } else {
                    stored.map_or_else(HashMap::new, |cursor| {
                        cursor.contrib_days.iter().copied().collect()
                    })
                },
            });
            if size > offset {
                self.enqueue_scan(path.to_path_buf(), mtime_ms, window);
            }
        }
        if let Some(reason) = registered_rebuild {
            self.record_diag(DiagnosticKind::CursorResetCount, self.cursor_reset_count, 0);
            self.record_diag(
                DiagnosticKind::CursorResetReason,
                rebuild_reason_code(reason),
                0,
            );
        }
    }

    fn scan_file(&mut self, path: &Path, window: DayWindow, now_ms: u64) -> u64 {
        if !self.path_retry_due(path, now_ms) {
            return 0;
        }
        let Some((size, mtime_ms)) = path_size_mtime(path) else {
            let _ = self.record_path_failure(path, now_ms);
            return 0;
        };
        self.files_stated = self.files_stated.saturating_add(1);
        let max_bytes = self.byte_budget();
        if let Some(cursor) = self.files.get_mut(path) {
            // A failed probe also observes the hot-file cooldown so other
            // files get their turn under the shared budget.
            cursor.last_stat_ms = now_ms;
        }
        let (prefix, file_id) = self.probe_identity(path);
        // Missing identity is not evidence of replacement. Retry without
        // advancing the cursor or erasing the previous durable identity.
        if file_id.is_none() || prefix.is_none() {
            let _ = self.record_path_failure(path, now_ms);
            return 0;
        }
        let (kind, offset, previous_model, rebuild, size_matches_offset, stale_contrib) = {
            let Some(cursor) = self.files.get_mut(path) else {
                return 0;
            };
            cursor.last_stat_ms = now_ms;
            let rebuild = cursor_rebuild_reason(cursor, size, mtime_ms, prefix, file_id);
            let mut stale_contrib = None;
            if rebuild.is_some() {
                cursor.offset = 0;
                cursor.discard_offset = None;
                cursor.last_model = None;
                cursor.waiting_incomplete = false;
                // The replay dedupes within a fresh window: keeping partial
                // keys is what produced the double-count cascade.
                let replayed = std::mem::take(&mut cursor.dedupe);
                if cursor.kind == SourceKind::Claude {
                    self.counted_requests.release(&replayed.seen_keys());
                }
                stale_contrib = Some(std::mem::take(&mut cursor.contrib_days));
            }
            if now_ms.saturating_sub(mtime_ms) > PENDING_RETENTION_MS
                && cursor.offset == cursor.size
                && cursor.dedupe.clear_pending()
            {
                self.checkpoint_dirty = true;
            }
            self.checkpoint_dirty |= cursor.last_prefix != prefix
                || cursor.last_file_id != file_id
                || cursor.size != size;
            cursor.last_prefix = prefix;
            cursor.last_file_id = file_id;
            let kind = cursor.kind;
            let offset = cursor.offset;
            let previous_model = cursor.last_model.clone();
            if size == cursor.offset {
                cursor.size = size;
                cursor.mtime_ms = mtime_ms;
                cursor.waiting_incomplete = false;
            }
            (
                kind,
                offset,
                previous_model,
                rebuild,
                size == cursor.offset,
                stale_contrib,
            )
        };
        if let Some(reason) = rebuild {
            self.last_rebuild_reason = Some(reason);
            self.cursor_reset_count = self.cursor_reset_count.saturating_add(1);
            self.record_diag(DiagnosticKind::CursorResetCount, self.cursor_reset_count, 0);
            self.record_diag(
                DiagnosticKind::CursorResetReason,
                rebuild_reason_code(reason),
                0,
            );
            self.checkpoint_dirty = true;
        }
        if let Some(days) = stale_contrib {
            // Remove what this file previously contributed before the replay
            // below re-adds exactly what the rewritten file still contains.
            let target = match kind {
                SourceKind::Claude => &mut self.snapshot.claude,
                SourceKind::Codex => &mut self.snapshot.codex,
            };
            subtract_file_contrib(target, window.today, days);
        }
        if size_matches_offset {
            return 0;
        }
        let chunk = read_appended(
            path,
            (
                offset,
                self.files
                    .get(path)
                    .and_then(|cursor| cursor.discard_offset),
            ),
            size,
            kind,
            previous_model.as_deref(),
            max_bytes,
            &mut self.read_buf,
        );
        if !chunk.opened {
            // Metadata and identity can succeed while the subsequent read is
            // denied (or loses a transient antivirus/share race). Keep the
            // committed cursor untouched and give this path the same bounded
            // retry/terminal treatment as a failed identity probe.
            let _ = self.record_path_failure(path, now_ms);
            return 0;
        }
        self.clear_path_failure(path);
        self.files_opened += u64::from(chunk.opened);
        self.usage_parse_bytes = self.usage_parse_bytes.saturating_add(chunk.read_bytes);
        let mut dedupe = {
            let Some(cursor) = self.files.get_mut(path) else {
                return chunk.consumed;
            };
            let previous_model = cursor.last_model.clone();
            self.checkpoint_dirty |= cursor.offset != chunk.new_offset || cursor.size != size;
            cursor.offset = chunk.new_offset;
            if chunk.new_offset != offset || chunk.consumed > 0 {
                cursor.active_month = window.month_start;
            }
            cursor.discard_offset = chunk.discard_offset;
            cursor.size = size;
            cursor.mtime_ms = mtime_ms;
            cursor.last_model = chunk.last_model;
            cursor.waiting_incomplete =
                cursor.size > cursor.offset && chunk.consumed == 0 && chunk.new_offset == offset;
            if cursor.last_model != previous_model {
                self.checkpoint_dirty = true;
            }
            std::mem::take(&mut cursor.dedupe)
        };
        if let Some(limits) = chunk.limits {
            if kind == SourceKind::Codex
                && !self.codex_from_remote
                && is_subscription_limits(&limits)
            {
                apply_provider_limits(&mut self.snapshot.codex, limits);
            }
        }
        let mut contrib_delta: HashMap<u32, ContribDelta> = HashMap::new();
        for (event, digest) in chunk.events.into_iter().zip(chunk.dedupe) {
            let (year, month, day_of_month) = window.local_date(event.timestamp_ms);
            let day = ymd_key(year, month, day_of_month);
            if !window.contains_month_day(day) {
                continue;
            }
            if let Some(digest) = digest {
                let key = UsageDedupeKey::new(digest, ymd_key(year, month, 1));
                let seen_cap = match kind {
                    SourceKind::Claude => None,
                    SourceKind::Codex => Some(SEEN_CAP_CODEX),
                };
                let revision = (kind == SourceKind::Claude).then(|| ClaudePendingUsage {
                    key,
                    day,
                    model: event.model.clone(),
                    usage: event.usage,
                });
                if dedupe.contains(key) {
                    if kind != SourceKind::Claude {
                        continue;
                    }
                    let Some(previous) = dedupe.pending(key).cloned() else {
                        continue;
                    };
                    if event.usage.total_tokens() <= previous.usage.total_tokens() {
                        continue;
                    }
                    let stale = counted_share(previous.day, &previous.model, previous.usage);
                    subtract_file_contrib(
                        &mut self.snapshot.claude,
                        window.today,
                        [(stale.day, stale.contrib)],
                    );
                    let delta = contrib_delta.entry(stale.day).or_default();
                    delta.nanos -= i128::from(stale.contrib.nanos);
                    delta.input -= i128::from(stale.contrib.input);
                    delta.output -= i128::from(stale.contrib.output);
                } else if kind == SourceKind::Claude && self.counted_requests.contains(key) {
                    // Another transcript has counted this request. Its share
                    // stays unless the copy here is a later revision.
                    let total_tokens = event.usage.total_tokens();
                    let Some(stale) = self.counted_requests.outgrown_by(key, total_tokens) else {
                        continue;
                    };
                    if !self.withdraw_request(key, stale, window.today) {
                        continue;
                    }
                }
                if kind == SourceKind::Claude {
                    let share = counted_share(day, &event.model, event.usage);
                    self.counted_requests.record(key, Some(share));
                }
                // Codex events are unique per file. `total_token_usage` is
                // cumulative and intentionally has no role in this decision.
                dedupe.remember(key, revision, seen_cap);
            }
            let day_iso = ymd_iso(year, month, day_of_month);
            // Unknown models have no API-equivalent dollars. Still count tokens
            // so month activity is visible even when Today cannot be priced.
            let nanos = cost_nanos(&event.model, event.usage, Some(&day_iso)).unwrap_or(0);
            let target = match kind {
                SourceKind::Claude => &mut self.snapshot.claude,
                SourceKind::Codex => &mut self.snapshot.codex,
            };
            if day == window.today {
                target.add_today_nanos(nanos);
            }
            if window.contains_month_day(day) {
                target.add_month_nanos(nanos);
                target.month_input_tokens = target
                    .month_input_tokens
                    .saturating_add(event.usage.processed_input_tokens());
                target.month_output_tokens = target
                    .month_output_tokens
                    .saturating_add(event.usage.processed_output_tokens());
                let delta = contrib_delta.entry(day).or_default();
                delta.nanos += i128::from(nanos);
                delta.input += i128::from(event.usage.processed_input_tokens());
                delta.output += i128::from(event.usage.processed_output_tokens());
            }
            self.last_collected_ms = self.last_collected_ms.max(event.timestamp_ms);
            self.checkpoint_dirty = true;
        }
        if kind == SourceKind::Claude
            && now_ms.saturating_sub(mtime_ms) > PENDING_RETENTION_MS
            && self
                .files
                .get(path)
                .is_some_and(|cursor| cursor.offset >= cursor.size)
        {
            // Keep revision candidates in memory while an old transcript is
            // being caught up across read-budget ticks. Once the entire file
            // is ingested, an idle file has no live stream left to supersede.
            self.checkpoint_dirty |= dedupe.clear_pending();
        }
        if let Some(cursor) = self.files.get_mut(path) {
            cursor.dedupe = dedupe;
            if !contrib_delta.is_empty() {
                for (day, delta) in contrib_delta {
                    let entry = cursor.contrib_days.entry(day).or_default();
                    entry.nanos = apply_signed_delta(entry.nanos, delta.nanos);
                    entry.input = apply_signed_delta(entry.input, delta.input);
                    entry.output = apply_signed_delta(entry.output, delta.output);
                }
                cursor.contrib_days.retain(|_, contrib| {
                    contrib.nanos > 0 || contrib.input > 0 || contrib.output > 0
                });
                self.checkpoint_dirty = true;
            }
        }
        chunk.consumed
    }

    /// Returns the files opened with new bytes, whether any pending file still
    /// has unread bytes, and the unread bytes of pending files readable now.
    /// Only pending files count: each of them is popped by a later tick, so a
    /// non-zero byte count always makes progress.
    fn scan_pending_and_hot(&mut self, window: DayWindow, now_ms: u64) -> (usize, bool, u64) {
        let mut bytes = 0_u64;
        let mut pending_bytes = 0_u64;
        let mut opens = 0_usize;
        let file_budget = self.file_budget();
        let byte_budget = self.byte_budget();
        // A long pending backlog can spend the entire normal read budget on
        // old files. Reserve one bounded read for a recently active, caught-up
        // file, while pending files retain their own byte budget. This lets
        // both a new append and the backlog advance on the same tick.
        let hot_restat = {
            let pending: HashSet<&PathBuf> = self.pending.iter().collect();
            self.files
                .iter()
                .filter(|(path, cursor)| {
                    !pending.contains(path)
                        && (cursor.size == cursor.offset
                            || cursor.waiting_incomplete
                            || self.path_retry_terminal(path))
                        && self.path_retry_due(path, now_ms)
                        && is_hot(cursor, now_ms)
                        && now_ms.saturating_sub(cursor.last_stat_ms) >= STAT_COOLDOWN_MS
                })
                .min_by_key(|(_, cursor)| {
                    (
                        window.day(cursor.mtime_ms) != window.today,
                        cursor.last_stat_ms,
                        std::cmp::Reverse(cursor.mtime_ms),
                    )
                })
                .map(|(path, _)| path.clone())
        };
        if self.file_work_remaining > usize::from(!self.pending.is_empty()) {
            if let Some(path) = hot_restat {
                self.file_work_remaining -= 1;
                let consumed = self.scan_file(&path, window, now_ms);
                if consumed > 0 {
                    opens += 1;
                    bytes += consumed;
                }
                if self.files.get(&path).is_some_and(|cursor| {
                    cursor.size != cursor.offset && !cursor.waiting_incomplete
                }) && !self.path_retry_terminal(&path)
                {
                    self.pending.push_back(path);
                }
            }
        }
        let mut queued = self.pending.len();
        while queued > 0
            && opens < file_budget
            && pending_bytes < byte_budget
            && self.file_work_remaining > 0
        {
            queued -= 1;
            let Some(path) = self.pop_pending_for_today(window) else {
                break;
            };
            self.file_work_remaining -= 1;
            let consumed = self.scan_file(&path, window, now_ms);
            if consumed > 0 {
                opens += 1;
                bytes += consumed;
                pending_bytes += consumed;
            }
            let retry_pending = self.path_retries.contains_key(&path);
            if (retry_pending
                || self.files.get(&path).is_some_and(|cursor| {
                    cursor.size != cursor.offset && !cursor.waiting_incomplete
                }))
                && !self.path_retry_terminal(&path)
            {
                self.pending.push_back(path);
            }
        }

        // Restat known files during catch-up as well.  A current-day append
        // can arrive after its initial scan, and it must not wait behind a
        // permanently unreadable registration.  The shared work budget and
        // cooldown keep this bounded while the rotation avoids starvation.
        let mut candidates = Vec::new();
        for (path, cursor) in &self.files {
            let unread = cursor.size != cursor.offset && !cursor.waiting_incomplete;
            if unread && !self.path_retry_terminal(path) {
                continue;
            }
            if !self.path_retry_due(path, now_ms) {
                continue;
            }
            let cooldown = if is_hot(cursor, now_ms) {
                STAT_COOLDOWN_MS
            } else {
                COLD_RESTAT_MS
            };
            if now_ms.saturating_sub(cursor.last_stat_ms) < cooldown {
                continue;
            }
            candidates.push((path, cursor));
        }
        // Prioritize sessions that were most recently active. The old
        // HashMap-order rotation could leave a growing file behind thousands
        // of cold cursors for hours after midnight.
        if candidates.len() > MAX_STAT_PER_TICK {
            candidates.select_nth_unstable_by(MAX_STAT_PER_TICK, |(_, left), (_, right)| {
                is_hot(right, now_ms)
                    .cmp(&is_hot(left, now_ms))
                    .then_with(|| right.mtime_ms.cmp(&left.mtime_ms))
                    .then_with(|| left.last_stat_ms.cmp(&right.last_stat_ms))
            });
            candidates.truncate(MAX_STAT_PER_TICK);
        }
        let restat: Vec<PathBuf> = candidates
            .into_iter()
            .take(MAX_STAT_PER_TICK)
            .map(|(path, _)| path.clone())
            .collect();

        for path in restat {
            if opens >= file_budget || bytes >= byte_budget || self.file_work_remaining == 0 {
                break;
            }
            self.file_work_remaining -= 1;
            let consumed = self.scan_file(&path, window, now_ms);
            if consumed > 0 {
                opens += 1;
                bytes += consumed;
            }
            if self
                .files
                .get(&path)
                .is_some_and(|cursor| cursor.size != cursor.offset && !cursor.waiting_incomplete)
                && !self.path_retry_terminal(&path)
            {
                self.pending.push_back(path);
            }
        }

        // Every pending, non-terminal file with unread bytes keeps the tick
        // busy and holds catch-up open, exactly as before #106. Only files
        // readable now count as backlog that speeds up the cadence: ticking
        // faster cannot advance a path that is waiting out a failure.
        let mut counted = HashSet::new();
        let mut unread_remaining = false;
        let mut readable_bytes = 0_u64;
        for path in &self.pending {
            if !counted.insert(path) || self.path_retry_terminal(path) {
                continue;
            }
            let Some(cursor) = self.files.get(path) else {
                continue;
            };
            if cursor.size == cursor.offset || cursor.waiting_incomplete {
                continue;
            }
            unread_remaining = true;
            if self.path_retry_due(path, now_ms) {
                // A cursor past a shrunk file still needs its rebuild read.
                readable_bytes =
                    readable_bytes.saturating_add(cursor.size.saturating_sub(cursor.offset).max(1));
            }
        }
        (opens, unread_remaining, readable_bytes)
    }

    fn enqueue_scan(&mut self, path: PathBuf, mtime_ms: u64, window: DayWindow) {
        if self.catch_up && !is_current_month(mtime_ms, window) {
            self.deferred.push_back(path);
            return;
        }
        if window.day(mtime_ms) == window.today {
            let index = self
                .pending
                .iter()
                .position(|queued| {
                    self.files
                        .get(queued)
                        .is_none_or(|cursor| cursor.mtime_ms < mtime_ms)
                })
                .unwrap_or(self.pending.len());
            self.pending.insert(index, path);
        } else {
            self.pending.push_back(path);
        }
    }

    fn pop_pending_for_today(&mut self, window: DayWindow) -> Option<PathBuf> {
        let preferred = self.next_hot_provider;
        for kind in [
            preferred,
            match preferred {
                SourceKind::Claude => SourceKind::Codex,
                SourceKind::Codex => SourceKind::Claude,
            },
        ] {
            if let Some(index) = self.pending.iter().position(|path| {
                self.files.get(path).is_some_and(|cursor| {
                    cursor.kind == kind && window.day(cursor.mtime_ms) == window.today
                })
            }) {
                self.next_hot_provider = match kind {
                    SourceKind::Claude => SourceKind::Codex,
                    SourceKind::Codex => SourceKind::Claude,
                };
                return self.pending.remove(index);
            }
        }
        self.pending.pop_front()
    }

    fn prioritize_newest_pending(&mut self) {
        let mut items: Vec<PathBuf> = self.pending.drain(..).collect();
        items.sort_by_key(|path| {
            std::cmp::Reverse(
                self.files
                    .get(path)
                    .map(|cursor| cursor.mtime_ms)
                    .unwrap_or(0),
            )
        });
        self.pending.extend(items);
    }

    fn finish_catch_up(&mut self, window: DayWindow) {
        self.catch_up = false;
        self.checkpoint_dirty = true;
        self.pending.append(&mut self.deferred);
        self.persist_checkpoint_if_needed(window);
    }

    fn try_reconcile_otak_cache(&mut self, window: DayWindow) {
        if !self.store_is_production() {
            return;
        }
        let Some(appdata) = std::env::var_os("APPDATA") else {
            self.record_otak_read(Err(SnapshotRejection::Storage));
            return;
        };
        let storage_dir = PathBuf::from(appdata)
            .join("Code")
            .join("User")
            .join("globalStorage")
            .join("odangoo.otak-usage");
        let read = read_usage_snapshot(
            &storage_dir,
            &self.claude_dir,
            &self.codex_home,
            window.month_start,
            window.today,
        );
        self.record_otak_read(read);
    }

    /// A rejected read keeps the current floor; the status says why the floor
    /// is not newer.
    fn record_otak_read(&mut self, read: Result<OtakSnapshot, SnapshotRejection>) {
        self.otak_cache_status = match read {
            Ok(source) => {
                if self.reconcile_otak_snapshot(source) {
                    CacheSnapshotStatus::Accepted
                } else {
                    CacheSnapshotStatus::Unchanged
                }
            }
            Err(reason) => CacheSnapshotStatus::Rejected(reason),
        };
    }

    fn reconcile_otak_snapshot(&mut self, source: OtakSnapshot) -> bool {
        if self
            .otak_cache_floor
            .is_some_and(|current| current.updated_at_ms >= source.updated_at_ms)
        {
            return false;
        }
        self.otak_cache_floor = Some(source);
        true
    }

    fn release_scratch(&mut self) {
        self.read_buf.clear();
        self.read_buf.shrink_to(0);
    }

    fn file_budget(&self) -> usize {
        if self.catching_up() || self.today_recovery_ticks > 0 {
            CATCH_UP_FILES_PER_TICK
        } else {
            MAX_FILES_PER_TICK
        }
    }

    fn byte_budget(&self) -> u64 {
        if self.today_recovery_ticks > 0 {
            TODAY_RECOVERY_BYTES_PER_TICK
        } else if self.catching_up() {
            CATCH_UP_BYTES_PER_TICK
        } else {
            MAX_BYTES_PER_TICK
        }
    }

    fn dir_budget(&self) -> usize {
        if self.catch_up || self.today_recovery_ticks > 0 {
            CATCH_UP_DIRS_PER_TICK
        } else {
            MAX_DIRS_PER_TICK
        }
    }

    fn apply_codex_limits(&mut self, now_ms: u64) {
        let mut newest: Vec<(&PathBuf, u64, u64)> = self
            .files
            .iter()
            .filter(|(_, cursor)| cursor.kind == SourceKind::Codex)
            .map(|(path, cursor)| (path, cursor.size, cursor.mtime_ms))
            .collect();
        newest.sort_by_key(|item| std::cmp::Reverse(item.2));
        for (path, size, mtime_ms) in newest.into_iter().take(CODEX_LIMITS_FILES) {
            if now_ms.saturating_sub(mtime_ms) > 7 * 86_400_000 {
                continue;
            }
            if let Some(limits) = read_codex_limits_tail(
                path,
                size,
                &mut self.files_opened,
                &mut self.limits_tail_bytes,
            ) {
                if is_subscription_limits(&limits) {
                    self.snapshot.codex.primary = limits.primary;
                    self.snapshot.codex.secondary = limits.secondary;
                    if limits.plan_len != 0 {
                        self.snapshot.codex.plan = limits.plan;
                        self.snapshot.codex.plan_len = limits.plan_len;
                    }
                    break;
                }
            }
        }
    }

    fn maybe_fetch_remote_limits(&mut self, hwnd: HWND, now_ms: u64) {
        if self.cancelled || hwnd.is_null() {
            return;
        }
        let claude_dir = self.claude_dir.clone();
        self.spawn_provider_fetch(
            ProviderFetchKind::Claude,
            hwnd,
            now_ms,
            CLAUDE_LIMITS_PERIOD_MS,
            "run-dog-claude-limits",
            move || fetch_claude_limits(&claude_dir, &mut send_https),
        );
        let codex_home = self.codex_home.clone();
        self.spawn_provider_fetch(
            ProviderFetchKind::Codex,
            hwnd,
            now_ms,
            CODEX_LIMITS_PERIOD_MS,
            "run-dog-codex-limits",
            move || fetch_codex_wham_limits(&codex_home),
        );
    }

    fn spawn_provider_fetch<F>(
        &mut self,
        kind: ProviderFetchKind,
        hwnd: HWND,
        now_ms: u64,
        period_ms: u64,
        name: &str,
        fetch: F,
    ) where
        F: FnOnce() -> Result<ProviderUsage, FetchErrorKind> + Send + 'static,
    {
        let spawn_failed = {
            let slot = match kind {
                ProviderFetchKind::Claude => &mut self.claude_fetch,
                ProviderFetchKind::Codex => &mut self.codex_fetch,
            };
            if slot.cancelled.load(Ordering::SeqCst) {
                return;
            }
            if !should_start_fetch(&slot.state, now_ms, period_ms) {
                return;
            }
            if slot
                .in_flight
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let generation = start_fetch(&mut slot.state, now_ms);
            slot.generation.store(generation, Ordering::SeqCst);
            let latest = Arc::clone(&slot.latest);
            let in_flight = Arc::clone(&slot.in_flight);
            let cancelled = Arc::clone(&slot.cancelled);
            let hwnd_bits = hwnd as isize;
            let worker = thread::Builder::new().name(name.to_owned()).spawn(move || {
                let observed_at_ms = unix_now_ms();
                let (usage, error) = if cancelled.load(Ordering::SeqCst) {
                    (None, Some(FetchErrorKind::Cancelled))
                } else {
                    match fetch() {
                        Ok(usage) => (Some(usage), None),
                        Err(error) => (None, Some(error)),
                    }
                };
                if let Ok(mut guard) = latest.lock() {
                    *guard = Some(SlotOutcome {
                        generation,
                        usage,
                        error,
                        observed_at_ms,
                    });
                }
                in_flight.store(false, Ordering::SeqCst);
                let _ = unsafe { PostMessageW(hwnd_bits as HWND, USAGE_READY_MESSAGE, 0, 0) };
            });
            if worker.is_err() {
                slot.in_flight.store(false, Ordering::SeqCst);
                record_spawn_failure(&mut slot.state, now_ms);
                true
            } else {
                false
            }
        };
        if spawn_failed {
            self.record_diag(
                fetch_kind_diag(kind),
                u64::from(FetchErrorKind::SpawnFailed.as_u32()),
                0,
            );
        }
    }

    fn apply_remote_outcome(
        &mut self,
        kind: ProviderFetchKind,
        outcome: SlotOutcome,
        now_ms: u64,
    ) -> bool {
        let cancelled = self.cancelled
            || match kind {
                ProviderFetchKind::Claude => self.claude_fetch.cancelled.load(Ordering::SeqCst),
                ProviderFetchKind::Codex => self.codex_fetch.cancelled.load(Ordering::SeqCst),
            };
        let started_generation = match kind {
            ProviderFetchKind::Claude => self.claude_fetch.state.request_generation,
            ProviderFetchKind::Codex => self.codex_fetch.state.request_generation,
        };
        if reject_late_result(cancelled, started_generation, outcome.generation) {
            match kind {
                ProviderFetchKind::Claude => self.claude_fetch.state.in_flight = false,
                ProviderFetchKind::Codex => self.codex_fetch.state.in_flight = false,
            }
            self.record_diag(
                fetch_kind_diag(kind),
                u64::from(FetchErrorKind::GenerationMismatch.as_u32()),
                0,
            );
            return false;
        }
        let reset_at_ms = outcome.usage.as_ref().map(provider_reset_at).unwrap_or(0);
        let fetch_outcome = FetchOutcome {
            generation: outcome.generation,
            succeeded: outcome.usage.is_some(),
            error: outcome.error,
            observed_at_ms: outcome.observed_at_ms,
            reset_at_ms,
        };
        let fetch_code = {
            let slot = match kind {
                ProviderFetchKind::Claude => &mut self.claude_fetch,
                ProviderFetchKind::Codex => &mut self.codex_fetch,
            };
            finish_fetch(&mut slot.state, now_ms, &fetch_outcome);
            fetch_result_code(slot.state.last_error, slot.state.freshness)
        };
        self.record_diag(
            fetch_kind_diag(kind),
            fetch_code,
            outcome.error.map(FetchErrorKind::as_u32).unwrap_or(0),
        );
        let Some(limits) = outcome.usage else {
            return false;
        };
        match kind {
            ProviderFetchKind::Claude => apply_provider_limits(&mut self.snapshot.claude, limits),
            ProviderFetchKind::Codex => {
                apply_provider_limits(&mut self.snapshot.codex, limits);
                self.codex_from_remote = true;
            }
        }
        true
    }

    fn record_diag(&mut self, kind: DiagnosticKind, value: u64, detail: u32) {
        self.diagnostics
            .push(DiagnosticEvent::new(kind, value, detail, unix_now_ms()));
    }

    fn record_tick_gauges(&mut self) {
        let snapshot = self.diagnostics();
        self.record_diag(DiagnosticKind::KnownFiles, snapshot.known_files, 0);
        self.record_diag(DiagnosticKind::DirsEnumerated, snapshot.dirs_enumerated, 0);
        self.record_diag(DiagnosticKind::FilesStated, snapshot.files_stated, 0);
        self.record_diag(DiagnosticKind::FilesOpened, snapshot.files_opened, 0);
        self.record_diag(
            DiagnosticKind::UsageParseBytes,
            snapshot.usage_parse_bytes,
            0,
        );
        self.record_diag(
            DiagnosticKind::IntegrityProbeBytes,
            snapshot.integrity_probe_bytes,
            0,
        );
        self.record_diag(
            DiagnosticKind::LimitsTailBytes,
            snapshot.limits_tail_bytes,
            0,
        );
        self.record_diag(
            DiagnosticKind::CursorResetCount,
            snapshot.cursor_reset_count,
            0,
        );
        self.record_diag(DiagnosticKind::CatchUpState, snapshot.catch_up, 0);
        self.record_diag(DiagnosticKind::RebuildState, snapshot.rebuild_state, 0);
        self.record_diag(DiagnosticKind::PendingFiles, snapshot.pending_files, 0);
        self.record_diag(
            DiagnosticKind::OldestPendingAge,
            snapshot.oldest_pending_age_ms,
            0,
        );
    }
}

fn fetch_kind_diag(kind: ProviderFetchKind) -> DiagnosticKind {
    match kind {
        ProviderFetchKind::Claude => DiagnosticKind::ClaudeFetch,
        ProviderFetchKind::Codex => DiagnosticKind::CodexFetch,
    }
}

fn provider_reset_at(usage: &ProviderUsage) -> u64 {
    usage
        .primary
        .or(usage.secondary)
        .or(usage.fable)
        .map(|window| window.resets_at_ms)
        .unwrap_or(0)
}

fn oldest_pending_age_ms(pending: &VecDeque<PathBuf>, files: &HashMap<PathBuf, FileCursor>) -> u64 {
    let now = unix_now_ms();
    pending
        .iter()
        .filter_map(|path| files.get(path).map(|cursor| cursor.mtime_ms))
        .min()
        .map(|mtime| now.saturating_sub(mtime))
        .unwrap_or(0)
}

struct ParsedEvent {
    model: String,
    timestamp_ms: u64,
    usage: TokenUsage,
}

fn is_hot(cursor: &FileCursor, now_ms: u64) -> bool {
    now_ms.saturating_sub(cursor.mtime_ms) <= HOT_AGE_MS || cursor.size != cursor.offset
}

fn is_jsonl(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
}

#[must_use]
pub(super) fn is_safe_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_HEADER_VALUE_BYTES
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn bearer_headers(token: &str, extra_lines: &str) -> Option<String> {
    is_safe_header_value(token).then(|| format!("Authorization: Bearer {token}\r\n{extra_lines}"))
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileId {
    volume: u32,
    index_high: u32,
    index_low: u32,
}

impl FileId {
    fn durable(self) -> [u32; 3] {
        [self.volume, self.index_high, self.index_low]
    }

    fn from_info(info: &BY_HANDLE_FILE_INFORMATION) -> Self {
        Self {
            volume: info.dwVolumeSerialNumber,
            index_high: info.nFileIndexHigh,
            index_low: info.nFileIndexLow,
        }
    }
}

fn read_regular_file(path: &Path) -> Option<String> {
    String::from_utf8(read_regular_file_bytes(path, MAX_CREDENTIAL_FILE_BYTES)?.0).ok()
}

fn read_regular_file_bytes(path: &Path, maximum_bytes: usize) -> Option<(Vec<u8>, FileId)> {
    let owned = OwnedHandle(open_existing_without_following_reparse(path)?);
    let id = regular_file_id(owned.0)?;
    Some((read_handle_bytes(owned.0, maximum_bytes)?, id))
}

fn regular_file_id(handle: HANDLE) -> Option<FileId> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return None;
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return None;
    }
    Some(FileId::from_info(&info))
}

fn read_handle_bytes(handle: HANDLE, maximum_bytes: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    let mut chunk = [0_u8; 8_192];
    loop {
        let mut read = 0_u32;
        if unsafe {
            ReadFile(
                handle,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut read,
                ptr::null_mut(),
            )
        } == 0
        {
            return None;
        }
        if read == 0 {
            break;
        }
        let read = read as usize;
        if body.len().saturating_add(read) > maximum_bytes {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(body)
}

fn open_existing_without_following_reparse(path: &Path) -> Option<HANDLE> {
    create_file(
        path,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT,
    )
}

fn create_file(
    path: &Path,
    access: u32,
    share: u32,
    disposition: u32,
    flags: u32,
) -> Option<HANDLE> {
    let path = wide_os_path(path)?;
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            share,
            ptr::null(),
            disposition,
            flags,
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(handle)
    }
}

fn wide_os_path(path: &Path) -> Option<Vec<u16>> {
    path.to_str()
        .map(|value| value.encode_utf16().chain(Some(0)).collect())
}

fn persist_claude_credentials(claude_dir: &Path, creds: &ClaudeCreds) -> bool {
    let path = claude_dir.join(".credentials.json");
    let Some((raw, original_id)) = read_regular_file_bytes(&path, MAX_CREDENTIAL_FILE_BYTES) else {
        return false;
    };
    let Ok(text) = String::from_utf8(raw) else {
        return false;
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(oauth) = value.get_mut("claudeAiOauth") else {
        return false;
    };
    oauth["accessToken"] = serde_json::Value::String(creds.access_token.clone());
    if let Some(refresh) = &creds.refresh_token {
        oauth["refreshToken"] = serde_json::Value::String(refresh.clone());
    }
    if let Some(expires) = creds.expires_at_ms {
        oauth["expiresAt"] = serde_json::Value::from(expires);
    }
    let Ok(encoded) = serde_json::to_vec(&value) else {
        return false;
    };

    let Some(tmp) = create_exclusive_tmp(&path, &encoded) else {
        return false;
    };
    let replaced = replace_regular_file(&path, &tmp, original_id);
    if !replaced {
        let _ = fs::remove_file(&tmp);
    }
    replaced
}

fn create_exclusive_tmp(original: &Path, encoded: &[u8]) -> Option<PathBuf> {
    let directory = original.parent()?;
    for attempt in 0..8_u32 {
        let tmp = directory.join(format!(
            ".credentials.{}.{attempt}.tmp",
            unix_now_ms().saturating_add(u64::from(attempt))
        ));
        let Some(handle) = create_file(
            &tmp,
            GENERIC_READ | GENERIC_WRITE,
            0,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
        ) else {
            continue;
        };
        let owned = OwnedHandle(handle);
        if regular_file_id(owned.0).is_none() {
            drop(owned);
            let _ = fs::remove_file(&tmp);
            continue;
        }
        if !write_handle_all(owned.0, encoded) {
            drop(owned);
            let _ = fs::remove_file(&tmp);
            return None;
        }
        drop(owned);
        return Some(tmp);
    }
    None
}

fn write_handle_all(handle: HANDLE, encoded: &[u8]) -> bool {
    let mut written_total = 0_usize;
    while written_total < encoded.len() {
        let mut written = 0_u32;
        let remaining = &encoded[written_total..];
        if unsafe {
            WriteFile(
                handle,
                remaining.as_ptr(),
                remaining.len() as u32,
                &mut written,
                ptr::null_mut(),
            )
        } == 0
            || written == 0
        {
            return false;
        }
        written_total += written as usize;
    }
    (unsafe { FlushFileBuffers(handle) }) != 0
}

fn replace_regular_file(original: &Path, tmp: &Path, original_id: FileId) -> bool {
    let Some(handle) = open_existing_without_following_reparse(original) else {
        return false;
    };
    let owned = OwnedHandle(handle);
    let Some(current_id) = regular_file_id(owned.0) else {
        return false;
    };
    drop(owned);
    if current_id != original_id {
        return false;
    }
    let backup = original.with_file_name(format!(".credentials.{}.bak", unix_now_ms()));
    let original_wide = wide_os_path(original);
    let tmp_wide = wide_os_path(tmp);
    let backup_wide = wide_os_path(&backup);
    let (Some(original_wide), Some(tmp_wide), Some(backup_wide)) =
        (original_wide, tmp_wide, backup_wide)
    else {
        return false;
    };
    let replaced = unsafe {
        ReplaceFileW(
            original_wide.as_ptr(),
            tmp_wide.as_ptr(),
            backup_wide.as_ptr(),
            REPLACEFILE_WRITE_THROUGH,
            ptr::null(),
            ptr::null(),
        )
    } != 0;
    let _ = fs::remove_file(backup);
    replaced
}

fn path_is_under(path: &Path, root: &Path) -> bool {
    let Ok(root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(path) = fs::canonicalize(path) else {
        return false;
    };
    path.starts_with(root)
}

fn is_current_month(mtime_ms: u64, window: DayWindow) -> bool {
    window.contains_month_day(window.day(mtime_ms))
}

struct AppendedChunk {
    opened: bool,
    read_bytes: u64,
    new_offset: u64,
    discard_offset: Option<u64>,
    consumed: u64,
    events: Vec<ParsedEvent>,
    dedupe: Vec<Option<u64>>,
    limits: Option<ProviderUsage>,
    last_model: Option<String>,
}

fn read_appended(
    path: &Path,
    position: (u64, Option<u64>),
    size: u64,
    kind: SourceKind,
    last_model: Option<&str>,
    max_bytes: u64,
    buf: &mut Vec<u8>,
) -> AppendedChunk {
    let (offset, discard_offset) = position;
    let read_start = discard_offset.unwrap_or(offset);
    let mut events = Vec::new();
    let mut keys = Vec::new();
    let mut limits = None;
    let mut model = last_model.map(str::to_owned);
    let empty = || AppendedChunk {
        opened: false,
        read_bytes: 0,
        new_offset: offset,
        discard_offset,
        consumed: 0,
        events: Vec::new(),
        dedupe: Vec::new(),
        limits: None,
        last_model: model.clone(),
    };
    if size <= read_start {
        return empty();
    }
    let Ok(mut file) = File::open(path) else {
        return empty();
    };
    if file.seek(SeekFrom::Start(read_start)).is_err() {
        return AppendedChunk {
            opened: true,
            ..empty()
        };
    }
    buf.clear();
    buf.resize(8_192, 0);
    let tick_limit = max_bytes.max(1);
    let mut line = Vec::new();
    let mut pos = read_start;
    let mut read_bytes = 0;
    let mut committed = offset;
    let mut oversize = discard_offset.is_some();
    while pos < size {
        let want = (size - pos) as usize;
        let cap = buf.len();
        let n = match file.read(&mut buf[..want.min(cap)]) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        read_bytes += n as u64;
        let mut stop = false;
        for &byte in &buf[..n] {
            pos += 1;
            if byte == b'\n' {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if !oversize && !line.is_empty() && line.len() <= MAX_PARSE_LINE {
                    take_jsonl_line(kind, &line, &mut model, &mut events, &mut keys, &mut limits);
                }
                line.clear();
                oversize = false;
                committed = pos;
                if committed.saturating_sub(read_start) >= tick_limit {
                    stop = true;
                    break;
                }
            } else if oversize {
                if pos.saturating_sub(read_start) >= MAX_SKIP_PER_READ {
                    stop = true;
                    break;
                }
            } else if line.len() < MAX_PARSE_LINE {
                line.push(byte);
            } else {
                line.clear();
                oversize = true;
            }
        }
        if stop {
            break;
        }
    }
    AppendedChunk {
        opened: true,
        read_bytes,
        new_offset: committed,
        discard_offset: oversize.then_some(pos),
        consumed: if oversize { pos } else { committed }.saturating_sub(read_start),
        events,
        dedupe: keys,
        limits,
        last_model: model,
    }
}

fn take_jsonl_line(
    kind: SourceKind,
    line: &[u8],
    model: &mut Option<String>,
    events: &mut Vec<ParsedEvent>,
    keys: &mut Vec<Option<u64>>,
    limits: &mut Option<ProviderUsage>,
) {
    let text = String::from_utf8_lossy(line);
    match kind {
        SourceKind::Claude => {
            if let Some((event, key)) = parse_claude_line(&text) {
                events.push(event);
                keys.push(key);
            }
        }
        SourceKind::Codex => {
            if let Some(next_model) = parse_codex_model(&text) {
                *model = Some(next_model);
                return;
            }
            if let Some(found) = parse_codex_limits_line(&text) {
                *limits = Some(found);
            }
            if let Some(event) = parse_codex_usage_line(&text, model.as_deref()) {
                keys.push(Some(codex_dedupe_digest(event.timestamp_ms, event.usage)));
                events.push(event);
            }
        }
    }
}

fn read_codex_limits_tail(
    path: &Path,
    size: u64,
    opened: &mut u64,
    read_bytes: &mut u64,
) -> Option<ProviderUsage> {
    let start = size.saturating_sub(CODEX_LIMITS_TAIL);
    let mut file = File::open(path).ok()?;
    *opened += 1;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    let result = file.take(CODEX_LIMITS_TAIL).read_to_end(&mut buf);
    *read_bytes += buf.len() as u64;
    result.ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let first = usize::from(start > 0);
    let mut fallback = None;
    for line in lines.iter().skip(first).rev() {
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        let Some(found) = parse_codex_limits_line(line) else {
            continue;
        };
        if is_subscription_limits(&found) {
            return Some(found);
        }
        if fallback.is_none() {
            fallback = Some(found);
        }
    }
    fallback
}

#[derive(Deserialize)]
struct ClaudeAssistantLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<ClaudeCacheCreation>,
    speed: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeCacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

fn parse_claude_line(line: &str) -> Option<(ParsedEvent, Option<u64>)> {
    let rec: ClaudeAssistantLine = serde_json::from_str(line).ok()?;
    if rec.kind.as_deref() != Some("assistant") {
        return None;
    }
    let message = rec.message?;
    let model = message.model.filter(|model| model != "<synthetic>")?;
    let usage = message.usage?;
    let timestamp = rec.timestamp.as_deref()?;
    let timestamp_ms = parse_timestamp(timestamp)?;
    let cache_write_5m = usage
        .cache_creation
        .as_ref()
        .and_then(|cache| cache.ephemeral_5m_input_tokens)
        .or(usage.cache_creation_input_tokens)
        .unwrap_or(0);
    let cache_write_1h = usage
        .cache_creation
        .as_ref()
        .and_then(|cache| cache.ephemeral_1h_input_tokens)
        .unwrap_or(0);
    let model = if usage.speed.as_deref() == Some("fast") {
        format!("{model}-fast")
    } else {
        model
    };
    let token_usage = TokenUsage {
        input: usage.input_tokens.unwrap_or(0),
        output: usage.output_tokens.unwrap_or(0),
        cache_read: usage.cache_read_input_tokens.unwrap_or(0),
        cache_write_5m,
        cache_write_1h,
        ..TokenUsage::default()
    };
    let key = match (message.id.as_deref(), rec.request_id.as_deref()) {
        (Some(message_id), Some(request_id)) => Some(claude_dedupe_digest(message_id, request_id)),
        _ => Some(claude_anonymous_dedupe_digest(
            timestamp,
            &model,
            token_usage,
        )),
    };
    // After the dedupe key, so the pricing tier never changes request identity.
    let model = claude_pricing_model(model, token_usage.processed_input_tokens());
    Some((
        ParsedEvent {
            model,
            timestamp_ms,
            usage: token_usage,
        },
        key,
    ))
}

#[derive(Deserialize)]
struct CodexLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    payload: Option<CodexPayload>,
}

#[derive(Deserialize)]
struct CodexPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    info: Option<CodexInfo>,
    rate_limits: Option<CodexRateLimits>,
}

#[derive(Deserialize)]
struct CodexInfo {
    last_token_usage: Option<CodexTokens>,
}

#[derive(Deserialize)]
struct CodexTokens {
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    /// Breakdown of `output_tokens`. Not an extra billed bucket.
    #[allow(dead_code)]
    reasoning_output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CodexRateLimits {
    primary: Option<CodexWindow>,
    secondary: Option<CodexWindow>,
    plan_type: Option<String>,
    rate_limit_reset_credits: Option<ResetCredits>,
}

#[derive(Deserialize)]
struct CodexWindow {
    used_percent: Option<f64>,
    resets_at: Option<f64>,
    window_minutes: Option<u16>,
}

fn parse_codex_model(line: &str) -> Option<String> {
    let rec: CodexLine = serde_json::from_str(line).ok()?;
    if rec.kind.as_deref() == Some("turn_context") {
        rec.payload?.model
    } else {
        None
    }
}

fn parse_codex_usage_line(line: &str, model: Option<&str>) -> Option<ParsedEvent> {
    let rec: CodexLine = serde_json::from_str(line).ok()?;
    if rec.kind.as_deref() != Some("event_msg") {
        return None;
    }
    let payload = rec.payload?;
    if payload.kind.as_deref() != Some("token_count") {
        return None;
    }
    let model = crate::core::resolve_codex_model(model?);
    let info = payload.info?;
    let last_tokens = info.last_token_usage?;
    let last = codex_tokens_to_totals(&last_tokens);
    let mut usage = last.to_usage();
    if is_long_context_request(model, last.input) {
        usage.long_context_input = usage.input;
        usage.long_context_cached_input = usage.cached_input;
        usage.long_context_output = usage.output;
    }
    Some(ParsedEvent {
        model: model.to_owned(),
        timestamp_ms: parse_timestamp(rec.timestamp.as_deref()?)?,
        usage,
    })
}

fn codex_tokens_to_totals(tokens: &CodexTokens) -> CodexTokenTotals {
    CodexTokenTotals {
        input: tokens.input_tokens.unwrap_or(0),
        cached: tokens.cached_input_tokens.unwrap_or(0),
        // Codex `reasoning_output_tokens` is a breakdown of `output_tokens`,
        // not an extra billed bucket (`total_tokens == input + output`).
        output: tokens.output_tokens.unwrap_or(0),
    }
}

fn parse_codex_limits_line(line: &str) -> Option<ProviderUsage> {
    let rec: CodexLine = serde_json::from_str(line).ok()?;
    let limits = rec.payload?.rate_limits?;
    let mut usage = ProviderUsage {
        primary: limits.primary.and_then(codex_window),
        secondary: limits.secondary.and_then(codex_window),
        banked_reset_available: reset_credit_count(limits.rate_limit_reset_credits),
        ..ProviderUsage::default()
    };
    if let Some(plan) = limits.plan_type {
        usage.set_chatgpt_plan(&plan);
    }
    if usage.primary.is_none()
        && usage.secondary.is_none()
        && usage.banked_reset_available.is_none()
    {
        None
    } else {
        Some(usage)
    }
}

fn codex_window(window: CodexWindow) -> Option<LimitWindow> {
    let used = window.used_percent?;
    Some(LimitWindow {
        used_tenths: (used * 10.0).round().clamp(0.0, 1000.0) as u16,
        resets_at_ms: window
            .resets_at
            .map(|seconds| (seconds * 1000.0) as u64)
            .unwrap_or(0),
        window_minutes: window.window_minutes.unwrap_or(0),
    })
}

#[derive(Deserialize)]
struct ClaudeCredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    oauth: Option<ClaudeOauth>,
}

#[derive(Deserialize)]
struct ClaudeOauth {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<u64>,
    #[serde(rename = "subscriptionType")]
    subscription_type: Option<String>,
    #[serde(rename = "rateLimitTier", alias = "rate_limit_tier")]
    rate_limit_tier: Option<String>,
}

struct ClaudeCreds {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<u64>,
    plan: Option<String>,
}

fn read_claude_credentials(claude_dir: &Path) -> Option<ClaudeCreds> {
    let raw = read_regular_file(&claude_dir.join(".credentials.json"))?;
    let file: ClaudeCredentialsFile = serde_json::from_str(&raw).ok()?;
    let oauth = file.oauth?;
    let access_token = oauth.access_token.filter(|token| !token.is_empty())?;
    Some(ClaudeCreds {
        access_token,
        refresh_token: oauth.refresh_token.filter(|token| !token.is_empty()),
        expires_at_ms: oauth.expires_at.map(normalize_expiry_ms),
        plan: claude_plan_slug(oauth.subscription_type, oauth.rate_limit_tier),
    })
}

/// Like Claude Code: `subscriptionType` is the plan, and `rateLimitTier` only
/// tells Max from Ultra. A Team premium seat carries the 5x tier but is Team.
fn claude_plan_slug(kind: Option<String>, tier: Option<String>) -> Option<String> {
    let kind = kind.filter(|kind| !kind.is_empty());
    let tier = tier.filter(|tier| !tier.is_empty());
    match kind.as_deref() {
        Some("max") | None => tier.or(kind),
        Some(_) => kind,
    }
}

fn normalize_expiry_ms(expires: u64) -> u64 {
    if expires < 100_000_000_000 {
        expires.saturating_mul(1_000)
    } else {
        expires
    }
}

fn claude_token_expired(creds: &ClaudeCreds) -> bool {
    creds
        .expires_at_ms
        .is_some_and(|expires| expires <= unix_now_ms())
}

#[derive(Deserialize)]
struct ClaudeUsageResponse {
    five_hour: Option<ClaudeUsageWindow>,
    seven_day: Option<ClaudeUsageWindow>,
    seven_day_fable: Option<ClaudeUsageWindow>,
    #[serde(default)]
    model_scoped: Vec<ClaudeModelScoped>,
    #[serde(default)]
    limits: Vec<ClaudeScopedLimit>,
}

#[derive(Deserialize)]
struct ClaudeModelScoped {
    display_name: Option<String>,
    utilization: Option<f64>,
    percent: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeScopedLimit {
    kind: Option<String>,
    percent: Option<f64>,
    utilization: Option<f64>,
    resets_at: Option<String>,
    scope: Option<ClaudeLimitScope>,
}

#[derive(Deserialize)]
struct ClaudeLimitScope {
    model: Option<ClaudeLimitModel>,
}

#[derive(Deserialize)]
struct ClaudeLimitModel {
    display_name: Option<String>,
}

#[derive(Clone, Deserialize)]
struct ClaudeUsageWindow {
    utilization: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    expires_at: Option<u64>,
}

/// One HTTPS call of a Claude limit fetch. Tests answer it without a network.
struct HttpsCall<'a> {
    host: &'a str,
    path: &'a str,
    headers: &'a str,
    /// `Some` is a POST, `None` a GET.
    payload: Option<&'a [u8]>,
    maximum_bytes: usize,
}

/// Status and body, or why there was no answer.
type HttpsAnswer = Result<(u32, Vec<u8>), String>;

fn send_https(call: &HttpsCall<'_>) -> HttpsAnswer {
    let &HttpsCall {
        host,
        path,
        headers,
        payload,
        maximum_bytes,
    } = call;
    match payload {
        None => super::update::https_get(host, path, headers, maximum_bytes),
        Some(payload) => super::update::https_post(host, path, headers, payload, maximum_bytes),
    }
}

/// Renews the login only when its token is expired or the usage request is
/// unauthorized, as docs/PRIVACY.md promises: a renewal rewrites a file that
/// Claude Code uses too, and helps against no other failure (#139).
fn fetch_claude_limits(
    claude_dir: &Path,
    send: &mut dyn FnMut(&HttpsCall<'_>) -> HttpsAnswer,
) -> Result<ProviderUsage, FetchErrorKind> {
    let Some(mut creds) = read_claude_credentials(claude_dir) else {
        return claude_access_without_login(claude_dir, env_has_anthropic_key());
    };
    if claude_token_expired(&creds) {
        let _ = refresh_claude_credentials(claude_dir, &mut creds, send);
    }
    let (mut status, mut body) = claude_usage_request(&creds.access_token, send)?;
    if status == HTTP_UNAUTHORIZED && refresh_claude_credentials(claude_dir, &mut creds, send) {
        (status, body) = claude_usage_request(&creds.access_token, send)?;
    }
    if status != 200 {
        return Err(FetchErrorKind::HttpStatus);
    }
    let text = String::from_utf8(body).map_err(|_| FetchErrorKind::Parse)?;
    parse_claude_usage_response(&text, creds.plan.as_deref()).ok_or(FetchErrorKind::Parse)
}

/// No claude.ai login: API-key access when Claude Code has a key configured,
/// otherwise signed out. A login wins when both exist, since only it has
/// live 5h / 7d limits (#112).
fn claude_access_without_login(
    claude_dir: &Path,
    env_has_key: bool,
) -> Result<ProviderUsage, FetchErrorKind> {
    let settings = read_regular_file(&claude_dir.join("settings.json"));
    if env_has_key || claude_settings_configure_api_key(settings.as_deref()) {
        let mut usage = ProviderUsage::default();
        usage.set_api_access();
        Ok(usage)
    } else {
        Err(FetchErrorKind::AuthMissing)
    }
}

/// Claude Code's documented API-key sources: `ANTHROPIC_API_KEY` /
/// `ANTHROPIC_AUTH_TOKEN`. Only presence is checked; the value is never kept.
fn env_has_anthropic_key() -> bool {
    ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

#[derive(Deserialize)]
struct ClaudeSettingsFile {
    #[serde(rename = "apiKeyHelper")]
    api_key_helper: Option<String>,
    env: Option<HashMap<String, serde_json::Value>>,
}

/// `~/.claude/settings.json` with `apiKeyHelper`, or an `env` block that sets
/// `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN`.
fn claude_settings_configure_api_key(raw: Option<&str>) -> bool {
    let Some(file) = raw.and_then(|raw| serde_json::from_str::<ClaudeSettingsFile>(raw).ok())
    else {
        return false;
    };
    let helper = file
        .api_key_helper
        .is_some_and(|helper| !helper.trim().is_empty());
    let env_key = file.env.is_some_and(|env| {
        ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
            .into_iter()
            .any(|name| {
                env.get(name)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|value| !value.is_empty())
            })
    });
    helper || env_key
}

/// Status and body, whatever the status: the caller decides what a refusal means.
fn claude_usage_request(
    token: &str,
    send: &mut dyn FnMut(&HttpsCall<'_>) -> HttpsAnswer,
) -> Result<(u32, Vec<u8>), FetchErrorKind> {
    let headers = bearer_headers(token, "anthropic-beta: oauth-2025-04-20\r\n")
        .ok_or(FetchErrorKind::AuthMissing)?;
    send(&HttpsCall {
        host: "api.anthropic.com",
        path: "/api/oauth/usage",
        headers: &headers,
        payload: None,
        maximum_bytes: 16 * 1_024,
    })
    .map_err(|_| FetchErrorKind::Transport)
}

fn refresh_claude_credentials(
    claude_dir: &Path,
    creds: &mut ClaudeCreds,
    send: &mut dyn FnMut(&HttpsCall<'_>) -> HttpsAnswer,
) -> bool {
    let Some(refresh_token) = creds.refresh_token.as_deref() else {
        return false;
    };
    if !is_safe_header_value(refresh_token) {
        return false;
    }
    let payload = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_OAUTH_CLIENT_ID,
    })
    .to_string();
    let headers = "Content-Type: application/json\r\n";
    for host in ["platform.claude.com", "console.anthropic.com"] {
        let Ok((status, body)) = send(&HttpsCall {
            host,
            path: "/v1/oauth/token",
            headers,
            payload: Some(payload.as_bytes()),
            maximum_bytes: 8 * 1_024,
        }) else {
            continue;
        };
        if status == 404 || status == 405 {
            continue;
        }
        if status != 200 {
            return false;
        }
        let Ok(text) = String::from_utf8(body) else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<OAuthTokenResponse>(&text) else {
            return false;
        };
        let Some(access) = parsed.access_token.filter(|token| !token.is_empty()) else {
            return false;
        };
        if !is_safe_header_value(&access) {
            return false;
        }
        creds.access_token = access;
        if let Some(next) = parsed.refresh_token.filter(|token| !token.is_empty()) {
            if !is_safe_header_value(&next) {
                return false;
            }
            creds.refresh_token = Some(next);
        }
        creds.expires_at_ms = Some(parsed.expires_at.map_or_else(
            || {
                unix_now_ms()
                    .saturating_add(parsed.expires_in.unwrap_or(3_600).saturating_mul(1_000))
            },
            normalize_expiry_ms,
        ));
        return persist_claude_credentials(claude_dir, creds);
    }
    false
}

#[derive(Deserialize)]
struct CodexAuthFile {
    auth_mode: Option<String>,
    #[serde(rename = "OPENAI_API_KEY")]
    openai_api_key: Option<String>,
    tokens: Option<CodexAuthTokens>,
}

impl CodexAuthFile {
    /// Codex on an OpenAI API key, per openai/codex `AuthDotJson`
    /// (`codex-rs/login/src/auth/storage.rs`, 13ab0b254): `auth_mode` is
    /// `apikey`; files written before `auth_mode` have `OPENAI_API_KEY` and
    /// no ChatGPT `tokens`. Other modes (ChatGPT, Bedrock, headers, …) are not.
    fn uses_api_key(&self) -> bool {
        match self.auth_mode.as_deref() {
            Some(mode) => mode == "apikey",
            None => {
                self.tokens.is_none()
                    && self
                        .openai_api_key
                        .as_deref()
                        .is_some_and(|key| !key.is_empty())
            }
        }
    }
}

#[derive(Deserialize)]
struct CodexAuthTokens {
    access_token: Option<String>,
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct WhamUsageResponse {
    plan_type: Option<String>,
    rate_limit: Option<WhamRateLimit>,
    rate_limit_reset_credits: Option<ResetCredits>,
}

#[derive(Deserialize)]
struct ResetCredits {
    available_count: Option<i64>,
}

#[derive(Deserialize)]
struct WhamRateLimit {
    primary_window: Option<WhamWindow>,
    secondary_window: Option<WhamWindow>,
}

#[derive(Deserialize)]
struct WhamWindow {
    used_percent: Option<f64>,
    limit_window_seconds: Option<u64>,
    reset_at: Option<f64>,
}

fn fetch_codex_wham_limits(codex_home: &Path) -> Result<ProviderUsage, FetchErrorKind> {
    let raw =
        read_regular_file(&codex_home.join("auth.json")).ok_or(FetchErrorKind::AuthMissing)?;
    let file: CodexAuthFile = serde_json::from_str(&raw).map_err(|_| FetchErrorKind::Parse)?;
    if file.uses_api_key() {
        // No ChatGPT plan or limits to fetch; the heading becomes `OpenAI API`.
        let mut usage = ProviderUsage::default();
        usage.set_api_access();
        return Ok(usage);
    }
    let tokens = file.tokens.ok_or(FetchErrorKind::AuthMissing)?;
    let access = tokens
        .access_token
        .filter(|token| !token.is_empty())
        .ok_or(FetchErrorKind::AuthMissing)?;
    let account = tokens
        .account_id
        .filter(|id| !id.is_empty())
        .ok_or(FetchErrorKind::AuthMissing)?;
    if !is_safe_header_value(&access) || !is_safe_header_value(&account) {
        return Err(FetchErrorKind::AuthMissing);
    }
    let (status, body) = super::update::https_get(
        "chatgpt.com",
        "/backend-api/wham/usage",
        &format!(
            "Authorization: Bearer {access}\r\nChatGPT-Account-Id: {account}\r\nAccept: application/json\r\n"
        ),
        16 * 1_024,
    )
    .map_err(|_| FetchErrorKind::Transport)?;
    if status != 200 {
        return Err(FetchErrorKind::HttpStatus);
    }
    let text = String::from_utf8(body).map_err(|_| FetchErrorKind::Parse)?;
    parse_wham_usage_response(&text).ok_or(FetchErrorKind::Parse)
}

pub fn parse_wham_usage_response(body: &str) -> Option<ProviderUsage> {
    let parsed: WhamUsageResponse = serde_json::from_str(body).ok()?;
    let mut usage = ProviderUsage {
        banked_reset_available: reset_credit_count(parsed.rate_limit_reset_credits),
        ..ProviderUsage::default()
    };
    if let Some(rate) = parsed.rate_limit {
        usage.primary = rate.primary_window.and_then(wham_window);
        usage.secondary = rate.secondary_window.and_then(wham_window);
    }
    if let Some(plan) = parsed.plan_type {
        usage.set_chatgpt_plan(&plan);
    }
    if usage.primary.is_none()
        && usage.secondary.is_none()
        && usage.banked_reset_available.is_none()
    {
        None
    } else {
        Some(usage)
    }
}

fn reset_credit_count(credits: Option<ResetCredits>) -> Option<u16> {
    let count = credits?.available_count?;
    u16::try_from(count).ok()
}

fn wham_window(window: WhamWindow) -> Option<LimitWindow> {
    let used = window.used_percent?;
    Some(LimitWindow {
        used_tenths: (used * 10.0).round().clamp(0.0, 1000.0) as u16,
        resets_at_ms: window
            .reset_at
            .map(|seconds| (seconds * 1000.0) as u64)
            .unwrap_or(0),
        window_minutes: window
            .limit_window_seconds
            .map(|seconds| (seconds / 60) as u16)
            .unwrap_or(0),
    })
}

fn apply_provider_limits(target: &mut ProviderUsage, limits: ProviderUsage) {
    target.primary = limits.primary;
    target.secondary = limits.secondary;
    target.fable = limits.fable;
    target.banked_reset_available = limits.banked_reset_available;
    if limits.plan_len != 0 {
        target.plan = limits.plan;
        target.plan_len = limits.plan_len;
    } else if target.is_api_access() {
        // A login replaced the API key. Its unknown plan must not keep "API".
        target.plan_len = 0;
    }
}

fn is_subscription_limits(usage: &ProviderUsage) -> bool {
    usage.secondary.is_some()
        || usage
            .primary
            .is_some_and(|window| window.window_minutes > 0 && window.window_minutes <= 300)
}

pub fn parse_claude_usage_response(body: &str, plan: Option<&str>) -> Option<ProviderUsage> {
    let parsed: ClaudeUsageResponse = serde_json::from_str(body).ok()?;
    let fable = extract_fable_window(&parsed);
    let mut usage = ProviderUsage {
        primary: claude_window(parsed.five_hour, 300),
        secondary: claude_window(parsed.seven_day, 10_080),
        fable,
        ..ProviderUsage::default()
    };
    if let Some(plan) = plan {
        usage.set_plan(plan);
    }
    if usage.primary.is_none() && usage.secondary.is_none() && usage.fable.is_none() {
        None
    } else {
        Some(usage)
    }
}

fn extract_fable_window(parsed: &ClaudeUsageResponse) -> Option<LimitWindow> {
    if let Some(window) = claude_window(parsed.seven_day_fable.clone(), 10_080) {
        return Some(window);
    }
    for scoped in &parsed.model_scoped {
        if !is_fable_label(scoped.display_name.as_deref()) {
            continue;
        }
        if let Some(window) = claude_scoped_window(
            scoped.utilization,
            scoped.percent,
            scoped.resets_at.as_deref(),
        ) {
            return Some(window);
        }
    }
    for limit in &parsed.limits {
        if !limit
            .kind
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("weekly_scoped"))
        {
            continue;
        }
        let name = limit
            .scope
            .as_ref()
            .and_then(|scope| scope.model.as_ref())
            .and_then(|model| model.display_name.as_deref());
        if !is_fable_label(name) {
            continue;
        }
        if let Some(window) =
            claude_scoped_window(limit.utilization, limit.percent, limit.resets_at.as_deref())
        {
            return Some(window);
        }
    }
    None
}

fn is_fable_label(name: Option<&str>) -> bool {
    name.is_some_and(|label| label.to_ascii_lowercase().contains("fable"))
}

fn claude_scoped_window(
    utilization: Option<f64>,
    percent: Option<f64>,
    resets_at: Option<&str>,
) -> Option<LimitWindow> {
    claude_window(
        Some(ClaudeUsageWindow {
            utilization: utilization.or(percent),
            resets_at: resets_at.map(str::to_owned),
        }),
        10_080,
    )
}

fn claude_window(window: Option<ClaudeUsageWindow>, minutes: u16) -> Option<LimitWindow> {
    let window = window?;
    let used = window.utilization?;
    Some(LimitWindow {
        used_tenths: (used * 10.0).round().clamp(0.0, 1000.0) as u16,
        resets_at_ms: window
            .resets_at
            .as_deref()
            .and_then(parse_timestamp)
            .unwrap_or(0),
        window_minutes: minutes,
    })
}

fn parse_timestamp(value: &str) -> Option<u64> {
    parse_rfc3339_ms(value)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) fn timezone_bias_minutes() -> i32 {
    let mut info = TIME_ZONE_INFORMATION::default();
    let zone_id = unsafe { GetTimeZoneInformation(&mut info) };
    windows_tz_bias_minutes(info.Bias, info.StandardBias, info.DaylightBias, zone_id)
}

fn day_window(now_ms: u64) -> DayWindow {
    let mut time_zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
    if unsafe { GetDynamicTimeZoneInformation(&mut time_zone) } == u32::MAX {
        time_zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
    }
    let (year, month, day) =
        local_date_in_zone(now_ms, &time_zone).unwrap_or_else(|| local_ymd(now_ms, 0));
    DayWindow {
        time_zone,
        #[cfg(test)]
        bias_minutes: timezone_bias_minutes(),
        today: ymd_key(year, month, day),
        month_start: ymd_key(year, month, 1),
    }
}

fn local_date_in_zone(unix_ms: u64, zone: &DYNAMIC_TIME_ZONE_INFORMATION) -> Option<(i32, u8, u8)> {
    let ticks = unix_ms
        .checked_mul(10_000)?
        .checked_add(116_444_736_000_000_000)?;
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // The Ex API uses the dynamic rules for the event's year, not today's bias.
    // https://learn.microsoft.com/windows/win32/api/timezoneapi/nf-timezoneapi-systemtimetotzspecificlocaltimeex
    if unsafe { FileTimeToSystemTime(&file_time, &mut utc) } == 0 {
        return None;
    }
    let converted = if zone.TimeZoneKeyName[0] == 0 {
        let fixed = TIME_ZONE_INFORMATION {
            Bias: zone.Bias,
            StandardBias: zone.StandardBias,
            DaylightBias: zone.DaylightBias,
            StandardDate: zone.StandardDate,
            DaylightDate: zone.DaylightDate,
            ..Default::default()
        };
        unsafe { SystemTimeToTzSpecificLocalTime(&fixed, &utc, &mut local) }
    } else {
        unsafe { SystemTimeToTzSpecificLocalTimeEx(zone, &utc, &mut local) }
    };
    if converted == 0 {
        return None;
    }
    Some((i32::from(local.wYear), local.wMonth as u8, local.wDay as u8))
}

fn previous_month_start(window: DayWindow) -> u32 {
    let year = (window.month_start / 10_000) as i32;
    let month = ((window.month_start / 100) % 100) as u8;
    let (year, month) = previous_month(year, month);
    ymd_key(year, month, 1)
}

fn previous_month(year: i32, month: u8) -> (i32, u8) {
    if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    }
}

fn codex_month_dir(home: &Path, year: i32, month: u8) -> PathBuf {
    home.join("sessions")
        .join(year.to_string())
        .join(format!("{month:02}"))
}

/// Enqueue Codex `sessions/{year}/{month}` dirs of the current and previous
/// calendar years: only those touched within `max_age_ms`, or every one when
/// it is `None`. Metadata only — never a full-history JSONL scan.
fn queue_codex_month_dirs(
    discover: &mut VecDeque<PathBuf>,
    home: &Path,
    year: i32,
    now_ms: u64,
    max_age_ms: Option<u64>,
) {
    for walk_year in [year, year - 1] {
        let year_dir = home.join("sessions").join(walk_year.to_string());
        let Ok(entries) = fs::read_dir(&year_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            if let Some(max_age_ms) = max_age_ms {
                let Some(mtime_ms) = path_mtime_ms(&path) else {
                    continue;
                };
                if now_ms.saturating_sub(mtime_ms) > max_age_ms {
                    continue;
                }
            }
            if !discover.contains(&path) {
                discover.push_back(path);
            }
        }
    }
}

fn checkpoint_disk_path(claude_dir: &Path, codex_home: &Path, key: &FileCheckpointKey) -> PathBuf {
    let (root, logical_id) = match key {
        FileCheckpointKey::Claude(id) => (claude_dir, id.as_str()),
        FileCheckpointKey::Codex(id) => (codex_home, id.as_str()),
    };
    let mut path = root.to_path_buf();
    for part in logical_id.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            continue;
        }
        path.push(part);
    }
    path
}

fn file_logical_id(
    path: &Path,
    claude_dir: &Path,
    codex_home: &Path,
    kind: SourceKind,
) -> Option<String> {
    match file_checkpoint_key(path, claude_dir, codex_home, kind)? {
        FileCheckpointKey::Claude(id) | FileCheckpointKey::Codex(id) => Some(id),
    }
}

fn file_checkpoint_key(
    path: &Path,
    claude_dir: &Path,
    codex_home: &Path,
    kind: SourceKind,
) -> Option<FileCheckpointKey> {
    let relative = match kind {
        SourceKind::Claude => path.strip_prefix(claude_dir).ok()?,
        SourceKind::Codex => path.strip_prefix(codex_home).ok()?,
    };
    let normalized = relative.to_string_lossy().replace('\\', "/");
    Some(match kind {
        SourceKind::Claude => FileCheckpointKey::Claude(normalized),
        SourceKind::Codex => FileCheckpointKey::Codex(normalized),
    })
}

fn restored_cursor_offset(
    checkpoint: &HashMap<FileCheckpointKey, UsageCursor>,
    path: &Path,
    claude_dir: &Path,
    codex_home: &Path,
    kind: SourceKind,
    size: u64,
    identity: (Option<u64>, Option<FileId>),
) -> (u64, Option<CursorRebuildReason>) {
    let (prefix, file_id) = identity;
    let Some(key) = file_checkpoint_key(path, claude_dir, codex_home, kind) else {
        return (0, None);
    };
    let Some(cursor) = checkpoint.get(&key) else {
        return (0, None);
    };
    if size < cursor.size || size < cursor.offset {
        return (0, Some(CursorRebuildReason::SizeShrunk));
    }
    if matches!((cursor.file_id, file_id.map(FileId::durable)), (Some(stored), Some(current)) if stored != current)
    {
        return (0, Some(CursorRebuildReason::FileIdChanged));
    }
    if let (Some(stored), Some(current)) = (cursor.prefix, prefix) {
        if stored != current {
            return (0, Some(CursorRebuildReason::PrefixChanged));
        }
    }
    (cursor.offset.min(size), None)
}

/// What a Claude request adds to the totals.
fn counted_share(day: u32, model: &str, usage: TokenUsage) -> CountedShare {
    let day_iso = ymd_iso(
        (day / 10_000) as i32,
        (day / 100 % 100) as u8,
        (day % 100) as u8,
    );
    CountedShare {
        day,
        total_tokens: usage.total_tokens(),
        contrib: FileDayContrib {
            nanos: cost_nanos(model, usage, Some(&day_iso)).unwrap_or(0),
            input: usage.processed_input_tokens(),
            output: usage.processed_output_tokens(),
        },
    }
}

/// Adds a stored contribution back to an aggregate rebuilt without its file.
fn add_file_contrib(target: &mut ProviderUsage, today: u32, days: &[(u32, FileDayContrib)]) {
    for (day, contrib) in days {
        target.add_month_nanos(contrib.nanos);
        if *day == today {
            target.add_today_nanos(contrib.nanos);
        }
        target.month_input_tokens = target.month_input_tokens.saturating_add(contrib.input);
        target.month_output_tokens = target.month_output_tokens.saturating_add(contrib.output);
    }
}

/// Removes a source file's recorded contribution from the aggregate: each
/// contributed day's nanos (month scope, plus today scope when the day is
/// still today) and its month token counters.
fn subtract_file_contrib(
    target: &mut ProviderUsage,
    today: u32,
    days: impl IntoIterator<Item = (u32, FileDayContrib)>,
) {
    for (day, contrib) in days {
        target.subtract_month_nanos(contrib.nanos);
        if day == today {
            target.subtract_today_nanos(contrib.nanos);
        }
        target.month_input_tokens = target.month_input_tokens.saturating_sub(contrib.input);
        target.month_output_tokens = target.month_output_tokens.saturating_sub(contrib.output);
    }
}

/// Signed per-day contribution delta accumulated while applying a chunk, so a
/// superseding usage can net against earlier ticks before it merges.
#[derive(Default)]
struct ContribDelta {
    nanos: i128,
    input: i128,
    output: i128,
}

fn apply_signed_delta(value: u64, delta: i128) -> u64 {
    if delta >= 0 {
        value.saturating_add(delta.min(i128::from(u64::MAX)) as u64)
    } else {
        value.saturating_sub((-delta).min(i128::from(u64::MAX)) as u64)
    }
}

fn cursor_rebuild_reason(
    cursor: &FileCursor,
    size: u64,
    mtime_ms: u64,
    prefix: Option<u64>,
    file_id: Option<FileId>,
) -> Option<CursorRebuildReason> {
    if size < cursor.offset {
        return Some(CursorRebuildReason::SizeShrunk);
    }
    let prefix_changed = matches!((cursor.last_prefix, prefix), (Some(previous), Some(current)) if previous != current);
    let file_id_changed = matches!((cursor.last_file_id, file_id), (Some(previous), Some(current)) if previous != current);
    if file_id_changed && prefix_changed {
        return Some(CursorRebuildReason::FileIdAndPrefixChanged);
    }
    if file_id_changed {
        return Some(CursorRebuildReason::FileIdChanged);
    }
    if prefix_changed {
        return Some(CursorRebuildReason::PrefixChanged);
    }
    // Same size + mtime move is a hint, not a complete rewrite detector.
    // Prefix/FileId can miss an in-place rewrite past the first 64 bytes.
    if size == cursor.offset && size == cursor.size && mtime_ms != cursor.mtime_ms {
        return Some(CursorRebuildReason::SameSizeRewriteHint);
    }
    None
}

fn path_mtime_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

fn path_size_mtime(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    Some((meta.len(), mtime))
}

#[cfg(test)]
mod tests {
    use super::{
        apply_provider_limits, claude_access_without_login, claude_plan_slug,
        claude_settings_configure_api_key, day_window, fetch_claude_limits,
        fetch_codex_wham_limits, is_current_month, is_safe_header_value, is_subscription_limits,
        parse_claude_line, parse_claude_usage_response, parse_codex_limits_line, parse_codex_model,
        parse_codex_usage_line, parse_timestamp, parse_wham_usage_response,
        persist_claude_credentials, read_claude_credentials, read_regular_file, unix_now_ms,
        CodexAuthFile, FetchErrorKind, FileCursor, OtakSnapshot, ProviderSnapshot, SourceKind,
        UsageCollector, UsageTick,
    };
    use crate::core::{
        local_hms, local_ymd, CursorKind, CursorRebuildReason, FileDayContrib, RescanReason,
        UsageCursor, PRICING_REVISION,
    };
    use std::{
        collections::HashMap,
        fs,
        path::{Path, PathBuf},
        ptr,
    };

    #[test]
    fn component_cache_snapshot_status_reports_the_last_read_outcome() {
        use super::CacheSnapshotStatus;
        use crate::windows::otak_snapshot::SnapshotRejection;
        let root = std::env::temp_dir().join("run-dog-otak-cache-status-test");
        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        assert_eq!(collector.otak_cache_status, CacheSnapshotStatus::Unchecked);
        assert_eq!(
            collector.diagnostic_source().cache_snapshot.as_str(),
            "unchecked"
        );
        collector.record_otak_read(Err(SnapshotRejection::Usage));
        assert_eq!(
            collector.otak_cache_status,
            CacheSnapshotStatus::Rejected(SnapshotRejection::Usage)
        );
        assert_eq!(
            collector.diagnostic_source().cache_snapshot.reason(),
            Some("usage")
        );
        assert!(collector.otak_cache_floor.is_none());

        let source = OtakSnapshot {
            updated_at_ms: unix_now_ms(),
            claude: Some(ProviderSnapshot {
                today_cost_nanos: 1_000_000_000,
                ..ProviderSnapshot::default()
            }),
            codex: None,
            unknown_usage_fields: 3,
        };
        collector.record_otak_read(Ok(source));
        assert_eq!(collector.otak_cache_status, CacheSnapshotStatus::Accepted);
        assert_eq!(collector.diagnostic_source().cache_floor, Some(source));
        collector.record_otak_read(Ok(source));
        assert_eq!(collector.otak_cache_status, CacheSnapshotStatus::Unchanged);
        assert_eq!(collector.diagnostic_source().cache_snapshot.reason(), None);

        // A later rejection keeps the floor and says why it is not newer.
        collector.record_otak_read(Err(SnapshotRejection::FenceChanged));
        let diagnostics = collector.diagnostic_source();
        assert_eq!(diagnostics.cache_snapshot.as_str(), "rejected");
        assert_eq!(diagnostics.cache_snapshot.reason(), Some("fence-changed"));
        assert_eq!(diagnostics.cache_floor, Some(source));
    }

    #[test]
    fn component_otak_cache_floors_are_independent_of_local_accounting() {
        let root = std::env::temp_dir().join("run-dog-otak-cache-reconcile-test");
        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        let window = day_window(unix_now_ms());
        collector.catch_up = false;
        collector.snapshot.claude.add_month_nanos(1_500_000_000_000);
        collector.snapshot.claude.add_today_nanos(4_880_000_000);
        collector.snapshot.codex.add_month_nanos(2_870_620_000_000);
        collector.snapshot.codex.add_today_nanos(42_760_000_000);
        let source = OtakSnapshot {
            updated_at_ms: unix_now_ms(),
            claude: Some(ProviderSnapshot {
                month_cost_nanos: 3_000_000_000_000,
                today_cost_nanos: 106_000_000_000,
                month_input_tokens: 5_000_000_000,
                month_output_tokens: 30_000_000,
            }),
            codex: Some(ProviderSnapshot {
                month_cost_nanos: 8_206_370_000_000,
                today_cost_nanos: 49_480_000_000,
                month_input_tokens: 4_000_000_000,
                month_output_tokens: 20_000_000,
            }),
            unknown_usage_fields: 0,
        };
        collector.files.insert(
            root.join("codex/session.jsonl"),
            FileCursor {
                active_month: window.month_start,
                size: 1,
                mtime_ms: source.updated_at_ms + 1,
                offset: 1,
                discard_offset: None,
                last_stat_ms: 0,
                last_model: None,
                dedupe: Default::default(),
                last_prefix: None,
                last_file_id: None,
                waiting_incomplete: false,
                kind: SourceKind::Codex,
                contrib_days: HashMap::new(),
            },
        );
        assert!(collector.reconcile_otak_snapshot(source));
        assert_eq!(collector.snapshot.claude.today_cost_nanos, 4_880_000_000);
        assert_eq!(collector.snapshot.codex.month_cost_nanos, 2_870_620_000_000);
        assert_eq!(
            collector.snapshot().claude.today_cost_nanos,
            source.claude.unwrap().today_cost_nanos
        );
        assert_eq!(
            collector.snapshot().codex.month_cost_nanos,
            source.codex.unwrap().month_cost_nanos
        );
        assert_eq!(
            collector.snapshot().codex.today_cost_nanos,
            source.codex.unwrap().today_cost_nanos
        );
        assert!(!collector.reconcile_otak_snapshot(source));
        let restored = crate::core::UsageState::decode(&collector.build_state(window).encode())
            .expect("durable local-only aggregate");
        assert_eq!(restored.aggregate.codex_cache_reconciled_month, None);
        assert_eq!(
            restored.aggregate.snapshot.codex.month_cost_nanos,
            2_870_620_000_000
        );
        assert_eq!(
            restored.aggregate.snapshot.claude.today_cost_nanos,
            4_880_000_000
        );
        collector.snapshot.codex.add_month_nanos(10_000_000_000);
        collector.snapshot.codex.add_today_nanos(10_000_000_000);
        collector.snapshot.claude.add_today_nanos(10_000_000_000);
        assert_eq!(
            collector.snapshot().codex.month_cost_nanos,
            source.codex.unwrap().month_cost_nanos
        );
        assert_eq!(
            collector.snapshot().claude.today_cost_nanos,
            source.claude.unwrap().today_cost_nanos
        );
        let updated = OtakSnapshot {
            updated_at_ms: source.updated_at_ms + 1,
            codex: Some(ProviderSnapshot {
                month_cost_nanos: source.codex.unwrap().month_cost_nanos + 10_000_000_000,
                today_cost_nanos: source.codex.unwrap().today_cost_nanos + 10_000_000_000,
                ..source.codex.unwrap()
            }),
            ..source
        };
        assert!(collector.reconcile_otak_snapshot(updated));
        assert_eq!(
            collector.snapshot().codex.month_cost_nanos,
            updated.codex.unwrap().month_cost_nanos
        );
        collector.snapshot.claude.add_today_nanos(110_000_000_000);
        assert_eq!(
            collector.snapshot().claude.today_cost_nanos,
            collector.snapshot.claude.today_cost_nanos,
            "local usage above the floor wins"
        );
    }

    #[test]
    fn component_checkpoint_priced_by_another_table_rebuilds_the_month() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-pricing-revision-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let window = day_window(unix_now_ms());
        let stale_cursor = || UsageCursor {
            kind: CursorKind::Claude,
            logical_id: "projects/p/session.jsonl".into(),
            offset: 12,
            size: 12,
            file_id: Some([1, 2, 3]),
            prefix: Some(42),
            last_model: None,
            seen_keys: Vec::new(),
            claude_pending: Vec::new(),
            contrib_days: vec![(
                window.today,
                FileDayContrib {
                    nanos: 147_470_000_000,
                    input: 10,
                    output: 20,
                },
            )],
            active_month: Some(window.month_start),
        };
        let priced_state = |collector: &UsageCollector, pricing_revision: u32| {
            let mut state = collector.build_state(window);
            state.pricing_revision = pricing_revision;
            state.aggregate.catch_up_done = true;
            state
                .aggregate
                .snapshot
                .claude
                .add_month_nanos(147_470_000_000);
            state.cursors.push(stale_cursor());
            state
        };

        // A checkpoint without the field (0) or from any other revision was
        // priced by a different table: drop the totals and replay the month
        // from the log, which is still on disk.
        let log = root.join("claude").join("projects/p/session.jsonl");
        fs::create_dir_all(log.parent().expect("log folder")).expect("log folder");
        fs::write(&log, "{}\n").expect("log");
        for other in [0, PRICING_REVISION + 1] {
            let mut collector =
                UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
            let state = priced_state(&collector, other);
            collector.apply_state(window, state);
            assert!(collector.catch_up, "revision {other}");
            assert_eq!(collector.snapshot.claude.month_cost_nanos, 0);
            assert!(collector.file_checkpoint.is_empty());
            assert!(collector.checkpoint_dirty);
            assert_eq!(
                collector.diagnostics().rescan_reason,
                RescanReason::PricingRevision as u64
            );
        }

        // The same revision restores the totals without a replay.
        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        let state = priced_state(&collector, PRICING_REVISION);
        assert_eq!(
            state.pricing_revision,
            collector.build_state(window).pricing_revision
        );
        collector.apply_state(window, state);
        assert!(!collector.catch_up);
        assert_eq!(collector.snapshot.claude.month_cost_nanos, 147_470_000_000);
        assert_eq!(collector.file_checkpoint.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_old_imported_checkpoint_rebuilds_local_only_aggregate() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-old-cache-marker-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let window = day_window(unix_now_ms());
        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        let mut old_state = collector.build_state(window);
        old_state.schema_version = 5;
        old_state.aggregate.catch_up_done = false;
        old_state.aggregate.codex_cache_reconciled_month = Some(window.month_start);
        old_state
            .aggregate
            .snapshot
            .codex
            .add_month_nanos(176_750_000_000);
        old_state.cursors.push(UsageCursor {
            kind: CursorKind::Codex,
            logical_id: "sessions/2026/09/23/session.jsonl".into(),
            offset: 12,
            size: 12,
            file_id: Some([1, 2, 3]),
            prefix: Some(42),
            last_model: None,
            seen_keys: Vec::new(),
            claude_pending: Vec::new(),
            contrib_days: Vec::new(),
            active_month: Some(window.month_start),
        });

        collector.apply_state(window, old_state);
        assert!(collector.catch_up);
        assert_eq!(collector.snapshot.codex.month_cost_nanos, 0);
        assert!(collector.file_checkpoint.is_empty());
        assert!(collector.checkpoint_dirty);
    }

    impl UsageCollector {
        fn test_file_offset(&self, path: &Path) -> Option<u64> {
            self.files.get(path).map(|cursor| cursor.offset)
        }

        fn test_force_restat(&mut self) {
            for cursor in self.files.values_mut() {
                cursor.last_stat_ms = 0;
            }
        }

        fn test_store_root(&self) -> Option<PathBuf> {
            self.store.as_ref().map(|store| store.root().to_path_buf())
        }

        fn test_last_model(&self, path: &Path) -> Option<String> {
            self.files
                .get(path)
                .and_then(|cursor| cursor.last_model.clone())
        }

        fn test_seen_keys(&self, path: &Path) -> Vec<crate::core::UsageDedupeKey> {
            self.files
                .get(path)
                .map(|cursor| cursor.dedupe.seen_keys())
                .unwrap_or_default()
        }

        fn test_mark_file_cold(&mut self, path: &Path) {
            if let Some(cursor) = self.files.get_mut(path) {
                cursor.mtime_ms = 1;
                cursor.last_stat_ms = 0;
            }
        }

        fn test_fail_file_id_for(&mut self, path: &Path) {
            self.fail_file_id_path = Some(path.to_path_buf());
        }

        fn test_complete_fetch(
            &mut self,
            kind: crate::core::ProviderFetchKind,
            usage: Option<crate::core::ProviderUsage>,
            error: Option<crate::core::FetchErrorKind>,
        ) -> bool {
            let now = unix_now_ms();
            let slot = match kind {
                crate::core::ProviderFetchKind::Claude => &mut self.claude_fetch,
                crate::core::ProviderFetchKind::Codex => &mut self.codex_fetch,
            };
            let generation = if slot.state.request_generation == 0 || !slot.state.in_flight {
                crate::core::start_fetch(&mut slot.state, now)
            } else {
                slot.state.request_generation
            };
            self.apply_remote_outcome(
                kind,
                super::SlotOutcome {
                    generation,
                    usage,
                    error,
                    observed_at_ms: now,
                },
                now,
            )
        }

        fn test_fetch_freshness(
            &self,
            kind: crate::core::ProviderFetchKind,
        ) -> crate::core::LimitsFreshness {
            match kind {
                crate::core::ProviderFetchKind::Claude => self.claude_fetch.state.freshness,
                crate::core::ProviderFetchKind::Codex => self.codex_fetch.state.freshness,
            }
        }

        fn test_mark_spawn_failure(&mut self, kind: crate::core::ProviderFetchKind) {
            let now = unix_now_ms();
            let slot = match kind {
                crate::core::ProviderFetchKind::Claude => &mut self.claude_fetch,
                crate::core::ProviderFetchKind::Codex => &mut self.codex_fetch,
            };
            let _ = crate::core::start_fetch(&mut slot.state, now);
            crate::core::record_spawn_failure(&mut slot.state, now);
        }

        fn test_remember_codex(&mut self, logical_id: &str) {
            self.file_checkpoint.insert(
                crate::core::FileCheckpointKey::Codex(logical_id.to_owned()),
                crate::core::UsageCursor {
                    active_month: None,
                    file_id: None,
                    kind: crate::core::CursorKind::Codex,
                    logical_id: logical_id.to_owned(),
                    offset: 0,
                    size: 0,
                    prefix: None,
                    last_model: None,
                    seen_keys: Vec::new(),
                    claude_pending: Vec::new(),
                    contrib_days: Vec::new(),
                },
            );
        }
    }

    fn sample_limit_usage(used_tenths: u16) -> crate::core::ProviderUsage {
        crate::core::ProviderUsage {
            primary: Some(crate::core::LimitWindow {
                used_tenths,
                resets_at_ms: unix_now_ms().saturating_add(3_600_000),
                window_minutes: 300,
            }),
            ..crate::core::ProviderUsage::default()
        }
    }

    fn current_stamp() -> String {
        stamp_at(unix_now_ms())
    }

    fn stamp_at(unix_ms: u64) -> String {
        let (year, month, day) = local_ymd(unix_ms, 0);
        let (hour, minute) = local_hms(unix_ms, 0);
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z")
    }

    fn stable_test_now() -> u64 {
        const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
        const NOON_MS: u64 = 12 * 60 * 60 * 1_000;
        let actual = unix_now_ms();
        let target_day = super::day_window(actual).today;
        let mut candidate = actual - actual % DAY_MS + NOON_MS;
        while super::day_window(candidate).today < target_day {
            candidate = candidate.saturating_add(DAY_MS);
        }
        while super::day_window(candidate).today > target_day {
            candidate = candidate.saturating_sub(DAY_MS);
        }
        candidate
    }

    fn claude_usage_line(id: &str, stamp: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{stamp}","requestId":"{id}","message":{{"id":"{id}","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
        )
    }

    fn claude_usage_line_with_len(id: &str, stamp: &str, target: usize) -> String {
        let prefix = format!(
            r#"{{"type":"assistant","timestamp":"{stamp}","requestId":"{id}","message":{{"id":"{id}","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}},"pad":""#
        );
        let suffix = "\"}";
        let pad = target.saturating_sub(prefix.len() + suffix.len());
        format!("{prefix}{}{suffix}", "x".repeat(pad))
    }

    fn tick_idle(collector: &mut UsageCollector) -> UsageTick {
        let mut last = UsageTick::MoreWork;
        for _ in 0..64 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && !collector.catch_up {
                break;
            }
        }
        last
    }

    fn new_claude_collector(root: &Path) -> UsageCollector {
        UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false)
    }

    fn new_persisted_collector(root: &Path, store_root: PathBuf) -> UsageCollector {
        UsageCollector::with_dirs_and_store(
            root.join("claude"),
            root.join("codex"),
            Some(super::FileUsageStore::at(store_root)),
        )
    }

    #[test]
    fn deleted_cursors_retire_in_bounded_batches_and_survive_restart_mid_sweep() {
        let root = std::env::temp_dir().join(format!("rundog-retirement-{}", std::process::id()));
        let store_root = root.join("store");
        let mut collector = new_persisted_collector(&root, store_root.clone());
        let now = unix_now_ms();
        let window = super::day_window(now);
        for index in 0..13 {
            write_codex_session(
                &root,
                &format!("{index}.jsonl"),
                &[token_count_line(&current_stamp(), 100, 0, 10, 100, 0, 10)],
            );
        }
        tick_idle(&mut collector);
        assert_eq!(collector.files.len(), 13);
        assert_eq!(collector.file_checkpoint.len(), 13);
        let snapshot = collector.snapshot;
        for path in collector.files.keys() {
            fs::remove_file(path).unwrap();
        }
        collector.queue_retirement();
        while !collector.retirement.is_empty() {
            collector.retire_obsolete_paths(window);
        }
        assert_eq!(
            collector.files.len(),
            13,
            "current-month missing files may return"
        );
        assert_eq!(collector.snapshot, snapshot);

        let mut next = window;
        next.month_start = if window.month_start / 100 % 100 == 12 {
            window.month_start + 8_900
        } else {
            window.month_start + 100
        };
        next.today = next.month_start;
        collector.reset_if_month_changed(next);
        collector.reset_if_day_changed(next);
        collector.retire_obsolete_paths(next);
        assert_eq!(collector.files.len(), 13 - super::MAX_RETIRE_PER_TICK);
        assert_eq!(collector.file_checkpoint.len(), collector.files.len());
        collector.persist_checkpoint_if_needed(next);
        let crate::core::LoadStatus::Loaded(state) = collector.store.as_ref().unwrap().load()
        else {
            panic!("durable checkpoint missing");
        };
        let mut restarted = new_persisted_collector(&root, store_root);
        restarted.apply_state(next, state);
        assert_eq!(
            restarted.file_checkpoint.len(),
            13 - super::MAX_RETIRE_PER_TICK
        );
        while !restarted.retirement.is_empty() {
            restarted.retire_obsolete_paths(next);
        }
        restarted.persist_checkpoint_if_needed(next);
        let crate::core::LoadStatus::Loaded(state) = restarted.store.as_ref().unwrap().load()
        else {
            panic!("durable checkpoint missing");
        };
        assert!(state.cursors.is_empty());
        assert!(restarted.files.is_empty() && restarted.pending.is_empty());
        assert_eq!(restarted.snapshot.codex.month_input_tokens, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_checkpoint_keeps_current_month_offsets_when_missing_file_returns() {
        let root =
            std::env::temp_dir().join(format!("rundog-retirement-return-{}", std::process::id()));
        let path = write_codex_session(
            &root,
            "session.jsonl",
            &[token_count_line(&current_stamp(), 100, 0, 10, 100, 0, 10)],
        );
        let mut collector = new_claude_collector(&root);
        tick_idle(&mut collector);
        let window = super::day_window(unix_now_ms());
        let mut state = collector.build_state(window);
        state.cursors[0].active_month = None;
        let parked = path.with_extension("parked");
        fs::rename(&path, &parked).unwrap();
        let mut restored = new_claude_collector(&root);
        restored.apply_state(window, state);
        restored.retire_obsolete_paths(window);
        assert_eq!(restored.file_checkpoint.len(), 1);
        fs::rename(&parked, &path).unwrap();
        use std::io::Write;
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{}",
            token_count_line(&current_stamp(), 50, 0, 5, 150, 0, 15)
        )
        .unwrap();
        tick_idle(&mut restored);
        assert_eq!(restored.snapshot.codex.month_input_tokens, 150);
        assert_eq!(restored.snapshot.codex.month_output_tokens, 15);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retired_cold_codex_session_rebuilds_baseline_when_resumed() {
        use std::{
            io::Write,
            time::{Duration, UNIX_EPOCH},
        };
        let root =
            std::env::temp_dir().join(format!("rundog-retirement-resume-{}", std::process::id()));
        let window = super::day_window(unix_now_ms());
        let path = write_codex_session(
            &root,
            "old.jsonl",
            &[token_count_line(
                "2001-01-02T12:00:00Z",
                100,
                0,
                10,
                100,
                0,
                10,
            )],
        );
        let mut collector = new_claude_collector(&root);
        tick_idle(&mut collector);
        collector.files.get_mut(&path).unwrap().active_month = 20_010_101;
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
            )
            .unwrap();
        collector.queue_retirement();
        collector.retire_obsolete_paths(window);
        assert!(collector.files.is_empty());
        assert!(collector.build_state(window).cursors.is_empty());
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{}",
            token_count_line(&current_stamp(), 50, 0, 5, 150, 0, 15)
        )
        .unwrap();
        collector.register_jsonl_file(&path, window, true, unix_now_ms());
        collector.scan_file(&path, window, unix_now_ms());
        assert_eq!(collector.snapshot.codex.month_input_tokens, 50);
        assert_eq!(collector.snapshot.codex.month_output_tokens, 5);
        assert_eq!(collector.test_seen_keys(&path).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retirement_keeps_unread_recent_and_nonregular_paths() {
        use std::time::{Duration, UNIX_EPOCH};
        let root =
            std::env::temp_dir().join(format!("rundog-retirement-keep-{}", std::process::id()));
        let unread = write_codex_session(&root, "unread.jsonl", &[]);
        let recent = write_codex_session(&root, "recent.jsonl", &[]);
        let nonregular = write_codex_session(&root, "directory.jsonl", &[]);
        let mut collector = new_claude_collector(&root);
        tick_idle(&mut collector);
        for cursor in collector.files.values_mut() {
            cursor.active_month = 20_010_101;
        }
        collector.files.get_mut(&unread).unwrap().offset = 0;
        fs::File::options()
            .write(true)
            .open(&unread)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
            )
            .unwrap();
        fs::remove_file(&nonregular).unwrap();
        fs::create_dir(&nonregular).unwrap();
        collector.queue_retirement();
        collector.retire_obsolete_paths(super::day_window(unix_now_ms()));
        assert!(collector.files.contains_key(&unread));
        assert!(collector.files.contains_key(&recent));
        assert!(collector.files.contains_key(&nonregular));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retirement_does_not_reregister_cold_paths_but_allows_live_resume_mid_sweep() {
        use std::{
            io::Write,
            time::{Duration, UNIX_EPOCH},
        };
        let root =
            std::env::temp_dir().join(format!("rundog-retirement-mid-{}", std::process::id()));
        let paths: Vec<_> = (0..9)
            .map(|index| write_codex_session(&root, &format!("{index}.jsonl"), &[]))
            .collect();
        let mut collector = new_claude_collector(&root);
        tick_idle(&mut collector);
        for path in &paths {
            collector.files.get_mut(path).unwrap().active_month = 20_010_101;
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
                )
                .unwrap();
        }
        let window = super::day_window(unix_now_ms());
        collector.queue_retirement();
        collector.retire_obsolete_paths(window);
        assert_eq!(collector.retired_paths.len(), super::MAX_RETIRE_PER_TICK);
        let path = collector.retired_paths.iter().next().unwrap().clone();
        collector.register_jsonl_file(&path, window, false, unix_now_ms());
        assert!(!collector.files.contains_key(&path));
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{}",
            token_count_line(&current_stamp(), 50, 0, 5, 50, 0, 5)
        )
        .unwrap();
        collector.register_jsonl_file(&path, window, false, unix_now_ms());
        collector.scan_file(&path, window, unix_now_ms());
        while !collector.retirement.is_empty() {
            collector.retire_obsolete_paths(window);
        }
        assert_eq!(collector.files.len(), 1);
        assert!(collector.files.contains_key(&path));
        assert!(collector.retired_paths.is_empty());
        assert_eq!(collector.snapshot.codex.month_input_tokens, 50);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn historical_claude_rows_do_not_repopulate_expired_dedupe_keys() {
        let root =
            std::env::temp_dir().join(format!("rundog-retirement-keys-{}", std::process::id()));
        let path = claude_session(&root);
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                claude_usage_line("old", "2001-01-02T12:00:00Z"),
                claude_usage_line("new", &current_stamp())
            ),
        )
        .unwrap();
        let mut collector = new_claude_collector(&root);
        tick_idle(&mut collector);
        assert_eq!(collector.test_seen_keys(&path).len(), 1);
        assert_eq!(collector.snapshot.claude.month_input_tokens, 1_000_000);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_claude_larger_same_request_replaces_partial_usage() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-claude-revision-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let path = claude_session(&root);
        let stamp = current_stamp();
        let line = |output| {
            format!(
                r#"{{"type":"assistant","timestamp":"{stamp}","requestId":"req-1","message":{{"id":"msg-1","model":"claude-opus-5","usage":{{"input_tokens":10,"output_tokens":{output}}}}}}}"#
            )
        };
        fs::write(&path, format!("{}\n{}\n", line(2), line(5))).unwrap();

        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);

        assert_eq!(collector.snapshot.claude.month_input_tokens, 10);
        assert_eq!(collector.snapshot.claude.month_output_tokens, 5);
        assert_eq!(collector.test_seen_keys(&path).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_stale_claude_revisions_survive_multitick_catch_up_and_restart() {
        use std::time::{Duration, SystemTime};

        let root = std::env::temp_dir().join(format!(
            "run-dog-stale-claude-revision-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let path = claude_session(&root);
        let stamp = current_stamp();
        let line = |output| {
            format!(
                r#"{{"type":"assistant","timestamp":"{stamp}","requestId":"req-1","message":{{"id":"msg-1","model":"claude-opus-5","usage":{{"input_tokens":100,"output_tokens":{output},"cache_read_input_tokens":200}}}}}}"#
            )
        };
        let padding = "{\"type\":\"user\"}\n".repeat(80_000);
        fs::write(&path, format!("{}\n{padding}{}\n", line(2), line(500))).unwrap();
        assert!(
            fs::metadata(&path).unwrap().len() > super::CATCH_UP_BYTES_PER_TICK * 2,
            "fixture must cross multiple read-budget ticks"
        );
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(SystemTime::now() - Duration::from_secs(2 * 60 * 60)),
            )
            .unwrap();

        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(first.tick(ptr::null_mut()), UsageTick::MoreWork);
        assert_eq!(first.snapshot.claude.month_output_tokens, 2);
        assert!(first.files[&path].offset < first.files[&path].size);

        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(restored.snapshot.claude.month_output_tokens, 2);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        assert_eq!(restored.snapshot.claude.month_input_tokens, 300);
        assert_eq!(restored.snapshot.claude.month_output_tokens, 500);
        assert!(restored.files[&path].dedupe.pending_values().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    const TURN_CONTEXT: &str = r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#;

    fn current_codex_session(root: &Path, name: &str) -> PathBuf {
        let now = unix_now_ms();
        let (year, month, _) = local_ymd(now, 0);
        let dir = root
            .join("codex")
            .join("sessions")
            .join(year.to_string())
            .join(format!("{month:02}"));
        fs::create_dir_all(&dir).expect("codex month");
        dir.join(name)
    }

    fn write_codex_session(root: &Path, name: &str, lines: &[String]) -> PathBuf {
        write_codex_session_with_model(root, name, "gpt-5.4", lines)
    }

    fn write_codex_session_with_model(
        root: &Path,
        name: &str,
        model: &str,
        lines: &[String],
    ) -> PathBuf {
        let session = current_codex_session(root, name);
        let mut body = String::new();
        body.push_str(&format!(
            r#"{{"type":"turn_context","payload":{{"model":"{model}"}}}}"#
        ));
        body.push('\n');
        for line in lines {
            body.push_str(line);
            body.push('\n');
        }
        fs::write(&session, body).expect("jsonl");
        session
    }

    /// A Codex session that started two months before the current one. Its
    /// day and month directories look untouched since then, as they do on
    /// disk: appending to a session changes neither.
    fn write_old_codex_session(root: &Path, name: &str, lines: &[String]) -> PathBuf {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let (year, month, _) = local_ymd(unix_now_ms(), 0);
        let (year, month) = super::previous_month(year, month);
        let (year, month) = super::previous_month(year, month);
        let month_dir = super::codex_month_dir(&root.join("codex"), year, month);
        let day_dir = month_dir.join("05");
        fs::create_dir_all(&day_dir).expect("old codex day");
        let session = day_dir.join(name);
        let mut body = String::from(r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#);
        body.push('\n');
        for line in lines {
            body.push_str(line);
            body.push('\n');
        }
        fs::write(&session, body).expect("jsonl");
        let untouched =
            std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 24 * 60 * 60);
        for dir in [&day_dir, &month_dir] {
            fs::OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(dir)
                .expect("open dir")
                .set_modified(untouched)
                .expect("age dir");
        }
        session
    }

    fn append_codex_lines(session: &Path, lines: &[String]) {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(session)
            .expect("append");
        for line in lines {
            writeln!(file, "{line}").expect("line");
        }
    }

    fn token_count_line(
        stamp: &str,
        last_in: u64,
        last_cached: u64,
        last_out: u64,
        total_in: u64,
        total_cached: u64,
        total_out: u64,
    ) -> String {
        format!(
            r#"{{"type":"event_msg","timestamp":"{stamp}","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":{last_in},"cached_input_tokens":{last_cached},"output_tokens":{last_out}}},"total_token_usage":{{"input_tokens":{total_in},"cached_input_tokens":{total_cached},"output_tokens":{total_out}}}}}}}}}"#
        )
    }

    fn token_count_line_no_total(
        stamp: &str,
        last_in: u64,
        last_cached: u64,
        last_out: u64,
    ) -> String {
        format!(
            r#"{{"type":"event_msg","timestamp":"{stamp}","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":{last_in},"cached_input_tokens":{last_cached},"output_tokens":{last_out}}}}}}}}}"#
        )
    }

    fn token_count_with_limits(
        stamp: &str,
        last_in: u64,
        last_cached: u64,
        last_out: u64,
        total_in: u64,
        total_cached: u64,
        total_out: u64,
    ) -> String {
        format!(
            r#"{{"type":"event_msg","timestamp":"{stamp}","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":{last_in},"cached_input_tokens":{last_cached},"output_tokens":{last_out}}},"total_token_usage":{{"input_tokens":{total_in},"cached_input_tokens":{total_cached},"output_tokens":{total_out}}}}},"rate_limits":{{"plan_type":"pro","primary":{{"used_percent":5.0,"resets_at":1780000000,"window_minutes":300}},"secondary":{{"used_percent":21.5,"resets_at":1780500000,"window_minutes":10080}}}}}}}}"#
        )
    }

    fn collect_codex(root: &Path) -> crate::core::ProviderUsage {
        let mut collector = new_claude_collector(root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        collector.snapshot().codex
    }

    fn year_outside_walk_window() -> i32 {
        let (year, _, _) = local_ymd(unix_now_ms(), 0);
        year - 3
    }

    fn write_old_year_codex_session(
        root: &Path,
        year: i32,
        name: &str,
        lines: &[String],
    ) -> PathBuf {
        let dir = super::codex_month_dir(&root.join("codex"), year, 1);
        fs::create_dir_all(&dir).expect("old year");
        let session = dir.join(name);
        let mut body = String::new();
        body.push_str(TURN_CONTEXT);
        body.push('\n');
        for line in lines {
            body.push_str(line);
            body.push('\n');
        }
        fs::write(&session, body).expect("jsonl");
        session
    }

    fn claude_session(root: &Path) -> PathBuf {
        let project = root.join("claude").join("projects").join("p1");
        fs::create_dir_all(&project).expect("project");
        project.join("session.jsonl")
    }

    fn read_chunk(path: &Path, offset: u64, max_bytes: u64) -> super::AppendedChunk {
        let size = fs::metadata(path).expect("meta").len();
        let mut buf = Vec::new();
        super::read_appended(
            path,
            (offset, None),
            size,
            super::SourceKind::Claude,
            None,
            max_bytes,
            &mut buf,
        )
    }

    #[test]
    fn component_usage_read_intervals_are_at_least_one_minute() {
        const {
            assert!(super::USAGE_IDLE_INTERVAL_MS >= 60_000);
            assert!(super::USAGE_CONTINUE_INTERVAL_MS >= 60_000);
            assert!(super::REDISCOVER_MS == super::USAGE_IDLE_INTERVAL_MS as u64);
            assert!(super::STAT_COOLDOWN_MS >= 60_000);
            assert!(super::CLAUDE_LIMITS_PERIOD_MS >= 60_000);
            assert!(super::CODEX_LIMITS_PERIOD_MS >= 60_000);
        }
    }

    #[test]
    fn component_calendar_dynamic_zone_uses_historical_rule_changes() {
        let mut zone = super::DYNAMIC_TIME_ZONE_INFORMATION::default();
        for (dest, unit) in zone
            .TimeZoneKeyName
            .iter_mut()
            .zip("Eastern Standard Time".encode_utf16())
        {
            *dest = unit;
        }
        // US DST began in April in 2006, but in March starting in 2007.
        for (stamp, expected) in [
            ("2006-03-20T04:30:00Z", (2006, 3, 19)),
            ("2007-03-20T04:30:00Z", (2007, 3, 20)),
        ] {
            assert_eq!(
                super::local_date_in_zone(parse_timestamp(stamp).unwrap(), &zone),
                Some(expected)
            );
        }
    }

    #[test]
    fn component_calendar_uses_event_dst_rules_for_dates_and_month_totals() {
        let zone = super::DYNAMIC_TIME_ZONE_INFORMATION {
            Bias: 300,
            DaylightBias: -60,
            StandardDate: super::SYSTEMTIME {
                wMonth: 11,
                wDay: 1,
                wHour: 2,
                ..Default::default()
            },
            DaylightDate: super::SYSTEMTIME {
                wMonth: 3,
                wDay: 2,
                wHour: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        for (stamp, date) in [
            ("2026-07-01T04:30:00Z", (2026, 7, 1)),
            ("2026-01-01T04:30:00Z", (2025, 12, 31)),
            ("2026-11-01T04:30:00Z", (2026, 11, 1)),
            ("2025-07-01T04:30:00Z", (2025, 7, 1)),
            ("2025-01-01T04:30:00Z", (2024, 12, 31)),
        ] {
            assert_eq!(
                super::local_date_in_zone(parse_timestamp(stamp).unwrap(), &zone),
                Some(date)
            );
        }
        let root = std::env::temp_dir().join(format!(
            "rundog-dst-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        fs::write(
            &session,
            format!("{}\n", claude_usage_line("dst", "2026-11-01T04:30:00Z")),
        )
        .unwrap();
        let mut collector = new_claude_collector(&root);
        let window = super::DayWindow {
            time_zone: zone,
            bias_minutes: 300,
            today: 20261101,
            month_start: 20261101,
        };
        collector.register_jsonl_file(&session, window, false, unix_now_ms());
        collector.scan_file(&session, window, unix_now_ms());
        assert_eq!(collector.snapshot.claude.month_input_tokens, 1_000_000);
        assert!(collector.snapshot.claude.today_cents > 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_month_window_excludes_future_events_and_handles_year_rollover() {
        let root = std::env::temp_dir().join(format!(
            "rundog-month-bounds-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        for (month_start, today, stamps) in [
            (
                20260901,
                20260930,
                [
                    "2026-08-31T23:59:59Z",
                    "2026-09-01T00:00:00Z",
                    "2026-09-30T23:59:59Z",
                    "2026-10-01T00:00:00Z",
                ],
            ),
            (
                20261201,
                20261231,
                [
                    "2026-11-30T23:59:59Z",
                    "2026-12-01T00:00:00Z",
                    "2026-12-31T23:59:59Z",
                    "2027-01-01T00:00:00Z",
                ],
            ),
        ] {
            let window = super::DayWindow {
                time_zone: super::DYNAMIC_TIME_ZONE_INFORMATION::default(),
                bias_minutes: 0,
                today,
                month_start,
            };
            let mut payload = String::new();
            for (i, stamp) in stamps.iter().enumerate() {
                assert_eq!(
                    is_current_month(parse_timestamp(stamp).unwrap(), window),
                    i == 1 || i == 2
                );
                payload.push_str(&claude_usage_line(&format!("event-{i}"), stamp));
                payload.push('\n');
            }
            fs::write(&session, payload).unwrap();
            let mut collector = new_claude_collector(&root);
            collector.register_jsonl_file(&session, window, false, unix_now_ms());
            collector.scan_file(&session, window, unix_now_ms());
            assert_eq!(collector.snapshot.claude.month_input_tokens, 2_000_000);
            assert!(collector.snapshot.claude.today_cents > 0);
            assert_eq!(
                collector.snapshot.claude.month_cents,
                collector.snapshot.claude.today_cents * 2
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_idle_collector_rediscovers_a_new_session_next_interval() {
        let root = std::env::temp_dir().join(format!(
            "rundog-rediscover-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);

        let session = claude_session(&root);
        let line = claude_usage_line("new-session", &current_stamp());
        fs::write(session, format!("{line}\n")).unwrap();
        collector.last_discover_ms = unix_now_ms().saturating_sub(super::REDISCOVER_MS + 1);

        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_a_new_log_in_a_known_nested_folder_is_found_next_interval() {
        let root = std::env::temp_dir().join(format!(
            "rundog-nested-rediscover-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let write = |path: &Path, id: &str| {
            fs::write(path, claude_usage_line(id, &stamp) + "\n").expect("log");
        };
        let session = claude_session(&root);
        write(&session, "main");
        let agents = session.with_extension("").join("subagents");
        let workflow = agents.join("workflows").join("wf_1");
        fs::create_dir_all(&workflow).expect("folders");
        write(&agents.join("agent-1.jsonl"), "agent-1");
        write(&workflow.join("agent-2.jsonl"), "agent-2");
        // A cold folder is known as well.
        let cold = session.with_file_name("cold").join("subagents");
        fs::create_dir_all(&cold).expect("cold folder");
        write(&cold.join("agent-3.jsonl"), "agent-3");
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 4_000_000);

        // Only the roots are listed again while nothing changes.
        let mut now = unix_now_ms();
        let listed = collector.dirs_enumerated;
        now += super::REDISCOVER_MS;
        assert_eq!(
            collector.tick_at(ptr::null_mut(), now),
            UsageTick::Idle,
            "a quiet minute"
        );
        assert_eq!(collector.dirs_enumerated - listed, 1);

        // Each new file changes the time of its own folder and of no parent.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&agents.join("agent-4.jsonl"), "agent-4");
        write(&workflow.join("agent-5.jsonl"), "agent-5");
        write(&cold.join("agent-6.jsonl"), "agent-6");
        let listed = collector.dirs_enumerated;
        for _ in 0..3 {
            now += super::REDISCOVER_MS;
            let _ = collector.tick_at(ptr::null_mut(), now);
        }
        assert_eq!(collector.snapshot().claude.month_input_tokens, 7_000_000);
        // Three changed folders once, and `projects` on each of three ticks.
        assert_eq!(collector.dirs_enumerated - listed, 6);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_a_folder_that_changed_once_is_not_overtaken_by_busy_folders() {
        let root = std::env::temp_dir().join(format!(
            "rundog-busy-folders-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let session = claude_session(&root);
        let agents = |name: &str| session.with_file_name(name).join("subagents");
        let write = |dir: &Path, id: &str| {
            let line = claude_usage_line(id, &stamp) + "\n";
            fs::write(dir.join(format!("{id}.jsonl")), line).expect("log");
        };
        // More busy folders than one steady tick can list.
        let busy: Vec<PathBuf> = (0..2 * super::MAX_DIRS_PER_TICK)
            .map(|index| agents(&format!("busy{index}")))
            .collect();
        let quiet = agents("quiet");
        for dir in busy.iter().chain([&quiet]) {
            fs::create_dir_all(dir).expect("folder");
        }
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);

        let settle = || std::thread::sleep(std::time::Duration::from_millis(5));
        settle();
        write(&quiet, "once");
        let mut now = unix_now_ms();
        for minute in 0..4 {
            settle();
            for dir in &busy {
                fs::write(dir.join(format!("{minute}.txt")), "").expect("activity");
            }
            now += super::REDISCOVER_MS;
            let _ = collector.tick_at(ptr::null_mut(), now);
        }
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);

        // The busy folders get their turn as well once they calm down.
        write(&busy[0], "last");
        for _ in 0..busy.len() {
            now += super::REDISCOVER_MS;
            let _ = collector.tick_at(ptr::null_mut(), now);
        }
        assert_eq!(collector.snapshot().claude.month_input_tokens, 2_000_000);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_current_codex_month_is_relisted_when_cached_mtime_is_unchanged() {
        let root = std::env::temp_dir().join(format!(
            "rundog-codex-day-rollover-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let now = unix_now_ms();
        let (year, month, _) = local_ymd(now, 0);
        let month_dir = root
            .join("codex/sessions")
            .join(year.to_string())
            .join(format!("{month:02}"));
        let first_day = month_dir.join("17");
        fs::create_dir_all(&first_day).unwrap();
        fs::write(
            first_day.join("first.jsonl"),
            format!(
                "{TURN_CONTEXT}\n{}\n",
                token_count_line(&current_stamp(), 1_000_000, 0, 0, 1_000_000, 0, 0)
            ),
        )
        .unwrap();

        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().codex.month_input_tokens, 1_000_000);

        let next_day = month_dir.join("18");
        fs::create_dir_all(&next_day).unwrap();
        fs::write(
            next_day.join("next.jsonl"),
            format!(
                "{TURN_CONTEXT}\n{}\n",
                token_count_line(&current_stamp(), 2_000_000, 0, 0, 2_000_000, 0, 0)
            ),
        )
        .unwrap();
        // Reproduce NTFS preserving the cached parent-directory timestamp.
        collector.dirs.get_mut(&month_dir).unwrap().mtime_ms =
            super::path_mtime_ms(&month_dir).unwrap();
        collector.last_discover_ms = now.saturating_sub(super::REDISCOVER_MS + 1);

        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().codex.month_input_tokens, 3_000_000);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_restat_prioritizes_recent_session_over_cold_cursor_backlog() {
        use std::io::Write;

        let root = std::env::temp_dir().join(format!(
            "rundog-hot-restat-priority-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut sessions = Vec::new();
        for index in 0..(super::MAX_STAT_PER_TICK * 3) {
            let dir = root.join("claude/projects").join(format!("p{index:02}"));
            fs::create_dir_all(&dir).unwrap();
            let session = dir.join("session.jsonl");
            fs::write(
                &session,
                format!(
                    "{}\n",
                    claude_usage_line(&format!("initial-{index}"), &current_stamp())
                ),
            )
            .unwrap();
            sessions.push(session);
        }
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);

        let active = sessions.last().unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(active)
            .unwrap()
            .write_all(
                format!("{}\n", claude_usage_line("active-append", &current_stamp())).as_bytes(),
            )
            .unwrap();
        for cursor in collector.files.values_mut() {
            cursor.mtime_ms = 1;
            cursor.last_stat_ms = 0;
        }
        collector.files.get_mut(active).unwrap().mtime_ms = unix_now_ms();
        collector.tick_at(ptr::null_mut(), unix_now_ms());

        assert_eq!(
            collector.snapshot().claude.month_input_tokens,
            (sessions.len() as u64 + 1) * 1_000_000
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_claude_assistant_line_extracts_tokens_and_fast_sku() {
        let line = r#"{"type":"assistant","timestamp":"2026-08-16T01:02:03Z","requestId":"r1","message":{"id":"m1","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":4,"cache_read_input_tokens":2,"speed":"fast"}}}"#;
        let (event, _) = parse_claude_line(line).expect("assistant usage line");
        assert_eq!(event.model, "claude-opus-5-fast");
        assert_eq!(event.usage.input, 10);
        assert_eq!(event.usage.output, 4);
        assert_eq!(event.usage.cache_read, 2);
    }

    #[test]
    fn component_claude_haiku_55_prompt_over_threshold_selects_long_context_tier() {
        let line = |input: u64| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-10-12T01:02:03Z","requestId":"r1","message":{{"id":"m1","model":"claude-haiku-5-5","usage":{{"input_tokens":{input},"output_tokens":4,"cache_read_input_tokens":60000,"cache_creation":{{"ephemeral_5m_input_tokens":30000,"ephemeral_1h_input_tokens":5000}}}}}}}}"#
            )
        };
        // Prompt length counts input plus cache reads and writes.
        let (at_threshold, _) = parse_claude_line(&line(5_000)).expect("usage line");
        assert_eq!(at_threshold.model, "claude-haiku-5-5");
        let (over_threshold, _) = parse_claude_line(&line(5_001)).expect("usage line");
        assert_eq!(over_threshold.model, "claude-haiku-5-5-long-context");
        assert_eq!(over_threshold.usage.input, 5_001);
        assert_eq!(over_threshold.usage.cache_read, 60_000);
    }

    #[test]
    fn component_claude_without_both_native_ids_uses_anonymous_dedupe_key() {
        let line = r#"{"type":"assistant","timestamp":"2026-08-16T01:02:03Z","message":{"model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":4}}}"#;
        let (_, first_key) = parse_claude_line(line).expect("assistant usage line");
        let (_, replay_key) = parse_claude_line(line).expect("replayed usage line");
        let changed = line.replace("\"output_tokens\":4", "\"output_tokens\":5");
        let (_, changed_key) = parse_claude_line(&changed).expect("changed usage line");

        assert_eq!(first_key, replay_key);
        assert_ne!(first_key, changed_key);
    }

    #[test]
    fn component_duplicate_idless_claude_rows_are_deduped() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-claude-idless-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let path = claude_session(&root);
        let line = format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#,
            current_stamp()
        );
        fs::write(&path, format!("{line}\n{line}\n")).expect("id-less Claude rows");

        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);
        assert_eq!(collector.test_seen_keys(&path).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn c2_header_values_reject_crlf_and_empty_tokens() {
        assert!(is_safe_header_value("eyJhbGciOiJIUzI1NiJ9.payload.sig"));
        assert!(!is_safe_header_value(""));
        assert!(!is_safe_header_value("abc\r\nX-Injected: 1"));
        assert!(!is_safe_header_value("abc\n"));
        assert!(!is_safe_header_value("token with space"));
    }

    fn api_test_dir(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "run-dog-{name}-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        root
    }

    #[test]
    fn component_codex_api_key_auth_reads_as_openai_api() {
        let parse = |raw: &str| serde_json::from_str::<CodexAuthFile>(raw).expect("auth.json");
        assert!(
            parse(r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-x","tokens":null}"#).uses_api_key()
        );
        assert!(parse(r#"{"auth_mode":"apikey","OPENAI_API_KEY":null}"#).uses_api_key());
        // Written before `auth_mode` existed.
        assert!(parse(r#"{"OPENAI_API_KEY":"sk-x","tokens":null}"#).uses_api_key());
        assert!(
            !parse(r#"{"OPENAI_API_KEY":"sk-x","tokens":{"access_token":"a"}}"#).uses_api_key()
        );
        assert!(!parse(r#"{"OPENAI_API_KEY":""}"#).uses_api_key());
        // Both machines checked on 2026-10-31 have this shape: ChatGPT login.
        assert!(!parse(
            r#"{"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":{"access_token":"a"},"last_refresh":"x"}"#
        )
        .uses_api_key());
        assert!(!parse(r#"{"auth_mode":"bedrockApiKey","OPENAI_API_KEY":null}"#).uses_api_key());

        let root = api_test_dir("codex-apikey");
        fs::write(
            root.join("auth.json"),
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-test"}"#,
        )
        .expect("auth.json");
        let usage = fetch_codex_wham_limits(&root);
        let _ = fs::remove_dir_all(&root);
        let usage = usage.expect("API-key access needs no network");
        assert_eq!(usage.plan_label().as_deref(), Some("API"));
        assert_eq!(usage.primary, None);
        assert_eq!(usage.secondary, None);
        assert_eq!(
            crate::core::format_usage_heading("Codex", usage.plan_label().as_deref()),
            "OpenAI API"
        );
    }

    #[test]
    fn component_claude_api_key_without_login_reads_as_claude_api() {
        assert!(claude_settings_configure_api_key(Some(
            r#"{"apiKeyHelper":"~/bin/get-key.cmd"}"#
        )));
        assert!(claude_settings_configure_api_key(Some(
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-ant-test"}}"#
        )));
        assert!(claude_settings_configure_api_key(Some(
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"gateway-token"}}"#
        )));
        assert!(!claude_settings_configure_api_key(Some(
            r#"{"env":{"ANTHROPIC_API_KEY":"","DISABLE_TELEMETRY":"1"},"apiKeyHelper":" "}"#
        )));
        assert!(!claude_settings_configure_api_key(Some(
            r#"{"model":"opus"}"#
        )));
        assert!(!claude_settings_configure_api_key(Some("not json")));
        assert!(!claude_settings_configure_api_key(None));

        let root = api_test_dir("claude-apikey");
        assert_eq!(
            claude_access_without_login(&root, false).map(|usage| usage.plan_len),
            Err(FetchErrorKind::AuthMissing)
        );
        let from_env = claude_access_without_login(&root, true).expect("env key");
        assert_eq!(from_env.plan_label().as_deref(), Some("API"));
        fs::write(
            root.join("settings.json"),
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-ant-test"}}"#,
        )
        .expect("settings.json");
        let from_settings = claude_access_without_login(&root, false);
        let _ = fs::remove_dir_all(&root);
        let from_settings = from_settings.expect("settings key");
        assert_eq!(
            crate::core::format_usage_heading("Claude", from_settings.plan_label().as_deref()),
            "Claude API"
        );
        assert_eq!(from_settings.primary, None);
    }

    #[test]
    fn component_login_after_api_key_drops_the_api_label() {
        let session = crate::core::LimitWindow {
            used_tenths: 120,
            resets_at_ms: u64::MAX,
            window_minutes: 300,
        };
        let login_without_plan = crate::core::ProviderUsage {
            primary: Some(session),
            ..crate::core::ProviderUsage::default()
        };

        let mut shown = crate::core::ProviderUsage::default();
        shown.set_api_access();
        assert!(shown.is_api_access());
        apply_provider_limits(&mut shown, login_without_plan);
        assert_eq!(shown.plan_label(), None);
        assert!(!shown.is_api_access());
        assert_eq!(shown.primary, Some(session));

        // A real plan still survives a fetch that omits it.
        let mut max = crate::core::ProviderUsage::default();
        max.set_plan("max");
        apply_provider_limits(&mut max, login_without_plan);
        assert_eq!(max.plan_label().as_deref(), Some("Max"));

        let mut api = crate::core::ProviderUsage::default();
        api.set_api_access();
        let mut chatgpt = login_without_plan;
        chatgpt.set_chatgpt_plan("plus");
        apply_provider_limits(&mut api, chatgpt);
        assert_eq!(api.plan_label().as_deref(), Some("ChatGPT Plus"));
    }

    fn sample_claude_credentials() -> String {
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-test","expiresAt":4102444800000,"subscriptionType":"pro"}}"#.to_owned()
    }

    #[test]
    fn component_regular_credentials_file_is_read_from_the_opened_handle() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-creds-regular-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        fs::write(root.join(".credentials.json"), sample_claude_credentials())
            .expect("credentials");
        let creds = read_claude_credentials(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            creds.map(|value| value.access_token),
            Some("sk-ant-test".to_owned())
        );
    }

    #[test]
    fn component_symlink_credentials_are_not_followed() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-creds-link-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        let target = root.join("elsewhere.json");
        fs::write(&target, sample_claude_credentials()).expect("target");
        let link = root.join(".credentials.json");
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        let creds = read_claude_credentials(&root);
        let through_link = read_regular_file(&link);
        let _ = fs::remove_dir_all(&root);
        if !linked {
            return;
        }
        assert!(creds.is_none());
        assert!(through_link.is_none());
    }

    #[test]
    fn component_credential_replace_updates_regular_file_and_refuses_symlinks() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-creds-replace-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&root).expect("temp dir");
        fs::write(root.join(".credentials.json"), sample_claude_credentials())
            .expect("credentials");
        let mut creds = read_claude_credentials(&root).expect("readable");
        creds.access_token = "sk-ant-refreshed".to_owned();
        creds.refresh_token = Some("refresh-token".to_owned());
        creds.expires_at_ms = Some(4102444800000);
        assert!(persist_claude_credentials(&root, &creds));
        let stored = read_claude_credentials(&root).expect("replaced");
        assert_eq!(stored.access_token, "sk-ant-refreshed");
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh-token"));

        let linked_root = root.join("linked");
        fs::create_dir_all(&linked_root).expect("linked dir");
        let target = linked_root.join("elsewhere.json");
        fs::write(&target, sample_claude_credentials()).expect("target");
        let link = linked_root.join(".credentials.json");
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        let persist_link = persist_claude_credentials(&linked_root, &creds);
        let target_after = fs::read_to_string(&target).ok();
        let _ = fs::remove_dir_all(&root);
        if linked {
            assert!(!persist_link);
            assert_eq!(
                target_after.as_deref(),
                Some(sample_claude_credentials().as_str())
            );
        }
    }

    const USAGE_OF_OLD: &str = "GET api.anthropic.com/api/oauth/usage old-access";
    const USAGE_OF_NEW: &str = "GET api.anthropic.com/api/oauth/usage new-access";
    const RENEW_OLD: &str = "POST platform.claude.com/v1/oauth/token old-refresh";
    const RENEW_OLD_FALLBACK: &str = "POST console.anthropic.com/v1/oauth/token old-refresh";
    const LIMITS: (u32, &str) = (200, r#"{"five_hour":{"utilization":12.5}}"#);
    const RENEWED: (u32, &str) = (
        200,
        r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
    );
    /// Status 0 stands for a host that cannot be reached.
    const UNREACHABLE: (u32, &str) = (0, "");
    const VALID_UNTIL_2100_MS: u64 = 4_102_444_800_000;

    struct ClaudeFetchRun {
        result: Result<crate::core::ProviderUsage, FetchErrorKind>,
        /// Method, address and the token that was sent, in order.
        sent: Vec<String>,
        login_before: String,
        login_after: String,
        files_after: Vec<String>,
    }

    fn claude_login(access: &str, expires_at: u64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"old-refresh","expiresAt":{expires_at},"scopes":["user:profile"],"subscriptionType":"pro"}},"other":1}}"#
        )
    }

    /// One whole limit fetch on a login file in a folder of its own. The usage
    /// address and the token addresses answer from their own lists; a request
    /// beyond the list finds the host unreachable.
    fn run_claude_fetch(
        name: &str,
        login: &str,
        usage: &[(u32, &str)],
        renewal: &[(u32, &str)],
    ) -> ClaudeFetchRun {
        let root = api_test_dir(&format!("claude-fetch-{name}"));
        let path = root.join(".credentials.json");
        fs::write(&path, login).expect("login file");
        let mut usage = usage.iter();
        let mut renewal = renewal.iter();
        let mut sent = Vec::new();
        let result = fetch_claude_limits(&root, &mut |call| {
            let (method, token, answer) = match call.payload {
                None => {
                    assert!(call
                        .headers
                        .contains("anthropic-beta: oauth-2025-04-20\r\n"));
                    let token = call
                        .headers
                        .lines()
                        .find_map(|line| line.strip_prefix("Authorization: Bearer "));
                    ("GET", token.unwrap_or("?").to_owned(), usage.next())
                }
                Some(payload) => {
                    assert_eq!(call.headers, "Content-Type: application/json\r\n");
                    let grant: serde_json::Value = serde_json::from_slice(payload).expect("grant");
                    assert_eq!(grant["grant_type"], "refresh_token");
                    assert_eq!(grant["client_id"], super::CLAUDE_OAUTH_CLIENT_ID);
                    let token = grant["refresh_token"].as_str().unwrap_or("?").to_owned();
                    ("POST", token, renewal.next())
                }
            };
            sent.push(format!("{method} {}{} {token}", call.host, call.path));
            match answer {
                Some(&(status, body)) if status != 0 => Ok((status, body.as_bytes().to_vec())),
                _ => Err("unreachable".to_owned()),
            }
        });
        let login_after = fs::read_to_string(&path).expect("login file stays");
        let mut files_after: Vec<String> = fs::read_dir(&root)
            .expect("folder")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        files_after.sort();
        let _ = fs::remove_dir_all(&root);
        ClaudeFetchRun {
            result,
            sent,
            login_before: login.to_owned(),
            login_after,
            files_after,
        }
    }

    impl ClaudeFetchRun {
        fn error(&self) -> Option<FetchErrorKind> {
            self.result.as_ref().err().copied()
        }

        fn assert_login_untouched(&self, case: &str) {
            assert_eq!(self.login_after, self.login_before, "{case}");
            assert_eq!(self.files_after, [".credentials.json"], "{case}");
        }
    }

    #[test]
    fn component_valid_claude_login_is_used_as_it_is() {
        // Claude Code writes milliseconds; an expiry in seconds is understood too.
        for expires_at in [VALID_UNTIL_2100_MS, VALID_UNTIL_2100_MS / 1_000] {
            let login = claude_login("old-access", expires_at);
            let run = run_claude_fetch("valid", &login, &[LIMITS], &[RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD], "{expires_at}");
            run.assert_login_untouched(&expires_at.to_string());
            let usage = run.result.expect("limits");
            assert_eq!(usage.primary.map(|window| window.used_tenths), Some(125));
            assert_eq!(usage.plan_label().as_deref(), Some("Pro"));
        }
    }

    #[test]
    fn component_claude_login_is_not_renewed_after_other_failures() {
        // docs/PRIVACY.md: only an expired token or an unauthorized request
        // renews the login and rewrites the file (#139).
        let login = claude_login("old-access", VALID_UNTIL_2100_MS);
        for (case, answer, expected) in [
            ("forbidden", (403, "{}"), FetchErrorKind::HttpStatus),
            ("rate limit", (429, "{}"), FetchErrorKind::HttpStatus),
            ("server error", (500, "{}"), FetchErrorKind::HttpStatus),
            ("unavailable", (503, ""), FetchErrorKind::HttpStatus),
            ("no limits", (200, "{}"), FetchErrorKind::Parse),
            ("not JSON", (200, "<html>"), FetchErrorKind::Parse),
            ("unreachable", UNREACHABLE, FetchErrorKind::Transport),
        ] {
            let run = run_claude_fetch("other", &login, &[answer, LIMITS], &[RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD], "{case}");
            assert_eq!(run.error(), Some(expected), "{case}");
            run.assert_login_untouched(case);
        }

        // A token that cannot go into a header is never sent, nor renewed.
        let login = claude_login("old access", VALID_UNTIL_2100_MS);
        let run = run_claude_fetch("unsafe", &login, &[LIMITS], &[RENEWED]);
        assert!(run.sent.is_empty(), "{:?}", run.sent);
        assert_eq!(run.error(), Some(FetchErrorKind::AuthMissing));
        run.assert_login_untouched("unsafe token");
    }

    #[test]
    fn component_unauthorized_claude_request_renews_the_login_once() {
        let login = claude_login("old-access", VALID_UNTIL_2100_MS);
        let before_ms = unix_now_ms();
        let run = run_claude_fetch("401", &login, &[(401, "{}"), LIMITS], &[RENEWED]);
        let after_ms = unix_now_ms();
        assert_eq!(run.sent, [USAGE_OF_OLD, RENEW_OLD, USAGE_OF_NEW]);
        assert_eq!(
            run.result.map(|usage| usage.primary.is_some()),
            Ok(true),
            "the repeated request is the result"
        );

        // Only the three renewed values change, and no copy of the login stays.
        assert_eq!(run.files_after, [".credentials.json"]);
        let mut stored: serde_json::Value =
            serde_json::from_str(&run.login_after).expect("login file");
        let expires_at = stored["claudeAiOauth"]["expiresAt"].as_u64().expect("time");
        assert!((before_ms + 3_600_000..=after_ms + 3_600_000).contains(&expires_at));
        assert_eq!(stored["claudeAiOauth"]["accessToken"], "new-access");
        assert_eq!(stored["claudeAiOauth"]["refreshToken"], "new-refresh");
        stored["claudeAiOauth"]["accessToken"] = "old-access".into();
        stored["claudeAiOauth"]["refreshToken"] = "old-refresh".into();
        stored["claudeAiOauth"]["expiresAt"] = VALID_UNTIL_2100_MS.into();
        let original: serde_json::Value = serde_json::from_str(&login).expect("login");
        assert_eq!(stored, original);

        // The repeated request is the last one, whatever it answers.
        for (answer, expected) in [
            ((401, "{}"), FetchErrorKind::HttpStatus),
            ((429, "{}"), FetchErrorKind::HttpStatus),
            ((200, "{}"), FetchErrorKind::Parse),
            (UNREACHABLE, FetchErrorKind::Transport),
        ] {
            let usage = [(401, "{}"), answer, LIMITS];
            let run = run_claude_fetch("401-twice", &login, &usage, &[RENEWED, RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD, RENEW_OLD, USAGE_OF_NEW]);
            assert_eq!(run.error(), Some(expected), "{answer:?}");
        }
    }

    #[test]
    fn component_expired_claude_login_is_renewed_before_the_usage_request() {
        for expires_at in [1_700_000_000_000, 1_700_000_000] {
            let login = claude_login("old-access", expires_at);
            let run = run_claude_fetch("expired", &login, &[LIMITS], &[RENEWED]);
            assert_eq!(run.sent, [RENEW_OLD, USAGE_OF_NEW], "{expires_at}");
            assert!(run.result.is_ok());
            assert!(run.login_after.contains("new-refresh"));
        }

        // Both conditions in one fetch: each renews once, and then it ends.
        let login = claude_login("old-access", 1);
        let usage = [(401, "{}"), (401, "{}"), LIMITS];
        let run = run_claude_fetch("expired-401", &login, &usage, &[RENEWED; 3]);
        let renew_new = RENEW_OLD.replace("old-refresh", "new-refresh");
        assert_eq!(
            run.sent,
            [RENEW_OLD, USAGE_OF_NEW, &renew_new, USAGE_OF_NEW]
        );
        assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus));

        // The answer may name the time instead of a duration; milliseconds are stored.
        let login = claude_login("old-access", 1);
        let named = r#"{"access_token":"new-access","expires_at":4102444800}"#;
        let run = run_claude_fetch("expires-at", &login, &[LIMITS], &[(200, named)]);
        let stored: serde_json::Value = serde_json::from_str(&run.login_after).expect("login file");
        assert_eq!(stored["claudeAiOauth"]["expiresAt"], VALID_UNTIL_2100_MS);
        assert_eq!(stored["claudeAiOauth"]["refreshToken"], "old-refresh");
    }

    #[test]
    fn component_refused_claude_renewal_keeps_the_login_file() {
        let valid = claude_login("old-access", VALID_UNTIL_2100_MS);
        for (case, answer) in [
            ("refused", (400, r#"{"error":"invalid_grant"}"#)),
            ("error with tokens", (500, RENEWED.1)),
            ("not JSON", (200, "<html>")),
            ("no token", (200, r#"{"refresh_token":"new-refresh"}"#)),
            ("empty token", (200, r#"{"access_token":""}"#)),
            ("unsafe token", (200, r#"{"access_token":"new access"}"#)),
            (
                "unsafe refresh token",
                (200, r#"{"access_token":"a","refresh_token":"b c"}"#),
            ),
        ] {
            let usage = [(401, "{}"), LIMITS];
            let run = run_claude_fetch("refused", &valid, &usage, &[answer, RENEWED]);
            assert_eq!(run.sent, [USAGE_OF_OLD, RENEW_OLD], "{case}");
            assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus), "{case}");
            run.assert_login_untouched(case);
        }

        // An expired token is still tried: the clock of this PC may be wrong.
        let expired = claude_login("old-access", 1);
        let run = run_claude_fetch("clock", &expired, &[LIMITS], &[(400, "{}")]);
        assert_eq!(run.sent, [RENEW_OLD, USAGE_OF_OLD]);
        assert!(run.result.is_ok());
        run.assert_login_untouched("expired, renewal refused");

        // A refresh token with a space is no token and is never sent.
        let unsafe_login = valid.replace("old-refresh", "old refresh");
        let usage = [(401, "{}"), LIMITS];
        let run = run_claude_fetch("unsafe-refresh", &unsafe_login, &usage, &[RENEWED]);
        assert_eq!(run.sent, [USAGE_OF_OLD]);
        assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus));

        // Without a refresh token there is nothing to renew with.
        let run = run_claude_fetch(
            "no-refresh",
            &sample_claude_credentials(),
            &[(401, "{}"), LIMITS],
            &[RENEWED],
        );
        assert_eq!(
            run.sent,
            ["GET api.anthropic.com/api/oauth/usage sk-ant-test"]
        );
        assert_eq!(run.error(), Some(FetchErrorKind::HttpStatus));
        run.assert_login_untouched("no refresh token");
    }

    #[test]
    fn component_claude_renewal_uses_the_second_address_only_when_the_first_is_gone() {
        let login = claude_login("old-access", 1);
        for first in [(404, ""), (405, ""), UNREACHABLE] {
            let run = run_claude_fetch("fallback", &login, &[LIMITS], &[first, RENEWED]);
            assert_eq!(
                run.sent,
                [RENEW_OLD, RENEW_OLD_FALLBACK, USAGE_OF_NEW],
                "{first:?}"
            );
            assert!(run.login_after.contains("new-access"), "{first:?}");
        }

        let nowhere = [UNREACHABLE, UNREACHABLE];
        let run = run_claude_fetch("nowhere", &login, &[LIMITS], &nowhere);
        assert_eq!(run.sent, [RENEW_OLD, RENEW_OLD_FALLBACK, USAGE_OF_OLD]);
        run.assert_login_untouched("no token address");
    }

    #[test]
    fn component_codex_turn_then_token_count_uses_last_token_usage() {
        assert_eq!(
            parse_codex_model(r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#)
                .as_deref(),
            Some("gpt-5.4")
        );
        let event = parse_codex_usage_line(
            r#"{"type":"event_msg","timestamp":"2026-08-16T01:02:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":20,"cached_input_tokens":5,"output_tokens":3}}}}"#,
            Some("gpt-5.4"),
        )
        .expect("token_count");
        assert_eq!(event.usage.input, 15);
        assert_eq!(event.usage.cached_input, 5);
        assert_eq!(event.usage.output, 3);

        let auto = parse_codex_usage_line(
            r#"{"type":"event_msg","timestamp":"2026-08-16T01:02:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":20,"cached_input_tokens":0,"output_tokens":3}}}}"#,
            Some("codex-auto-review"),
        )
        .expect("auto-review");
        assert_eq!(auto.model, "gpt-5.4");
    }

    #[test]
    fn component_codex_reasoning_tokens_are_not_added_on_top_of_output() {
        // Upstream last_token_usage: total_tokens = input + output.
        // reasoning_output_tokens is a breakdown of output, not an extra bucket.
        // Public numbers from openai/codex#5276 (no secrets).
        let event = parse_codex_usage_line(
            r#"{"type":"event_msg","timestamp":"2025-10-17T05:54:20.209Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":6245,"cached_input_tokens":5376,"output_tokens":407,"reasoning_output_tokens":320,"total_tokens":6652}}}}"#,
            Some("gpt-5.4"),
        )
        .expect("token_count");
        assert_eq!(event.usage.input, 869);
        assert_eq!(event.usage.cached_input, 5376);
        assert_eq!(event.usage.output, 407);
        assert_eq!(event.usage.processed_output_tokens(), 407);
    }

    #[test]
    fn component_long_context_classification_does_not_inflate_measured_tokens() {
        let event = parse_codex_usage_line(
            r#"{"type":"event_msg","timestamp":"2026-08-16T01:02:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":272001,"cached_input_tokens":1,"output_tokens":10}}}}"#,
            Some("gpt-5.4"),
        )
        .expect("token_count");
        assert_eq!(event.usage.input, 272_000);
        assert_eq!(event.usage.cached_input, 1);
        assert_eq!(event.usage.long_context_input, 272_000);
        assert_eq!(event.usage.processed_input_tokens(), 272_001);
        assert_eq!(event.usage.processed_output_tokens(), 10);
    }

    proptest::proptest! {
        #[test]
        fn pbt_codex_output_equals_output_tokens_not_output_plus_reasoning(
            output in 0u64..1_000_000u64,
            reasoning in 0u64..1_000_000u64,
        ) {
            let line = format!(
                r#"{{"type":"event_msg","timestamp":"2026-08-16T01:02:03Z","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":20,"cached_input_tokens":0,"output_tokens":{output},"reasoning_output_tokens":{reasoning}}}}}}}}}"#
            );
            let event = parse_codex_usage_line(&line, Some("gpt-5.4")).expect("token_count");
            proptest::prop_assert_eq!(event.usage.output, output);
        }
    }

    #[test]
    fn component_codex_gpt6_astra_today_cost_is_priced() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-astra-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session_with_model(
            &root,
            "rollout.jsonl",
            "gpt-6-astra",
            &[token_count_line(
                &stamp, 100_000, 0, 100_000, 100_000, 0, 100_000,
            )],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.today_cents, 600);
        assert_eq!(usage.month_cents, 600);
        assert_eq!(usage.month_output_tokens, 100_000);
        assert_eq!(usage.month_input_tokens, 100_000);
    }

    #[test]
    fn component_codex_split_cost_rounds_once_across_restart() {
        let root = std::env::temp_dir().join(format!(
            "rundog-codex-precise-cost-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let window = super::day_window(unix_now_ms());
        let year = window.month_start / 10_000;
        let month = (window.month_start / 100) % 100;
        // Keep the synthetic events in the current local month regardless of
        // the machine's UTC offset or the time this test happens to run.
        let stamp = format!("{year:04}-{month:02}-02");
        let first_lines = (1..=10_000)
            .map(|total| {
                let timestamp = format!(
                    "{stamp}T{:02}:{:02}:{:02}Z",
                    total / 3_600,
                    total / 60 % 60,
                    total % 60
                );
                token_count_line(&timestamp, 1, 0, 0, total, 0, 0)
            })
            .collect::<Vec<_>>();
        let session = write_codex_session(&root, "split-cost.jsonl", &first_lines);

        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().codex.month_cost_nanos, 25_000_000);
        assert_eq!(first.snapshot().codex.month_cents, 3);

        let second_lines = (10_001..=20_000)
            .map(|total| {
                let timestamp = format!(
                    "{stamp}T{:02}:{:02}:{:02}Z",
                    total / 3_600,
                    total / 60 % 60,
                    total % 60
                );
                token_count_line(&timestamp, 1, 0, 0, total, 0, 0)
            })
            .collect::<Vec<_>>();
        append_codex_lines(&session, &second_lines);
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(restored.snapshot().codex.month_cost_nanos, 25_000_000);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);

        let usage = restored.snapshot().codex;
        fs::remove_dir_all(root).unwrap();
        assert_eq!(usage.month_cost_nanos, 50_000_000);
        assert_eq!(usage.month_cents, 5);
    }

    #[test]
    fn component_codex_unpriced_model_still_counts_tokens() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-unpriced-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session_with_model(
            &root,
            "rollout.jsonl",
            "mystery-model",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.today_cents, 0);
        assert_eq!(usage.month_cents, 0);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
        assert!(usage.has_month_activity());
    }

    #[test]
    fn component_codex_identical_snapshot_is_not_double_counted() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-snap-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let turn = token_count_line(&stamp, 80, 20, 5, 80, 20, 5);
        write_codex_session(&root, "rollout.jsonl", &[turn.clone(), turn]);
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_rate_limit_only_renotify_is_not_counted() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-limits-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
                token_count_with_limits(&stamp, 80, 20, 5, 80, 20, 5),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_cumulative_usage_counts_last_turn_only() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-cum-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
                token_count_line(&stamp, 40, 10, 2, 120, 30, 7),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 120);
        assert_eq!(usage.month_output_tokens, 7);
    }

    #[test]
    fn component_codex_replay_after_idle_does_not_add_tokens() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-replay-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let session = write_codex_session(
            &root,
            "rollout.jsonl",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().codex.month_input_tokens, 80);
        append_codex_lines(&session, &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)]);
        collector.test_force_restat();
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        let usage = collector.snapshot().codex;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_fork_counts_last_usage_events_without_total_inference() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-fork-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 20, 5, 160, 40, 10),
                token_count_line(&stamp, 40, 0, 3, 200, 40, 13),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 120);
        assert_eq!(usage.month_output_tokens, 8);
    }

    #[test]
    fn component_codex_resume_renotify_is_replay() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-resume-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_same_second_distinct_milliseconds_are_separate_events() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-subsecond-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let second = current_stamp();
        let second = second.strip_suffix('Z').expect("UTC suffix");
        let first = format!("{second}.250Z");
        let later = format!("{second}.750Z");
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&first, 80, 20, 5, 80, 20, 5),
                token_count_line(&later, 80, 20, 5, 160, 40, 10),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 160);
        assert_eq!(usage.month_output_tokens, 10);
    }

    #[test]
    fn component_codex_process_restart_keeps_event_dedupe_key() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-restart-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let stamp = current_stamp();
        let session = write_codex_session(
            &root,
            "rollout.jsonl",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().codex.month_input_tokens, 80);
        assert_eq!(first.test_last_model(&session).as_deref(), Some("gpt-5.4"));
        assert_eq!(first.test_seen_keys(&session).len(), 1);
        append_codex_lines(&session, &[token_count_line(&stamp, 40, 10, 2, 120, 30, 7)]);
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(restored.snapshot().codex.month_input_tokens, 80);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        let usage = restored.snapshot().codex;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 120);
        assert_eq!(usage.month_output_tokens, 7);
    }

    #[test]
    fn component_codex_restart_between_turn_context_and_token_count_keeps_model() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-gap-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = current_codex_session(&root, "rollout.jsonl");
        fs::write(&session, format!("{TURN_CONTEXT}\n")).expect("turn only");
        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().codex.month_input_tokens, 0);
        assert_eq!(first.test_last_model(&session).as_deref(), Some("gpt-5.4"));
        append_codex_lines(
            &session,
            &[token_count_line(&current_stamp(), 80, 20, 5, 80, 20, 5)],
        );
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        let usage = restored.snapshot().codex;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_repeated_tuple_stays_deduped_after_other_usage() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-ooo-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
                token_count_line(&stamp, 40, 10, 2, 120, 30, 7),
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 120);
        assert_eq!(usage.month_output_tokens, 7);
    }

    #[test]
    fn component_codex_counter_reset_counts_new_epoch() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-reset-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 0, 5, 80, 0, 5),
                token_count_line(&stamp, 10, 0, 1, 10, 0, 1),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 90);
        assert_eq!(usage.month_output_tokens, 6);
    }

    #[test]
    fn component_codex_duplicate_tuple_ignores_cumulative_total() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-tuple-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
                token_count_line(&stamp, 80, 20, 5, 160, 40, 10),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_same_tuple_at_a_different_timestamp_is_new_usage() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-timestamp-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let next_stamp = stamp.replace(":00Z", ":01Z");
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5),
                token_count_line(&next_stamp, 80, 20, 5, 160, 40, 10),
            ],
        );

        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 160);
        assert_eq!(usage.month_output_tokens, 10);
    }

    #[test]
    fn component_codex_replay_without_total_is_deduped() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-nototal-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[
                token_count_line_no_total(&stamp, 80, 20, 5),
                token_count_line_no_total(&stamp, 80, 20, 5),
            ],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_old_month_dir_with_today_event_is_still_counted() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-oldmonth-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let now = unix_now_ms();
        let window = super::day_window(now);
        let (year, month, day) = local_ymd(now, window.bias_minutes);
        let (hour, minute) = local_hms(now, window.bias_minutes);
        let mut old_year = year;
        let mut old_month = month;
        for _ in 0..3 {
            let (next_year, next_month) = super::previous_month(old_year, old_month);
            old_year = next_year;
            old_month = next_month;
        }
        let dir = super::codex_month_dir(&root.join("codex"), old_year, old_month);
        fs::create_dir_all(&dir).expect("old month");
        let stamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z");
        fs::write(
            dir.join("rollout.jsonl"),
            format!(
                "{TURN_CONTEXT}\n{}\n",
                token_count_line(&stamp, 80, 20, 5, 80, 20, 5)
            ),
        )
        .expect("jsonl");
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_today_usage_beyond_first_64_pending_files_is_collected() {
        use std::time::{Duration, SystemTime};

        let root = PathBuf::from(std::env::var_os("USERPROFILE").unwrap())
            .join("tmp")
            .join(format!(
                "rundog-today-pending-{}-{}",
                std::process::id(),
                unix_now_ms()
            ));
        let now = stable_test_now();
        let window = day_window(now);
        let current = write_codex_session(
            &root,
            "today.jsonl",
            &[token_count_line(
                &stamp_at(now),
                1_000_000,
                0,
                0,
                1_000_000,
                0,
                0,
            )],
        );
        let mut collector = new_claude_collector(&root);
        collector.catch_up = false;
        collector.register_jsonl_file(&current, window, true, now);

        let old_dir = root.join("claude").join("projects").join("old");
        fs::create_dir_all(&old_dir).unwrap();
        for index in 0..65 {
            let path = old_dir.join(format!("{index}.jsonl"));
            fs::write(&path, b"{}\n").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(SystemTime::now() - Duration::from_secs(86_400)),
                )
                .unwrap();
            collector.register_jsonl_file(&path, window, true, now);
        }
        collector.pending.retain(|path| path != &current);
        collector.pending.push_back(current);
        collector.last_discover_ms = now;

        collector.tick_at(ptr::null_mut(), now);
        let today = collector.snapshot().codex.today_cents;
        let old_progress = collector.files[&old_dir.join("0.jsonl")].offset;
        fs::remove_dir_all(root).unwrap();
        assert!(today > 0, "today's usage must win over the old backlog");
        assert!(old_progress > 0, "the old backlog must also advance");
    }

    #[test]
    fn component_today_append_is_restatted_while_old_file_uses_read_budget() {
        use std::time::{Duration, SystemTime};

        let root = PathBuf::from(std::env::var_os("USERPROFILE").unwrap())
            .join("tmp")
            .join(format!(
                "rundog-today-restat-{}-{}",
                std::process::id(),
                unix_now_ms()
            ));
        let now = stable_test_now();
        let window = day_window(now);
        let current = write_codex_session(
            &root,
            "today.jsonl",
            &[token_count_line(
                &stamp_at(now),
                1_000_000,
                0,
                0,
                1_000_000,
                0,
                0,
            )],
        );
        let mut collector = new_claude_collector(&root);
        collector.catch_up = false;
        collector.register_jsonl_file(&current, window, true, now);
        collector.last_discover_ms = now;
        collector.tick_at(ptr::null_mut(), now);
        let before = collector.snapshot().codex.today_cents;
        assert!(before > 0);

        append_codex_lines(
            &current,
            &[token_count_line(
                &stamp_at(now + 60_000),
                1_000_000,
                0,
                0,
                2_000_000,
                0,
                0,
            )],
        );
        let old = current_codex_session(&root, "old.jsonl");
        fs::write(
            &old,
            format!("{{\"pad\":\"{}\"}}\n", "x".repeat(128 * 1_024)),
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(86_400)),
            )
            .unwrap();
        collector.register_jsonl_file(&old, window, true, now);
        collector.last_discover_ms = now + super::STAT_COOLDOWN_MS;
        collector.tick_at(ptr::null_mut(), now + super::STAT_COOLDOWN_MS);
        let after = collector.snapshot().codex.today_cents;
        let old_progress = collector.files[&old].offset;
        fs::remove_dir_all(root).unwrap();
        assert!(
            after > before,
            "a live append must be visible despite old unread bytes"
        );
        assert!(old_progress > 0, "the old backlog must also advance");
    }

    /// #106: a long-lived Codex session keeps growing in the day directory of
    /// its start date. Once its known unread bytes exceed one steady read, the
    /// collector must keep reading at the catch-up cadence instead of 96 KiB a
    /// minute, so an event behind megabytes of response items counts within
    /// seconds rather than never.
    #[test]
    fn component_known_codex_backlog_drains_at_catch_up_cadence() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-backlog-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let now = stable_test_now();
        let window = day_window(now);
        let session = write_codex_session(
            &root,
            "long-lived.jsonl",
            &[token_count_line(&stamp_at(now), 1_000, 0, 10, 1_000, 0, 10)],
        );
        let mut collector = new_claude_collector(&root);
        collector.catch_up = false;
        collector.register_jsonl_file(&session, window, true, now);
        collector.last_discover_ms = now;
        collector.tick_at(ptr::null_mut(), now);
        assert_eq!(collector.snapshot().codex.month_input_tokens, 1_000);

        let filler = format!(
            r#"{{"type":"response_item","payload":{{"type":"message","content":"{}"}}}}"#,
            "x".repeat(64 * 1_024)
        );
        let mut lines = vec![filler; 64];
        lines.push(token_count_line(
            &stamp_at(now),
            1_000_000,
            0,
            1_000,
            1_001_000,
            0,
            1_010,
        ));
        append_codex_lines(&session, &lines);

        let mut tick_ms = now + super::STAT_COOLDOWN_MS;
        collector.last_discover_ms = tick_ms;
        collector.tick_at(ptr::null_mut(), tick_ms);
        let switched = collector.catching_up();
        let mut showed_scanning = collector.snapshot().month_scan_in_progress;
        let mut ticks = 1;
        while collector.snapshot().codex.month_input_tokens < 1_001_000 && ticks < 12 {
            tick_ms += u64::from(super::USAGE_CATCH_UP_INTERVAL_MS);
            collector.tick_at(ptr::null_mut(), tick_ms);
            showed_scanning |= collector.snapshot().month_scan_in_progress;
            ticks += 1;
        }
        let usage = collector.snapshot().codex;
        let offset = collector.files[&session].offset;
        let size = fs::metadata(&session).unwrap().len();
        let drained = (collector.backlog_bytes, collector.catching_up());
        fs::remove_dir_all(&root).unwrap();
        assert!(
            switched,
            "known unread bytes must switch to the catch-up cadence"
        );
        assert_eq!(
            usage.month_input_tokens, 1_001_000,
            "4 MiB of known unread bytes must drain within 12 catch-up ticks (read {offset} of {size} bytes in {ticks} ticks)"
        );
        assert_eq!(offset, size);
        assert_eq!(
            drained,
            (0, false),
            "a drained backlog returns to the steady cadence"
        );
        assert!(
            !showed_scanning,
            "a few MiB drain in seconds and must not flash the scanning label"
        );
    }

    #[test]
    fn component_failed_paths_keep_wall_clock_retries_at_catch_up_cadence() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-retry-cadence-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let now = stable_test_now();
        let window = day_window(now);
        let session = write_codex_session(
            &root,
            "long-lived.jsonl",
            &[token_count_line(&stamp_at(now), 1_000, 0, 10, 1_000, 0, 10)],
        );
        let mut collector = new_claude_collector(&root);
        collector.catch_up = false;
        collector.register_jsonl_file(&session, window, true, now);
        collector.last_discover_ms = now;
        collector.tick_at(ptr::null_mut(), now);
        let filler = format!(
            r#"{{"type":"response_item","payload":{{"type":"message","content":"{}"}}}}"#,
            "x".repeat(64 * 1_024)
        );
        let mut lines = vec![filler; 64];
        lines.push(token_count_line(
            &stamp_at(now),
            1_000_000,
            0,
            1_000,
            1_001_000,
            0,
            1_010,
        ));
        append_codex_lines(&session, &lines);
        let fresh = write_codex_session(
            &root,
            "fresh.jsonl",
            &[token_count_line(&stamp_at(now), 5_000, 0, 10, 5_000, 0, 10)],
        );
        let mut tick_ms = now + super::STAT_COOLDOWN_MS;
        collector.last_discover_ms = tick_ms;
        collector.tick_at(ptr::null_mut(), tick_ms);
        let backlog_switched = collector.catching_up();

        // An on-access scan now denies the pending session and the
        // registration of a session that has just started.
        collector.fail_file_id = true;
        collector.queue_registration(fresh.clone(), true, tick_ms);
        let step = u64::from(super::USAGE_CATCH_UP_INTERVAL_MS);
        let retries = |collector: &UsageCollector| {
            [&session, &fresh].map(|path| {
                collector
                    .path_retries
                    .get(path)
                    .map(|state| (state.attempts, state.terminal))
            })
        };
        tick_ms += step;
        let first_failure = tick_ms;
        while tick_ms < first_failure + super::PATH_RETRY_MS {
            collector.tick_at(ptr::null_mut(), tick_ms);
            tick_ms += step;
        }
        let after_first_delay = retries(&collector);
        let waiting = (
            collector.backlog_bytes,
            collector.catching_up(),
            collector.registration_paths.contains(&fresh),
        );
        let second_failure = tick_ms;
        while tick_ms < second_failure + 2 * super::PATH_RETRY_MS {
            collector.tick_at(ptr::null_mut(), tick_ms);
            tick_ms += step;
        }
        let after_second_delay = retries(&collector);

        collector.fail_file_id = false;
        let mut ticks = 0;
        while collector.snapshot().codex.month_input_tokens < 1_006_000 && ticks < 24 {
            collector.tick_at(ptr::null_mut(), tick_ms);
            tick_ms += step;
            ticks += 1;
        }
        let recovered = (
            collector.snapshot().codex.month_input_tokens,
            collector.path_retries.is_empty(),
            collector.catching_up(),
        );
        fs::remove_dir_all(&root).unwrap();
        assert!(
            backlog_switched,
            "the appended backlog drives catch-up ticks"
        );
        assert_eq!(
            after_first_delay,
            [Some((1, false)); 2],
            "catch-up ticks must not spend retry attempts faster than wall-clock time"
        );
        assert_eq!(
            waiting,
            (0, false, true),
            "a path waiting out a failure is not readable backlog, and its registration stays queued"
        );
        assert_eq!(
            after_second_delay,
            [Some((2, false)); 2],
            "the second delay doubles"
        );
        assert_eq!(
            recovered,
            (1_006_000, true, false),
            "both sessions recover in {ticks} ticks"
        );
    }

    #[test]
    fn component_unterminated_tail_line_does_not_hold_the_catch_up_cadence() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-partial-tail-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let now = stable_test_now();
        let window = day_window(now);
        let session = write_codex_session(
            &root,
            "writing.jsonl",
            &[token_count_line(&stamp_at(now), 1_000, 0, 10, 1_000, 0, 10)],
        );
        {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().append(true).open(&session).unwrap();
            write!(
                file,
                r#"{{"type":"response_item","payload":"{}"#,
                "y".repeat(4_096)
            )
            .unwrap();
        }
        let mut collector = new_claude_collector(&root);
        collector.catch_up = false;
        collector.register_jsonl_file(&session, window, true, now);
        collector.last_discover_ms = now;
        // The first read consumes the complete line; only the next read can
        // tell that the remainder is an unterminated record.
        collector.tick_at(ptr::null_mut(), now);
        let tick = collector.tick_at(
            ptr::null_mut(),
            now + u64::from(super::USAGE_CATCH_UP_INTERVAL_MS),
        );
        let state = (
            collector.backlog_bytes,
            collector.catching_up(),
            collector.files[&session].waiting_incomplete,
        );
        let counted = collector.snapshot().codex.month_input_tokens;
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(counted, 1_000);
        assert_eq!(tick, UsageTick::Idle);
        assert_eq!(
            state,
            (0, false, true),
            "a line still being written is not readable backlog"
        );
    }

    #[test]
    fn component_unread_backlog_sets_budgets_cadence_and_scanning_flag() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-backlog-flags-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut collector = new_claude_collector(&root);
        collector.catch_up = false;
        assert!(!collector.catching_up());
        assert_eq!(collector.file_budget(), super::MAX_FILES_PER_TICK);
        assert_eq!(collector.byte_budget(), super::MAX_BYTES_PER_TICK);

        collector.backlog_bytes = 1;
        assert!(collector.catching_up());
        assert_eq!(collector.file_budget(), super::CATCH_UP_FILES_PER_TICK);
        assert_eq!(collector.byte_budget(), super::CATCH_UP_BYTES_PER_TICK);
        assert!(!collector.snapshot().month_scan_in_progress);

        collector.backlog_bytes = super::SCANNING_BACKLOG_BYTES;
        assert!(collector.snapshot().month_scan_in_progress);
        assert_eq!(
            collector.diagnostic_source().unread_bytes,
            super::SCANNING_BACKLOG_BYTES
        );

        collector.rescan_current_month();
        assert_eq!(
            collector.backlog_bytes, 0,
            "a rescan drops the old pending queue"
        );
        assert!(
            collector.catching_up(),
            "the rescan itself is catch-up work"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_today_discovers_both_providers_ahead_of_old_directory_backlog() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-today-discovery-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let projects = root.join("claude").join("projects");
        for index in 0..40 {
            fs::create_dir_all(projects.join(format!("old-{index:02}"))).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let active = projects.join("active");
        fs::create_dir_all(&active).unwrap();
        let stamp = current_stamp();
        fs::write(
            active.join("session.jsonl"),
            claude_usage_line("today", &stamp) + "\n",
        )
        .unwrap();
        let now = unix_now_ms();
        let (year, month, day) = super::day_window(now).local_date(now);
        let codex_day =
            super::codex_month_dir(&root.join("codex"), year, month).join(format!("{day:02}"));
        fs::create_dir_all(&codex_day).unwrap();
        fs::write(
            codex_day.join("rollout.jsonl"),
            format!(
                "{TURN_CONTEXT}\n{}\n",
                token_count_line(&stamp, 1_000_000, 0, 0, 1_000_000, 0, 0)
            ),
        )
        .unwrap();

        let mut collector = new_claude_collector(&root);
        for index in 0..40 {
            let logical_id = format!("projects/old-{index:02}/stale.jsonl");
            collector.file_checkpoint.insert(
                crate::core::FileCheckpointKey::Claude(logical_id.clone()),
                crate::core::UsageCursor {
                    active_month: None,
                    kind: crate::core::CursorKind::Claude,
                    logical_id,
                    offset: 0,
                    size: 0,
                    prefix: None,
                    file_id: None,
                    last_model: None,
                    seen_keys: Vec::new(),
                    claude_pending: Vec::new(),
                    contrib_days: Vec::new(),
                },
            );
        }
        collector.catch_up = false;
        collector.today_recovery_ticks = super::TODAY_RECOVERY_TICKS;
        collector.tick_at(std::ptr::null_mut(), now);
        assert!(collector.snapshot().claude.today_cents > 0);
        assert!(collector.snapshot().codex.today_cents > 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn component_month_rescan_counts_codex_session_started_before_previous_month() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-old-start-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let session = write_old_codex_session(
            &root,
            "rollout.jsonl",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().codex.month_input_tokens, 80);
        assert!(collector.files.contains_key(&session));

        collector.rescan_current_month();
        assert_eq!(collector.snapshot().codex.month_input_tokens, 0);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().codex.month_input_tokens, 80);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn component_codex_session_resumed_after_retirement_is_found_by_the_history_walk() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-resumed-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = write_old_codex_session(&root, "rollout.jsonl", &[]);
        let dormant =
            std::time::SystemTime::now() - std::time::Duration::from_secs(100 * 24 * 60 * 60);
        fs::File::options()
            .write(true)
            .open(&session)
            .unwrap()
            .set_modified(dormant)
            .unwrap();
        let mut collector = new_claude_collector(&root);
        let start = unix_now_ms();
        assert_eq!(collector.tick_at(ptr::null_mut(), start), UsageTick::Idle);
        assert!(!collector.catch_up);
        // Too old for a cursor, and it never took a registration slot.
        assert!(!collector.files.contains_key(&session));
        collector.queue_registration(session.clone(), true, start);
        assert!(collector.registrations.is_empty());

        let day_dir = session.parent().unwrap().to_path_buf();
        let dir_mtime = super::path_mtime_ms(&day_dir);
        append_codex_lines(
            &session,
            &[token_count_line(&current_stamp(), 80, 20, 5, 80, 20, 5)],
        );
        assert_eq!(super::path_mtime_ms(&day_dir), dir_mtime);

        // Ordinary rediscovery trusts the unchanged directories.
        let before_walk = start + super::CODEX_HISTORY_WALK_MS - super::REDISCOVER_MS;
        let _ = collector.tick_at(ptr::null_mut(), before_walk);
        assert!(collector.discover.is_empty());
        assert!(!collector.files.contains_key(&session));

        let mut now = start + super::CODEX_HISTORY_WALK_MS;
        for _ in 0..8 {
            if collector.tick_at(ptr::null_mut(), now) == UsageTick::Idle {
                break;
            }
            now += super::REDISCOVER_MS;
        }
        assert_eq!(collector.snapshot().codex.month_input_tokens, 80);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn component_codex_cold_month_dir_waits_for_the_history_walk() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-cold-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let dir = super::codex_month_dir(&root, 2024, 1);
        fs::create_dir_all(&dir).expect("cold month");
        let mtime = super::path_mtime_ms(&dir).expect("mtime");
        let mut discover = std::collections::VecDeque::new();
        let now = mtime.saturating_add(super::HOT_AGE_MS + 1);
        super::queue_codex_month_dirs(&mut discover, &root, 2024, now, Some(super::HOT_AGE_MS));
        assert!(!discover.iter().any(|path| path == &dir));
        super::queue_codex_month_dirs(&mut discover, &root, 2024, now, None);
        let _ = fs::remove_dir_all(&root);
        assert!(discover.iter().any(|path| path == &dir));
    }

    #[test]
    fn component_codex_known_cold_file_append_is_restatted() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-coldfile-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let session = write_codex_session(
            &root,
            "rollout.jsonl",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().codex.month_input_tokens, 80);
        collector.test_mark_file_cold(&session);
        append_codex_lines(&session, &[token_count_line(&stamp, 40, 10, 2, 120, 30, 7)]);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        let usage = collector.snapshot().codex;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 120);
        assert_eq!(usage.month_output_tokens, 7);
    }

    #[test]
    fn component_checkpoint_path_rejects_parent_segments() {
        let root = Path::new(r"C:\tmp\codex");
        let escaped = super::checkpoint_disk_path(
            Path::new(r"C:\tmp\claude"),
            root,
            &crate::core::FileCheckpointKey::Codex("../secret.jsonl".to_owned()),
        );
        assert_eq!(escaped, root.join("secret.jsonl"));
        let slash_escape = super::checkpoint_disk_path(
            Path::new(r"C:\tmp\claude"),
            root,
            &crate::core::FileCheckpointKey::Codex(r"..\..\Windows\secret.jsonl".to_owned()),
        );
        assert_eq!(slash_escape, root.join("Windows").join("secret.jsonl"));
    }

    #[test]
    fn component_codex_year_before_walk_window_is_not_scanned() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-oldyear-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        write_old_year_codex_session(
            &root,
            year_outside_walk_window(),
            "rollout.jsonl",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let usage = collect_codex(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 0);
        assert_eq!(usage.month_output_tokens, 0);
    }

    #[test]
    fn component_codex_known_file_outside_walk_window_is_reconciled() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-knownold-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let year = year_outside_walk_window();
        write_old_year_codex_session(
            &root,
            year,
            "rollout.jsonl",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let mut collector = new_claude_collector(&root);
        collector.test_remember_codex(&format!("sessions/{year}/01/rollout.jsonl"));
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        let usage = collector.snapshot().codex;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 80);
        assert_eq!(usage.month_output_tokens, 5);
    }

    #[test]
    fn component_codex_known_old_session_restart_sees_append() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-codex-oldrestart-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let stamp = current_stamp();
        let year = year_outside_walk_window();
        let session = write_old_year_codex_session(
            &root,
            year,
            "rollout.jsonl",
            &[token_count_line(&stamp, 80, 20, 5, 80, 20, 5)],
        );
        let mut first = new_persisted_collector(&root, store_root.clone());
        first.test_remember_codex(&format!("sessions/{year}/01/rollout.jsonl"));
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().codex.month_input_tokens, 80);
        append_codex_lines(&session, &[token_count_line(&stamp, 40, 10, 2, 120, 30, 7)]);
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        let usage = restored.snapshot().codex;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(usage.month_input_tokens, 120);
        assert_eq!(usage.month_output_tokens, 7);
    }

    #[test]
    fn component_claude_failure_does_not_block_codex_apply() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-fetch-isol-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut collector = new_claude_collector(&root);
        assert!(collector.test_complete_fetch(
            crate::core::ProviderFetchKind::Codex,
            Some(sample_limit_usage(210)),
            None,
        ));
        assert!(!collector.test_complete_fetch(
            crate::core::ProviderFetchKind::Claude,
            None,
            Some(crate::core::FetchErrorKind::HttpStatus),
        ));
        let snap = collector.snapshot();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(snap.codex.primary.unwrap().used_tenths, 210);
        assert!(snap.claude.primary.is_none());
        assert_eq!(
            collector.test_fetch_freshness(crate::core::ProviderFetchKind::Claude),
            crate::core::LimitsFreshness::Failed
        );
        assert_eq!(
            collector.test_fetch_freshness(crate::core::ProviderFetchKind::Codex),
            crate::core::LimitsFreshness::Current
        );
    }

    #[test]
    fn component_local_jsonl_limits_keep_expired_percent_for_presentation() {
        let expired = crate::core::LimitWindow {
            used_tenths: 280,
            resets_at_ms: 1_000,
            window_minutes: 300,
        };
        assert_eq!(expired.effective(2_000).used_tenths, 0);
        assert_eq!(expired.used_tenths, 280);
        assert!(!expired.is_current(2_000));
        assert_eq!(
            crate::core::format_limit_label("5h", Some(expired), 2_000),
            "5h: —"
        );
        assert_ne!(
            crate::core::format_limit_label("5h", Some(expired), 2_000),
            "5h: 0%"
        );
    }

    #[test]
    fn component_failed_fetch_does_not_write_zero_percent() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-fetch-zero-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut collector = new_claude_collector(&root);
        assert!(collector.test_complete_fetch(
            crate::core::ProviderFetchKind::Claude,
            Some(sample_limit_usage(410)),
            None,
        ));
        assert!(!collector.test_complete_fetch(
            crate::core::ProviderFetchKind::Claude,
            None,
            Some(crate::core::FetchErrorKind::Transport),
        ));
        let window = collector.snapshot().claude.primary.unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(window.used_tenths, 410);
        assert_ne!(window.used_tenths, 0);
        assert_eq!(
            collector.test_fetch_freshness(crate::core::ProviderFetchKind::Claude),
            crate::core::LimitsFreshness::Stale
        );
    }

    #[test]
    fn component_late_fetch_after_cancel_is_rejected() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-fetch-late-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut collector = new_claude_collector(&root);
        let now = unix_now_ms();
        let generation = crate::core::start_fetch(&mut collector.claude_fetch.state, now);
        collector.cancel_remote_fetches();
        let applied = collector.apply_remote_outcome(
            crate::core::ProviderFetchKind::Claude,
            super::SlotOutcome {
                generation,
                usage: Some(sample_limit_usage(990)),
                error: None,
                observed_at_ms: now,
            },
            now,
        );
        let _ = fs::remove_dir_all(&root);
        assert!(!applied);
        assert!(collector.snapshot().claude.primary.is_none());
    }

    #[test]
    fn component_spawn_failure_clears_inflight() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-fetch-spawn-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut collector = new_claude_collector(&root);
        collector.test_mark_spawn_failure(crate::core::ProviderFetchKind::Codex);
        let _ = fs::remove_dir_all(&root);
        assert!(!collector.codex_fetch.state.in_flight);
        assert_eq!(
            collector.codex_fetch.state.last_error,
            Some(crate::core::FetchErrorKind::SpawnFailed)
        );
        assert!(crate::core::should_start_fetch(
            &collector.codex_fetch.state,
            unix_now_ms() + crate::core::FETCH_BACKOFF_INITIAL_MS,
            super::CODEX_LIMITS_PERIOD_MS,
        ));
    }

    #[test]
    fn component_diagnostics_are_bounded_and_secret_free() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-diag-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        write_codex_session(
            &root,
            "rollout.jsonl",
            &[token_count_line(&current_stamp(), 80, 20, 5, 80, 20, 5)],
        );
        let mut collector = new_persisted_collector(&root, store_root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        collector.test_complete_fetch(
            crate::core::ProviderFetchKind::Claude,
            None,
            Some(crate::core::FetchErrorKind::AuthMissing),
        );
        let snapshot = collector.diagnostics();
        let rendered = format!("{snapshot:?}");
        let _ = fs::remove_dir_all(&root);
        assert!(snapshot.known_files >= 1);
        assert!(snapshot.usage_parse_bytes > 0);
        assert_eq!(
            snapshot.checkpoint_schema,
            u64::from(crate::core::USAGE_STATE_SCHEMA_VERSION)
        );
        assert_eq!(snapshot.startup_mode, crate::core::StartupMode::Test as u64);
        assert!(!rendered.contains("Bearer"));
        assert!(!rendered.contains("Authorization"));
        assert!(!rendered.contains("sk-"));
        assert!(!rendered.contains("prompt"));
        assert!(!rendered.contains("refresh_token"));
    }

    #[test]
    fn component_diagnostics_report_live_queues_and_provider_work_without_mutation() {
        use super::{DirListing, Ordering, PathRetryState};

        let root = std::env::temp_dir().join("run-dog-diagnostic-gauges");
        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        let empty = collector.diagnostics();
        assert_eq!(empty.retained_dirs, 0);
        assert_eq!(empty.queued_discover_dirs, 0);
        assert_eq!(empty.queued_pending_files, 0);
        assert_eq!(empty.queued_registrations, 0);
        assert_eq!(empty.queued_deferred_files, 0);
        assert_eq!(empty.queued_retirements, 0);
        assert_eq!(empty.deduped_registration_paths, 0);
        assert_eq!(empty.deduped_retired_paths, 0);
        assert_eq!(empty.tracked_path_retries, 0);
        assert_eq!(empty.stored_file_checkpoints, 0);
        assert_eq!(empty.claude_fetch_in_flight, 0);
        assert_eq!(empty.codex_fetch_in_flight, 0);

        let dir = root.join("sessions");
        let file = dir.join("session.jsonl");
        collector.dirs.insert(
            dir.clone(),
            DirListing {
                mtime_ms: 0,
                dirs: Vec::new(),
            },
        );
        collector.discover.push_back(dir.clone());
        collector.discover.push_back(root.join("other"));
        collector.pending.push_back(file.clone());
        collector.registrations.push_back((file.clone(), true));
        collector.deferred.push_back(file.clone());
        collector
            .retirement
            .push_back((file.clone(), SourceKind::Codex));
        collector.registration_paths.insert(file.clone());
        collector.retired_paths.insert(file.clone());
        collector.path_retries.insert(
            file,
            PathRetryState {
                attempts: 1,
                terminal: false,
                retry_after_ms: 0,
            },
        );
        collector.test_remember_codex("sessions/2026/09/26/session.jsonl");
        collector
            .claude_fetch
            .in_flight
            .store(true, Ordering::SeqCst);

        let first = collector.diagnostics();
        assert_eq!(first.retained_dirs, 1);
        assert_eq!(first.queued_discover_dirs, 2);
        assert_eq!(first.queued_pending_files, 1);
        assert_eq!(first.queued_registrations, 1);
        assert_eq!(
            first.pending_files, 2,
            "existing combined gauge is unchanged"
        );
        assert_eq!(first.queued_deferred_files, 1);
        assert_eq!(first.queued_retirements, 1);
        assert_eq!(first.deduped_registration_paths, 1);
        assert_eq!(first.deduped_retired_paths, 1);
        assert_eq!(first.tracked_path_retries, 1);
        assert_eq!(first.stored_file_checkpoints, 1);
        assert_eq!(first.claude_fetch_in_flight, 1);
        assert_eq!(first.codex_fetch_in_flight, 0);
        assert_eq!(collector.diagnostics(), first, "diagnostics is read-only");
        assert_eq!(collector.discover.len(), 2);
        assert_eq!(collector.file_checkpoint.len(), 1);

        collector
            .claude_fetch
            .in_flight
            .store(false, Ordering::SeqCst);
        collector
            .codex_fetch
            .in_flight
            .store(true, Ordering::SeqCst);
        collector.registrations.clear();
        let changed = collector.diagnostics();
        assert_eq!(changed.pending_files, 1);
        assert_eq!(changed.queued_registrations, 0);
        assert_eq!(changed.claude_fetch_in_flight, 0);
        assert_eq!(changed.codex_fetch_in_flight, 1);
    }

    #[test]
    fn component_codex_and_claude_limit_payloads_round_trip() {
        let codex = parse_codex_limits_line(
            r#"{"timestamp":"2026-08-16T01:02:03Z","payload":{"rate_limits":{"plan_type":"promax","primary":{"used_percent":5.0,"resets_at":1780000000,"window_minutes":300},"secondary":{"used_percent":21.5,"resets_at":1780500000,"window_minutes":10080}}}}"#,
        )
        .expect("codex limits");
        assert_eq!(codex.plan_label().as_deref(), Some("ChatGPT Pro 500"));
        assert_eq!(codex.primary.unwrap().used_tenths, 50);
        assert_eq!(codex.secondary.unwrap().window_minutes, 10_080);

        let claude = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":28.4,"resets_at":"2026-08-16T07:39:00Z"},"seven_day":{"utilization":13,"resets_at":"2026-08-18T00:00:00Z"}}"#,
            Some("max"),
        )
        .expect("claude limits");
        assert_eq!(claude.plan_label().as_deref(), Some("Max"));
        assert_eq!(claude.primary.unwrap().used_tenths, 284);
        assert_eq!(claude.secondary.unwrap().window_minutes, 10_080);

        let max_20x = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":1.0},"seven_day":{"utilization":34.0}}"#,
            Some("default_claude_max_20x"),
        )
        .expect("claude max 20x");
        assert_eq!(max_20x.plan_label().as_deref(), Some("Ultra"));
        assert!(max_20x.fable.is_none());

        let max_5x = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":1.0},"seven_day":{"utilization":34.0}}"#,
            Some("default_claude_max_5x"),
        )
        .expect("claude max 5x");
        assert_eq!(max_5x.plan_label().as_deref(), Some("Max"));
    }

    #[test]
    fn component_claude_plan_comes_from_subscription_type_and_max_tier() {
        let plan = |kind: Option<&str>, tier: Option<&str>| {
            claude_plan_slug(kind.map(str::to_owned), tier.map(str::to_owned))
        };
        // Local credentials on 2026-10-31: subscriptionType max + 20x tier.
        assert_eq!(
            plan(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("default_claude_max_20x")
        );
        assert_eq!(plan(Some("max"), None).as_deref(), Some("max"));
        assert_eq!(
            plan(None, Some("default_claude_max_5x")).as_deref(),
            Some("default_claude_max_5x")
        );
        // A Team premium seat carries the 5x tier but is still Team.
        assert_eq!(
            plan(Some("team"), Some("default_claude_max_5x")).as_deref(),
            Some("team")
        );
        assert_eq!(plan(Some("pro"), Some("")).as_deref(), Some("pro"));
        assert_eq!(plan(Some(""), Some("")), None);
        assert_eq!(plan(None, None), None);
    }

    #[test]
    fn component_claude_fable_model_scoped_is_not_the_weekly_all_models_window() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":61.0,"resets_at":"2026-08-16T07:39:00Z"},"seven_day":{"utilization":40.0,"resets_at":"2026-08-18T00:00:00Z"},"model_scoped":[{"display_name":"Fable","utilization":41.0,"resets_at":"2026-08-18T00:00:00Z"}]}"#,
            Some("max"),
        )
        .expect("claude with fable");
        assert_eq!(usage.secondary.unwrap().used_tenths, 400);
        assert_eq!(usage.fable.unwrap().used_tenths, 410);
        assert_eq!(usage.fable.unwrap().window_minutes, 10_080);
        assert_eq!(
            usage.fable.unwrap().resets_at_ms,
            usage.secondary.unwrap().resets_at_ms
        );
    }

    #[test]
    fn component_claude_fable_weekly_scoped_limit_uses_percent() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":8.0},"seven_day":{"utilization":2.0},"limits":[{"kind":"weekly_scoped","percent":65.0,"resets_at":"2026-07-31T23:59:59Z","scope":{"model":{"display_name":"Fable"}},"is_active":true}]}"#,
            None,
        )
        .expect("weekly_scoped fable");
        assert_eq!(usage.fable.unwrap().used_tenths, 650);
        assert_eq!(usage.secondary.unwrap().used_tenths, 20);
    }

    #[test]
    fn component_claude_absent_fable_is_not_invented() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":10.0},"seven_day":{"utilization":20.0},"model_scoped":[{"display_name":"Opus","utilization":90.0}],"limits":[{"kind":"weekly_scoped","percent":12.0,"scope":{"model":{"display_name":"Sonnet"}}}]}"#,
            None,
        )
        .expect("no fable");
        assert!(usage.fable.is_none());
        assert_eq!(usage.secondary.unwrap().used_tenths, 200);
    }

    #[test]
    fn component_claude_seven_day_fable_field_is_accepted_when_present() {
        let usage = parse_claude_usage_response(
            r#"{"five_hour":{"utilization":1.0},"seven_day":{"utilization":2.0},"seven_day_fable":{"utilization":55.0,"resets_at":"2026-08-18T00:00:00Z"}}"#,
            None,
        )
        .expect("seven_day_fable");
        assert_eq!(usage.fable.unwrap().used_tenths, 550);
    }

    #[test]
    fn component_codex_spark_extra_limit_is_not_the_subscription_window() {
        let spark = parse_codex_limits_line(
            r#"{"payload":{"rate_limits":{"limit_name":"GPT-5.3-Codex-Spark","plan_type":"pro","primary":{"used_percent":0.0,"window_minutes":10080,"resets_at":1787381403},"secondary":null}}}"#,
        )
        .expect("spark extra limit");
        assert!(!is_subscription_limits(&spark));
        assert!(is_subscription_limits(&parse_codex_limits_line(
            r#"{"payload":{"rate_limits":{"plan_type":"pro","primary":{"used_percent":5.0,"window_minutes":300,"resets_at":1780000000},"secondary":{"used_percent":21.5,"window_minutes":10080,"resets_at":1780500000}}}}"#,
        )
        .expect("subscription windows")));
    }

    #[test]
    fn component_codex_jsonl_banked_reset_count_is_optional() {
        let with_credits = parse_codex_limits_line(
            r#"{"payload":{"rate_limits":{"plan_type":"plus","primary":{"used_percent":5.0,"window_minutes":300,"resets_at":1780000000},"secondary":{"used_percent":4.0,"window_minutes":10080,"resets_at":1780500000},"rate_limit_reset_credits":{"available_count":3}}}}"#,
        )
        .expect("jsonl banked");
        assert_eq!(with_credits.banked_reset_available, Some(3));
        let without = parse_codex_limits_line(
            r#"{"payload":{"rate_limits":{"plan_type":"plus","primary":{"used_percent":5.0,"window_minutes":300,"resets_at":1780000000}}}}"#,
        )
        .expect("jsonl windows");
        assert!(without.banked_reset_available.is_none());
    }

    #[test]
    fn component_chatgpt_wham_usage_maps_primary_and_weekly_windows() {
        let usage = parse_wham_usage_response(
            r#"{"plan_type":"pro","rate_limit":{"primary_window":{"used_percent":34,"limit_window_seconds":18000,"reset_at":1778091218},"secondary_window":{"used_percent":37,"limit_window_seconds":604800,"reset_at":1778605571}}}"#,
        )
        .expect("wham usage");
        assert_eq!(usage.plan_label().as_deref(), Some("ChatGPT Pro 200"));
        assert_eq!(usage.primary.unwrap().window_minutes, 300);
        assert_eq!(usage.primary.unwrap().used_tenths, 340);
        assert_eq!(usage.secondary.unwrap().window_minutes, 10_080);
        assert_eq!(usage.secondary.unwrap().used_tenths, 370);
        assert!(usage.banked_reset_available.is_none());
    }

    #[test]
    fn component_chatgpt_wham_usage_reads_banked_reset_count() {
        let usage = parse_wham_usage_response(
            r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":27,"limit_window_seconds":18000,"reset_at":1782770922},"secondary_window":{"used_percent":4,"limit_window_seconds":604800,"reset_at":1783357722}},"rate_limit_reset_credits":{"available_count":2}}"#,
        )
        .expect("wham with banked resets");
        assert_eq!(usage.plan_label().as_deref(), Some("ChatGPT Plus"));
        assert_eq!(usage.banked_reset_available, Some(2));
        assert_eq!(usage.primary.unwrap().used_tenths, 270);
        assert_eq!(usage.secondary.unwrap().used_tenths, 40);
    }

    #[test]
    fn component_chatgpt_wham_usage_does_not_invent_banked_reset() {
        assert_eq!(
            parse_wham_usage_response(
                r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":27,"limit_window_seconds":18000,"reset_at":1782770922}}}"#,
            )
            .expect("windows only")
            .banked_reset_available,
            None
        );
        assert_eq!(
            parse_wham_usage_response(r#"{"rate_limit_reset_credits":{"available_count":0}}"#)
                .expect("zero banked")
                .banked_reset_available,
            Some(0)
        );
    }

    #[test]
    fn component_catch_up_window_keeps_current_month_and_drops_epoch() {
        let window = super::day_window(unix_now_ms());
        assert!(is_current_month(unix_now_ms(), window));
        assert!(!is_current_month(0, window));
    }

    #[test]
    fn component_deleted_pending_log_releases_catch_up_and_can_resume() {
        let root = std::env::temp_dir().join(format!(
            "rundog-deleted-pending-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let start = stable_test_now();
        let stamp = stamp_at(start);
        let body: String = (0..8)
            .map(|n| {
                format!(
                    "{}\n",
                    claude_usage_line_with_len(&format!("event-{n}"), &stamp, 200_000)
                )
            })
            .collect();
        fs::write(&session, &body).unwrap();
        let mut collector = new_claude_collector(&root);
        assert_eq!(
            collector.tick_at(ptr::null_mut(), start),
            UsageTick::MoreWork
        );
        let collected = collector.snapshot().claude.month_input_tokens;
        let offset = collector.test_file_offset(&session).unwrap();
        assert!(offset > 0 && offset < body.len() as u64);
        fs::remove_file(&session).unwrap();
        for tick in 1..=super::MAX_PATH_RETRIES {
            collector.tick_at(
                ptr::null_mut(),
                start.saturating_add(u64::from(tick) * super::REDISCOVER_MS),
            );
        }
        assert!(!collector.snapshot().month_scan_in_progress);
        assert!(collector.pending.is_empty());
        assert!(collector
            .path_retries
            .get(&session)
            .is_some_and(|state| state.terminal));
        assert_eq!(collector.test_file_offset(&session), Some(offset));
        assert_eq!(collector.snapshot().claude.month_input_tokens, collected);
        // Reappearance must resume without counting the already collected IDs.
        fs::write(&session, body).unwrap();
        for tick in 1_u64..=32 {
            collector.tick_at(
                ptr::null_mut(),
                start
                    .saturating_add(super::TERMINAL_PATH_RETRY_MS)
                    .saturating_add(super::COLD_RESTAT_MS)
                    .saturating_add(tick * super::REDISCOVER_MS),
            );
        }
        assert_eq!(collector.snapshot().claude.month_input_tokens, 8_000_000);
        assert_eq!(collector.snapshot().claude.today_cost_nanos, 40_000_000_000);
        assert!(!collector.path_retries.contains_key(&session));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_permanent_registration_failure_reaches_terminal_and_keeps_healthy_append_live() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!(
            "rundog-terminal-registration-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let healthy = claude_session(&root);
        fs::write(
            &healthy,
            format!("{}\n", claude_usage_line("healthy-first", &current_stamp())),
        )
        .unwrap();
        let unreadable_dir = root.join("claude").join("projects").join("unreadable");
        fs::create_dir_all(&unreadable_dir).unwrap();
        let unreadable = unreadable_dir.join("session.jsonl");
        fs::write(
            &unreadable,
            format!("{}\n", claude_usage_line("never-probed", &current_stamp())),
        )
        .unwrap();

        let mut collector = new_claude_collector(&root);
        collector.test_fail_file_id_for(&unreadable);
        let start = unix_now_ms();
        collector.tick_at(ptr::null_mut(), start);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);

        fs::OpenOptions::new()
            .append(true)
            .open(&healthy)
            .unwrap()
            .write_all(
                format!(
                    "{}\n",
                    claude_usage_line("healthy-append", &current_stamp())
                )
                .as_bytes(),
            )
            .unwrap();
        for tick in 1..=super::MAX_PATH_RETRIES {
            collector.tick_at(
                ptr::null_mut(),
                start.saturating_add(u64::from(tick) * super::REDISCOVER_MS),
            );
        }

        assert!(!collector.snapshot().month_scan_in_progress);
        assert!(collector.registrations.is_empty());
        assert!(collector
            .path_retries
            .get(&unreadable)
            .is_some_and(|state| state.terminal));
        assert_eq!(collector.snapshot().claude.month_input_tokens, 2_000_000);
        assert_eq!(collector.snapshot().claude.today_cost_nanos, 10_000_000_000);
        assert_eq!(collector.snapshot().claude.month_cost_nanos, 10_000_000_000);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn component_new_session_during_terminal_catch_up_is_discovered_once_after_roll_forward() {
        let root = std::env::temp_dir().join(format!(
            "rundog-hot-session-during-catch-up-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let start = stable_test_now();
        let stamp = stamp_at(start);
        let unreadable_dir = root.join("claude").join("projects").join("unreadable");
        fs::create_dir_all(&unreadable_dir).unwrap();
        let unreadable = unreadable_dir.join("session.jsonl");
        fs::write(
            &unreadable,
            format!("{}\n", claude_usage_line("never-probed", &stamp)),
        )
        .unwrap();
        let mut collector = new_claude_collector(&root);
        collector.test_fail_file_id_for(&unreadable);
        collector.tick_at(ptr::null_mut(), start);

        let hot_dir = root.join("claude").join("projects").join("hot");
        fs::create_dir_all(&hot_dir).unwrap();
        let hot = hot_dir.join("session.jsonl");
        fs::write(
            &hot,
            format!("{}\n", claude_usage_line("hot-session", &stamp)),
        )
        .unwrap();
        // Model filesystems whose directory timestamps are too coarse to
        // distinguish creation of the new session directory from the first
        // projects-root scan.
        let projects = root.join("claude").join("projects");
        let unchanged_mtime = super::path_mtime_ms(&projects).unwrap();
        collector
            .dirs
            .get_mut(&projects)
            .expect("projects root was discovered")
            .mtime_ms = unchanged_mtime;

        for tick in 1..=(super::MAX_PATH_RETRIES + 1) {
            collector.tick_at(
                ptr::null_mut(),
                start.saturating_add(u64::from(tick) * super::REDISCOVER_MS),
            );
        }
        assert!(!collector.snapshot().month_scan_in_progress);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);
        assert_eq!(collector.snapshot().claude.today_cost_nanos, 5_000_000_000);

        // A second rediscovery must not replay the committed hot session.
        collector.tick_at(
            ptr::null_mut(),
            start.saturating_add(u64::from(super::MAX_PATH_RETRIES + 2) * super::REDISCOVER_MS),
        );
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);
        assert_eq!(collector.snapshot().claude.today_cost_nanos, 5_000_000_000);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn component_empty_snapshot_catch_up_reads_current_month_jsonl() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-usage-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let project = root.join("claude").join("projects").join("p1");
        fs::create_dir_all(&project).expect("temp project");
        let now = unix_now_ms();
        let (year, month, day) = local_ymd(now, 0);
        let (hour, minute) = local_hms(now, 0);
        let line = format!(
            r#"{{"type":"assistant","timestamp":"{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z","requestId":"r1","message":{{"id":"m1","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
        );
        fs::write(project.join("session.jsonl"), format!("{line}\n")).expect("jsonl");

        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        assert_eq!(collector.snapshot().claude.month_cents, 0);
        let mut last = UsageTick::MoreWork;
        for _ in 0..16 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents > 0 {
                break;
            }
        }
        let _ = fs::remove_dir_all(&root);
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 500);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);
        assert_eq!(collector.snapshot().claude.month_output_tokens, 0);
        assert!(!collector.catch_up);
    }

    #[test]
    fn component_oversized_jsonl_line_does_not_block_later_usage() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-usage-long-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let project = root.join("claude").join("projects").join("p1");
        fs::create_dir_all(&project).expect("temp project");
        let now = unix_now_ms();
        let (year, month, day) = local_ymd(now, 0);
        let (hour, minute) = local_hms(now, 0);
        let timestamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z");
        let event = |id: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"{timestamp}","requestId":"{id}","message":{{"id":"{id}","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
            )
        };
        let blob = "x".repeat(600_000);
        let jsonl = format!(
            "{}\n{{\"type\":\"user\",\"blob\":\"{blob}\"}}\n{}\n",
            event("a"),
            event("b")
        );
        fs::write(project.join("session.jsonl"), jsonl).expect("jsonl");

        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        let mut last = UsageTick::MoreWork;
        for _ in 0..64 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents == 1_000 {
                break;
            }
        }
        let _ = fs::remove_dir_all(&root);
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 1_000);
        assert!(!collector.catch_up);
    }

    #[test]
    fn component_checkpoint_restore_reads_only_appended_jsonl() {
        use super::{
            day_window, file_checkpoint_key, parse_timestamp, unix_now_ms, SourceKind,
            UsageCollector, UsageTick,
        };
        use crate::core::{FileCheckpointCursor, UsageCheckpoint};
        use std::collections::HashMap;

        let root = std::env::temp_dir().join(format!(
            "run-dog-usage-checkpoint-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let claude_dir = root.join("claude");
        let codex_home = root.join("codex");
        let project = claude_dir.join("projects").join("p1");
        fs::create_dir_all(&project).expect("temp project");
        let session = project.join("session.jsonl");
        let now = unix_now_ms();
        let (year, month, day) = local_ymd(now, 0);
        let (hour, minute) = local_hms(now, 0);
        let timestamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z");
        let timestamp_ms = parse_timestamp(&timestamp).expect("timestamp");
        let event = |id: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"{timestamp}","requestId":"{id}","message":{{"id":"{id}","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
            )
        };
        fs::write(&session, format!("{}\n", event("a"))).expect("jsonl");

        let mut collector =
            UsageCollector::with_dirs(claude_dir.clone(), codex_home.clone(), false);
        let mut last = UsageTick::MoreWork;
        for _ in 0..16 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents > 0 {
                break;
            }
        }
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 500);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);

        let window = day_window(now);
        let file_size = fs::metadata(&session).expect("session").len();
        let key = file_checkpoint_key(&session, &claude_dir, &codex_home, SourceKind::Claude)
            .expect("checkpoint key");
        let checkpoint = UsageCheckpoint {
            month_start: window.month_start,
            today: window.today,
            last_collected_ms: timestamp_ms,
            catch_up_done: true,
            snapshot: collector.snapshot(),
            files: HashMap::from([(
                key,
                FileCheckpointCursor {
                    offset: file_size,
                    size: file_size,
                },
            )]),
        };

        fs::OpenOptions::new()
            .append(true)
            .open(&session)
            .and_then(|mut file| {
                use std::io::Write;
                file.write_all(format!("{}\n", event("b")).as_bytes())
            })
            .expect("append");

        let mut restored = UsageCollector::with_dirs(claude_dir.clone(), codex_home.clone(), false);
        restored.apply_checkpoint(window, checkpoint);
        last = UsageTick::MoreWork;
        for _ in 0..16 {
            last = restored.tick(ptr::null_mut());
            if last == UsageTick::Idle && restored.snapshot().claude.month_cents == 1_000 {
                break;
            }
        }
        let _ = fs::remove_dir_all(&root);
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(restored.snapshot().claude.month_cents, 1_000);
        assert_eq!(restored.snapshot().claude.month_input_tokens, 2_000_000);
        assert!(!restored.catch_up);
    }

    #[test]
    fn component_rescan_current_month_rebuilds_totals_from_jsonl() {
        use super::{unix_now_ms, UsageCollector, UsageTick};
        use crate::core::local_ymd;

        let root = std::env::temp_dir().join(format!(
            "run-dog-usage-rescan-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let claude_dir = root.join("claude");
        let project = claude_dir.join("projects").join("p1");
        fs::create_dir_all(&project).expect("temp project");
        let now = unix_now_ms();
        let (year, month, day) = local_ymd(now, 0);
        let timestamp = format!("{year:04}-{month:02}-{day:02}T12:00:00Z");
        let line = format!(
            r#"{{"type":"assistant","timestamp":"{timestamp}","requestId":"a","message":{{"id":"a","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
        );
        fs::write(project.join("session.jsonl"), format!("{line}\n")).expect("jsonl");

        let mut collector =
            UsageCollector::with_dirs(claude_dir.clone(), root.join("codex"), false);
        for _ in 0..16 {
            if collector.tick(ptr::null_mut()) == UsageTick::Idle
                && collector.snapshot().claude.month_cents == 500
            {
                break;
            }
        }
        assert_eq!(collector.snapshot().claude.month_cents, 500);

        collector.snapshot.claude.month_cents = 12;
        collector.snapshot.claude.month_input_tokens = 0;
        collector.catch_up = false;
        collector.rescan_current_month();
        assert!(collector.catch_up);
        assert_eq!(collector.snapshot().claude.month_cents, 0);

        let mut last = UsageTick::MoreWork;
        for _ in 0..16 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents == 500 {
                break;
            }
        }
        let _ = fs::remove_dir_all(&root);
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 500);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 1_000_000);
    }

    #[test]
    fn component_rewritten_transcript_replaces_contribution_instead_of_rebilling() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-usage-rewrite-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let project = root.join("claude").join("projects").join("p1");
        fs::create_dir_all(&project).expect("temp project");
        let session = project.join("session.jsonl");
        let now = unix_now_ms();
        let (year, month, day) = local_ymd(now, 0);
        let (hour, minute) = local_hms(now, 0);
        let timestamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z");
        let event = |id: usize| {
            format!(
                r#"{{"type":"assistant","timestamp":"{timestamp}","requestId":"r{id}","message":{{"id":"m{id}","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
            )
        };
        let write_session = |path: &Path, count: usize| {
            let mut body = String::new();
            for id in 0..count {
                body.push_str(&event(id));
                body.push('\n');
            }
            fs::write(path, body).expect("jsonl");
        };
        // More events than the 512-key dedupe window: a replay must not re-bill
        // keys that leave the window while the replay is still in flight.
        write_session(&session, 600);

        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        let mut last = UsageTick::MoreWork;
        for _ in 0..64 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents == 300_000 {
                break;
            }
        }
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 300_000);

        // Atomic replacement keeps the 600 events and adds 10. A FileId change
        // rebuilds the cursor; the totals must reflect the replacement, not
        // the old share plus the full replay.
        // A non-.jsonl staged name stays out of the scanner's discovery.
        let staged = project.join("session.staged");
        write_session(&staged, 610);
        fs::remove_file(&session).expect("remove old");
        fs::rename(&staged, &session).expect("replace");
        collector.last_discover_ms = 0;
        last = UsageTick::MoreWork;
        for _ in 0..64 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents == 305_000 {
                break;
            }
        }
        let _ = fs::remove_dir_all(&root);
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 305_000);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 610_000_000);
    }

    #[test]
    fn component_shrunk_transcript_removes_the_dropped_share() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-usage-shrink-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let project = root.join("claude").join("projects").join("p1");
        fs::create_dir_all(&project).expect("temp project");
        let session = project.join("session.jsonl");
        let now = unix_now_ms();
        let (year, month, day) = local_ymd(now, 0);
        let (hour, minute) = local_hms(now, 0);
        let timestamp = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z");
        let event = |id: usize| {
            format!(
                r#"{{"type":"assistant","timestamp":"{timestamp}","requestId":"r{id}","message":{{"id":"m{id}","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
            )
        };
        let write_session = |count: usize| {
            let mut body = String::new();
            for id in 0..count {
                body.push_str(&event(id));
                body.push('\n');
            }
            fs::write(&session, body).expect("jsonl");
        };
        write_session(600);

        let mut collector =
            UsageCollector::with_dirs(root.join("claude"), root.join("codex"), false);
        let mut last = UsageTick::MoreWork;
        for _ in 0..64 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents == 300_000 {
                break;
            }
        }
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 300_000);

        // Truncate in place: the dropped 10 events must leave the aggregate.
        // An in-place rewrite leaves the directory mtime untouched, so the
        // file re-enters through the cooled-down hot restat arm instead of a
        // rediscovery.
        write_session(590);
        let mut tick_ms = unix_now_ms() + super::STAT_COOLDOWN_MS;
        last = UsageTick::MoreWork;
        for _ in 0..64 {
            last = collector.tick_at(ptr::null_mut(), tick_ms);
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents == 295_000 {
                break;
            }
            tick_ms += super::STAT_COOLDOWN_MS;
        }
        let _ = fs::remove_dir_all(&root);
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 295_000);
        assert_eq!(collector.snapshot().claude.month_input_tokens, 590_000_000);
    }

    #[test]
    fn component_older_jsonl_still_counts_after_newer_file() {
        use super::{unix_now_ms, UsageCollector, UsageTick};

        let root = std::env::temp_dir().join(format!(
            "run-dog-usage-order-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let claude_dir = root.join("claude");
        let project = claude_dir.join("projects").join("p1");
        fs::create_dir_all(&project).expect("temp project");
        let stamp = stamp_at(stable_test_now());
        let event = |id: &str, stamp: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"{stamp}","requestId":"{id}","message":{{"id":"{id}","model":"claude-opus-5","usage":{{"input_tokens":1000000,"output_tokens":0}}}}}}"#
            )
        };
        fs::write(
            project.join("older.jsonl"),
            format!("{}\n", event("old", &stamp)),
        )
        .expect("older jsonl");
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            project.join("newer.jsonl"),
            format!("{}\n", event("new", &stamp)),
        )
        .expect("newer jsonl");

        let mut collector = UsageCollector::with_dirs(claude_dir, root.join("codex"), false);
        let mut last = UsageTick::MoreWork;
        for _ in 0..32 {
            last = collector.tick(ptr::null_mut());
            if last == UsageTick::Idle && collector.snapshot().claude.month_cents == 1_000 {
                break;
            }
        }
        let cents = collector.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(last, UsageTick::Idle);
        assert_eq!(
            cents, 1_000,
            "newer-first scan must still count older files"
        );
    }

    #[test]
    #[ignore = "manual: scans installed Claude/Codex JSONL on this machine"]
    fn live_installed_jsonl_full_scan_round_trips_month_totals() {
        use std::path::PathBuf;

        let home = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_default();
        let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let codex_home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        if !claude_dir.join("projects").is_dir() && !codex_home.is_dir() {
            eprintln!("skip: no Claude/Codex directories");
            return;
        }

        let mut collector = UsageCollector::with_dirs(claude_dir, codex_home, false);
        let baseline = run_until_scan_idle(&mut collector, 20_000);
        eprintln!(
            "baseline: claude_month={}c codex_month={}c claude_in={} claude_out={} codex_in={} codex_out={} scan={}",
            baseline.claude.month_cents,
            baseline.codex.month_cents,
            baseline.claude.month_input_tokens,
            baseline.claude.month_output_tokens,
            baseline.codex.month_input_tokens,
            baseline.codex.month_output_tokens,
            baseline.month_scan_in_progress
        );
        if std::env::var_os("RUNDOG_AUDIT_ONCE").is_some() {
            assert!(
                !baseline.month_scan_in_progress,
                "scan did not finish within tick budget"
            );
            return;
        }

        collector.rescan_current_month();
        let reset = collector.snapshot();
        assert!(
            reset.month_scan_in_progress,
            "expected catch_up after rescan"
        );
        assert_eq!(reset.claude.month_cents, 0, "claude month should reset");
        assert_eq!(reset.codex.month_cents, 0, "codex month should reset");

        let rebuilt = run_until_scan_idle(&mut collector, 20_000);
        eprintln!(
            "rebuilt: claude_month={}c codex_month={}c claude_in={} claude_out={}",
            rebuilt.claude.month_cents,
            rebuilt.codex.month_cents,
            rebuilt.claude.month_input_tokens,
            rebuilt.claude.month_output_tokens,
        );
        assert!(
            !rebuilt.month_scan_in_progress,
            "scan did not finish within tick budget"
        );
        assert_eq!(
            rebuilt.claude.month_cents, baseline.claude.month_cents,
            "claude month should match after full rescan"
        );
        assert_eq!(
            rebuilt.codex.month_cents, baseline.codex.month_cents,
            "codex month should match after full rescan"
        );
    }

    #[test]
    fn component_reader_one_byte_at_a_time_does_not_commit_incomplete() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-byte-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let line = claude_usage_line("a", &current_stamp());
        let committed = 0_u64;
        for end in 1..=line.len() {
            fs::write(&session, &line[..end]).expect("prefix");
            let chunk = read_chunk(&session, committed, super::MAX_BYTES_PER_TICK);
            assert!(chunk.events.is_empty());
            assert_eq!(chunk.new_offset, committed);
        }
        fs::write(&session, format!("{line}\n")).expect("complete");
        let chunk = read_chunk(&session, 0, super::MAX_BYTES_PER_TICK);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(chunk.events.len(), 1);
        assert!(chunk.new_offset > 0);
    }

    #[test]
    fn component_reader_mid_json_and_utf8_do_not_advance() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-mid-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let line = claude_usage_line("a", &current_stamp());
        fs::write(&session, &line[..line.len() / 2]).expect("mid json");
        let mid = read_chunk(&session, 0, super::MAX_BYTES_PER_TICK);
        assert_eq!(mid.new_offset, 0);
        let dog = "犬";
        fs::write(&session, &dog.as_bytes()[..1]).expect("mid utf8");
        let utf8 = read_chunk(&session, 0, super::MAX_BYTES_PER_TICK);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(utf8.new_offset, 0);
        assert!(utf8.events.is_empty());
    }

    #[test]
    fn component_reader_record_over_tick_budget_is_still_counted() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-budget-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let line = claude_usage_line_with_len("a", &current_stamp(), 200_000);
        assert!(line.len() as u64 > super::MAX_BYTES_PER_TICK);
        assert!(line.len() <= super::MAX_PARSE_LINE);
        fs::write(&session, format!("{line}\n")).expect("long");
        let chunk = read_chunk(&session, 0, super::MAX_BYTES_PER_TICK);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(chunk.events.len(), 1);
    }

    #[test]
    fn component_reader_just_under_max_parse_line_is_counted() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-undermax-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let line = claude_usage_line_with_len("a", &current_stamp(), super::MAX_PARSE_LINE);
        assert_eq!(line.len(), super::MAX_PARSE_LINE);
        fs::write(&session, format!("{line}\n")).expect("under max");
        let chunk = read_chunk(&session, 0, super::MAX_BYTES_PER_TICK);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(chunk.events.len(), 1);
    }

    #[test]
    fn component_restart_persists_non_usage_and_incomplete_boundaries() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!(
            "rundog-position-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        fs::write(
            &session,
            format!("{}\n", claude_usage_line("baseline", &current_stamp())),
        )
        .unwrap();
        let store = root.join("store");
        let mut collector = new_persisted_collector(&root, store.clone());
        tick_idle(&mut collector);
        let initial = fs::metadata(&session).unwrap().len();
        let suffix = format!(
            "{}{}",
            "{\"type\":\"user\",\"text\":\"no usage\"}\n".repeat(1000),
            "{\"partial\":"
        );
        fs::OpenOptions::new()
            .append(true)
            .open(&session)
            .unwrap()
            .write_all(suffix.as_bytes())
            .unwrap();
        let boundary = initial + suffix.len() as u64 - "{\"partial\":".len() as u64;
        collector.test_force_restat();
        tick_idle(&mut collector);
        collector.flush_checkpoint();
        assert_eq!(collector.test_file_offset(&session), Some(boundary));
        drop(collector);
        for _ in 0..3 {
            let mut restored = new_persisted_collector(&root, store.clone());
            assert_eq!(
                restored.file_checkpoint.values().next().unwrap().offset,
                boundary
            );
            tick_idle(&mut restored);
            assert_eq!(restored.snapshot.claude.month_input_tokens, 1_000_000);
            assert_eq!(restored.test_file_offset(&session), Some(boundary));
            assert!(
                restored.usage_parse_bytes < 100,
                "only the incomplete suffix may be reread"
            );
            restored.flush_checkpoint();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_discovery_progresses_at_real_timer_intervals() {
        let root = std::env::temp_dir().join(format!(
            "rundog-discover-budget-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let mut collector = new_claude_collector(&root);
        tick_idle(&mut collector);
        for i in 0..30 {
            let dir = root.join("claude/projects").join(format!("p{i}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("session.jsonl"),
                format!(
                    "{}\n",
                    claude_usage_line(&format!("event{i}"), &current_stamp())
                ),
            )
            .unwrap();
        }
        // Force cache invalidation without relying on filesystem clock resolution.
        collector.dirs.clear();
        let start = unix_now_ms();
        for i in 1..=50 {
            let before = collector.files_opened;
            // Readable backlog left by the previous tick selects the catch-up
            // budget (#106); discovery itself starts at the steady budget.
            let budget = collector.file_budget();
            if i == 1 {
                assert_eq!(budget, super::MAX_FILES_PER_TICK);
            }
            collector.tick_at(ptr::null_mut(), start + i * super::REDISCOVER_MS);
            assert!(collector.files_opened - before <= (budget * 3) as u64);
        }
        assert!(!collector.catching_up());
        assert_eq!(collector.files.len(), 30);
        assert_eq!(collector.snapshot.claude.month_input_tokens, 30_000_000);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_restored_identity_probes_share_tick_budget() {
        let root = std::env::temp_dir().join(format!(
            "rundog-probe-budget-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let dir = session.parent().unwrap();
        for i in 0..40 {
            fs::write(dir.join(format!("{i}.jsonl")), b"{}\n").unwrap();
        }
        let store = root.join("store");
        let mut first = new_persisted_collector(&root, store.clone());
        tick_idle(&mut first);
        drop(first);
        let mut restored = new_persisted_collector(&root, store);
        assert_eq!(restored.files_opened, 0);
        let _ = restored.tick(ptr::null_mut());
        let registrations = super::MAX_FILES_PER_TICK.div_ceil(2);
        assert_eq!(restored.files.len(), registrations);
        assert!(restored.files_opened >= (registrations * 2) as u64);
        assert!(restored.files_opened <= (super::MAX_FILES_PER_TICK * 3) as u64);
        assert!(restored.integrity_probe_bytes >= (registrations * 3) as u64);
        assert!(restored.integrity_probe_bytes <= (super::MAX_FILES_PER_TICK * 3) as u64);
        assert_eq!(restored.usage_parse_bytes, 0);
        tick_idle(&mut restored);
        assert_eq!(restored.files.len(), 40);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_identity_failure_preserves_state_and_retries() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!(
            "rundog-identity-failure-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        fs::write(
            &session,
            format!("{}\n", claude_usage_line("first", &current_stamp())),
        )
        .unwrap();
        let store = root.join("store");
        let mut first = new_persisted_collector(&root, store.clone());
        tick_idle(&mut first);
        let window = super::day_window(unix_now_ms());
        let original = first.build_state(window).cursors[0].clone();
        fs::OpenOptions::new()
            .append(true)
            .open(&session)
            .unwrap()
            .write_all(format!("{}\n", claude_usage_line("second", &current_stamp())).as_bytes())
            .unwrap();
        first.fail_file_id = true;
        first.test_force_restat();
        tick_idle(&mut first);
        assert_eq!(first.build_state(window).cursors[0], original);
        first.flush_checkpoint();
        drop(first);
        let mut restored = new_persisted_collector(&root, store.clone());
        restored.fail_file_id = true;
        let _ = restored.tick(ptr::null_mut());
        assert_eq!(restored.snapshot.claude.month_input_tokens, 1_000_000);
        assert_eq!(restored.cursor_reset_count, 0);
        assert_eq!(restored.build_state(window).cursors[0], original);
        restored.fail_file_id = false;
        // The failed probe is retried once its wall-clock delay has passed;
        // ticking faster than that spends no attempt (#106).
        let retry_at = unix_now_ms() + super::PATH_RETRY_MS;
        for _ in 0..64 {
            if restored.tick_at(ptr::null_mut(), retry_at) == UsageTick::Idle && !restored.catch_up
            {
                break;
            }
        }
        assert_eq!(restored.snapshot.claude.month_input_tokens, 2_000_000);
        assert_eq!(restored.cursor_reset_count, 0);
        restored.flush_checkpoint();
        drop(restored);
        let mut again = new_persisted_collector(&root, store);
        tick_idle(&mut again);
        assert_eq!(again.usage_parse_bytes, 0);
        assert_eq!(again.snapshot.claude.month_input_tokens, 2_000_000);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_current_schema_missing_identity_preserves_aggregate() {
        let root = std::env::temp_dir().join(format!(
            "rundog-current-identity-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        fs::write(
            &session,
            format!("{}\n", claude_usage_line("first", &current_stamp())),
        )
        .unwrap();
        let mut first = new_claude_collector(&root);
        tick_idle(&mut first);
        let window = super::day_window(unix_now_ms());
        let mut state = first.build_state(window);
        state.cursors[0].file_id = None;
        let mut restored = new_claude_collector(&root);
        restored.apply_state(window, state);
        assert_eq!(restored.snapshot.claude.month_input_tokens, 1_000_000);
        assert!(!restored.catch_up);
        tick_idle(&mut restored);
        assert_eq!(restored.usage_parse_bytes, 0);
        assert_eq!(restored.cursor_reset_count, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_store_legacy_identity_rebuilds_aggregate_and_cursors_together() {
        let root = std::env::temp_dir().join(format!(
            "rundog-legacy-fileid-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let store_root = root.join("store");
        fs::write(
            &session,
            format!("{}\n", claude_usage_line("old", &current_stamp())),
        )
        .unwrap();
        let mut first = new_persisted_collector(&root, store_root.clone());
        tick_idle(&mut first);
        let mut state = first.build_state(super::day_window(unix_now_ms()));
        state.schema_version = 2;
        for cursor in &mut state.cursors {
            cursor.file_id = None;
        }
        // Bypass the current writer's schema upgrade to construct an actual
        // on-disk version 2 fixture.
        use crate::core::GenerationBlobs;
        let mut legacy_store = super::FileUsageStore::at(store_root.clone());
        state.generation = legacy_store.read_current().unwrap() + 1;
        assert!(legacy_store.write_blob(state.generation, state.encode().as_bytes()));
        assert!(legacy_store.write_current(state.generation));
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(
            restored.diagnostics().restore_result,
            super::RestoreResult::Rebuilding as u64
        );
        assert_eq!(
            restored.diagnostics().rescan_reason,
            super::RescanReason::LegacyIdentity as u64
        );
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        assert_eq!(restored.snapshot.claude.month_input_tokens, 1_000_000);
        assert!(restored
            .build_state(super::day_window(unix_now_ms()))
            .cursors[0]
            .file_id
            .is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_reader_restart_detects_same_prefix_larger_replacement() {
        let root = std::env::temp_dir().join(format!(
            "rundog-fileid-restart-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let store = root.join("store");
        let prefix = format!("{}\n", " ".repeat(80));
        let stamp = current_stamp();
        fs::write(
            &session,
            format!("{prefix}{}\n", claude_usage_line("old", &stamp)),
        )
        .unwrap();
        let mut first = new_persisted_collector(&root, store.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot.claude.month_input_tokens, 1_000_000);
        let state = first.build_state(super::day_window(unix_now_ms()));
        assert!(state.cursors[0].file_id.is_some());
        assert_eq!(
            crate::core::UsageState::decode(&state.encode())
                .unwrap()
                .cursors,
            state.cursors
        );
        drop(first);
        fs::rename(&session, root.join("old-session.saved")).unwrap();
        fs::write(
            &session,
            format!(
                "{prefix}{}\n{}\n",
                claude_usage_line("new", &stamp),
                claude_usage_line("newer", &stamp)
            ),
        )
        .unwrap();
        let mut restored = new_persisted_collector(&root, store);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        // The replacement file holds only "new"+"newer": its contribution
        // swaps out the vanished "old" line instead of adding on top.
        assert_eq!(restored.snapshot.claude.month_input_tokens, 2_000_000);
        assert_eq!(
            restored.last_rebuild_reason,
            Some(CursorRebuildReason::FileIdChanged)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_reader_oversized_suffix_is_never_a_record_across_ticks_or_restart() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-huge-suffix-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let stamp = current_stamp();
        let suffix = claude_usage_line("must-skip", &stamp);
        let good = claude_usage_line("must-count", &stamp);
        let incomplete = format!("{}{suffix}", " ".repeat(1_100 * 1_024));
        fs::write(&session, &incomplete).unwrap();
        let mut position = (0, None);
        let mut buf = Vec::new();
        for _ in 0..4 {
            let chunk = super::read_appended(
                &session,
                position,
                incomplete.len() as u64,
                super::SourceKind::Claude,
                None,
                super::MAX_BYTES_PER_TICK,
                &mut buf,
            );
            assert_eq!(chunk.new_offset, 0);
            assert!(chunk.events.is_empty());
            assert!(chunk.consumed <= super::MAX_SKIP_PER_READ);
            position = (chunk.new_offset, chunk.discard_offset);
        }
        // Restart restores only the committed boundary, not the transient head.
        let restart = read_chunk(&session, position.0, super::MAX_BYTES_PER_TICK);
        assert_eq!(restart.new_offset, 0);
        assert!(restart.events.is_empty());
        fs::write(&session, format!("{incomplete}\n{good}\n")).unwrap();
        for start in [position, (restart.new_offset, restart.discard_offset)] {
            let mut position = start;
            let mut count = 0;
            let size = fs::metadata(&session).unwrap().len();
            for _ in 0..6 {
                let chunk = super::read_appended(
                    &session,
                    position,
                    size,
                    super::SourceKind::Claude,
                    None,
                    super::MAX_BYTES_PER_TICK,
                    &mut buf,
                );
                count += chunk.events.len();
                if chunk.new_offset != 0 {
                    assert!(chunk.new_offset > incomplete.len() as u64);
                }
                position = (chunk.new_offset, chunk.discard_offset);
            }
            assert_eq!(count, 1);
            assert_eq!(position, (size, None));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn component_reader_oversize_then_good_line_is_counted() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-oversize-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let stamp = current_stamp();
        let huge = claude_usage_line_with_len("skip", &stamp, super::MAX_PARSE_LINE + 8);
        let good = claude_usage_line("b", &stamp);
        fs::write(&session, format!("{huge}\n{good}\n")).expect("oversize+good");
        let chunk = read_chunk(&session, 0, super::CATCH_UP_BYTES_PER_TICK);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(chunk.events.len(), 1);
        assert_eq!(chunk.events[0].usage.input, 1_000_000);
    }

    #[test]
    fn component_reader_malformed_and_crlf_keep_later_good_lines() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-mixed-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let stamp = current_stamp();
        let lf = claude_usage_line("lf", &stamp);
        let crlf = claude_usage_line("crlf", &stamp);
        fs::write(&session, format!("not-json\n{lf}\n{crlf}\r\n")).expect("mixed");
        let chunk = read_chunk(&session, 0, super::MAX_BYTES_PER_TICK);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(chunk.events.len(), 2);
    }

    #[test]
    fn component_reader_restart_during_partial_does_not_checkpoint_past_record() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-restart-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = claude_session(&root);
        let line = claude_usage_line("a", &current_stamp());
        fs::write(&session, &line[..line.len() / 2]).expect("partial");
        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().claude.month_cents, 0);
        assert_eq!(first.test_file_offset(&session), Some(0));
        fs::write(&session, format!("{line}\n")).expect("complete");
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        let cents = restored.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(cents, 500);
    }

    #[test]
    fn component_reader_truncate_rereads_without_in_process_double_count() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-trunc-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let stamp = current_stamp();
        fs::write(&session, format!("{}\n", claude_usage_line("a", &stamp))).expect("a");
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 500);
        fs::write(&session, "").expect("truncate");
        collector.test_force_restat();
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(
            collector.last_rebuild_reason,
            Some(CursorRebuildReason::SizeShrunk)
        );
        fs::write(&session, format!("{}\n", claude_usage_line("b", &stamp))).expect("b");
        collector.test_force_restat();
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        let cents = collector.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        // The truncation removed "a" from the file; only "b" contributes.
        assert_eq!(cents, 500);
    }

    #[test]
    fn component_reader_same_path_replace_counts_new_ids() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-replace-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let stamp = current_stamp();
        let first = claude_usage_line_with_len("a", &stamp, 512);
        let second = claude_usage_line_with_len("b", &stamp, 512);
        assert_eq!(first.len(), second.len());
        assert_eq!(&first.as_bytes()[..64], &second.as_bytes()[..64]);
        fs::write(&session, format!("{first}\n")).expect("a");
        let first_modified = fs::metadata(&session).unwrap().modified().unwrap();
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 500);
        fs::write(&session, format!("{second}\n")).expect("same-size b");
        // This case exercises the mtime hint: both the file ID and the
        // bounded prefix remain unchanged. Fast CI writes can share one
        // millisecond, so establish the required timestamp change explicitly.
        fs::OpenOptions::new()
            .write(true)
            .open(&session)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(first_modified + std::time::Duration::from_secs(2)),
            )
            .unwrap();
        collector.test_force_restat();
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(
            collector.last_rebuild_reason,
            Some(CursorRebuildReason::SameSizeRewriteHint)
        );
        let cents = collector.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        // The rewrite replaced "a" with "b"; the file contributes "b" once.
        assert_eq!(cents, 500);
    }

    #[test]
    fn component_reader_rename_recreate_does_not_double_same_id() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-rename-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let session = claude_session(&root);
        let stamp = current_stamp();
        fs::write(&session, format!("{}\n", claude_usage_line("a", &stamp))).expect("a");
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        let archived = session.with_file_name("archived.jsonl");
        fs::rename(&session, &archived).expect("rename");
        fs::write(&session, format!("{}\n", claude_usage_line("a", &stamp))).expect("recreate a");
        collector.test_force_restat();
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        let cents = collector.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(cents, 500);
    }

    #[test]
    fn component_store_restart_does_not_double_complete_record() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-store-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = claude_session(&root);
        fs::write(
            &session,
            format!("{}\n", claude_usage_line("a", &current_stamp())),
        )
        .expect("a");
        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().claude.month_cents, 500);
        assert!(first.test_store_root().is_some());
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        let cents = restored.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(cents, 500);
        assert!(!restored.catch_up);
    }

    fn store_blob_text(store_root: &Path) -> String {
        let entry = fs::read_dir(store_root)
            .expect("store")
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(".state"))
            .expect("blob");
        fs::read_to_string(entry.path()).expect("blob text")
    }

    #[test]
    fn component_store_restart_rename_counts_a_copied_request_once() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-dedupe-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = claude_session(&root);
        let stamp = current_stamp();
        fs::write(&session, format!("{}\n", claude_usage_line("a", &stamp))).expect("a");
        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().claude.month_cents, 500);
        let blob = store_blob_text(&store_root);
        assert!(blob.contains("seen=c\t"));
        assert!(!blob.contains("dkey="));
        assert!(!blob.contains("ckey="));
        assert!(!blob.contains("requestId"));
        assert!(!blob.contains("message\":"));
        let archived = session.with_file_name("archived.jsonl");
        fs::rename(&session, &archived).expect("rename");
        fs::write(&session, format!("{}\n", claude_usage_line("a", &stamp))).expect("recreate");
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        let cents = restored.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        // The renamed archive and the recreated path hold the same request.
        assert_eq!(cents, 500);
    }

    #[test]
    fn component_claude_request_copied_into_other_transcripts_counts_once() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-claude-fork-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = claude_session(&root);
        let stamp = current_stamp();
        let lines = |ids: std::ops::Range<u32>| {
            ids.map(|id| format!("{}\n", claude_usage_line(&format!("m{id}"), &stamp)))
                .collect::<String>()
        };
        // Longer than the 512 keys a transcript used to remember.
        fs::write(&session, lines(0..600)).expect("session");
        // A resumed session starts with a copy of the earlier transcript.
        fs::write(session.with_file_name("fork.jsonl"), lines(0..601)).expect("fork");
        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut first), UsageTick::Idle);
        assert_eq!(first.snapshot().claude.month_cents, 601 * 500);
        assert_eq!(first.snapshot().claude.today_cents, 601 * 500);
        assert_eq!(first.snapshot().claude.month_input_tokens, 601 * 1_000_000);

        fs::write(session.with_file_name("late.jsonl"), lines(0..602)).expect("late fork");
        let mut restored = new_persisted_collector(&root, store_root);
        assert!(!restored.catch_up, "the stored totals are still valid");
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        assert_eq!(restored.snapshot().claude.month_cents, 602 * 500);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_the_latest_revision_of_a_forked_request_counts_whichever_log_has_it() {
        let stamp = current_stamp();
        let line = |id: &str, output: u32| {
            claude_usage_line(id, &stamp).replace(
                r#""output_tokens":0"#,
                &format!(r#""output_tokens":{output}"#),
            ) + "\n"
        };
        let totals = |collector: &UsageCollector| {
            let claude = collector.snapshot().claude;
            (
                claude.month_cost_nanos,
                claude.today_cost_nanos,
                claude.month_input_tokens,
                claude.month_output_tokens,
            )
        };
        // Every total has to equal the shares it is made of.
        let shares = |collector: &UsageCollector| {
            let state = collector.build_state(super::day_window(unix_now_ms()));
            let mut sum = (0, 0, 0);
            for (_, share) in state.cursors.iter().flat_map(|cursor| &cursor.contrib_days) {
                sum = (
                    sum.0 + share.nanos,
                    sum.1 + share.input,
                    sum.2 + share.output,
                );
            }
            sum
        };
        // Forked while "r" was still streaming: only one log got its end.
        let (partial, complete) = (line("r", 3), line("r", 6_000));
        let mut expected = None;
        for order in [[0, 1, 2], [1, 0, 2], [1, 2, 0]] {
            let root = std::env::temp_dir().join(format!(
                "run-dog-claude-revision-{}-{}-{}",
                order[0],
                std::process::id(),
                unix_now_ms()
            ));
            let store_root = root.join("store");
            let session = claude_session(&root);
            let logs = [
                line("before", 0) + &complete,
                line("before", 0) + &partial,
                line("before", 0) + &partial + &line("after", 0),
            ];
            let path = |log: usize| session.with_file_name(format!("log{log}.jsonl"));
            let mut collector = new_persisted_collector(&root, store_root.clone());
            for log in order {
                fs::write(path(log), &logs[log]).expect("log");
                collector.dirs.clear();
                collector.last_discover_ms = 0;
                assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
            }
            let live = totals(&collector);
            assert_eq!((live.2, live.3), (3_000_000, 6_000), "order {order:?}");
            assert_eq!(live.0, live.1, "order {order:?}");
            assert_eq!(live, *expected.get_or_insert(live), "order {order:?}");
            assert_eq!(
                shares(&collector),
                (live.0, live.2, live.3),
                "order {order:?}"
            );

            // A log that lost the request to another one can still be replayed.
            let rewritten = line("before", 0) + &line("r", 4);
            fs::write(path(1), rewritten).expect("rewrite");
            collector.test_force_restat();
            assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
            assert_eq!(totals(&collector), live, "order {order:?}");
            collector.persist_checkpoint_if_needed(super::day_window(unix_now_ms()));

            // The end of the stream reaches a log only after a restart. The log
            // that counted the request may be gone by then.
            let deleted = order[0] == 0;
            if deleted {
                fs::remove_file(path(0)).expect("delete the owner");
            }
            fs::write(path(3), line("before", 0) + &line("r", 7_000)).expect("late end");
            let mut restored = new_persisted_collector(&root, store_root);
            let _ = tick_idle(&mut restored);
            assert_eq!(restored.snapshot().claude.month_output_tokens, 7_000);
            let late = totals(&restored);
            assert_eq!(
                shares(&restored),
                (late.0, late.2, late.3),
                "order {order:?}"
            );

            // Logs that went cold long ago still agree after a full rescan.
            for log in usize::from(deleted)..4 {
                fs::File::options()
                    .write(true)
                    .open(path(log))
                    .and_then(|file| {
                        file.set_modified(
                            std::time::SystemTime::now()
                                - std::time::Duration::from_secs(2 * 60 * 60),
                        )
                    })
                    .expect("cold log");
            }
            restored.rescan_current_month();
            assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
            assert_eq!(totals(&restored), late, "order {order:?}");
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn component_rewritten_transcript_counts_its_own_requests_again_once() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-claude-rewrite-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = claude_session(&root);
        let stamp = current_stamp();
        let line = |id: &str| format!("{}\n", claude_usage_line(id, &stamp));
        fs::write(&session, line("a") + &line("b") + &line("c")).expect("session");
        let mut collector = new_persisted_collector(&root, store_root.clone());
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 1_500);

        // Rewritten while running: "c" is gone, "a" and "b" remain.
        fs::write(&session, line("a") + &line("b")).expect("rewrite");
        collector.test_force_restat();
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        assert_eq!(collector.snapshot().claude.month_cents, 1_000);
        collector.persist_checkpoint_if_needed(super::day_window(unix_now_ms()));

        // Rewritten while RunDog was closed: only "a" remains.
        fs::write(&session, line("a")).expect("rewrite while closed");
        let mut restored = new_persisted_collector(&root, store_root);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        assert_eq!(restored.snapshot().claude.month_cents, 500);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_accounting_rescan_keeps_the_share_of_deleted_logs() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-deleted-share-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let stamp = current_stamp();
        let line = |id: &str| format!("{}\n", claude_usage_line(id, &stamp));
        let codex_gone = write_codex_session(
            &root,
            "gone.jsonl",
            &[token_count_line(&stamp, 100, 0, 10, 100, 0, 10)],
        );
        write_codex_session(
            &root,
            "kept.jsonl",
            &[token_count_line(&stamp, 50, 0, 5, 50, 0, 5)],
        );
        let claude_gone = claude_session(&root);
        fs::write(&claude_gone, line("a") + &line("b")).expect("session");
        let mut collector = new_claude_collector(&root);
        assert_eq!(tick_idle(&mut collector), UsageTick::Idle);
        let counted = collector.snapshot();
        assert_eq!(counted.codex.month_input_tokens, 150);
        assert_eq!(counted.claude.month_cents, 1_000);

        let window = super::day_window(unix_now_ms());
        let stored = collector.build_state(window);
        let parked = root.join("parked");
        fs::rename(&codex_gone, &parked).expect("delete the Codex log");
        fs::remove_file(&claude_gone).expect("delete the Claude log");
        // A fork of the deleted transcript is still there, with one new request.
        let fork = claude_gone.with_file_name("fork.jsonl");
        fs::write(&fork, line("a") + &line("b") + &line("c")).expect("fork");

        let mut repriced = stored.clone();
        repriced.pricing_revision = PRICING_REVISION - 1;
        let mut previous_schema = stored.clone();
        previous_schema.schema_version = crate::core::USAGE_STATE_SCHEMA_VERSION - 1;
        for (case, state) in [("pricing", repriced), ("schema", previous_schema)] {
            let mut restored = new_claude_collector(&root);
            restored.apply_state(window, state);
            assert!(restored.catch_up, "{case}: files on disk are replayed");
            assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
            let usage = restored.snapshot();
            assert_eq!(usage.codex.month_input_tokens, 150, "{case}");
            assert_eq!(usage.codex.month_output_tokens, 15, "{case}");
            assert_eq!(
                usage.codex.month_cost_nanos, counted.codex.month_cost_nanos,
                "{case}"
            );
            assert_eq!(
                usage.codex.today_cost_nanos, counted.codex.today_cost_nanos,
                "{case}"
            );
            assert_eq!(usage.claude.month_cents, 1_500, "{case}");
            assert_eq!(usage.claude.today_cents, 1_500, "{case}");

            // The kept share survives the next restart, and a log that comes
            // back continues from its cursor instead of counting again.
            let next = restored.build_state(window);
            fs::copy(&parked, &codex_gone).expect("restore the Codex log");
            let mut restarted = new_claude_collector(&root);
            restarted.apply_state(window, next);
            // The deleted transcript is looked for again until its retries end.
            let start = unix_now_ms();
            let settled = (0..16).any(|second| {
                restarted.tick_at(ptr::null_mut(), start + second * 1_000) == UsageTick::Idle
            });
            assert!(settled, "{case}");
            assert_eq!(restarted.snapshot().codex.month_input_tokens, 150, "{case}");
            assert_eq!(restarted.snapshot().claude.month_cents, 1_500, "{case}");
            fs::remove_file(&codex_gone).expect("delete it again");
        }

        // The menu command rebuilds from the logs on disk only.
        let mut rescanned = new_claude_collector(&root);
        rescanned.apply_state(window, stored);
        rescanned.rescan_current_month();
        assert_eq!(tick_idle(&mut rescanned), UsageTick::Idle);
        assert_eq!(rescanned.snapshot().codex.month_input_tokens, 50);
        assert_eq!(rescanned.snapshot().claude.month_cents, 1_500);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_store_resume_mid_catch_up_does_not_double() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-jsonl-mid-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = claude_session(&root);
        let stamp = current_stamp();
        let line_len = 4_096;
        let count = ((super::CATCH_UP_BYTES_PER_TICK as usize / line_len) + 8) as u32;
        let mut body = String::new();
        for index in 0..count {
            body.push_str(&claude_usage_line_with_len(
                &format!("m{index}"),
                &stamp,
                line_len,
            ));
            body.push('\n');
        }
        fs::write(&session, body).expect("many lines");
        let expected = count.saturating_mul(500);
        let mut first = new_persisted_collector(&root, store_root.clone());
        assert_eq!(first.tick(ptr::null_mut()), UsageTick::MoreWork);
        assert!(first.catch_up);
        let partial = first.snapshot().claude.month_cents;
        assert!(partial > 0);
        assert!(partial < expected);
        let mut restored = new_persisted_collector(&root, store_root);
        assert!(restored.catch_up);
        assert_eq!(restored.snapshot().claude.month_cents, partial);
        assert_eq!(tick_idle(&mut restored), UsageTick::Idle);
        let cents = restored.snapshot().claude.month_cents;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(cents, expected);
        assert!(!restored.catch_up);
    }

    #[test]
    fn component_production_catch_up_coalesces_checkpoint_writes_and_flushes_on_exit() {
        let root = std::env::temp_dir().join(format!(
            "run-dog-checkpoint-cadence-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let store_root = root.join("store");
        let session = claude_session(&root);
        let stamp = current_stamp();
        let line_len = 4_096;
        let count = (super::CATCH_UP_BYTES_PER_TICK as usize * 4 / line_len) + 8;
        let mut body = String::new();
        for index in 0..count {
            body.push_str(&claude_usage_line_with_len(
                &format!("m{index}"),
                &stamp,
                line_len,
            ));
            body.push('\n');
        }
        fs::write(&session, body).expect("many lines");

        let mut collector = new_persisted_collector(&root, store_root.clone());
        collector.startup_mode = super::StartupMode::Production;
        let now = unix_now_ms();
        assert_eq!(collector.tick_at(ptr::null_mut(), now), UsageTick::MoreWork);
        let first = fs::read_to_string(store_root.join("current")).expect("first checkpoint");
        assert_eq!(
            collector.tick_at(ptr::null_mut(), now + 50),
            UsageTick::MoreWork
        );
        assert!(collector.checkpoint_dirty);
        assert_eq!(
            fs::read_to_string(store_root.join("current")).unwrap(),
            first
        );

        assert_eq!(
            collector.tick_at(
                ptr::null_mut(),
                now + super::CATCH_UP_CHECKPOINT_INTERVAL_MS
            ),
            UsageTick::MoreWork
        );
        let second = fs::read_to_string(store_root.join("current")).unwrap();
        assert_ne!(second, first, "checkpoint resumes after the rate window");
        assert_eq!(
            collector.tick_at(
                ptr::null_mut(),
                now + super::CATCH_UP_CHECKPOINT_INTERVAL_MS + 50,
            ),
            UsageTick::MoreWork
        );
        let before_flush = collector.snapshot().claude.month_cents;
        collector.flush_checkpoint();
        let flushed = fs::read_to_string(store_root.join("current")).unwrap();
        assert_ne!(flushed, second, "shutdown flushes the last partial batch");
        let restored = new_persisted_collector(&root, store_root);
        assert_eq!(restored.snapshot().claude.month_cents, before_flush);
        fs::remove_dir_all(root).unwrap();
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 64,
            rng_seed: proptest::test_runner::RngSeed::Fixed(0x5EED_2026_0905_0002),
            failure_persistence: Some(Box::new(
                proptest::test_runner::FileFailurePersistence::Direct(
                    "verification/evidence/usage-ingest-pbt.regressions",
                ),
            )),
            ..proptest::prelude::ProptestConfig::default()
        })]
        #[test]
        fn pbt_reader_prefix_without_newline_never_advances(cut in 1usize..80) {
            let root = std::env::temp_dir().join(format!(
                "run-dog-jsonl-pbt-{}-{}-{cut}",
                std::process::id(),
                unix_now_ms()
            ));
            let session = claude_session(&root);
            let line = claude_usage_line("pbt", &current_stamp());
            let end = cut.min(line.len().saturating_sub(1)).max(1);
            fs::write(&session, &line[..end]).expect("prefix");
            let chunk = read_chunk(&session, 0, super::MAX_BYTES_PER_TICK);
            let _ = fs::remove_dir_all(&root);
            proptest::prop_assert_eq!(chunk.new_offset, 0);
            proptest::prop_assert!(chunk.events.is_empty());
        }

        #[test]
        fn pbt_production_collector_counts_appends_once_across_ticks_and_restarts(
            actions in proptest::collection::vec(0_u8..5, 1..40),
        ) {
            use std::io::Write;

            let case_id = actions.iter().fold(0_u64, |hash, action| {
                hash.wrapping_mul(31).wrapping_add(u64::from(*action) + 1)
            });
            let root = std::env::temp_dir().join(format!(
                "run-dog-production-stateful-pbt-{}-{}-{case_id}",
                std::process::id(),
                unix_now_ms()
            ));
            let store_root = root.join("store");
            let session = claude_session(&root);
            fs::write(&session, "").expect("empty session");
            // This property models ingestion within one day; rollover has separate
            // regressions. Restats are forced below, so ticks need not consume a
            // real cooldown minute and accidentally cross midnight on CI.
            let mut logical_now = stable_test_now();
            let test_day = day_window(logical_now).today;
            let stamp = stamp_at(logical_now);
            let mut collector = new_persisted_collector(&root, store_root.clone());
            let mut unique_events = 0_u64;
            let mut last_line = None;

            for action in actions {
                match action {
                    0 => {
                        let line = format!(
                            "{}\n",
                            claude_usage_line(&format!("pbt-event-{unique_events}"), &stamp)
                        );
                        fs::OpenOptions::new()
                            .append(true)
                            .open(&session)
                            .expect("append unique event")
                            .write_all(line.as_bytes())
                            .expect("write unique event");
                        unique_events += 1;
                        last_line = Some(line);
                    }
                    1 => {
                        if let Some(line) = &last_line {
                            fs::OpenOptions::new()
                                .append(true)
                                .open(&session)
                                .expect("append replay")
                                .write_all(line.as_bytes())
                                .expect("write replay");
                        }
                    }
                    2 => {
                        collector.test_force_restat();
                        logical_now = logical_now.saturating_add(1);
                        let _ = collector.tick_at(ptr::null_mut(), logical_now);
                    }
                    3 => {
                        for _ in 0..16 {
                            collector.test_force_restat();
                            logical_now = logical_now.saturating_add(1);
                            if collector.tick_at(ptr::null_mut(), logical_now) == UsageTick::Idle
                                && !collector.catch_up
                            {
                                break;
                            }
                        }
                    }
                    _ => {
                        collector.flush_checkpoint();
                        drop(collector);
                        collector = new_persisted_collector(&root, store_root.clone());
                    }
                }
            }

            for _ in 0..64 {
                collector.test_force_restat();
                logical_now = logical_now.saturating_add(1);
                if collector.tick_at(ptr::null_mut(), logical_now) == UsageTick::Idle
                    && !collector.catch_up
                {
                    break;
                }
            }
            let expected = unique_events.saturating_mul(1_000_000);
            let usage = collector.snapshot().claude;
            let _ = fs::remove_dir_all(&root);
            proptest::prop_assert_eq!(day_window(logical_now).today, test_day);
            proptest::prop_assert_eq!(usage.month_input_tokens, expected);
            proptest::prop_assert_eq!(
                usage.today_cost_nanos,
                unique_events.saturating_mul(5_000_000_000)
            );
        }
    }

    #[test]
    fn component_bounded_jsonl_timestamp_fuzz_never_passes_safe_record() {
        use crate::core::{
            contains_forbidden_secret, fuzz_case_count, last_safe_complete_record_offset, mutate,
            seed_corpus, XorShift, FUZZ_SEED,
        };

        let corpus = seed_corpus();
        let mut rng = XorShift::new(FUZZ_SEED ^ 0x51);
        for _ in 0..fuzz_case_count() {
            let seed = &corpus[rng.below(corpus.len())];
            let input = mutate(&mut rng, seed);
            let safe = last_safe_complete_record_offset(&input);
            assert!(safe <= input.len() as u64);
            if let Ok(text) = std::str::from_utf8(&input) {
                assert!(!contains_forbidden_secret(text));
                let _ = parse_timestamp(text.trim());
                for line in text.split('\n') {
                    let trimmed = line.trim_end_matches('\r');
                    if trimmed.is_empty() {
                        continue;
                    }
                    let _ = parse_claude_line(trimmed);
                    let _ = parse_codex_model(trimmed);
                    let _ = parse_codex_usage_line(trimmed, Some("gpt-5.4"));
                    let _ = parse_codex_limits_line(trimmed);
                }
            }
            if !input.contains(&b'\n') {
                assert_eq!(safe, 0);
            }
        }
    }

    fn run_until_scan_idle(
        collector: &mut UsageCollector,
        max_ticks: usize,
    ) -> crate::core::UsageSnapshot {
        let mut last = collector.snapshot();
        for tick in 0..max_ticks {
            let more = collector.tick(ptr::null_mut());
            last = collector.snapshot();
            if tick % 100 == 0 {
                eprintln!(
                    "tick {tick}: catch_up={} claude_month={}c codex_month={}c",
                    last.month_scan_in_progress, last.claude.month_cents, last.codex.month_cents,
                );
            }
            if more == UsageTick::Idle && !last.month_scan_in_progress {
                return last;
            }
        }
        last
    }
}
