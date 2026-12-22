/// Local Claude Code / Codex CLI usage shown on the hover flyout.
///
/// Amounts are API-equivalent estimates. Subscription rate-limit windows are
/// separate from those dollar figures.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TokenUsage {
    pub input: u64,
    pub cached_input: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub output: u64,
    pub long_context_input: u64,
    pub long_context_cached_input: u64,
    pub long_context_output: u64,
    /// Long-context subsets of the cache classes. otak-usage snapshots report
    /// them; the local Claude reader selects a `-long-context` SKU instead.
    pub long_context_cache_read: u64,
    pub long_context_cache_write_5m: u64,
    pub long_context_cache_write_1h: u64,
}

impl TokenUsage {
    /// Measured input-side tokens. `long_context_*` classify the same tokens
    /// for pricing and must not be added again.
    #[must_use]
    pub const fn processed_input_tokens(self) -> u64 {
        self.input
            .saturating_add(self.cached_input)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
    }

    /// Measured output-side tokens. `long_context_output` is a pricing class.
    #[must_use]
    pub const fn processed_output_tokens(self) -> u64 {
        self.output
    }

    /// Total raw token count used by Claude's larger-revision rule.
    #[must_use]
    pub const fn total_tokens(self) -> u64 {
        self.processed_input_tokens()
            .saturating_add(self.processed_output_tokens())
    }
}

/// One 5-hour or weekly rate-limit window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LimitWindow {
    /// Tenths of a percent, 0–1000 for 0.0%–100.0%.
    pub used_tenths: u16,
    /// Unix epoch milliseconds. Zero means unknown.
    pub resets_at_ms: u64,
    pub window_minutes: u16,
}

impl LimitWindow {
    #[must_use]
    pub fn used_percent(self) -> f32 {
        f32::from(self.used_tenths) / 10.0
    }

    /// Expired data, not a display instruction. Flyout text uses [`is_current`].
    #[must_use]
    pub fn effective(self, now_ms: u64) -> Self {
        if self.resets_at_ms != 0 && self.resets_at_ms <= now_ms {
            Self {
                used_tenths: 0,
                resets_at_ms: 0,
                window_minutes: self.window_minutes,
            }
        } else {
            self
        }
    }

    /// Live percentage may be shown only before `resets_at_ms`.
    ///
    /// Unknown (`resets_at_ms == 0`) and expired windows are not current.
    /// Presentation must not render those as 0%.
    #[must_use]
    pub const fn is_current(self, now_ms: u64) -> bool {
        self.resets_at_ms != 0 && self.resets_at_ms > now_ms
    }
}

/// Flyout label for a rate-limit window.
///
/// Expired / unknown reset times are "—" — never a fabricated 0%.
/// Missing windows use the same dash so a failed fetch cannot look unused.
#[must_use]
pub fn format_limit_label(name: &str, window: Option<LimitWindow>, now_ms: u64) -> String {
    match window {
        Some(window) if window.is_current(now_ms) => {
            format!("{name}: {:.0}%", window.used_percent())
        }
        _ => format!("{name}: —"),
    }
}

/// Flyout label for the Claude Fable weekly bucket.
///
/// Same freshness contract as [`format_limit_label`].
#[must_use]
pub fn format_fable_limit_label(window: LimitWindow, now_ms: u64) -> String {
    format_limit_label("Fable", Some(window), now_ms)
}

/// Codex banked reset count. Hidden when the field is absent or zero.
///
/// This is a credit count, not a third reset timestamp and not a usage %.
#[must_use]
pub fn format_banked_reset_label(available: Option<u16>) -> Option<String> {
    match available {
        Some(count) if count > 0 => Some(format!("Banked Reset: {count}")),
        _ => None,
    }
}

/// Nanodollars in one display cent. Accumulators stay in nanos; UI rounds once.
pub const NANOS_PER_CENT: u64 = 10_000_000;

/// Bytes kept for a plan label. Every [`CHATGPT_PLAN_LABELS`] entry fits whole.
const PLAN_LABEL_CAPACITY: usize = 40;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderUsage {
    pub today_cents: u32,
    pub month_cents: u32,
    /// Unrounded API-equivalent cost. `today_cents` is display-rounded from this.
    pub today_cost_nanos: u64,
    pub month_cost_nanos: u64,
    pub month_input_tokens: u64,
    pub month_output_tokens: u64,
    pub plan: [u8; PLAN_LABEL_CAPACITY],
    pub plan_len: u8,
    pub primary: Option<LimitWindow>,
    pub secondary: Option<LimitWindow>,
    /// Claude weekly Fable-scoped meter. Absent when the provider omitted it.
    pub fable: Option<LimitWindow>,
    /// Codex banked reset credits (`available_count`). `None` means omitted.
    pub banked_reset_available: Option<u16>,
}

// `[u8; N]` derives `Default` only up to N = 32.
impl Default for ProviderUsage {
    fn default() -> Self {
        Self {
            today_cents: 0,
            month_cents: 0,
            today_cost_nanos: 0,
            month_cost_nanos: 0,
            month_input_tokens: 0,
            month_output_tokens: 0,
            plan: [0; PLAN_LABEL_CAPACITY],
            plan_len: 0,
            primary: None,
            secondary: None,
            fable: None,
            banked_reset_available: None,
        }
    }
}

impl ProviderUsage {
    #[must_use]
    pub fn plan_label(self) -> Option<String> {
        if self.plan_len == 0 {
            return None;
        }
        let bytes = self.plan.get(..self.plan_len as usize)?;
        core::str::from_utf8(bytes).ok().map(str::to_owned)
    }

    pub fn set_plan(&mut self, label: &str) {
        self.store_plan(&format_plan_label(label));
    }

    /// Codex / ChatGPT `plan_type` uses ChatGPT product names, not Claude plan names.
    pub fn set_chatgpt_plan(&mut self, label: &str) {
        self.store_plan(&format_chatgpt_plan_label(label));
    }

    fn store_plan(&mut self, formatted: &str) {
        let bytes = formatted.as_bytes();
        let len = bytes.len().min(self.plan.len());
        self.plan[..len].copy_from_slice(&bytes[..len]);
        self.plan_len = len as u8;
    }

    /// Marks API-key access. The heading becomes `Claude API` / `OpenAI API`.
    pub fn set_api_access(&mut self) {
        self.store_plan(API_PLAN_LABEL);
    }

    #[must_use]
    pub fn is_api_access(&self) -> bool {
        self.plan.get(..usize::from(self.plan_len)) == Some(API_PLAN_LABEL.as_bytes())
    }

    /// True when this month's jsonl produced an API-equivalent cost.
    ///
    /// Limit windows alone do not count. Flyout visibility uses
    /// [`Self::is_in_use`], which also accepts a live window with usage.
    #[must_use]
    pub const fn has_month_activity(self) -> bool {
        self.month_cents > 0
            || self.today_cents > 0
            || self.month_input_tokens > 0
            || self.month_output_tokens > 0
    }

    /// Flyout card visibility: this month's JSONL, or a live limit window
    /// (5h / 7d / Fable) with usage above 0%.
    ///
    /// A plan name, a credential file, a local folder, a failed fetch, and an
    /// unknown/expired or 0% window are not use (#112).
    #[must_use]
    pub fn is_in_use(self, now_ms: u64) -> bool {
        if self.has_month_activity() {
            return true;
        }
        [self.session_window(), self.weekly_window(), self.fable]
            .into_iter()
            .flatten()
            .any(|window| window.is_current(now_ms) && window.used_tenths > 0)
    }

    #[must_use]
    pub fn session_window(self) -> Option<LimitWindow> {
        self.window_matching(|minutes| minutes > 0 && minutes < 1_440)
    }

    #[must_use]
    pub fn weekly_window(self) -> Option<LimitWindow> {
        self.window_matching(|minutes| minutes >= 1_440)
    }

    fn window_matching(self, pred: impl Fn(u16) -> bool) -> Option<LimitWindow> {
        [self.primary, self.secondary]
            .into_iter()
            .flatten()
            .find(|window| pred(window.window_minutes))
    }

    /// True when the Codex payload reported a positive banked-reset count.
    #[must_use]
    pub const fn shows_banked_reset(self) -> bool {
        matches!(self.banked_reset_available, Some(count) if count > 0)
    }

    pub fn add_today_nanos(&mut self, nanos: u64) {
        self.today_cost_nanos = self.today_cost_nanos.saturating_add(nanos);
        self.today_cents = display_cents(self.today_cost_nanos);
    }

    pub fn subtract_today_nanos(&mut self, nanos: u64) {
        self.today_cost_nanos = self.today_cost_nanos.saturating_sub(nanos);
        self.today_cents = display_cents(self.today_cost_nanos);
    }

    pub fn add_month_nanos(&mut self, nanos: u64) {
        self.month_cost_nanos = self.month_cost_nanos.saturating_add(nanos);
        self.month_cents = display_cents(self.month_cost_nanos);
    }

    pub fn subtract_month_nanos(&mut self, nanos: u64) {
        self.month_cost_nanos = self.month_cost_nanos.saturating_sub(nanos);
        self.month_cents = display_cents(self.month_cost_nanos);
    }

    pub fn clear_today_cost(&mut self) {
        self.today_cost_nanos = 0;
        self.today_cents = 0;
    }

    pub fn clear_month_cost(&mut self) {
        self.month_cost_nanos = 0;
        self.month_cents = 0;
    }
}

