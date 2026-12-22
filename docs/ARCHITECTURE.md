# Architecture (current)

This is the short current map. `PLAN.md` is a historical implementation
plan, not the spec. Uninstall is [`UNINSTALL.md`](UNINSTALL.md). Privacy is
[`PRIVACY.md`](PRIVACY.md).

## Process

One Win32 message-loop thread owns the tray icon, flyout, timers, and
settings commits. Update check and vendor limit fetch use short-lived
workers. There is no GUI framework and no resident poller thread.

## Durable locations

| Kind | Location |
| --- | --- |
| Program | `%LOCALAPPDATA%\Programs\RunDog` |
| Settings | `HKCU\Software\RunDog` |
| Startup | `HKCU\...\Run` value `RunDog` |
| Usage state | `%LOCALAPPDATA%\RunDog\usage` (`rundog-usage-state-2`) |
| Process diagnostics | `%LOCALAPPDATA%\RunDog\diagnostics` (64 KiB bounded termination log, active-run marker, and bounded live usage status) |
| Update cache | `%LOCALAPPDATA%\RunDog\updates` |

Claude and Codex homes are read-only inputs except Claude
`.credentials.json`, which OAuth refresh may rewrite. They are never the
usage store and must survive uninstall.

On first startup after upgrading, RunDog moves the legacy
`%LOCALAPPDATA%\SystemExe\RunDog\usage` directory to the current usage-state
location before loading it. The move stays on the same volume and does not copy
the state payloads.

RunDog 1.1.56 and earlier kept its settings in
`HKCU\Software\SystemExe\RunDog`. On every start, after the single-instance
check and before the first settings read, RunDog retires those names:

- Settings: when only the legacy key exists, its whole tree is copied to
  `HKCU\Software\RunDog.migrating` and renamed to `HKCU\Software\RunDog`, so the
  current key never holds a partial copy. An existing current key always wins.
  The legacy key is deleted afterwards, and its shared parent only when empty.
  When the copy or rename fails, this process keeps using the legacy key and
  the next start retries. The outcome is logged as `settings_key_migration` in
  `termination.log` whenever a legacy key was involved.
- Update cache: RunDog installers and partial downloads in
  `%LOCALAPPDATA%\SystemExe\RunDog\updates` are deleted, then each legacy
  folder that is empty. Nothing is done through a junction or symbolic link.
- Single instance: a new RunDog also yields to an older one still holding the
  legacy single-instance mutex.

Every legacy name lives in `src/windows/legacy_identity.rs`.

RunDog creates an active-run marker after acquiring the single-instance mutex
and removes it only after a controlled exit. A marker found by the next launch
is recorded as `unclean_previous_run` in `termination.log`; this proves the
prior process did not complete its exit path, but cannot by itself distinguish
a crash, Task Manager termination, power loss, or an OS-forced shutdown.

## Usage ingest

JSONL cursors commit only on a complete newline. Failed persist is not
reported durable. Month rollover must not replay history. Formal model:
`formal/RunDogUsageIngest.tla`. TLC PASS is not a Rust proof.

`UsageCollector` owns cursor retirement. Restore and month rollover enqueue a
single pass; each tick inspects at most four paths using metadata only. A cursor
active this month is preserved even while its file is missing. Older cursors may
be retired when their file is missing, or when it is fully consumed and its mtime
predates the previous month. Unread files, recent files, reparse points and
metadata errors other than NotFound are preserved. No provider file is deleted.
Queues are filtered once per pass, so retirement bookkeeping is O(N).

The optional `active_month` named record in schema 3 persists the last month in
which bytes were consumed; legacy cursors inherit the checkpoint aggregate month.
This protects offsets across restart and allows an interrupted retirement pass
to continue. A resumed retired session is parsed again to rebuild its Codex
cumulative baseline; only events in the requested month contribute to that month.
Claude deduplication keys are retained only for the requested month.

A Claude request counts once per month across all transcripts, because a resumed
or forked session starts with a copy of the earlier one. One transcript owns each
counted request. A copy in another transcript is skipped, unless it is a later
revision (more tokens, after a fork in the middle of a stream): then that
transcript takes the request over. A transcript replayed from its start releases
its own requests first. Codex events are unique per file.

A change to the price table or to the counting rules replays the month from the
logs on disk. The stored share of a log that no longer exists is kept, at the
rates it was counted at. The menu command that rescans the month keeps nothing.

## Updates

Public GitHub Releases only. SHA-256 sidecar is required before Inno
silent install. SignPath Authenticode is pending; see
[`../CODE_SIGNING.md`](../CODE_SIGNING.md) and
[`REPRODUCIBILITY.md`](REPRODUCIBILITY.md).
