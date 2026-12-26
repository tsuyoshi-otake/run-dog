use core::str::Lines;

use super::{FpsLimit, ThemePreference, TrayDisplayMode};

/// Persisted user settings. Every field has a safe default so a malformed
/// registry value can never prevent the tray process from starting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppSettings {
    pub theme: ThemePreference,
    pub fps_limit: FpsLimit,
    pub launch_at_startup: bool,
    pub display_mode: TrayDisplayMode,
    pub auto_update: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self::from_persisted(None, None, None, None, None)
    }
}

impl AppSettings {
    #[must_use]
    pub fn from_persisted(
        theme: Option<&str>,
        fps_limit: Option<&str>,
        launch_at_startup: Option<bool>,
        display_mode: Option<&str>,
        auto_update: Option<bool>,
    ) -> Self {
        Self {
            theme: theme
                .and_then(ThemePreference::parse_persisted)
                .unwrap_or_default(),
            fps_limit: fps_limit
                .and_then(FpsLimit::parse_persisted)
                .unwrap_or_default(),
            launch_at_startup: launch_at_startup.unwrap_or(false),
            display_mode: display_mode
                .and_then(TrayDisplayMode::parse_persisted)
                .unwrap_or_default(),
            auto_update: auto_update.unwrap_or(true),
        }
    }
}

/// One durable configuration generation. Readers observe either a complete
/// record or fall back to defaults; partial field tuples are not representable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingsRecord {
    pub generation: u64,
    pub last_operation_id: u64,
    pub settings: AppSettings,
}

const RECORD_HEADER_V1: &str = "rundog-settings-1";
const RECORD_HEADER_V2: &str = "rundog-settings-2";
const RECORD_HEADER_V3: &str = "rundog-settings-3";
const RECORD_HEADER_V4: &str = "rundog-settings-4";

impl SettingsRecord {
    #[must_use]
    pub const fn new(generation: u64, last_operation_id: u64, settings: AppSettings) -> Self {
        Self {
            generation,
            last_operation_id,
            settings,
        }
    }

    #[must_use]
    pub fn encode(self) -> String {
        format!(
            "{RECORD_HEADER_V4}\ngeneration={}\noperation_id={}\n{}",
            self.generation,
            self.last_operation_id,
            encode_settings(self.settings, ""),
        )
    }

    #[must_use]
    pub fn decode(payload: &str) -> Option<Self> {
        let mut lines = payload.lines();
        let (has_operation_id, has_display, has_auto_update) = match lines.next()? {
            RECORD_HEADER_V4 => (true, true, true),
            RECORD_HEADER_V3 => (true, true, false),
            RECORD_HEADER_V2 => (true, false, false),
            RECORD_HEADER_V1 => (false, false, false),
            _ => return None,
        };
        // Initializers run top to bottom, so they must follow the line order.
        let record = Self {
            generation: parse_field(lines.next()?, "generation")?.parse().ok()?,
            last_operation_id: if has_operation_id {
                parse_field(lines.next()?, "operation_id")?.parse().ok()?
            } else {
                0
            },
            settings: decode_settings(&mut lines, "", has_display, has_auto_update)?,
        };
        lines.next().is_none().then_some(record)
    }
}

/// Durable in-flight Run/settings saga. Crash recovery finishes or rolls back
/// using this journal before the tray loop accepts new commits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingJournal {
    pub operation_id: u64,
    pub base_generation: u64,
    pub desired: AppSettings,
    pub previous: AppSettings,
    pub sync_run_entry: bool,
    pub deadline_millis: u64,
}

const PENDING_HEADER_V1: &str = "rundog-pending-1";
const PENDING_HEADER_V2: &str = "rundog-pending-2";
const PENDING_HEADER_V3: &str = "rundog-pending-3";

impl PendingJournal {
    #[must_use]
    pub fn encode(self) -> String {
        format!(
            "{PENDING_HEADER_V3}\noperation_id={}\nbase_generation={}\nsync_run={}\ndeadline={}\n{}{}",
            self.operation_id,
            self.base_generation,
            u8::from(self.sync_run_entry),
            self.deadline_millis,
            encode_settings(self.desired, "desired_"),
            encode_settings(self.previous, "previous_"),
        )
    }