/// Claude `subscriptionType` / `rateLimitTier` → plan name on claude.com/pricing.
///
/// The 2026-10 rename made the $200 Max 20x tier `Ultra` and the $100 Max 5x
/// tier plain `Max`. Tier IDs kept their old names, so `max` + `20x` is Ultra.
/// Multipliers are no longer part of any plan name.
#[must_use]
pub fn format_plan_label(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let name = if lower.contains("enterprise") {
        "Enterprise"
    } else if lower.contains("team") {
        "Team"
    } else if lower.contains("ultra") || (lower.contains("max") && lower.contains("20x")) {
        "Ultra"
    } else if lower.contains("max") {
        "Max"
    } else if lower.contains("pro") {
        "Pro"
    } else {
        raw.trim()
    };
    if name.is_empty() {
        raw.to_owned()
    } else {
        name.to_owned()
    }
}

/// ChatGPT / Codex `plan_type` slug → the name Codex CLI `/status` shows,
/// prefixed with `ChatGPT`.
///
/// Mirrors openai/codex `codex-rs/tui/src/subscription.rs`
/// (`SubscriptionDisplay::Status`, fea1d7f7d) and the slug aliases of
/// `codex-rs/protocol/src/auth.rs` `PlanType::from_raw_value`. The slug is
/// not the product name: `pro` is Pro 200, `promax` Pro 500, `team` Business
/// and `business` Enterprise. The `chatgpt_` / `chatgpt-` rows predate that
/// source and keep their base slug's label.
const CHATGPT_PLAN_LABELS: &[(&str, &str)] = &[
    ("free", "ChatGPT Free"),
    ("go", "ChatGPT Go"),
    ("chatgpt_go", "ChatGPT Go"),
    ("chatgpt-go", "ChatGPT Go"),
    ("plus", "ChatGPT Plus"),
    ("chatgpt_plus", "ChatGPT Plus"),
    ("chatgpt-plus", "ChatGPT Plus"),
    ("pro", "ChatGPT Pro 200"),
    ("chatgpt_pro", "ChatGPT Pro 200"),
    ("chatgpt-pro", "ChatGPT Pro 200"),
    ("prolite", "ChatGPT Pro 100"),
    ("promax", "ChatGPT Pro 500"),
    ("team", "ChatGPT Business"),
    ("self_serve_business_usage_based", "ChatGPT Business"),
    ("self_serve_business_prolite", "ChatGPT Business Premium"),
    ("business", "ChatGPT Enterprise"),
    ("chatgpt_business", "ChatGPT Enterprise"),
    ("chatgpt-business", "ChatGPT Enterprise"),
    ("enterprise", "ChatGPT Enterprise"),
    ("hc", "ChatGPT Enterprise"),
    ("ent26", "ChatGPT Enterprise"),
    ("enterprise_cbp_usage_based", "ChatGPT Enterprise"),
    (
        "enterprise_cbp_automation",
        "ChatGPT Enterprise (Automation)",
    ),
    ("edu", "ChatGPT Edu"),
    ("education", "ChatGPT Edu"),
    ("edu_plus", "ChatGPT Edu Plus"),
    ("edu_pro", "ChatGPT Edu Pro"),
    ("sci", "ChatGPT Academic Researchers"),
    ("sci_plus", "ChatGPT Academic Researchers Plus"),
];

const _: () = {
    let mut i = 0;
    while i < CHATGPT_PLAN_LABELS.len() {
        assert!(CHATGPT_PLAN_LABELS[i].1.len() <= PLAN_LABEL_CAPACITY);
        i += 1;
    }
};

/// ChatGPT / Codex `plan_type` from WHAM or JSONL `rate_limits`.
///
/// Unknown tokens stay raw when they are a short ASCII slug. No invented
/// product name and no Claude `Pro 20x` fallback.
#[must_use]
pub fn format_chatgpt_plan_label(raw: &str) -> String {
    let key = raw.trim().to_ascii_lowercase();
    if key.is_empty() {
        return String::new();
    }
    for (id, label) in CHATGPT_PLAN_LABELS {
        if key == *id {
            return (*label).to_owned();
        }
    }
    if key.len() <= 16
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        key
    } else {
        String::new()
    }
}

/// Plan label stored for API-key access instead of a subscription plan.
pub const API_PLAN_LABEL: &str = "API";

