//! Usage-event deduplication.
//!
//! Each source file has a [`FileDedupeWindow`]. Claude requests are also unique
//! across files ([`CountedRequests`]), because a resumed or forked session
//! starts with a copy of the earlier transcript (#131).

use std::collections::{HashMap, HashSet, VecDeque};

use super::{FileDayContrib, TokenUsage};

pub const SEEN_CAP_CODEX: usize = 32;
pub const PENDING_CAP_CLAUDE: usize = 32;
pub const PENDING_RETENTION_MS: u64 = 30 * 60 * 1_000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct UsageDedupeKey {
    pub digest: u64,
    pub month: u32,
}

impl UsageDedupeKey {
    #[must_use]
    pub const fn new(digest: u64, month: u32) -> Self {
        Self { digest, month }
    }

    #[must_use]
    pub fn encode_hex(self) -> String {
        format!("{:016x}", self.digest)
    }
}

/// The latest Claude contribution for a message that can still be revised.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudePendingUsage {
    pub key: UsageDedupeKey,
    /// Local `YYYYMMDD` event day, used to reverse the earlier aggregate.
    pub day: u32,
    pub model: String,
    pub usage: TokenUsage,
}

/// Runtime state for one source file. Membership is O(1); the order queues give
/// oldest-first eviction and the bounded revision window.
#[derive(Clone, Debug, Default)]
pub struct FileDedupeWindow {
    order: VecDeque<UsageDedupeKey>,
    seen: HashSet<UsageDedupeKey>,
    /// The last 32 ingested keys, including events without revision state.
    recent_order: VecDeque<UsageDedupeKey>,
    pending: HashMap<UsageDedupeKey, ClaudePendingUsage>,
}

impl FileDedupeWindow {
    #[must_use]
    pub fn from_parts(seen_keys: Vec<UsageDedupeKey>, pending: Vec<ClaudePendingUsage>) -> Self {
        let mut window = Self::default();
        for key in seen_keys {
            if window.seen.insert(key) {
                window.order.push_back(key);
            }
        }
        window.recent_order.extend(
            window
                .order
                .iter()
                .skip(window.order.len().saturating_sub(PENDING_CAP_CLAUDE))
                .copied(),
        );
        for event in pending {
            if window.recent_order.contains(&event.key) {
                window.pending.entry(event.key).or_insert(event);
            }
        }
        window
    }

    #[must_use]
    pub fn contains(&self, key: UsageDedupeKey) -> bool {
        self.seen.contains(&key)
    }

    #[must_use]
    pub fn pending(&self, key: UsageDedupeKey) -> Option<&ClaudePendingUsage> {
        self.pending.get(&key)
    }

    /// Add or supersede a key and anchor it at the newest position. Without a
    /// `seen_cap` the window keeps every key until `retain_month`.
    pub fn remember(
        &mut self,
        key: UsageDedupeKey,
        revision: Option<ClaudePendingUsage>,
        seen_cap: Option<usize>,
    ) {
        self.forget(key);
        self.order.push_back(key);
        self.recent_order.push_back(key);
        self.seen.insert(key);
        if let Some(revision) = revision {
            self.pending.insert(key, revision);
        }
        while self.recent_order.len() > PENDING_CAP_CLAUDE {
            if let Some(oldest) = self.recent_order.pop_front() {
                self.remove_pending(oldest);
            }
        }
        while seen_cap.is_some_and(|cap| self.order.len() > cap) {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
                self.recent_order.retain(|existing| *existing != oldest);
                self.remove_pending(oldest);
            }
        }
    }

    /// Drops one key. False when this file does not hold it.
    pub fn forget(&mut self, key: UsageDedupeKey) -> bool {
        let held = self.seen.remove(&key);
        if held {
            remove_newest(&mut self.order, key);
            remove_newest(&mut self.recent_order, key);
            self.remove_pending(key);
        }
        held
    }

    pub fn clear_pending(&mut self) -> bool {
        let changed = !self.pending.is_empty();
        self.pending.clear();
        changed
    }

    pub fn retain_month(&mut self, month_start: u32) {
        self.order.retain(|key| key.month >= month_start);
        self.seen.retain(|key| key.month >= month_start);
        self.recent_order
            .retain(|key| key.month >= month_start && self.seen.contains(key));
        let recent_order = &self.recent_order;
        self.pending.retain(|key, _| recent_order.contains(key));
    }

    #[must_use]
    pub fn seen_keys(&self) -> Vec<UsageDedupeKey> {
        self.order.iter().copied().collect()
    }

    #[must_use]
    pub fn pending_values(&self) -> Vec<ClaudePendingUsage> {
        self.recent_order
            .iter()
            .filter_map(|key| self.pending.get(key).cloned())
            .collect()
    }

    fn remove_pending(&mut self, key: UsageDedupeKey) {
        self.pending.remove(&key);
    }
}