    #[must_use]
    pub fn decode(payload: &str) -> Option<Self> {
        let mut lines = payload.lines();
        let (has_display, has_auto_update) = match lines.next()? {
            PENDING_HEADER_V3 => (true, true),
            PENDING_HEADER_V2 => (true, false),
            PENDING_HEADER_V1 => (false, false),
            _ => return None,
        };
        // Initializers run top to bottom, so they must follow the line order.
        let journal = Self {
            operation_id: parse_field(lines.next()?, "operation_id")?.parse().ok()?,
            base_generation: parse_field(lines.next()?, "base_generation")?
                .parse()
                .ok()?,
            sync_run_entry: parse_bool01(parse_field(lines.next()?, "sync_run")?)?,
            deadline_millis: parse_field(lines.next()?, "deadline")?.parse().ok()?,
            desired: decode_settings(&mut lines, "desired_", has_display, has_auto_update)?,
            previous: decode_settings(&mut lines, "previous_", has_display, has_auto_update)?,
        };
        lines.next().is_none().then_some(journal)
    }
}

fn encode_settings(settings: AppSettings, prefix: &str) -> String {
    format!(
        "{prefix}theme={}\n{prefix}fps={}\n{prefix}startup={}\n{prefix}display={}\n{prefix}auto_update={}\n",
        settings.theme.persisted_name(),
        settings.fps_limit.persisted_name(),
        u8::from(settings.launch_at_startup),
        settings.display_mode.persisted_name(),
        u8::from(settings.auto_update),
    )
}

/// Reads consecutive `{prefix}{name}=value` lines. Fields that the payload's
/// version predates are not read and take their defaults.
fn decode_settings(
    lines: &mut Lines<'_>,
    prefix: &str,
    has_display: bool,
    has_auto_update: bool,
) -> Option<AppSettings> {
    let mut field = |name| parse_field(lines.next()?.strip_prefix(prefix)?, name);
    Some(AppSettings {
        theme: ThemePreference::parse_persisted(field("theme")?)?,
        fps_limit: FpsLimit::parse_persisted(field("fps")?)?,
        launch_at_startup: parse_bool01(field("startup")?)?,
        display_mode: if has_display {
            TrayDisplayMode::parse_persisted(field("display")?)?
        } else {
            TrayDisplayMode::Dog
        },
        auto_update: !has_auto_update || parse_bool01(field("auto_update")?)?,
    })
}

fn parse_field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (key, value) = line.split_once('=')?;
    (key == name).then_some(value)
}