/// Flyout heading: ChatGPT product names stand alone. Claude stays `Claude {plan}`.
///
/// API-key access reads `Claude API` / `OpenAI API`: Codex on an API key is
/// billed by the OpenAI API, not a ChatGPT plan. Unknown Codex slugs keep the
/// `Codex` prefix. Empty plan is just the title — no trailing space.
#[must_use]
pub fn format_usage_heading(title: &str, plan: Option<&str>) -> String {
    match (title, plan) {
        ("Codex", Some(API_PLAN_LABEL)) => "OpenAI API".to_owned(),
        ("Codex", Some(plan)) if plan.starts_with("ChatGPT ") => plan.to_owned(),
        (_, Some(plan)) if !plan.is_empty() => format!("{title} {plan}"),
        _ => title.to_owned(),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageSnapshot {
    pub claude: ProviderUsage,
    pub codex: ProviderUsage,
    /// True while the collector is re-reading JSONL for the current month.
    pub month_scan_in_progress: bool,
}

/// Compact decimal token count for flyout labels (`1.2K`, `3.4M`, `5.6B`).
#[must_use]
pub fn format_compact_token_count(tokens: u64) -> String {
    const K: f64 = 1_000.0;
    const M: f64 = 1_000_000.0;
    const B: f64 = 1_000_000_000.0;
    let value = tokens as f64;
    if value >= B {
        format!("{:.1}B", value / B)
    } else if value >= M {
        format!("{:.1}M", value / M)
    } else if value >= K {
        format!("{:.1}K", value / K)
    } else {
        tokens.to_string()
    }
}

/// Half-up display cents from an unrounded nanodollar total.
#[must_use]
pub fn display_cents(nanos: u64) -> u32 {
    let rounded = (u128::from(nanos) + u128::from(NANOS_PER_CENT) / 2) / u128::from(NANOS_PER_CENT);
    u32::try_from(rounded).unwrap_or(u32::MAX)
}

/// Unrounded nanodollars from a per-million-token price table.
///
/// `effective_day` is a `YYYY-MM-DD` local day used for scheduled price
/// revisions, matching otak-usage `calcCost`.
#[must_use]
pub fn cost_nanos(model: &str, usage: TokenUsage, effective_day: Option<&str>) -> Option<u64> {
    let pricing = resolve_pricing(model, effective_day)?;
    let long_input_premium = pricing.long_context_input_multiplier.unwrap_or(1.0) - 1.0;
    let long_output_premium = pricing.long_context_output_multiplier.unwrap_or(1.0) - 1.0;
    let mut total = 0_u128;
    for (tokens, usd_per_mtok) in [
        (usage.input, pricing.input),
        (usage.cached_input, pricing.cached_input),
        (usage.cache_read, pricing.cache_read),
        (usage.cache_write_5m, pricing.cache_write_5m),
        (usage.cache_write_1h, pricing.cache_write_1h),
        (usage.output, pricing.output),
        (usage.long_context_input, pricing.input * long_input_premium),
        (
            usage.long_context_cached_input,
            pricing.cached_input * long_input_premium,
        ),
        (
            usage.long_context_cache_read,
            pricing.cache_read * long_input_premium,
        ),
        (
            usage.long_context_cache_write_5m,
            pricing.cache_write_5m * long_input_premium,
        ),
        (
            usage.long_context_cache_write_1h,
            pricing.cache_write_1h * long_input_premium,
        ),
        (
            usage.long_context_output,
            pricing.output * long_output_premium,
        ),
    ] {
        let nanos_per_token = usd_per_mtok_to_nanos_per_token(usd_per_mtok)?;
        total =
            total.saturating_add(u128::from(tokens).saturating_mul(u128::from(nanos_per_token)));
    }
    u64::try_from(total).ok()
}

/// USD cents from a per-million-token price table. Display-round of one event.
///
/// Do not sum this across events; accumulate [`cost_nanos`] and call
/// [`display_cents`] once.
#[must_use]
pub fn cost_cents(model: &str, usage: TokenUsage, effective_day: Option<&str>) -> Option<u32> {
    Some(display_cents(cost_nanos(model, usage, effective_day)?))
}

/// $1 / 1MTok = 1000 nanodollars per token.
fn usd_per_mtok_to_nanos_per_token(usd_per_mtok: f64) -> Option<u64> {
    if !usd_per_mtok.is_finite() || usd_per_mtok < 0.0 {
        return None;
    }
    let nanos = (usd_per_mtok * 1_000.0).round();
    if !nanos.is_finite() || nanos < 0.0 || nanos > u64::MAX as f64 {
        return None;
    }
    Some(nanos as u64)
}

struct ModelPricing {
    key: &'static str,
    input: f64,
    output: f64,
    cached_input: f64,
    cache_read: f64,
    cache_write_5m: f64,
    cache_write_1h: f64,
    long_context_threshold: Option<u64>,
    long_context_input_multiplier: Option<f64>,
    long_context_output_multiplier: Option<f64>,
}

fn entry(key: &'static str, input: f64, output: f64) -> ModelPricing {
    ModelPricing {
        key,
        input,
        output,
        cached_input: input * 0.1,
        cache_read: input * 0.1,
        cache_write_5m: input * 1.25,
        cache_write_1h: input * 2.0,
        long_context_threshold: None,
        long_context_input_multiplier: None,
        long_context_output_multiplier: None,
    }
}

fn entry_cached(key: &'static str, input: f64, cached: f64, output: f64) -> ModelPricing {
    let mut pricing = entry(key, input, output);
    pricing.cached_input = cached;
    pricing
}

fn entry_cache_read(key: &'static str, input: f64, cache_read: f64, output: f64) -> ModelPricing {
    let mut pricing = entry(key, input, output);
    pricing.cached_input = cache_read;
    pricing.cache_read = cache_read;
    pricing
}

fn entry_long_context(key: &'static str, input: f64, cached: f64, output: f64) -> ModelPricing {
    let mut pricing = entry_cached(key, input, cached, output);
    pricing.long_context_threshold = Some(272_000);
    pricing.long_context_input_multiplier = Some(2.0);
    pricing.long_context_output_multiplier = Some(1.5);
    pricing
}

/// Claude Haiku 5.5 prices a request by prompt length: input plus cache reads
/// and writes. Over the threshold, every token class costs `multiplier` times
/// its base rate. The local reader expresses this as the `-long-context`
/// entry; otak-usage snapshots instead report over-threshold tokens as
/// `long_context_*` subsets, which the multipliers price identically.
fn entry_prompt_tier(
    key: &'static str,
    input: f64,
    output: f64,
    threshold: u64,
    multiplier: f64,
) -> ModelPricing {
    let mut pricing = entry(key, input, output);
    pricing.long_context_threshold = Some(threshold);
    pricing.long_context_input_multiplier = Some(multiplier);
    pricing.long_context_output_multiplier = Some(multiplier);
    pricing
}

/// Revision of everything that decides the cost of an already-ingested event:
/// the price table, its dated revisions, and model matching.
///
/// Persisted month totals and per-file contributions are nanodollars computed
/// under one revision. A checkpoint carrying a different value is rebuilt from
/// the transcripts instead of restored, so bump this with every such change.
/// `component_pricing_revision_is_bumped_whenever_a_rate_changes` pins the
/// table and its dated revisions to this value; a matching-rule change is not
/// covered by the pin and needs the bump by hand. Real revisions start at 1;
/// a checkpoint without the field reads as 0.
pub const PRICING_REVISION: u32 = 4;

fn pricing_table() -> [ModelPricing; 80] {
    [
        entry_cache_read("claude-fable-5-2-fast", 16.0, 0.4, 80.0),
        entry_cache_read("claude-mythos-5-2-fast", 16.0, 0.4, 80.0),
        entry_cache_read("claude-fable-5-2", 8.0, 0.2, 40.0),
        entry_cache_read("claude-mythos-5-2", 8.0, 0.2, 40.0),
        entry_cache_read("claude-fable-5-1", 10.0, 0.25, 50.0),
        entry_cache_read("claude-mythos-5-1", 10.0, 0.25, 50.0),
        entry_cache_read("claude-opus-5-6-fast", 8.0, 0.4, 40.0),
        entry_cache_read("claude-opus-5.6-fast", 8.0, 0.4, 40.0),
        entry_cache_read("claude-opus-5-6", 4.0, 0.2, 20.0),
        entry_cache_read("claude-opus-5.6", 4.0, 0.2, 20.0),
        entry_cache_read("claude-opus-5-5-fast", 8.0, 0.4, 40.0),
        entry_cache_read("claude-opus-5.5-fast", 8.0, 0.4, 40.0),
        entry_cache_read("claude-opus-5-5", 4.0, 0.2, 20.0),
        entry_cache_read("claude-opus-5.5", 4.0, 0.2, 20.0),
        entry("claude-fable-5", 10.0, 50.0),
        entry("claude-mythos-5", 10.0, 50.0),
        entry("claude-opus-5", 5.0, 25.0),
        entry("claude-opus-4-8", 5.0, 25.0),
        entry("claude-opus-4-7", 5.0, 25.0),
        entry("claude-opus-4-6", 5.0, 25.0),
        entry("claude-opus-4-5", 5.0, 25.0),
        entry("claude-opus-4-1", 15.0, 75.0),
        entry("claude-opus-4", 15.0, 75.0),
        entry("claude-opus-5-fast", 10.0, 50.0),
        entry("claude-opus-4-8-fast", 10.0, 50.0),
        entry("claude-opus-4-7-fast", 30.0, 150.0),
        entry("claude-opus-4-6-fast", 30.0, 150.0),
        entry_cache_read("claude-sonnet-5-6", 2.0, 0.1, 10.0),
        entry_cache_read("claude-sonnet-5-5", 2.0, 0.1, 10.0),
        entry("claude-sonnet-5", 2.0, 10.0),
        entry("claude-sonnet-4-6", 3.0, 15.0),
        entry("claude-sonnet-4-5", 3.0, 15.0),
        entry("claude-sonnet-4", 3.0, 15.0),
        entry("claude-haiku-5-5-long-context", 0.5, 2.5),
        entry_prompt_tier("claude-haiku-5-5", 0.1, 0.5, 100_000, 5.0),
        entry("claude-haiku-4-5", 1.0, 5.0),
        entry("claude-3-7-sonnet", 3.0, 15.0),
        entry("claude-3-5-sonnet", 3.0, 15.0),
        entry("claude-3-5-haiku", 0.8, 4.0),
        entry("claude-3-opus", 15.0, 75.0),
        entry("claude-3-sonnet", 3.0, 15.0),
        entry("claude-3-haiku", 0.25, 1.25),
        entry_long_context("gpt-6.3-astra", 8.0, 0.4, 40.0),
        entry_long_context("gpt-6.2-astra", 8.0, 0.4, 40.0),
        entry_long_context("gpt-6.2-sol", 2.0, 0.1, 10.0),
        entry_long_context("gpt-6-astra", 10.0, 1.0, 50.0),
        entry_long_context("gpt-6.1-sol", 2.0, 0.1, 10.0),
        entry_long_context("gpt-6.1-terra", 1.0, 0.05, 5.0),
        entry_long_context("gpt-6-sol", 2.0, 0.2, 10.0),
        entry_long_context("gpt-6-luna", 0.1, 0.01, 0.5),
        entry_long_context("gpt-5.6-sol", 5.0, 0.5, 30.0),
        entry_long_context("gpt-5.6-terra", 2.5, 0.25, 15.0),
        entry_long_context("gpt-5.6-luna", 1.0, 0.1, 6.0),
        entry_long_context("gpt-5.6", 5.0, 0.5, 30.0),
        entry_long_context("gpt-5.5-pro", 30.0, 3.0, 180.0),
        entry_long_context("gpt-5.5", 5.0, 0.5, 30.0),
        entry_long_context("gpt-5.4-pro", 30.0, 3.0, 180.0),
        entry_cached("gpt-5.4-mini", 0.75, 0.075, 4.5),
        entry_cached("gpt-5.4-nano", 0.2, 0.02, 1.25),
        entry_long_context("gpt-5.4", 2.5, 0.25, 15.0),
        entry_cached("gpt-5.3-codex", 1.75, 0.175, 14.0),
        entry_cached("gpt-5.2-codex", 1.75, 0.175, 14.0),
        entry_cached("gpt-5.2", 1.75, 0.175, 14.0),
        entry_cached("gpt-5.1-codex-mini", 0.25, 0.025, 2.0),
        entry_cached("gpt-5.1-codex", 1.25, 0.125, 10.0),
        entry_cached("gpt-5.1", 1.25, 0.125, 10.0),
        entry_cached("gpt-5-codex", 1.25, 0.125, 10.0),
        entry_cached("gpt-5-mini", 0.25, 0.025, 2.0),
        entry_cached("gpt-5-nano", 0.05, 0.005, 0.4),
        entry_cached("gpt-5", 1.25, 0.125, 10.0),
        entry_cached("codex-mini-latest", 1.5, 0.375, 6.0),
        entry("o3-pro", 20.0, 80.0),
        entry_cached("o3-mini", 1.1, 0.55, 4.4),
        entry_cached("o3", 2.0, 0.5, 8.0),
        entry_cached("o4-mini", 1.1, 0.275, 4.4),
        entry_cached("gpt-4.1-mini", 0.4, 0.1, 1.6),
        entry_cached("gpt-4.1-nano", 0.1, 0.025, 0.4),
        entry_cached("gpt-4.1", 2.0, 0.5, 8.0),
        entry_cached("gpt-4o-mini", 0.15, 0.075, 0.6),
        entry_cached("gpt-4o", 2.5, 1.25, 10.0),
    ]
}

fn resolve_pricing(model: &str, effective_day: Option<&str>) -> Option<ModelPricing> {
    let table = pricing_table();
    let mut pricing = if let Some(exact) = table.iter().find(|entry| entry.key == model) {
        copy_pricing(exact)
    } else {
        table
            .iter()
            .filter(|entry| model_matches(model, entry.key))
            .max_by_key(|entry| entry.key.len())
            .map(copy_pricing)?
    };
    apply_revisions(&mut pricing, effective_day);
    Some(pricing)
}

fn apply_revisions(pricing: &mut ModelPricing, effective_day: Option<&str>) {
    let Some(day) = effective_day else {
        return;
    };
    match pricing.key {
        "gpt-5.6-terra" if day >= "2026-07-30" => {
            pricing.input = 2.0;
            pricing.cached_input = 0.2;
            pricing.output = 12.0;
        }
        "gpt-5.6-luna" if day >= "2026-07-30" => {
            pricing.input = 0.2;
            pricing.cached_input = 0.02;
            pricing.output = 1.2;
        }
        "gpt-5.6-sol" | "gpt-5.6" if day >= "2026-08-21" => {
            pricing.input = 4.0;
            pricing.output = 20.0;
            refresh_cache_from_input(pricing);
        }
        _ => {}
    }
}

fn refresh_cache_from_input(pricing: &mut ModelPricing) {
    pricing.cached_input = pricing.input * 0.1;
    pricing.cache_read = pricing.input * 0.1;
    pricing.cache_write_5m = pricing.input * 1.25;
    pricing.cache_write_1h = pricing.input * 2.0;
}

fn copy_pricing(entry: &ModelPricing) -> ModelPricing {
    ModelPricing {
        key: entry.key,
        input: entry.input,
        output: entry.output,
        cached_input: entry.cached_input,
        cache_read: entry.cache_read,
        cache_write_5m: entry.cache_write_5m,
        cache_write_1h: entry.cache_write_1h,
        long_context_threshold: entry.long_context_threshold,
        long_context_input_multiplier: entry.long_context_input_multiplier,
        long_context_output_multiplier: entry.long_context_output_multiplier,
    }
}

#[must_use]
pub fn is_long_context_request(model: &str, input_tokens: u64) -> bool {
    resolve_pricing(model, None)
        .and_then(|pricing| pricing.long_context_threshold)
        .is_some_and(|threshold| input_tokens > threshold)
}

/// Pricing model for one Claude request. A prompt over the model's threshold
/// (input plus cache reads and writes) selects its `-long-context` tier.
#[must_use]
pub fn claude_pricing_model(model: String, prompt_tokens: u64) -> String {
    if is_long_context_request(&model, prompt_tokens) {
        format!("{model}{LONG_CONTEXT_SUFFIX}")
    } else {
        model
    }
}

#[must_use]
pub fn resolve_codex_model(model: &str) -> &str {
    if model == "codex-auto-review" {
        "gpt-5.4"
    } else {
        model
    }
}

#[must_use]
pub fn ymd_iso(year: i32, month: u8, day: u8) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

const LONG_CONTEXT_SUFFIX: &str = "-long-context";

/// Prefix match; a SKU suffix also matches a dated model carrying it.
fn model_matches(model: &str, key: &str) -> bool {
    if has_key_prefix(model, key) {
        return true;
    }
    ["-fast", LONG_CONTEXT_SUFFIX].iter().any(|suffix| {
        key.ends_with(suffix)
            && model.ends_with(suffix)
            && has_key_prefix(
                &model[..model.len() - suffix.len()],
                &key[..key.len() - suffix.len()],
            )
    })
}

/// `key` is a prefix of `model` that ends on a number boundary. A key never
/// splits a number, so the dated Fable 5 ID `claude-fable-5-20260601` stays on
/// `claude-fable-5` instead of matching the `claude-fable-5-2` key.
fn has_key_prefix(model: &str, key: &str) -> bool {
    model.strip_prefix(key).is_some_and(|rest| {
        !(key.ends_with(|last: char| last.is_ascii_digit())
            && rest.starts_with(|next: char| next.is_ascii_digit()))
    })
}

/// Windows `TIME_ZONE_INFORMATION` composition.
///
/// `TIME_ZONE_ID_STANDARD` (1) adds `StandardBias`. `TIME_ZONE_ID_DAYLIGHT`
/// (2) adds `DaylightBias`. Unknown / invalid keep `Bias` only — do not invent
/// a DST transition.
#[must_use]
pub fn windows_tz_bias_minutes(
    bias: i32,
    standard_bias: i32,
    daylight_bias: i32,
    zone_id: u32,
) -> i32 {
    match zone_id {
        1 => bias.saturating_add(standard_bias),
        2 => bias.saturating_add(daylight_bias),
        _ => bias,
    }
}

/// Parse an RFC3339-like timestamp to Unix milliseconds (UTC).
///
/// Accepts `Z`, `+HH:MM`, `-HH:MM`, `+HHMM`, and `-HHMM`. A missing offset is
/// not a unique instant and is rejected. The civil clock is never treated as
/// UTC when an offset is present.
#[must_use]
pub fn parse_rfc3339_ms(value: &str) -> Option<u64> {
    if value.len() < 20 {
        return None;
    }
    let bytes = value.as_bytes();
    if bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || bytes.get(10) != Some(&b'T')
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let year: i32 = value.get(0..4)?.parse().ok()?;
    let month: u8 = value.get(5..7)?.parse().ok()?;
    let day: u8 = value.get(8..10)?.parse().ok()?;
    let hour: u8 = value.get(11..13)?.parse().ok()?;
    let minute: u8 = value.get(14..16)?.parse().ok()?;
    let second: u8 = value.get(17..19)?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut idx = 19;
    let mut millisecond = 0_u64;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let mut fraction_digits = 0;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            if fraction_digits < 3 {
                millisecond = millisecond * 10 + u64::from(bytes[idx] - b'0');
            }
            fraction_digits += 1;
            idx += 1;
        }
        if fraction_digits == 0 {
            return None;
        }
        for _ in fraction_digits.min(3)..3 {
            millisecond *= 10;
        }
    }
    let offset_minutes = parse_rfc3339_offset(value.get(idx..)?)?;
    let days = ymd_to_epoch_days(year, month, day)?;
    let civil_ms = days
        .saturating_mul(86_400)
        .saturating_add(u64::from(hour) * 3_600)
        .saturating_add(u64::from(minute) * 60)
        .saturating_add(u64::from(second))
        .saturating_mul(1_000)
        .saturating_add(millisecond);
    let utc = i64::try_from(civil_ms)
        .ok()?
        .checked_sub(i64::from(offset_minutes) * 60_000)?;
    u64::try_from(utc).ok()
}