/// A superseded key is one of the newest, so search from the back.
fn remove_newest(order: &mut VecDeque<UsageDedupeKey>, key: UsageDedupeKey) {
    if let Some(index) = order.iter().rposition(|existing| *existing == key) {
        order.remove(index);
    }
}

/// What one counted request added to the totals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CountedShare {
    pub day: u32,
    pub total_tokens: u64,
    pub contrib: FileDayContrib,
}

/// The Claude requests counted this month, whichever transcript counted them.
///
/// Exactly one transcript owns a counted request: the key sits in that file's
/// [`FileDedupeWindow`], which is what the checkpoint stores. This map covers
/// the union of those windows, so a Claude window never evicts a key before the
/// month ends, and a transcript that is replayed from its start releases its
/// own keys first.
///
/// A session forked while a request streams leaves copies that end at different
/// revisions. The largest one counts, so its transcript takes the request over.
/// That needs the share to replace, which is unknown (`None`) for a request
/// restored from a checkpoint without its revision state.
#[derive(Debug, Default)]
pub struct CountedRequests {
    shares: HashMap<UsageDedupeKey, Option<CountedShare>>,
}

impl CountedRequests {
    #[must_use]
    pub fn contains(&self, key: UsageDedupeKey) -> bool {
        self.shares.contains_key(&key)
    }

    /// The counted share that a copy with `total_tokens` has to replace. None
    /// when the counted revision is the same, larger, or unknown.
    #[must_use]
    pub fn outgrown_by(&self, key: UsageDedupeKey, total_tokens: u64) -> Option<CountedShare> {
        self.shares
            .get(&key)
            .copied()
            .flatten()
            .filter(|share| total_tokens > share.total_tokens)
    }

    pub fn record(&mut self, key: UsageDedupeKey, share: Option<CountedShare>) {
        self.shares.insert(key, share);
    }

    pub fn release(&mut self, keys: &[UsageDedupeKey]) {
        for key in keys {
            self.shares.remove(key);
        }
    }

    pub fn retain_month(&mut self, month_start: u32) {
        self.shares.retain(|key, _| key.month >= month_start);
    }

    pub fn clear(&mut self) {
        self.shares = HashMap::new();
    }
}

#[must_use]
pub fn claude_dedupe_digest(message_id: &str, request_id: &str) -> u64 {
    digest(format!("claude:{message_id}:{request_id}").as_bytes())
}

#[must_use]
pub fn claude_anonymous_dedupe_digest(timestamp: &str, model: &str, usage: TokenUsage) -> u64 {
    digest(
        format!(
            "anon:{timestamp}:{model}:{}:{}:{}:{}:{}",
            usage.input, usage.cache_read, usage.cache_write_5m, usage.cache_write_1h, usage.output,
        )
        .as_bytes(),
    )
}

#[must_use]
pub fn codex_dedupe_digest(timestamp_ms: u64, usage: TokenUsage) -> u64 {
    digest(
        format!(
            "codex:{timestamp_ms}:{}:{}:{}",
            usage.input, usage.cached_input, usage.output
        )
        .as_bytes(),
    )
}

#[must_use]
pub fn hex_decode(text: &str) -> Option<u64> {
    if text.len() != 16 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(text, 16).ok()
}