fn parse_bool01(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{AppSettings, PendingJournal, SettingsRecord};
    use crate::core::{FpsLimit, ThemePreference, TrayDisplayMode};
    use proptest::prelude::*;

    #[test]
    fn c2_persisted_settings_cover_valid_and_invalid_optional_values() {
        assert_eq!(
            AppSettings::from_persisted(None, None, None, None, None),
            AppSettings::default()
        );
        assert!(AppSettings::default().auto_update);
        assert_eq!(
            AppSettings::from_persisted(
                Some("dark"),
                Some("30"),
                Some(true),
                Some("cpu"),
                Some(false)
            ),
            AppSettings {
                theme: ThemePreference::Dark,
                fps_limit: FpsLimit::Fps30,
                launch_at_startup: true,
                display_mode: TrayDisplayMode::Cpu,
                auto_update: false,
            }
        );
        assert_eq!(
            AppSettings::from_persisted(
                Some("invalid"),
                Some("999"),
                Some(false),
                Some("parrot"),
                None
            ),
            AppSettings::default()
        );
    }

    #[test]
    fn c2_settings_record_round_trips_v4_and_accepts_older_upgrades() {
        let record = SettingsRecord::new(
            7,
            11,
            AppSettings {
                theme: ThemePreference::Light,
                fps_limit: FpsLimit::Fps40,
                launch_at_startup: true,
                display_mode: TrayDisplayMode::CodexWeek,
                auto_update: false,
            },
        );
        assert_eq!(SettingsRecord::decode(&record.encode()), Some(record));
        assert!(record.encode().starts_with("rundog-settings-4\n"));

        let legacy_v3 = "rundog-settings-3\ngeneration=5\noperation_id=9\ntheme=dark\nfps=20\nstartup=0\ndisplay=cpu\n";
        assert_eq!(
            SettingsRecord::decode(legacy_v3),
            Some(SettingsRecord::new(
                5,
                9,
                AppSettings {
                    theme: ThemePreference::Dark,
                    fps_limit: FpsLimit::Fps20,
                    launch_at_startup: false,
                    display_mode: TrayDisplayMode::Cpu,
                    auto_update: true,
                }
            ))
        );

        let legacy_v2 =
            "rundog-settings-2\ngeneration=4\noperation_id=8\ntheme=light\nfps=10\nstartup=1\n";
        assert_eq!(
            SettingsRecord::decode(legacy_v2),
            Some(SettingsRecord::new(
                4,
                8,
                AppSettings {
                    theme: ThemePreference::Light,
                    fps_limit: FpsLimit::Fps10,
                    launch_at_startup: true,
                    display_mode: TrayDisplayMode::Dog,
                    auto_update: true,
                }
            ))
        );

        let legacy = "rundog-settings-1\ngeneration=3\ntheme=dark\nfps=20\nstartup=0\n";
        assert_eq!(
            SettingsRecord::decode(legacy),
            Some(SettingsRecord::new(
                3,
                0,
                AppSettings {
                    theme: ThemePreference::Dark,
                    fps_limit: FpsLimit::Fps20,
                    launch_at_startup: false,
                    display_mode: TrayDisplayMode::Dog,
                    auto_update: true,
                }
            ))
        );
        assert_eq!(
            SettingsRecord::decode("rundog-settings-3\ngeneration=1\n"),
            None
        );
        assert_eq!(
            SettingsRecord::decode("rundog-settings-4\ngeneration=1\n"),
            None
        );
    }

    #[test]
    fn c2_pending_journal_round_trips_and_accepts_v1() {
        let journal = PendingJournal {
            operation_id: 9,
            base_generation: 4,
            desired: AppSettings {
                theme: ThemePreference::Dark,
                fps_limit: FpsLimit::Fps30,
                launch_at_startup: true,
                display_mode: TrayDisplayMode::Memory,
                auto_update: false,
            },
            previous: AppSettings::default(),
            sync_run_entry: true,
            deadline_millis: 1_000,
        };
        assert_eq!(PendingJournal::decode(&journal.encode()), Some(journal));

        let legacy = "rundog-pending-1\noperation_id=2\nbase_generation=1\nsync_run=0\ndeadline=50\ndesired_theme=light\ndesired_fps=10\ndesired_startup=1\nprevious_theme=system\nprevious_fps=40\nprevious_startup=0\n";
        assert_eq!(
            PendingJournal::decode(legacy),
            Some(PendingJournal {
                operation_id: 2,
                base_generation: 1,
                desired: AppSettings {
                    theme: ThemePreference::Light,
                    fps_limit: FpsLimit::Fps10,
                    launch_at_startup: true,
                    display_mode: TrayDisplayMode::Dog,
                    auto_update: true,
                },
                previous: AppSettings::default(),
                sync_run_entry: false,
                deadline_millis: 50,
            })
        );
    }

    proptest! {
        #[test]
        fn pbt_defaults_are_stable_for_unknown_persisted_strings(
            theme in "[^\\x00]{0,40}",
            fps in "[^\\x00]{0,40}",
            startup in any::<bool>(),
            display in "[^\\x00]{0,40}",
            auto_update in any::<bool>(),
        ) {
            let settings = AppSettings::from_persisted(
                Some(&theme),
                Some(&fps),
                Some(startup),
                Some(&display),
                Some(auto_update),
            );
            prop_assert!(ThemePreference::ALL.contains(&settings.theme));
            prop_assert!(FpsLimit::ALL.contains(&settings.fps_limit));
            prop_assert_eq!(settings.launch_at_startup, startup);
            prop_assert!(TrayDisplayMode::ALL.contains(&settings.display_mode));
            prop_assert_eq!(settings.auto_update, auto_update);
        }

        #[test]
        fn pbt_settings_record_encode_decode_is_lossless(
            generation in any::<u64>(),
            operation_id in any::<u64>(),
            theme in prop::sample::select(ThemePreference::ALL.to_vec()),
            fps_limit in prop::sample::select(FpsLimit::ALL.to_vec()),
            launch_at_startup in any::<bool>(),
            display_mode in prop::sample::select(TrayDisplayMode::ALL.to_vec()),
            auto_update in any::<bool>(),
        ) {
            let record = SettingsRecord::new(
                generation,
                operation_id,
                AppSettings {
                    theme,
                    fps_limit,
                    launch_at_startup,
                    display_mode,
                    auto_update,
                },
            );
            prop_assert_eq!(SettingsRecord::decode(&record.encode()), Some(record));
        }
    }
}