fn parse_rfc3339_offset(value: &str) -> Option<i32> {
    if value == "Z" || value == "z" {
        return Some(0);
    }
    let sign = match value.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = value.get(1..)?;
    let (hours, minutes) = if rest.len() == 5 && rest.as_bytes().get(2) == Some(&b':') {
        (
            rest.get(0..2)?.parse::<i32>().ok()?,
            rest.get(3..5)?.parse::<i32>().ok()?,
        )
    } else if rest.len() == 4 {
        (
            rest.get(0..2)?.parse::<i32>().ok()?,
            rest.get(2..4)?.parse::<i32>().ok()?,
        )
    } else {
        return None;
    };
    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
        return None;
    }
    Some(sign * (hours * 60 + minutes))
}

fn ymd_to_epoch_days(year: i32, month: u8, day: u8) -> Option<u64> {
    if !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let (y, m) = if month <= 2 {
        (year - 1, i32::from(month) + 9)
    } else {
        (year, i32::from(month) - 3)
    };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let doy = (153 * m as u64 + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era as i64 * 146_097 + doe as i64 - 719_468) as u64)
}

/// Civil date from Unix milliseconds shifted by a timezone bias in minutes.
/// Windows `TIME_ZONE_INFORMATION.Bias` is UTC = local + Bias.
#[must_use]
pub fn local_ymd(unix_ms: u64, bias_minutes: i32) -> (i32, u8, u8) {
    let local_ms = unix_ms as i64 - i64::from(bias_minutes) * 60_000;
    let days = local_ms.div_euclid(86_400_000);
    days_to_ymd(days)
}

#[must_use]
pub fn ymd_key(year: i32, month: u8, day: u8) -> u32 {
    (year as u32) * 10_000 + u32::from(month) * 100 + u32::from(day)
}

#[must_use]
pub fn local_hms(unix_ms: u64, bias_minutes: i32) -> (u8, u8) {
    let local_ms = unix_ms as i64 - i64::from(bias_minutes) * 60_000;
    let seconds = local_ms.div_euclid(1_000).rem_euclid(86_400);
    ((seconds / 3_600) as u8, ((seconds % 3_600) / 60) as u8)
}