fn digest(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        claude_dedupe_digest, codex_dedupe_digest, hex_decode, ClaudePendingUsage, CountedRequests,
        CountedShare, FileDedupeWindow, UsageDedupeKey, PENDING_CAP_CLAUDE,
    };
    use crate::core::{FileDayContrib, TokenUsage};

    fn key(digest: u64) -> UsageDedupeKey {
        UsageDedupeKey::new(digest, 20_260_901)
    }

    fn pending(digest: u64) -> ClaudePendingUsage {
        ClaudePendingUsage {
            key: key(digest),
            day: 20_260_905,
            model: "claude-opus-4-8".to_owned(),
            usage: TokenUsage {
                output: digest,
                ..TokenUsage::default()
            },
        }
    }

    #[test]
    fn component_event_digests_are_stable_and_provider_scoped() {
        let usage = TokenUsage {
            input: 4,
            cached_input: 2,
            output: 1,
            ..TokenUsage::default()
        };
        assert_eq!(
            codex_dedupe_digest(1_780_000_000_000, usage),
            codex_dedupe_digest(1_780_000_000_000, usage)
        );
        assert_ne!(
            codex_dedupe_digest(1_780_000_000_000, usage),
            claude_dedupe_digest("1", "780000000000")
        );
        assert_eq!(hex_decode(&format!("{:016x}", 42)), Some(42));
    }

    #[test]
    fn component_window_suppresses_duplicates_and_reanchors_revisions() {
        let mut window = FileDedupeWindow::default();
        window.remember(key(1), Some(pending(1)), Some(32));
        assert!(window.contains(key(1)));
        window.remember(key(2), None, Some(32));
        window.remember(key(1), Some(pending(3)), Some(32));
        assert_eq!(window.seen_keys(), vec![key(2), key(1)]);
        assert_eq!(window.pending(key(1)).unwrap().usage.output, 3);
    }

    #[test]
    fn component_window_bounds_presence_and_supersede_state_separately() {
        let mut window = FileDedupeWindow::default();
        for value in 0..64 {
            window.remember(key(value), Some(pending(value)), None);
        }
        assert_eq!(window.pending_values().len(), PENDING_CAP_CLAUDE);
        assert!(window.pending(key(63)).is_some());
        assert!(window.pending(key(31)).is_none());
        for value in 64..2_000 {
            window.remember(key(value), None, None);
        }
        assert_eq!(window.seen_keys().len(), 2_000);
        assert!(window.contains(key(0)));
        for value in 2_000..2_600 {
            window.remember(key(value), None, Some(32));
        }
        assert_eq!(window.seen_keys().len(), 32);
        assert!(!window.contains(key(0)));
    }

    #[test]
    fn component_only_a_larger_copy_replaces_a_counted_request() {
        let share = CountedShare {
            day: 20_260_901,
            total_tokens: 10,
            contrib: FileDayContrib::default(),
        };
        let mut counted = CountedRequests::default();
        assert!(!counted.contains(key(1)));
        assert_eq!(counted.outgrown_by(key(1), 11), None);
        counted.record(key(1), Some(share));
        counted.record(key(2), None);
        assert!(counted.contains(key(1)) && counted.contains(key(2)));
        assert_eq!(counted.outgrown_by(key(1), 10), None);
        assert_eq!(counted.outgrown_by(key(1), 11), Some(share));
        assert_eq!(counted.outgrown_by(key(2), 11), None, "unknown share");

        counted.release(&[key(1), key(9)]);
        assert!(!counted.contains(key(1)));
        counted.retain_month(20_261_001);
        assert!(!counted.contains(key(2)), "a new month starts empty");
        counted.record(key(1), None);
        counted.clear();
        assert!(!counted.contains(key(1)));
    }

    #[test]
    fn component_window_forgets_one_key_with_its_revision_state() {
        let mut window = FileDedupeWindow::default();
        window.remember(key(1), Some(pending(1)), None);
        window.remember(key(2), Some(pending(2)), None);
        assert!(window.forget(key(1)));
        assert!(!window.forget(key(1)));
        assert_eq!(window.seen_keys(), vec![key(2)]);
        assert_eq!(window.pending_values().len(), 1);
    }

    #[test]
    fn component_revision_state_expires_after_thirty_two_new_file_events() {
        let mut window = FileDedupeWindow::default();
        window.remember(key(1), Some(pending(1)), None);
        for value in 2..=33 {
            window.remember(key(value), None, None);
        }

        assert!(window.contains(key(1)));
        assert!(window.pending(key(1)).is_none());
    }
}