/// Howard Hinnant's civil-from-days. `days` is the count since 1970-01-01.
#[must_use]
pub fn days_to_ymd(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i32 + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::{
        claude_pricing_model, cost_cents, cost_nanos, days_to_ymd, display_cents,
        format_banked_reset_label, format_chatgpt_plan_label, format_compact_token_count,
        format_fable_limit_label, format_limit_label, format_plan_label, format_usage_heading,
        is_long_context_request, local_ymd, parse_rfc3339_ms, pricing_table, resolve_codex_model,
        resolve_pricing, windows_tz_bias_minutes, ymd_iso, ymd_key, LimitWindow, ProviderUsage,
        TokenUsage, PRICING_REVISION,
    };

    #[test]
    fn component_split_event_cost_matches_one_batch_after_display_rounding() {
        let one = TokenUsage {
            input: 1,
            ..TokenUsage::default()
        };
        let batch = TokenUsage {
            input: 10_000,
            ..TokenUsage::default()
        };
        let nanos_sum: u64 = (0..10_000)
            .map(|_| cost_nanos("claude-opus-5", one, None).expect("priced"))
            .sum();
        let batch_nanos = cost_nanos("claude-opus-5", batch, None).expect("priced");

        assert_eq!(cost_cents("claude-opus-5", one, None), Some(0));
        assert_eq!(nanos_sum, batch_nanos);
        assert_eq!(display_cents(nanos_sum), 5);
        assert_eq!(cost_cents("claude-opus-5", batch, None), Some(5));
    }

    proptest::proptest! {
        #[test]
        fn pbt_split_event_cost_matches_one_batch(
            tokens in 1u64..8_000u64,
            parts in 1u64..64u64,
        ) {
            let batch = TokenUsage {
                input: tokens,
                ..TokenUsage::default()
            };
            let batch_nanos = cost_nanos("claude-opus-5", batch, None).expect("priced");
            let base = tokens / parts;
            let remainder = tokens % parts;
            let mut split_nanos = 0_u64;
            for index in 0..parts {
                let input = base + u64::from(index < remainder);
                split_nanos = split_nanos.saturating_add(
                    cost_nanos(
                        "claude-opus-5",
                        TokenUsage {
                            input,
                            ..TokenUsage::default()
                        },
                        None,
                    )
                    .expect("priced"),
                );
            }
            proptest::prop_assert_eq!(split_nanos, batch_nanos);
            proptest::prop_assert_eq!(display_cents(split_nanos), display_cents(batch_nanos));
        }
    }

    #[test]
    fn component_compact_token_counts_use_decimal_si_suffixes() {
        assert_eq!(format_compact_token_count(0), "0");
        assert_eq!(format_compact_token_count(999), "999");
        assert_eq!(format_compact_token_count(1_500), "1.5K");
        assert_eq!(format_compact_token_count(2_500_000), "2.5M");
        assert_eq!(format_compact_token_count(3_400_000_000), "3.4B");
    }

    #[test]
    fn component_processed_token_totals_are_measurement_not_pricing_class() {
        let usage = TokenUsage {
            input: 10,
            cached_input: 2,
            cache_read: 3,
            cache_write_5m: 4,
            cache_write_1h: 5,
            output: 7,
            long_context_input: 10,
            long_context_cached_input: 2,
            long_context_output: 7,
            long_context_cache_read: 3,
            long_context_cache_write_5m: 4,
            long_context_cache_write_1h: 5,
        };
        assert_eq!(usage.processed_input_tokens(), 24);
        assert_eq!(usage.processed_output_tokens(), 7);
        let priced = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            long_context_input: 1_000_000,
            long_context_output: 1_000_000,
            ..TokenUsage::default()
        };
        let classified = cost_cents("gpt-5.4", priced, None).expect("priced");
        let measurement_only = cost_cents(
            "gpt-5.4",
            TokenUsage {
                long_context_input: 0,
                long_context_output: 0,
                ..priced
            },
            None,
        )
        .expect("base");
        assert!(
            classified > measurement_only,
            "long-context copies still apply the pricing premium"
        );
    }

    proptest::proptest! {
        #[test]
        fn pbt_processed_tokens_ignore_long_context_copies(
            input in 0u64..50_000u64,
            cached in 0u64..50_000u64,
            output in 0u64..10_000u64,
        ) {
            let usage = TokenUsage {
                input,
                cached_input: cached,
                output,
                long_context_input: input,
                long_context_cached_input: cached,
                long_context_output: output,
                ..TokenUsage::default()
            };
            proptest::prop_assert_eq!(usage.processed_input_tokens(), input + cached);
            proptest::prop_assert_eq!(usage.processed_output_tokens(), output);
        }
    }

    #[test]
    fn component_opus_standard_request_matches_published_rates() {
        let usage = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(cost_cents("claude-opus-5", usage, None), Some(3_000));
        assert_eq!(cost_cents("claude-fable-5", usage, None), Some(6_000));
        assert_eq!(cost_cents("claude-fable-5-1", usage, None), Some(6_000));
        assert_eq!(cost_cents("claude-mythos-5-1", usage, None), Some(6_000));
        assert_eq!(cost_cents("claude-opus-5-fast", usage, None), Some(6_000));
        assert_eq!(
            cost_cents("claude-opus-5-20260120-fast", usage, None),
            Some(6_000)
        );
        assert_eq!(
            cost_cents("claude-opus-4-6-fast", usage, None),
            Some(18_000)
        );
        assert_eq!(cost_cents("claude-opus-4-7", usage, None), Some(3_000));
        assert_eq!(cost_cents("claude-sonnet-5", usage, None), Some(1_200));
        assert_eq!(
            cost_cents("claude-sonnet-5", usage, Some("2026-09-01")),
            Some(1_200)
        );
        assert_eq!(
            cost_cents("claude-sonnet-5-5", usage, Some("2026-09-30")),
            Some(1_200)
        );
        assert_eq!(
            cost_cents("claude-sonnet-5-5-20260928", usage, Some("2026-09-30")),
            Some(1_200)
        );
        let sonnet_cache = TokenUsage {
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            ..TokenUsage::default()
        };
        // Sonnet 5.5 cache hits cost 0.05x input ($0.10); Sonnet 5 keeps 0.1x.
        assert_eq!(
            cost_cents("claude-sonnet-5-5", sonnet_cache, Some("2026-09-30")),
            Some(660)
        );
        assert_eq!(
            cost_cents("claude-sonnet-5-5-20260928", sonnet_cache, None),
            Some(660)
        );
        assert_eq!(cost_cents("claude-sonnet-5", sonnet_cache, None), Some(670));
        assert_eq!(cost_cents("gpt-5.6-sol", usage, None), Some(3_500));
        assert_eq!(
            cost_cents("gpt-5.6-sol", usage, Some("2026-08-20")),
            Some(3_500)
        );
        assert_eq!(
            cost_cents("gpt-5.6-sol", usage, Some("2026-08-21")),
            Some(2_400)
        );
        assert_eq!(cost_cents("gpt-5.6-terra", usage, None), Some(1_750));
        assert_eq!(
            cost_cents("gpt-5.6-terra", usage, Some("2026-08-19")),
            Some(1_400)
        );
        assert_eq!(resolve_codex_model("codex-auto-review"), "gpt-5.4");
        assert!(is_long_context_request("gpt-5.4", 272_001));
        assert!(!is_long_context_request("gpt-5.4", 272_000));
    }

    #[test]
    fn component_haiku_55_prices_both_prompt_tiers_for_every_token_class() {
        let usage = TokenUsage {
            input: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        // $0.10 + $0.01 + $0.125 + $0.20 + $0.50 per MTok.
        assert_eq!(
            cost_nanos("claude-haiku-5-5", usage, Some("2026-10-12")),
            Some(935_000_000)
        );
        assert_eq!(
            cost_nanos("claude-haiku-5-5-20261001", usage, None),
            Some(935_000_000)
        );
        // Over 100,000 prompt tokens: $0.50 + $0.05 + $0.625 + $1.00 + $2.50.
        assert_eq!(
            cost_nanos("claude-haiku-5-5-long-context", usage, None),
            Some(4_675_000_000)
        );
        assert_eq!(
            cost_nanos("claude-haiku-5-5-20261001-long-context", usage, None),
            Some(4_675_000_000)
        );
        assert_eq!(
            claude_pricing_model("claude-haiku-5-5".to_owned(), 100_000),
            "claude-haiku-5-5"
        );
        assert_eq!(
            claude_pricing_model("claude-haiku-5-5".to_owned(), 100_001),
            "claude-haiku-5-5-long-context"
        );
        assert_eq!(
            claude_pricing_model("claude-haiku-5-5-20261001".to_owned(), 100_001),
            "claude-haiku-5-5-20261001-long-context"
        );
        // Other Claude models keep one tier at any prompt length.
        assert_eq!(
            claude_pricing_model("claude-haiku-4-5".to_owned(), 900_000),
            "claude-haiku-4-5"
        );
        assert_eq!(
            claude_pricing_model("claude-opus-5-5".to_owned(), 900_000),
            "claude-opus-5-5"
        );
    }

    #[test]
    fn component_fable_51_cache_hits_use_quarter_of_fable_5_rate() {
        let cache_hits = TokenUsage {
            cache_read: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(cost_cents("claude-fable-5", cache_hits, None), Some(100));
        assert_eq!(cost_cents("claude-mythos-5", cache_hits, None), Some(100));
        assert_eq!(cost_cents("claude-fable-5-1", cache_hits, None), Some(25));
        assert_eq!(cost_cents("claude-mythos-5-1", cache_hits, None), Some(25));
        assert_eq!(
            cost_cents("claude-fable-5-1-20260901", cache_hits, None),
            Some(25)
        );
        let cache_write = TokenUsage {
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(
            cost_cents("claude-fable-5-1", cache_write, None),
            Some(3_250)
        );
        assert_eq!(cost_cents("claude-fable-5", cache_write, None), Some(3_250));
    }

    #[test]
    fn component_fable_52_matches_published_standard_and_fast_rates() {
        let standard = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        let cache_hits = TokenUsage {
            cache_read: 1_000_000,
            ..TokenUsage::default()
        };
        let cache_write = TokenUsage {
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            ..TokenUsage::default()
        };
        // $8 input, $40 output, $0.20 cache read, $10 / $16 cache writes.
        for model in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-fable-5-2-20261109",
        ] {
            assert_eq!(cost_cents(model, standard, None), Some(4_800), "{model}");
            assert_eq!(cost_cents(model, cache_hits, None), Some(20), "{model}");
            assert_eq!(cost_cents(model, cache_write, None), Some(2_600), "{model}");
            assert!(!is_long_context_request(model, 2_000_000), "{model}");
        }
        // Fast mode doubles the base rates and the cache multipliers stack.
        for model in [
            "claude-fable-5-2-fast",
            "claude-mythos-5-2-fast",
            "claude-fable-5-2-20261109-fast",
        ] {
            assert_eq!(cost_cents(model, standard, None), Some(9_600), "{model}");
            assert_eq!(cost_cents(model, cache_hits, None), Some(40), "{model}");
            assert_eq!(cost_cents(model, cache_write, None), Some(5_200), "{model}");
        }
    }

    #[test]
    fn component_opus_56_and_sonnet_56_match_published_rates() {
        let standard = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        let cache_hits = TokenUsage {
            cache_read: 1_000_000,
            ..TokenUsage::default()
        };
        let cache_write = TokenUsage {
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            ..TokenUsage::default()
        };
        // (model, input + output, cache read, 5m + 1h cache writes) in cents.
        for (model, tokens, read, write) in [
            // $4 / $20, cache read $0.20 (0.05x), cache writes $5 / $8.
            ("claude-opus-5-6", 2_400, 20, 1_300),
            ("claude-opus-5.6", 2_400, 20, 1_300),
            ("claude-opus-5-6[1m]", 2_400, 20, 1_300),
            ("claude-opus-5-6-20261215", 2_400, 20, 1_300),
            // Fast mode: $8 / $40, and the cache multipliers stack.
            ("claude-opus-5-6-fast", 4_800, 40, 2_600),
            ("claude-opus-5.6-fast", 4_800, 40, 2_600),
            ("claude-opus-5-6-20261215-fast", 4_800, 40, 2_600),
            // $2 / $10, cache read $0.10 (0.05x), cache writes $2.50 / $4.
            ("claude-sonnet-5-6", 1_200, 10, 650),
            ("claude-sonnet-5-6-20261215", 1_200, 10, 650),
        ] {
            assert_eq!(cost_cents(model, standard, None), Some(tokens), "{model}");
            assert_eq!(cost_cents(model, cache_hits, None), Some(read), "{model}");
            assert_eq!(cost_cents(model, cache_write, None), Some(write), "{model}");
            assert!(!is_long_context_request(model, 2_000_000), "{model}");
        }
        // Opus 5 and Sonnet 5 keep their own rates.
        assert_eq!(cost_cents("claude-opus-5", standard, None), Some(3_000));
        assert_eq!(cost_cents("claude-opus-5", cache_hits, None), Some(50));
        assert_eq!(cost_cents("claude-sonnet-5", cache_hits, None), Some(20));
    }

    #[test]
    fn component_dated_model_id_never_matches_a_key_that_splits_its_number() {
        let standard = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        let cache_hits = TokenUsage {
            cache_read: 1_000_000,
            ..TokenUsage::default()
        };
        // The date starts with `2`, but `5-2026…` is Fable 5, not Fable 5.2.
        for model in [
            "claude-fable-5-20260601",
            "claude-mythos-5-20260601",
            "claude-fable-5-20260601-fast",
        ] {
            assert_eq!(cost_cents(model, standard, None), Some(6_000), "{model}");
            assert_eq!(cost_cents(model, cache_hits, None), Some(100), "{model}");
        }
        assert_eq!(
            cost_cents("claude-opus-4-20250514", standard, None),
            Some(9_000)
        );
        assert_eq!(cost_cents("claude-opus-4-10", standard, None), Some(9_000));
        assert_eq!(cost_cents("gpt-5-2025-08-07", standard, None), Some(1_125));
    }

    #[test]
    fn component_gpt61_terra_and_bare_gpt56_follow_published_rates() {
        let standard = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        let cached = TokenUsage {
            cached_input: 1_000_000,
            ..TokenUsage::default()
        };
        let long = TokenUsage {
            long_context_input: standard.input,
            long_context_output: standard.output,
            ..standard
        };
        // $1 input, $0.05 cached, $5 output; 2x / 1.5x above 272K.
        assert_eq!(cost_cents("gpt-6.1-terra", standard, None), Some(600));
        assert_eq!(cost_cents("gpt-6.1-terra", cached, None), Some(5));
        assert_eq!(cost_cents("gpt-6.1-terra", long, None), Some(950));
        assert!(is_long_context_request("gpt-6.1-terra", 272_001));
        assert!(!is_long_context_request("gpt-6.1-terra", 272_000));

        // The bare family ID follows the same 2026-08-21 revision as `-sol`.
        assert_eq!(
            cost_cents("gpt-5.6", standard, Some("2026-08-20")),
            Some(3_500)
        );
        assert_eq!(
            cost_cents("gpt-5.6", standard, Some("2026-08-21")),
            Some(2_400)
        );
        assert_eq!(cost_cents("gpt-5.6", cached, Some("2026-08-21")), Some(40));
        assert_eq!(cost_cents("gpt-5.6", standard, None), Some(3_500));
    }

    #[test]
    fn component_gpt62_astra_and_sol_follow_published_rates() {
        let standard = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        let cached = TokenUsage {
            cached_input: 1_000_000,
            ..TokenUsage::default()
        };
        let long = TokenUsage {
            long_context_input: standard.input,
            long_context_output: standard.output,
            ..standard
        };
        let long_cached = TokenUsage {
            long_context_cached_input: cached.cached_input,
            ..cached
        };

        // Astra: $8 input, $0.40 cached, $40 output; above 272K $16 / $0.80 / $60.
        assert_eq!(cost_cents("gpt-6.2-astra", standard, None), Some(4_800));
        assert_eq!(
            cost_cents("gpt-6.2-astra-20261117", standard, None),
            Some(4_800)
        );
        assert_eq!(cost_cents("gpt-6.2-astra", cached, None), Some(40));
        assert_eq!(cost_cents("gpt-6.2-astra", long, None), Some(7_600));
        assert_eq!(cost_cents("gpt-6.2-astra", long_cached, None), Some(80));
        assert!(is_long_context_request("gpt-6.2-astra", 272_001));
        assert!(!is_long_context_request("gpt-6.2-astra", 272_000));

        // Sol keeps the GPT-6.1 Sol rates: $2 / $0.10 / $10; above 272K $4 / $0.20 / $15.
        assert_eq!(cost_cents("gpt-6.2-sol", standard, None), Some(1_200));
        assert_eq!(
            cost_cents("gpt-6.2-sol-20261117", standard, None),
            Some(1_200)
        );
        assert_eq!(cost_cents("gpt-6.2-sol", cached, None), Some(10));
        assert_eq!(cost_cents("gpt-6.2-sol", long, None), Some(1_900));
        assert_eq!(cost_cents("gpt-6.2-sol", long_cached, None), Some(20));
        assert!(is_long_context_request("gpt-6.2-sol", 272_001));
        assert!(!is_long_context_request("gpt-6.2-sol", 272_000));

        // The new keys leave the GPT-6 rows alone: Astra $10 / $1, Sol $0.20 cached.
        assert_eq!(cost_cents("gpt-6-astra", standard, None), Some(6_000));
        assert_eq!(cost_cents("gpt-6-astra", cached, None), Some(100));
        assert_eq!(cost_cents("gpt-6-sol", cached, None), Some(20));
        assert_eq!(cost_cents("gpt-6.1-sol", standard, None), Some(1_200));
    }

    #[test]
    fn component_gpt63_astra_follows_published_rates() {
        let standard = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        let cached = TokenUsage {
            cached_input: 1_000_000,
            ..TokenUsage::default()
        };
        let long = TokenUsage {
            long_context_input: standard.input,
            long_context_output: standard.output,
            ..standard
        };
        let long_cached = TokenUsage {
            long_context_cached_input: cached.cached_input,
            ..cached
        };

        // Astra keeps the GPT-6.2 Astra rates: $8 / $0.40 / $40; above 272K $16 / $0.80 / $60.
        assert_eq!(cost_cents("gpt-6.3-astra", standard, None), Some(4_800));
        assert_eq!(
            cost_cents("gpt-6.3-astra-20261212", standard, None),
            Some(4_800)
        );
        assert_eq!(cost_cents("gpt-6.3-astra", cached, None), Some(40));
        assert_eq!(cost_cents("gpt-6.3-astra", long, None), Some(7_600));
        assert_eq!(cost_cents("gpt-6.3-astra", long_cached, None), Some(80));
        assert!(is_long_context_request("gpt-6.3-astra", 272_001));
        assert!(!is_long_context_request("gpt-6.3-astra", 272_000));

        // The new key leaves the earlier Astra rows alone.
        assert_eq!(cost_cents("gpt-6.2-astra", standard, None), Some(4_800));
        assert_eq!(cost_cents("gpt-6-astra", standard, None), Some(6_000));
        assert_eq!(cost_cents("gpt-6-astra", cached, None), Some(100));
    }

    #[test]
    fn component_pricing_revision_is_bumped_whenever_a_rate_changes() {
        // FNV-1a over every key's rates on both sides of each dated revision.
        // A new revision date must be added to `days`.
        let days = ["2026-07-29", "2026-07-30", "2026-08-20", "2026-08-21"];
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        let mut mix = |bytes: &[u8]| {
            for byte in bytes {
                hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        for entry in pricing_table() {
            for day in days {
                let pricing = resolve_pricing(entry.key, Some(day)).expect("table key resolves");
                mix(pricing.key.as_bytes());
                for rate in [
                    pricing.input,
                    pricing.output,
                    pricing.cached_input,
                    pricing.cache_read,
                    pricing.cache_write_5m,
                    pricing.cache_write_1h,
                    pricing.long_context_input_multiplier.unwrap_or(1.0),
                    pricing.long_context_output_multiplier.unwrap_or(1.0),
                ] {
                    mix(&rate.to_bits().to_le_bytes());
                }
                mix(&pricing.long_context_threshold.unwrap_or(0).to_le_bytes());
            }
        }
        assert_eq!(
            (PRICING_REVISION, hash),
            (4, 0xf91d_5900_e645_f340_u64),
            "price table changed: bump PRICING_REVISION (rebuilds persisted totals), then this pin"
        );
    }

    #[test]
    fn component_unknown_model_has_no_api_equivalent_cost() {
        assert_eq!(
            cost_cents("mystery-model", TokenUsage::default(), None),
            None
        );
    }

    #[test]
    fn component_gpt6_astra_matches_published_standard_and_long_context_rates() {
        let usage = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(cost_cents("gpt-6-astra", usage, None), Some(6_000));
        assert_eq!(cost_cents("gpt-6-astra-20260904", usage, None), Some(6_000));
        let cached = TokenUsage {
            cached_input: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(cost_cents("gpt-6-astra", cached, None), Some(100));
        let long = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            long_context_input: 1_000_000,
            long_context_output: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(cost_cents("gpt-6-astra", long, None), Some(9_500));
        assert!(is_long_context_request("gpt-6-astra", 272_001));
        assert!(!is_long_context_request("gpt-6-astra", 272_000));
    }

    #[test]
    fn component_expired_limit_window_reads_as_unused() {
        let window = LimitWindow {
            used_tenths: 280,
            resets_at_ms: 1_000,
            window_minutes: 300,
        };
        assert_eq!(window.effective(999).used_tenths, 280);
        assert_eq!(window.effective(1_000).used_tenths, 0);
    }

    #[test]
    fn component_fable_label_does_not_fabricate_zero_after_reset() {
        let window = LimitWindow {
            used_tenths: 410,
            resets_at_ms: 1_000,
            window_minutes: 10_080,
        };
        assert_eq!(format_fable_limit_label(window, 999), "Fable: 41%");
        assert_eq!(format_fable_limit_label(window, 1_000), "Fable: —");
        let unknown = LimitWindow {
            used_tenths: 410,
            resets_at_ms: 0,
            window_minutes: 10_080,
        };
        assert_eq!(format_fable_limit_label(unknown, 1), "Fable: —");
        assert!(!format_fable_limit_label(window, 1_000).contains("0%"));
        assert!(!format_fable_limit_label(unknown, 1).contains("0%"));
        assert_eq!(format_limit_label("5h", Some(window), 999), "5h: 41%");
        assert_eq!(format_limit_label("5h", Some(window), 1_000), "5h: —");
        assert_eq!(format_limit_label("7d", Some(unknown), 1), "7d: —");
        assert_eq!(format_limit_label("5h", None, 1), "5h: —");
        assert_ne!(format_limit_label("5h", Some(window), 1_000), "5h: 0%");
        assert_ne!(format_limit_label("7d", Some(window), 1_000), "7d: 0%");
        assert_eq!(
            format_limit_label("Fable", Some(window), 1_000),
            format_fable_limit_label(window, 1_000)
        );
    }

    #[test]
    fn component_banked_reset_label_hides_absent_and_zero() {
        assert_eq!(format_banked_reset_label(None), None);
        assert_eq!(format_banked_reset_label(Some(0)), None);
        assert_eq!(
            format_banked_reset_label(Some(2)).as_deref(),
            Some("Banked Reset: 2")
        );
    }

    #[test]
    fn component_rfc3339_offsets_are_utc_instants_not_wall_clock() {
        let z = parse_rfc3339_ms("2026-08-16T01:02:03Z").expect("Z");
        let plus = parse_rfc3339_ms("2026-08-16T10:02:03+09:00").expect("+09");
        let minus = parse_rfc3339_ms("2026-08-15T17:02:03-08:00").expect("-08");
        let compact = parse_rfc3339_ms("2026-08-16T10:02:03+0900").expect("compact");
        assert_eq!(z, plus);
        assert_eq!(z, minus);
        assert_eq!(z, compact);
        // Fail-first: the old parser treated +09:00 civil digits as UTC.
        assert_ne!(
            plus,
            parse_rfc3339_ms("2026-08-16T10:02:03Z").expect("wall Z")
        );
        assert!(parse_rfc3339_ms("2026-08-16T01:02:03").is_none());
        assert!(parse_rfc3339_ms("not-a-timestamp-at-all!!").is_none());
        assert!(parse_rfc3339_ms("2026-08-16 01:02:03Z").is_none());
    }

    #[test]
    fn component_gpt61_sol_and_existing_models_match_published_rates() {
        let standard = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(cost_cents("gpt-6.1-sol", standard, None), Some(1_200));
        assert_eq!(
            cost_cents("gpt-6.1-sol-20260930", standard, None),
            Some(1_200)
        );
        assert_eq!(cost_cents("gpt-6-sol", standard, None), Some(1_200));
        assert_eq!(cost_cents("gpt-6-luna", standard, None), Some(60));
        assert_eq!(cost_cents("claude-opus-5-5", standard, None), Some(2_400));
        assert_eq!(
            cost_cents("claude-opus-5-5-fast", standard, None),
            Some(4_800)
        );

        let cached = TokenUsage {
            cached_input: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(cost_cents("gpt-6.1-sol", cached, None), Some(10));
        assert_eq!(cost_cents("gpt-6-sol", cached, None), Some(20));

        let long = TokenUsage {
            long_context_input: standard.input,
            long_context_output: standard.output,
            ..standard
        };
        assert_eq!(cost_cents("gpt-6.1-sol", long, None), Some(1_900));
        assert!(!is_long_context_request("gpt-6.1-sol", 272_000));
        assert!(is_long_context_request("gpt-6.1-sol", 272_001));
    }

    #[test]
    fn component_rfc3339_preserves_milliseconds_like_date_parse() {
        let whole = parse_rfc3339_ms("2026-08-16T01:02:03Z").expect("whole second");
        assert_eq!(
            parse_rfc3339_ms("2026-08-16T01:02:03.2Z"),
            Some(whole + 200)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-08-16T01:02:03.25Z"),
            Some(whole + 250)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-08-16T01:02:03.2509Z"),
            Some(whole + 250)
        );
        assert!(parse_rfc3339_ms("2026-08-16T01:02:03.Z").is_none());
    }

    #[test]
    fn component_rfc3339_month_boundary_keeps_utc_then_local_bucket() {
        let utc = parse_rfc3339_ms("2026-08-31T23:30:00+09:00").expect("boundary");
        assert_eq!(local_ymd(utc, -540), (2026, 8, 31));
        assert_eq!(local_ymd(utc, 0), (2026, 8, 31));
        let usage = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(
            cost_cents("claude-sonnet-5", usage, Some(&ymd_iso(2026, 8, 31))),
            Some(1_200)
        );
        assert_eq!(
            cost_cents("claude-sonnet-5", usage, Some(&ymd_iso(2026, 9, 1))),
            Some(1_200)
        );
    }

    #[test]
    fn component_windows_tz_bias_uses_standard_or_daylight_addend() {
        // US Pacific: Bias=480, StandardBias=0, DaylightBias=-60
        assert_eq!(windows_tz_bias_minutes(480, 0, -60, 1), 480);
        assert_eq!(windows_tz_bias_minutes(480, 0, -60, 2), 420);
        assert_eq!(windows_tz_bias_minutes(480, 0, -60, 0), 480);
    }

    #[test]
    fn component_ambiguous_and_nonexistent_local_without_offset_are_rejected() {
        assert!(parse_rfc3339_ms("2026-11-01T01:30:00").is_none());
        assert!(parse_rfc3339_ms("2026-03-08T02:30:00").is_none());
    }

    #[test]
    fn component_civil_dates_cover_epoch_leap_and_timezone_bias() {
        assert_eq!(days_to_ymd(0), (1970, 1, 1));
        assert_eq!(days_to_ymd(19_782), (2024, 2, 29));
        assert_eq!(local_ymd(0, -540), (1970, 1, 1));
        assert_eq!(local_ymd(0, 0), (1970, 1, 1));
        assert_eq!(ymd_key(2026, 8, 16), 20_260_816);
    }

    #[test]
    fn component_claude_plan_labels_use_renamed_plan_names() {
        // support.claude.com: "The Max 20x plan is now called the Ultra plan";
        // the $100 Max 5x tier is plain Max. Tier IDs kept their old names.
        assert_eq!(format_plan_label("default_claude_max_20x"), "Ultra");
        assert_eq!(format_plan_label("default_claude_max_5x"), "Max");
        assert_eq!(format_plan_label("max"), "Max");
        assert_eq!(format_plan_label("ultra"), "Ultra");
        assert_eq!(format_plan_label("pro"), "Pro");
        assert_eq!(format_plan_label("team"), "Team");
        assert_eq!(format_plan_label("enterprise"), "Enterprise");
        assert_eq!(format_plan_label("future_tier"), "future_tier");
        assert_ne!(format_plan_label("default_claude_max_20x"), "Max 20x");
        assert_ne!(format_plan_label("default_claude_max_5x"), "Max 5x");
    }

    #[test]
    fn component_chatgpt_plan_ids_match_codex_status_labels() {
        // openai/codex codex-rs/tui/src/subscription.rs, SubscriptionDisplay::Status.
        for (slug, label) in [
            ("free", "ChatGPT Free"),
            ("go", "ChatGPT Go"),
            ("plus", "ChatGPT Plus"),
            ("pro", "ChatGPT Pro 200"),
            ("prolite", "ChatGPT Pro 100"),
            ("promax", "ChatGPT Pro 500"),
            ("team", "ChatGPT Business"),
            ("self_serve_business_usage_based", "ChatGPT Business"),
            ("self_serve_business_prolite", "ChatGPT Business Premium"),
            ("business", "ChatGPT Enterprise"),
            ("enterprise", "ChatGPT Enterprise"),
            ("hc", "ChatGPT Enterprise"),
            ("ent26", "ChatGPT Enterprise"),
            ("enterprise_cbp_usage_based", "ChatGPT Enterprise"),
            (
                "enterprise_cbp_automation",
                "ChatGPT Enterprise (Automation)",
            ),
            ("edu", "ChatGPT Edu"),
            ("education", "ChatGPT Edu"),
            ("edu_plus", "ChatGPT Edu Plus"),
            ("edu_pro", "ChatGPT Edu Pro"),
            ("sci", "ChatGPT Academic Researchers"),
            ("sci_plus", "ChatGPT Academic Researchers Plus"),
        ] {
            assert_eq!(format_chatgpt_plan_label(slug), label, "{slug}");
        }
        assert_eq!(format_chatgpt_plan_label(" ProMax "), "ChatGPT Pro 500");
        assert_eq!(format_chatgpt_plan_label("chatgpt-pro"), "ChatGPT Pro 200");
        assert_eq!(format_chatgpt_plan_label("future_tier"), "future_tier");
        assert_eq!(format_chatgpt_plan_label("not a plan!!"), "");
        assert_ne!(format_chatgpt_plan_label("promax"), "promax");
        assert_ne!(format_chatgpt_plan_label("pro"), "Pro 20x");
    }

    #[test]
    fn component_longest_chatgpt_plan_label_is_stored_whole() {
        let mut usage = ProviderUsage::default();
        usage.set_chatgpt_plan("sci_plus");
        assert_eq!(
            usage.plan_label().as_deref(),
            Some("ChatGPT Academic Researchers Plus")
        );
        usage.set_chatgpt_plan("promax");
        assert_eq!(usage.plan_label().as_deref(), Some("ChatGPT Pro 500"));
    }

    #[test]
    fn component_usage_heading_does_not_stack_codex_on_chatgpt() {
        assert_eq!(
            format_usage_heading("Codex", Some("ChatGPT Pro 500")),
            "ChatGPT Pro 500"
        );
        assert_eq!(
            format_usage_heading("Codex", Some("ChatGPT Plus")),
            "ChatGPT Plus"
        );
        assert_eq!(
            format_usage_heading("Codex", Some("ChatGPT Go")),
            "ChatGPT Go"
        );
        assert_eq!(
            format_usage_heading("Codex", Some("ChatGPT Business")),
            "ChatGPT Business"
        );
        assert_eq!(
            format_usage_heading("Codex", Some("future_tier")),
            "Codex future_tier"
        );
        assert_eq!(format_usage_heading("Codex", None), "Codex");
        assert_eq!(format_usage_heading("Codex", Some("")), "Codex");
        assert_ne!(
            format_usage_heading("Codex", Some("ChatGPT Pro 500")),
            "Codex ChatGPT Pro 500"
        );
        assert_eq!(
            format_usage_heading("Claude", Some("Ultra")),
            "Claude Ultra"
        );
        assert_eq!(format_usage_heading("Claude", None), "Claude");
    }

    #[test]
    fn component_month_activity_requires_this_month_cost() {
        assert!(!ProviderUsage::default().has_month_activity());
        assert!(ProviderUsage {
            month_cents: 1,
            ..ProviderUsage::default()
        }
        .has_month_activity());
        assert!(ProviderUsage {
            today_cents: 1,
            ..ProviderUsage::default()
        }
        .has_month_activity());
        assert!(!ProviderUsage {
            primary: Some(LimitWindow {
                used_tenths: 250,
                resets_at_ms: 0,
                window_minutes: 300,
            }),
            ..ProviderUsage::default()
        }
        .has_month_activity());
    }

    #[test]
    fn component_provider_card_shows_only_when_in_use() {
        const NOW: u64 = 1_786_865_940_000;
        assert!(!ProviderUsage::default().is_in_use(NOW));

        // #112: a signed-in plan alone is not use. A Claude-only user with a
        // ChatGPT login must not get a ChatGPT card.
        let mut plan = ProviderUsage::default();
        plan.set_chatgpt_plan("pro");
        assert!(!plan.is_in_use(NOW));
        assert_eq!(plan.plan_label().as_deref(), Some("ChatGPT Pro 200"));
        assert_ne!(plan.plan_label().as_deref(), Some("Pro 20x"));
        let mut api = ProviderUsage::default();
        api.set_api_access();
        assert!(!api.is_in_use(NOW));

        let month = ProviderUsage {
            month_cents: 1,
            ..plan
        };
        assert!(month.is_in_use(NOW));

        let live = ProviderUsage {
            primary: Some(LimitWindow {
                used_tenths: 30,
                resets_at_ms: NOW + 1,
                window_minutes: 300,
            }),
            ..ProviderUsage::default()
        };
        assert!(live.is_in_use(NOW));
        assert!(!live.has_month_activity());

        let weekly = ProviderUsage {
            secondary: Some(LimitWindow {
                used_tenths: 200,
                resets_at_ms: NOW + 1,
                window_minutes: 10_080,
            }),
            ..ProviderUsage::default()
        };
        assert!(weekly.is_in_use(NOW));

        let fable = ProviderUsage {
            fable: Some(LimitWindow {
                used_tenths: 1,
                resets_at_ms: NOW + 1,
                window_minutes: 10_080,
            }),
            ..ProviderUsage::default()
        };
        assert!(fable.is_in_use(NOW));

        // A live window at 0% means signed in but unused in that window.
        let idle = ProviderUsage {
            primary: Some(LimitWindow {
                used_tenths: 0,
                resets_at_ms: NOW + 1,
                window_minutes: 300,
            }),
            secondary: Some(LimitWindow {
                used_tenths: 0,
                resets_at_ms: NOW + 1,
                window_minutes: 10_080,
            }),
            ..plan
        };
        assert!(!idle.is_in_use(NOW));

        let expired = ProviderUsage {
            primary: Some(LimitWindow {
                used_tenths: 30,
                resets_at_ms: NOW,
                window_minutes: 300,
            }),
            ..ProviderUsage::default()
        };
        assert!(!expired.is_in_use(NOW));

        let unknown = ProviderUsage {
            primary: Some(LimitWindow {
                used_tenths: 30,
                resets_at_ms: 0,
                window_minutes: 300,
            }),
            ..ProviderUsage::default()
        };
        assert!(!unknown.is_in_use(NOW));

        let mut garbage = ProviderUsage::default();
        garbage.set_chatgpt_plan("not a plan!!");
        assert!(!garbage.is_in_use(NOW));
        assert_eq!(garbage.plan_len, 0);
    }

    #[test]
    fn component_api_access_headings_name_the_api() {
        let mut usage = ProviderUsage::default();
        usage.set_api_access();
        let plan = usage.plan_label();
        assert_eq!(plan.as_deref(), Some("API"));
        assert_eq!(
            format_usage_heading("Claude", plan.as_deref()),
            "Claude API"
        );
        assert_eq!(format_usage_heading("Codex", plan.as_deref()), "OpenAI API");
        assert_ne!(format_usage_heading("Codex", plan.as_deref()), "Codex API");
        // Subscription headings are unchanged.
        assert_eq!(
            format_usage_heading("Claude", Some("Ultra")),
            "Claude Ultra"
        );
        assert_eq!(
            format_usage_heading("Codex", Some("ChatGPT Pro 200")),
            "ChatGPT Pro 200"
        );
        assert_eq!(
            format_usage_heading("Codex", Some("future")),
            "Codex future"
        );
        assert_eq!(format_usage_heading("Codex", None), "Codex");
    }

    #[test]
    fn component_long_context_cache_classes_price_like_otak_usage() {
        // otak-usage: each cache class pays its own rate times the input
        // premium. The subset fields never add measured tokens.
        let usage = TokenUsage {
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            long_context_cache_read: 1_000_000,
            long_context_cache_write_5m: 1_000_000,
            long_context_cache_write_1h: 1_000_000,
            ..TokenUsage::default()
        };
        // gpt-6-luna: cache read $0.01, write 5m $0.125, write 1h $0.2 per
        // MTok, long-context input multiplier 2.0.
        assert_eq!(cost_nanos("gpt-6-luna", usage, None), Some(670_000_000));
        assert_eq!(usage.processed_input_tokens(), 3_000_000);
        let short = TokenUsage {
            long_context_cache_read: 0,
            long_context_cache_write_5m: 0,
            long_context_cache_write_1h: 0,
            ..usage
        };
        assert_eq!(cost_nanos("gpt-6-luna", short, None), Some(335_000_000));
    }

    #[test]
    fn component_haiku_snapshot_subsets_match_local_long_context_sku() {
        let measured = TokenUsage {
            input: 50_000,
            cache_read: 60_000,
            cache_write_5m: 10_000,
            cache_write_1h: 2_000,
            output: 5_000,
            ..TokenUsage::default()
        };
        let classified = TokenUsage {
            long_context_input: measured.input,
            long_context_cache_read: measured.cache_read,
            long_context_cache_write_5m: measured.cache_write_5m,
            long_context_cache_write_1h: measured.cache_write_1h,
            long_context_output: measured.output,
            ..measured
        };
        let local = cost_nanos("claude-haiku-5-5-long-context", measured, None).expect("sku");
        let snapshot = cost_nanos("claude-haiku-5-5", classified, None).expect("subsets");
        assert_eq!(local, snapshot);
        assert_eq!(local, 48_750_000);
        assert!(local > cost_nanos("claude-haiku-5-5", measured, None).expect("base"));
    }
}
