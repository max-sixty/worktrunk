//! Statusline output for hosts that render in the background (Claude Code's
//! statusline, a `tmux` status bar).
//!
//! Outputs a single-line status for the current worktree:
//! `branch  status  @±  ^↕  ^…±  Remote⇅  CI  URL`
//!
//! This command reuses the data collection infrastructure from `wt list`,
//! avoiding duplication of git operations.
//!
//! Which worktree gets described has one resolution point, in [`run`]:
//! `--format=claude-code` takes the directory Claude Code names on stdin,
//! since that's the session's directory rather than wt's; every other caller
//! (and claude-code mode with no stdin) gets [`Repository::current_worktree`].
//! That accessor resolves against the repository's discovery path, so `-C`
//! selects the worktree — `std::env::current_dir()` would not, because `-C`
//! sets the discovery path without chdir'ing the process.

use std::collections::HashMap;
use std::env;
use std::io::{self, IsTerminal, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use worktrunk::git::{Repository, WorkingTree, WorktreeId};
use worktrunk::styling::{
    ColorChoice, fix_dim_after_color_reset, println, terminal_width_for_statusline,
    truncate_visible,
};

use super::list::{self, CollectOptions, StatuslineSegment, json_output};
use crate::cli::StatuslineFormat;
use crate::output::print_json;

/// Claude Code context parsed from stdin JSON
struct ClaudeCodeContext {
    /// Working directory from `.workspace.current_dir`
    current_dir: String,
    /// Model name from `.model.display_name`
    model_name: Option<String>,
    /// Context window usage percentage from `.context_window.used_percentage`
    context_used_percentage: Option<f64>,
    /// Rate-limit window readings from `.rate_limits.{five_hour,seven_day}`.
    /// Empty when absent (non-subscribers, or before the first API response).
    rate_limits: Vec<RateLimitReading>,
}

/// A single rate-limit window reading parsed from Claude Code's JSON.
#[derive(Clone, Debug)]
struct RateLimitReading {
    /// Window key in Claude Code's JSON: `five_hour` or `seven_day`.
    name: &'static str,
    /// 0–100 from `.rate_limits.<window>.used_percentage`.
    used_percentage: f64,
    /// Unix epoch seconds from `.rate_limits.<window>.resets_at`.
    resets_at: i64,
    /// Window length in seconds (5h or 7d).
    window_secs: i64,
    /// Prior parameters for this window.
    priors: &'static WindowPriors,
}

impl ClaudeCodeContext {
    /// Parse Claude Code context from a JSON string.
    /// Returns None if not valid JSON or missing required fields.
    fn parse(input: &str) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(input).ok()?;

        // current_dir is required - if missing, treat as invalid JSON
        let current_dir = v
            .pointer("/workspace/current_dir")
            .and_then(|v| v.as_str())?
            .to_string();

        let model_name = v
            .pointer("/model/display_name")
            .and_then(|v| v.as_str())
            .map(String::from);

        let context_used_percentage = v
            .pointer("/context_window/used_percentage")
            .and_then(|v| v.as_f64());

        let rate_limits = parse_rate_limits(&v);

        Some(Self {
            current_dir,
            model_name,
            context_used_percentage,
            rate_limits,
        })
    }

    /// Try to read and parse Claude Code context from stdin.
    /// Returns None if stdin is a terminal or not valid JSON.
    fn from_stdin() -> Option<Self> {
        if io::stdin().is_terminal() {
            return None;
        }

        let mut input = String::new();
        io::stdin().read_to_string(&mut input).ok()?;
        Self::parse(&input)
    }
}

/// Format a directory path in fish-style (abbreviated parent directories).
///
/// Examples:
/// - `/home/user/workspace/project` -> `~/w/project`
/// - `/home/user` -> `~`
/// - `/tmp/test` -> `/t/test`
/// - `/srv/repo/.claude/worktrees/fix` -> `/s/r/.c/w/fix`
fn format_directory_fish_style(path: &Path) -> String {
    // Replace home directory prefix with ~
    let (suffix, tilde_prefix) = worktrunk::path::home_dir()
        .and_then(|home| path.strip_prefix(&home).ok().map(|s| (s, true)))
        .unwrap_or((path, false));

    // Collect normal components (skip RootDir, CurDir, etc.)
    let components: Vec<_> = suffix
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect();

    // Build result: ~/a/b/last or /a/b/last
    let abbreviated = components
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if i == components.len() - 1 {
                s.to_string() // Keep last component full
            } else {
                // Like fish's `prompt_pwd`, a hidden directory keeps its dot
                // plus one character; the dot alone reads as `./`.
                let keep = if s.starts_with('.') { 2 } else { 1 };
                s.chars().take(keep).collect()
            }
        })
        .collect::<Vec<_>>();

    match (tilde_prefix, abbreviated.is_empty()) {
        (true, true) => "~".to_string(),
        (true, false) => format!("~/{}", abbreviated.join("/")),
        (false, _) if path.is_absolute() => format!("/{}", abbreviated.join("/")),
        (false, _) => abbreviated.join("/"),
    }
}

/// Priority for directory segment (Claude Code only).
/// Highest priority - directory context is essential.
const PRIORITY_DIRECTORY: u8 = 0;

/// Priority for model name segment (Claude Code only).
/// Same as Branch - model identity is important.
const PRIORITY_MODEL: u8 = 1;

/// Priority for context gauge segment (Claude Code only).
/// Lower priority than model (higher number = dropped first when truncating).
const PRIORITY_CONTEXT: u8 = 2;

/// Priority for the rate-limit segment (Claude Code only).
/// Lower priority than context — drops first when the line is tight.
const PRIORITY_RATE_LIMITS: u8 = 3;

// ---------------------------------------------------------------------------
// Rate-limit pace prediction
//
// Claude Code exposes two rolling rate-limit windows (5-hour and weekly) with
// `used_percentage` and `resets_at`. We want to surface a one-line statusline
// warning when the user is likely to actually hit the cap — *not* whenever
// they're momentarily ahead of pace, which is normal early-window noise.
//
// ## The question
//
// Given fraction-of-limit-used `u` and fraction-of-window-elapsed `t`, what
// is the probability that final usage `C(1) ≥ 1`?
//
// The naive answer is the linear projection `u/t`: alarm when `u > t`. That
// triggers wildly early in a window — 5% used at 3% elapsed projects to
// 167%, but you've barely sampled anything. The fix isn't a different
// estimator; it's wrapping uncertainty around the projection so a thin slice
// of data carries less weight than a fat one.
//
// ## The model
//
// Cumulative consumption as Brownian-with-drift:
//
//     C(t) = λ·t + σ·W(t)
//
// `λ` is the user's long-run rate (λ=1 ⇒ "they'll exactly fill the window"),
// `σ` is within-window burstiness, `W(t)` is standard Brownian motion.
//
// `λ` is unknown. Prior: `λ ~ N(m0, s0²)`. With `m0 ≈ 0.8` the prior says
// "most windows finish under the cap" — that's what suppresses the
// hair-trigger on early data.
//
// Observing `C(t) = u` updates the posterior on `λ` by Bayes (Gaussian on
// Gaussian = precision-weighted blend of prior and the observed rate `u/t`).
// The predictive distribution for `C(1)` is itself Gaussian, and the answer
// is its upper tail at 1.0.
//
// ## σ for the week
//
// If consumption were a sum of independent bursts, `σ_7d` would be
// `σ_5h / √(168/5) ≈ σ_5h / 6` by CLT. It isn't — busy days cluster, busy
// weeks cluster — so `σ_7d` is only modestly below `σ_5h`. The values below
// are calibrated by feel; with real `(u, t, resets_at)` traces logged, fit
// them from data and delete this paragraph.
//
// ## Two questions, two axes
//
// `P(over)` above answers *whether* — it gates the segment's appearance. It
// saturates near 1, so it can't also grade *how bad*: a near-certain cross in
// the last hour and one halfway through the week both read ≈1. Severity is a
// second axis, [`expected_lockout`], which keeps discriminating after
// `P(over)` has flat-lined; the segment's colour depth comes from it. The two
// coincide only at the show boundary (`P(over) ≈ 0.5` ⇔ a cross right at the
// reset ⇔ ~0 lockout) and diverge above it.
// ---------------------------------------------------------------------------

/// Prior parameters for one rate-limit window's pace prediction.
#[derive(Debug)]
struct WindowPriors {
    /// Within-window volatility — residual scatter of `C(t)` around `λ·t`.
    sigma: f64,
    /// Prior mean rate. `m0 < 1` ⇒ we expect most windows to finish under.
    m0: f64,
    /// Prior std on rate. Bigger = weaker prior = data takes over sooner.
    s0: f64,
}

const FIVE_HOUR_PRIORS: WindowPriors = WindowPriors {
    sigma: 0.35,
    m0: 0.8,
    s0: 0.5,
};
const SEVEN_DAY_PRIORS: WindowPriors = WindowPriors {
    sigma: 0.30,
    m0: 0.8,
    s0: 0.5,
};

const FIVE_HOUR_SECS: i64 = 5 * 3600;
const SEVEN_DAY_SECS: i64 = 7 * 86400;

/// Show the rate-limit segment when P(over) crosses this threshold.
const RATE_LIMIT_P_THRESHOLD: f64 = 0.50;

/// Above this usage (in percent), display used % instead of pace.
///
/// Close to the cap, proximity beats velocity: pace answers "will the limit
/// be hit?", but once usage is nearly there that's all but settled, and "how
/// much is left?" becomes the actionable number.
const RATE_LIMIT_NEAR_CAP_PCT: f64 = 90.0;

/// Extract any present rate-limit windows from the Claude Code JSON.
///
/// Both windows are independently optional: subscribers see `rate_limits`
/// only after the first API response, and each window may be missing.
fn parse_rate_limits(v: &serde_json::Value) -> Vec<RateLimitReading> {
    // Ground truth for debugging window selection: which windows Claude Code
    // actually sent, before any parsing or clamping. The explicit absent case
    // distinguishes "no rate_limits key" from "stdin context never parsed"
    // (which logs nothing at all).
    match v.get("rate_limits") {
        Some(rl) => tracing::debug!(rate_limits = %rl, "rate_limits input: {rl}"),
        None => tracing::debug!("rate_limits input: absent"),
    }
    let mut out = Vec::new();
    for (key, window_secs, priors) in [
        ("five_hour", FIVE_HOUR_SECS, &FIVE_HOUR_PRIORS),
        ("seven_day", SEVEN_DAY_SECS, &SEVEN_DAY_PRIORS),
    ] {
        let used = v
            .pointer(&format!("/rate_limits/{key}/used_percentage"))
            .and_then(|x| x.as_f64());
        let resets = v
            .pointer(&format!("/rate_limits/{key}/resets_at"))
            .and_then(|x| x.as_i64());
        if let (Some(u), Some(r)) = (used, resets) {
            out.push(RateLimitReading {
                name: key,
                used_percentage: u,
                resets_at: r,
                window_secs,
                priors,
            });
        }
    }
    out
}

/// Standard normal CDF via Abramowitz & Stegun 7.1.26 (|error| < 1.5e-7).
fn standard_normal_cdf(z: f64) -> f64 {
    0.5 * (1.0 + erf(z / std::f64::consts::SQRT_2))
}

/// Error function via Abramowitz & Stegun 7.1.26 (|error| < 1.5e-7).
///
/// For `x ≥ 0`, with `t = 1 / (1 + p·x)`:
///
/// ```text
///     erf(x) ≈ 1 − (a₁·t + a₂·t² + a₃·t³ + a₄·t⁴ + a₅·t⁵) · exp(−x²)
/// ```
///
/// `p` and the `aᵢ` are numerically fit — they don't come from a closed
/// form. For `x < 0` we use the odd symmetry `erf(−x) = −erf(x)`.
fn erf(x: f64) -> f64 {
    const P: f64 = 0.3275911;
    const COEFFS: [f64; 5] = [
        0.254829592,
        -0.284496736,
        1.421413741,
        -1.453152027,
        1.061405429,
    ];
    let sign = x.signum();
    let x = x.abs();
    let t = 1.0 / (1.0 + P * x);
    // Horner's method: build `a₁ + a₂·t + … + a₅·t⁴` inside-out, then one
    // more multiply by `t` to get the `a₁·t + … + a₅·t⁵` we actually want.
    let poly = COEFFS.iter().rev().fold(0.0, |acc, &c| acc * t + c) * t;
    sign * (1.0 - poly * (-x * x).exp())
}

/// Posterior mean and variance of the long-run rate `λ` after observing
/// `C(t) = u`. Shared by [`p_over`] (the show/no-show gate) and
/// [`expected_lockout`] (the colour-severity axis) so the one Bayes update
/// can't drift between them.
///
/// Gaussian-on-Gaussian conjugate update: both precisions live on `λ`. The
/// data precision is `t/σ²` because observing `C(t) = u` is equivalent to
/// observing the rate `u/t` with variance `σ²/t`:
///
/// ```text
///     post_prec = prior_prec + data_prec
///     post_mean = (prior_prec · m₀ + data_prec · (u/t)) / post_prec
/// ```
///
/// The `data_prec · (u/t)` term is rewritten as `u / σ²` so both terms share
/// a denominator and the multiplication is cheaper. At `t = 0` the data
/// precision is 0 and this collapses to the prior `(m₀, s₀²)`.
fn posterior_lambda(u: f64, t: f64, p: &WindowPriors) -> (f64, f64) {
    let sigma2 = p.sigma * p.sigma;
    let prior_prec = 1.0 / (p.s0 * p.s0);
    let data_prec = t / sigma2;
    let post_var = 1.0 / (prior_prec + data_prec);
    let post_mean = post_var * (p.m0 * prior_prec + u / sigma2);
    (post_mean, post_var)
}

/// Probability that final usage hits or exceeds the limit (`C(1) ≥ 1.0`),
/// given fraction-of-limit-used `u` and fraction-of-window-elapsed `t`.
///
/// See the section header above [`WindowPriors`] for the model. In short:
/// posterior on the rate via Bayes, predictive on final usage is Gaussian,
/// answer is its upper tail at 1.0.
fn p_over(u: f64, t: f64, p: &WindowPriors) -> f64 {
    // End of window: deterministic — we either crossed or we didn't.
    if t >= 1.0 {
        return if u >= 1.0 { 1.0 } else { 0.0 };
    }
    let (mean, var) = if t <= 0.0 {
        // No data yet. Predictive collapses to the prior on `λ` plus one
        // window's worth of process noise on top.
        (p.m0, p.s0 * p.s0 + p.sigma * p.sigma)
    } else {
        // Posterior on `λ`, then the predictive for
        // `C(1) = u + (rate × time remaining) + noise`.
        //
        // Mean: what we've used, plus the posterior rate projected over the
        // remaining `(1 - t)` of the window.
        //
        // Variance has two pieces: uncertainty in the rate estimate
        // propagated over `(1 - t)` (squared because it scales the
        // deterministic drift term), plus accumulated process noise
        // `σ² · (1 - t)` over the remaining interval (linear because Brownian
        // variance grows with time).
        let (post_mean, post_var) = posterior_lambda(u, t, p);
        let mean = u + post_mean * (1.0 - t);
        let var = post_var * (1.0 - t).powi(2) + p.sigma * p.sigma * (1.0 - t);
        (mean, var)
    };
    // Upper tail of the Gaussian predictive at 1.0: `P(C(1) ≥ 1)`.
    standard_normal_cdf((mean - 1.0) / var.sqrt())
}

/// Gauss–Hermite nodes and weights (7-point, physicists' convention) for
/// integrating a smooth function against `N(m, s²)`:
///
/// ```text
///     E[g(λ)] ≈ (1/√π) · Σ wᵢ · g(m + √2·s·xᵢ)
/// ```
///
/// Seven nodes is ample for a colour-tier decision. The integrand's only
/// non-smoothness is the lockout kink at `λ = (1−u)/(1−t)`; a finer rule
/// wouldn't move the resulting tier.
const GAUSS_HERMITE_7: [(f64, f64); 7] = [
    (-2.651_961_356_835_233, 0.000_971_781_245_100),
    (-1.673_551_628_767_471, 0.054_515_582_819_127),
    (-0.816_287_882_858_965, 0.425_607_252_610_128),
    (0.0, 0.810_264_617_556_807),
    (0.816_287_882_858_965, 0.425_607_252_610_128),
    (1.673_551_628_767_471, 0.054_515_582_819_127),
    (2.651_961_356_835_233, 0.000_971_781_245_100),
];

/// Expected fraction of the window that will be spent locked out at the cap,
/// under the posterior on the rate `λ`. This is the colour-severity axis.
///
/// Where [`p_over`] decides *whether* the cap is likely to be hit, this grades
/// *how much of the window* is lost once it is. Given a rate `λ`, the mean
/// trajectory crosses the cap at `t* = t + (1−u)/λ`, so the remaining locked-
/// out fraction is `max(0, 1 − t*)`. Averaging that over the posterior
/// `λ ~ N(posterior_lambda)` is what makes the metric degrade gracefully:
///
/// - When a cross is unlikely, most of the posterior mass never reaches the
///   cap (lockout 0), so the expectation stays near zero and tracks
///   confidence — a thin early-window burst inflates the raw `u/t` pace but
///   not this.
/// - When a cross is near-certain, the expectation tracks the deterministic
///   lockout and keeps discriminating *after* `p_over` has saturated at 1 —
///   "crosses halfway through the week" reads as worse than "crosses in the
///   last hour", which `p_over` alone cannot tell apart.
///
/// A non-positive `λ` never crosses, so its lockout is clamped to 0; without
/// the clamp the `(1−u)/λ` term would blow up for the Gaussian's negative
/// tail.
fn expected_lockout(u: f64, t: f64, p: &WindowPriors) -> f64 {
    let remaining = 1.0 - t;
    if remaining <= 0.0 {
        return 0.0;
    }
    let headroom = (1.0 - u).max(0.0);
    let (mean, var) = posterior_lambda(u, t, p);
    let sd = var.sqrt();
    let mut acc = 0.0;
    for (x, w) in GAUSS_HERMITE_7 {
        let lambda = mean + std::f64::consts::SQRT_2 * sd * x;
        let lockout = if lambda > 0.0 {
            (remaining - headroom / lambda).max(0.0)
        } else {
            0.0
        };
        acc += w * lockout;
    }
    acc / std::f64::consts::PI.sqrt()
}

/// Expected-lockout colour-tier thresholds for the pace segment.
///
/// The segment only appears once a cap is likely to be hit ([`p_over`] ≥
/// [`RATE_LIMIT_P_THRESHOLD`]); these grade severity, deepening the colour.
///
/// They are cutoffs on the **duration-weighted cost** ([`lockout_cost`]), not
/// the raw lockout fraction — anchored on the 5-hour window, where the weight
/// is 1 so cost equals the fraction. So for the 5h window `0.10` ≈ a tenth of
/// the window forfeited and `0.30` ≈ a third (its original calibration is
/// preserved); a longer window crosses the same cutoff at a proportionally
/// smaller fraction. Feel-calibrated; tune from real traces once they're
/// logged.
const LOCKOUT_DIM_YELLOW: f64 = 0.10;
const LOCKOUT_YELLOW: f64 = 0.30;

/// Weight an expected-lockout fraction into a cross-window severity *cost*.
///
/// The same lockout *fraction* costs very different amounts of real time
/// across windows: 0.30 of the 5-hour window is 1.5 h forfeited, 0.30 of the
/// 7-day window is ~50 h (~2 days). Colouring on the raw fraction would treat
/// those as equally severe. The `√(window/5h)` weight fixes that: a longer
/// window reaches a given tier at a smaller fraction, so losing real hours of
/// a week outranks losing the same fraction of five hours.
///
/// **Duration drives this, not volatility.** The windows differ 33.6× in
/// length but only 1.17× in `σ`, and `σ` is already folded into
/// [`expected_lockout`]'s posterior integral — so weighting by `σ` would both
/// under-separate the windows and double-count uncertainty. `window_secs` is
/// known exactly, free, and has the right dynamic range.
///
/// The exponent is `0.5` (√), not `1.0` (linear): pain is taken to *saturate*
/// in absolute time — the tenth hour of a week forfeited stings less than the
/// first — so a longer window earns somewhat more absolute-time tolerance
/// before alarming. The 5-hour anchor has weight `√1 = 1`, leaving its
/// thresholds (and snapshots) unchanged.
fn lockout_cost(lockout: f64, window_secs: i64) -> f64 {
    lockout * (window_secs as f64 / FIVE_HOUR_SECS as f64).sqrt()
}

/// Colour the pace segment by expected-lockout severity, deepening
/// `dim → dim-yellow → yellow`. The peak is the segment's original flat
/// yellow; lower-severity-but-still-shown cases are dimmed rather than
/// recoloured, so the escalation stays within the statusline's
/// named-ANSI + `dim` vocabulary and respects the terminal theme.
///
/// Severity is the duration-weighted [`lockout_cost`], so the threshold a
/// window must clear scales with its length (see [`LOCKOUT_YELLOW`]).
fn colorize_pace(body: &str, lockout: f64, window_secs: i64) -> String {
    let cost = lockout_cost(lockout, window_secs);
    if cost >= LOCKOUT_YELLOW {
        color_print::cformat!("<yellow>{body}</>")
    } else if cost >= LOCKOUT_DIM_YELLOW {
        color_print::cformat!("<dim,yellow>{body}</>")
    } else {
        color_print::cformat!("<dim>{body}</>")
    }
}

/// 12-hour vs 24-hour clock preference. Carried as a parameter so the
/// formatters stay pure and unit-testable; the env-driven detection lives in
/// [`detect_clock_format`] at the call-site boundary.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ClockFormat {
    /// `3pm`, `5:45pm` — US/Philippine convention. `:00` minutes elided.
    H12,
    /// `15:00`, `15:45` — ISO/European convention. Minutes always shown,
    /// hour zero-padded.
    H24,
}

/// Classify a `LC_*`/`LANG` value into 12h or 24h. Pure so it can be tested
/// without env mutation; strips any `.encoding` or `@modifier` suffix.
///
/// 12h: the small set of locales where 12h is the everyday written form —
/// US English (`en_US`), Philippine English (`en_PH`), Canadian English
/// (`en_CA`). Everything else, including the POSIX `C` and `POSIX` locales
/// and the empty string (unset), is 24h.
fn classify_locale(locale: &str) -> ClockFormat {
    // `en_US.UTF-8@posix` → `en_US`; `C` → `C`; `` → ``.
    let lang = locale.split(['.', '@']).next().unwrap_or("");
    if matches!(lang, "en_US" | "en_PH" | "en_CA") {
        ClockFormat::H12
    } else {
        ClockFormat::H24
    }
}

/// Detect the user's clock preference from environment, in POSIX precedence:
/// `LC_ALL` overrides `LC_TIME` overrides `LANG`. Reading env directly
/// (instead of going through `sys_locale` or `CFLocale`) honors the shell
/// config the user actually set — for a CLI, the env IS the configuration.
fn detect_clock_format() -> ClockFormat {
    let locale = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_TIME"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    classify_locale(&locale)
}

/// Format a `DateTime` as a clock time only.
///
/// 12h: `3pm`, `5:45pm` (`:00` elided — chrono can't do that conditionally in
/// one format string). 24h: `15:00`, `09:45` (always show minutes,
/// zero-padded hour).
fn format_clock<Tz: chrono::TimeZone>(dt: &chrono::DateTime<Tz>, fmt: ClockFormat) -> String
where
    Tz::Offset: std::fmt::Display,
{
    use chrono::Timelike as _;
    match fmt {
        ClockFormat::H12 if dt.minute() == 0 => dt.format("%-I%P").to_string(),
        ClockFormat::H12 => dt.format("%-I:%M%P").to_string(),
        ClockFormat::H24 => dt.format("%H:%M").to_string(),
    }
}

/// Format the rate-limit window's start and end as a short label that
/// goes inside the parenthetical: `10am–3pm` (12h) / `10:00–15:00` (24h) for
/// the 5-hour window, `Mon–Mon 3pm` / `Mon–Mon 15:00` for the 7-day window.
///
/// The 5h variant uses clock times on both endpoints. The longer window
/// uses the weekday on both ends (they're equal for a true 7-day rolling
/// window) and the clock time only on the end, which is the reset.
///
/// Weekday is English (`%a`) regardless of locale — chrono's localized
/// weekday names require the `unstable-locales` feature; clock format is the
/// part of the follow-up that mattered.
///
/// Generic over `TimeZone` so unit tests can pass `&chrono::Utc` directly
/// without mutating the process-global `TZ`; production passes
/// `&chrono::Local`.
fn format_window_bounds<Tz: chrono::TimeZone>(
    resets_at: i64,
    window_secs: i64,
    tz: &Tz,
    fmt: ClockFormat,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let to_tz = |unix| {
        chrono::DateTime::from_timestamp(unix, 0)
            .map(|t| t.with_timezone(tz))
            .unwrap_or_else(|| chrono::Utc::now().with_timezone(tz))
    };
    let start = to_tz(resets_at - window_secs);
    let end = to_tz(resets_at);
    // En-dash (U+2013) is the typographically correct separator for a
    // numeric range and stays visually distinct from the ASCII hyphens
    // used elsewhere in the statusline (e.g. `-3` for line deletions).
    if window_secs <= 12 * 3600 {
        format!("{}–{}", format_clock(&start, fmt), format_clock(&end, fmt))
    } else {
        format!(
            "{}–{} {}",
            start.format("%a"),
            end.format("%a"),
            format_clock(&end, fmt)
        )
    }
}

/// Pick the window most likely to be hit; return `None` to hide the segment.
///
/// Both windows can simultaneously be over the show threshold. We surface
/// only the worse-projected one because a single-segment statusline is
/// already crowded — the user gets the binding constraint, not a list.
///
/// Split out from rendering so the selection logic stays testable without
/// dragging in `chrono::Local`.
fn select_binding_window(
    readings: &[RateLimitReading],
    now_unix: i64,
) -> Option<&RateLimitReading> {
    readings
        .iter()
        .filter_map(|r| {
            let u = (r.used_percentage / 100.0).clamp(0.0, 1.0);
            let elapsed = (now_unix - (r.resets_at - r.window_secs)) as f64 / r.window_secs as f64;
            let t = elapsed.clamp(0.0, 1.0);
            let p = p_over(u, t, r.priors);
            let lockout = expected_lockout(u, t.max(0.001), r.priors);
            tracing::debug!(
                "rate-limit {} window: used={:.1}% elapsed={:.1}% pace={:.2}× P(over)={p:.3} lockout={lockout:.3} cost={:.3} (show threshold {RATE_LIMIT_P_THRESHOLD})",
                r.name,
                u * 100.0,
                t * 100.0,
                u / t.max(0.001),
                lockout_cost(lockout, r.window_secs),
            );
            (p >= RATE_LIMIT_P_THRESHOLD).then_some((p, r))
        })
        .max_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, r)| r)
}

/// Build the rate-limit segment, or `None` to hide.
///
/// Shape: `<pace>×(<window_bounds>)` — e.g. `1.4×(10am–3pm)` or
/// `1.9×(Mon–Mon 3pm)`. `pace` is the **naive `u/t` ratio**: what the
/// user has actually consumed per unit elapsed window. `1.0×` is on pace
/// to exactly fill the window; `>1.0×` is over-pace. The Bayesian
/// posterior only drives *decisions* — whether to show ([`p_over`]) and how
/// deeply to colour ([`expected_lockout`]); the *displayed* number stays the
/// raw measurement, which is more honest, more transparent, and tracks
/// bursts naturally.
///
/// Above [`RATE_LIMIT_NEAR_CAP_PCT`] used, the shape becomes
/// `<used>%(<window_bounds>)` — e.g. `93%(10am–3pm)` — showing how close
/// the limit is rather than how fast it's being approached.
fn format_rate_limit_segment(readings: &[RateLimitReading], now_unix: i64) -> Option<String> {
    let r = select_binding_window(readings, now_unix)?;
    let u = r.used_percentage / 100.0;
    // `t` is the elapsed fraction of the window. Floor avoids division by
    // zero on absurd inputs; in practice `select_binding_window` only
    // returns a reading whose `P(over) ≥ 0.5`, which requires `t > 0`.
    let elapsed = (now_unix - (r.resets_at - r.window_secs)) as f64 / r.window_secs as f64;
    let t = elapsed.clamp(0.001, 1.0);
    let reading = if r.used_percentage > RATE_LIMIT_NEAR_CAP_PCT {
        format!("{:.0}%", r.used_percentage)
    } else {
        format!("{:.1}×", u / t)
    };
    let bounds = format_window_bounds(
        r.resets_at,
        r.window_secs,
        &chrono::Local,
        detect_clock_format(),
    );
    // The whole segment is coloured because its appearance *is* the warning —
    // unlike informational segments where colour picks out one sub-glyph
    // (`@+1` green, `?` cyan), here the entire string is the "you should look
    // at this" signal. Its *depth* grades severity: expected lockout (how
    // much of the window will be spent capped) deepens dim → dim-yellow →
    // yellow. The displayed number stays the raw `u/t` pace; only the colour
    // carries the Bayesian severity, so an early-window burst inflates the
    // number without lighting up the segment.
    let lockout = expected_lockout(u, t, r.priors);
    Some(colorize_pace(
        &format!("{reading}({bounds})"),
        lockout,
        r.window_secs,
    ))
}

/// Format context usage as a moon phase gauge.
///
/// Uses moon phase emoji to show fill level (waning - gets darker as context fills).
/// Thresholds use exponential halving where each range is half the previous.
/// Formula: 5 buckets with ratio 16:8:4:2:1, normalized to 100% (sum = 31).
/// - 🌕 (0-51%) - full moon (plenty of room) - 16/31 ≈ 52%
/// - 🌔 (52-77%) - waning gibbous - 8/31 ≈ 26%
/// - 🌓 (78-90%) - last quarter - 4/31 ≈ 13%
/// - 🌒 (91-97%) - waning crescent - 2/31 ≈ 7%
/// - 🌑 (98-100%) - new moon (nearly full, warning) - 1/31 ≈ 3%
fn format_context_gauge(percentage: f64) -> String {
    // Clamp to valid range to handle edge cases (negative or >100%)
    let clamped = percentage.clamp(0.0, 100.0);
    let symbol = match clamped as u32 {
        0..=51 => '🌕',
        52..=77 => '🌔',
        78..=90 => '🌓',
        91..=97 => '🌒',
        _ => '🌑',
    };
    // Display the original percentage (not clamped) for transparency.
    // A space separates the moon emoji from the percent: unlike the ASCII
    // prefix-char segments (`@+1`, `↓1`, `?^|`) that run flush, emoji glyphs
    // are double-width and bleed into the next cell on most terminals, so they
    // need a trailing space to keep from colliding with the digits.
    format!("{symbol} {:.0}%", percentage)
}

/// Run the statusline command.
///
/// Output goes through anstream like every other stdout surface, with the
/// process-global [`ColorChoice`] set to `Always` so the escapes survive:
/// shell prompts (PS1) and Claude Code always expect ANSI codes, and neither
/// is a tty from this process's point of view.
pub fn run(format: StatuslineFormat) -> Result<()> {
    // Statusline runs on every prompt redraw — deprecation warnings on stderr
    // would appear above each prompt.
    worktrunk::config::suppress_warnings();

    // A shell prompt or Claude Code captures this line and re-renders it, so
    // the escapes are part of the answer rather than presentation this process
    // chose. `Always` is the conventional `--color=always` semantic and
    // overrides `NO_COLOR` by design — an explicit request for color wins
    // (no-color.org).
    ColorChoice::Always.write_global();

    // JSON format: output current worktree as JSON
    if matches!(format, StatuslineFormat::Json) {
        return run_json();
    }

    let claude_code = matches!(format, StatuslineFormat::ClaudeCode);

    // Get context from stdin (claude-code mode only)
    let (workspace_dir, model_name, context_used_percentage, rate_limits) = if claude_code {
        let ctx = ClaudeCodeContext::from_stdin();
        let dir = ctx.as_ref().map(|c| PathBuf::from(&c.current_dir));
        let model = ctx.as_ref().and_then(|c| c.model_name.clone());
        let context_pct = ctx.as_ref().and_then(|c| c.context_used_percentage);
        let limits = ctx.map(|c| c.rate_limits).unwrap_or_default();
        (dir, model, context_pct, limits)
    } else {
        (None, None, None, Vec::new())
    };

    let repo = Repository::current().ok();

    // The worktree this statusline describes. Claude Code names its session's
    // directory on stdin, which wins; every other caller is described by the
    // directory `wt` itself was pointed at, which is `current_worktree()` and
    // not `env::current_dir()` — `-C` sets the discovery path without chdir'ing
    // the process, so reading the process cwd would silently drop the flag.
    let worktree = repo.as_ref().map(|repo| match &workspace_dir {
        Some(dir) => repo.worktree_at(dir),
        None => repo.current_worktree(),
    });

    // Build segments with priorities
    let mut segments: Vec<StatuslineSegment> = Vec::new();

    // Directory (claude-code mode only) - priority 0
    let dir_str = if claude_code {
        // Without stdin the directory falls back to the worktree above, so it
        // honours `-C` too; the process cwd is the last resort for a path that
        // isn't in a repo at all.
        let dir = workspace_dir
            .or_else(|| worktree.as_ref().map(|wt| wt.path().to_path_buf()))
            .unwrap_or_else(|| env::current_dir().unwrap_or_default());
        let formatted = format_directory_fish_style(&dir);
        // Only push non-empty directory segments (empty can happen if cwd is ".")
        if !formatted.is_empty() {
            segments.push(StatuslineSegment::new(
                formatted.clone(),
                PRIORITY_DIRECTORY,
            ));
        }
        Some(formatted)
    } else {
        None
    };

    // Git status segments
    if let Some(worktree) = &worktree
        && worktree.git_dir().is_ok()
    {
        segments.extend(git_status_segments(worktree, dir_str.as_deref())?);
    }

    // Model name (claude-code mode only) - priority 1 (same as Branch).
    // The two-space inter-segment separator handles spacing on its own; no
    // decorative prefix needed.
    if let Some(model) = model_name {
        segments.push(StatuslineSegment::new(model, PRIORITY_MODEL));
    }

    // Context gauge (claude-code mode only) - priority 2 (placed after model)
    if let Some(pct) = context_used_percentage {
        segments.push(StatuslineSegment::new(
            format_context_gauge(pct),
            PRIORITY_CONTEXT,
        ));
    }

    // Rate-limit segment (claude-code mode only) - priority 3, shown only
    // when the binding window has a real chance of going over.
    // `epoch_now()` honours `WORKTRUNK_TEST_EPOCH` so snapshot tests can pin
    // "now" alongside `TZ=UTC` for deterministic output.
    if !rate_limits.is_empty()
        && let Some(content) =
            format_rate_limit_segment(&rate_limits, worktrunk::utils::epoch_now() as i64)
    {
        segments.push(StatuslineSegment::new(content, PRIORITY_RATE_LIMITS));
    }

    if segments.is_empty() {
        return Ok(());
    }

    // Fit segments to terminal width using priority-based dropping; with no
    // detectable width (no `COLUMNS` from Claude Code), render everything
    let max_width = terminal_width_for_statusline().unwrap_or(usize::MAX);
    // Reserve 1 char for leading space (ellipsis handled by truncate_visible fallback)
    let content_budget = max_width.saturating_sub(1);
    let fitted_segments = StatuslineSegment::fit_to_width(segments, content_budget);

    // Join and apply final truncation as fallback
    let output = StatuslineSegment::join(&fitted_segments);

    let reset = anstyle::Reset;
    let output = fix_dim_after_color_reset(&output);
    let output = truncate_visible(&format!("{reset} {output}"), max_width);

    println!("{}", output);

    Ok(())
}

/// The collection plan both statusline surfaces share.
///
/// The statusline renders the full column set condensed (status, diffs,
/// ahead/behind, upstream, CI, URL — see `format_statusline_segments`) but no
/// LLM summary, so its plan is every column's tasks under full gates: CI runs,
/// summary doesn't. URL is gated on a configured template like everywhere else.
fn statusline_options(repo: &Repository) -> CollectOptions {
    let gates = list::columns::ColumnGates {
        show_full: true,
        summary_enabled: false,
        has_llm_command: false,
        has_url_template: repo.url_template().is_some(),
    };
    CollectOptions::for_columns(list::columns::all_columns(), &gates)
}

/// Build the unpopulated list item for `worktree`.
///
/// `None` when the directory belongs to no worktree of the repo; the two
/// callers render that differently (an empty JSON result, a bare branch
/// segment), so this reports it rather than deciding.
fn current_worktree_item(worktree: &WorkingTree) -> Result<Option<list::model::ListItem>> {
    let repo = worktree.repo();
    let Some(wt) = worktree.worktree_info()? else {
        return Ok(None);
    };

    // Determine if this is the primary worktree
    // - Normal repos: the main worktree (repo root)
    // - Bare repos: the default branch's worktree. Finding it lists every
    //   worktree, so a worktree on another branch, which can't be it, doesn't
    //   ask.
    let may_be_home = !repo.is_bare()? || wt.branch == repo.default_branch();
    let is_home = may_be_home
        && repo
            .primary_worktree()
            .ok()
            .flatten()
            .is_some_and(|primary| WorktreeId::new(primary) == wt.id());

    Ok(Some(list::build_worktree_item(&wt, is_home, true, false)))
}

/// Run statusline with JSON output format.
///
/// Outputs the current worktree as JSON, using the same structure as `wt list --format=json`.
fn run_json() -> Result<()> {
    let repo = Repository::current().context("Not in a git repository")?;

    // Warnings are suppressed on this surface, so an invalid key falls back
    // to the default schema without corrupting the prompt.
    let json_schema = list::resolve_json_schema(&repo);

    let mut options = statusline_options(&repo);
    // Schema 2 JSON carries `worktree.modified_at`, so it needs the per-file
    // mtimes like the `wt list` JSON path; schema 1 has no such field, so it
    // keeps the cheap plan. Only this one worktree is populated, so the cost
    // is one worktree's stats, not the whole repo's.
    options.needs_mtime = json_schema == 2;
    // What the schema-2 envelope reports as requested — read from the task
    // plan itself (like `collect()` does), so it can't drift from the gates.
    let collected = list::model::Collected {
        minimal: false,
        ci: options.tasks.contains(&list::collect::TaskKind::CiStatus),
        summary: options
            .tasks
            .contains(&list::collect::TaskKind::SummaryGenerate),
    };
    let print_empty = || -> Result<()> {
        if json_schema == 2 {
            // `default_branch: None`: with no items there is no relation to
            // report, and resolving it here could reach the network on a
            // fresh clone — this path runs on every prompt redraw.
            let envelope = list::json_v2::envelope_with_items(&repo, None, collected, vec![]);
            print_json(&envelope)
        } else {
            print_json(&serde_json::json!([]))
        }
    };

    let worktree = repo.current_worktree();
    // Verify the directory this command operates on (`-C`, else the process
    // cwd) is in a worktree
    if worktree.git_dir().is_err() {
        // Not in a worktree - emit an empty result (consistent with wt list)
        return print_empty();
    }

    let Some(mut item) = current_worktree_item(&worktree)? else {
        return print_empty();
    };

    // Populate computed fields (parallel git operations)
    list::populate_item(&repo, &mut item, options)?;

    // Convert to JSON format — single-branch lookup (not all_vars_entries)
    let mut all_vars = HashMap::new();
    if let Some(branch) = item.branch() {
        let entries = repo.vars_entries(branch);
        if !entries.is_empty() {
            all_vars.insert(branch.to_string(), entries);
        }
    }
    // No custom columns: the statusline path never expands `[list.custom-columns]`
    // (prompt hot path; its compact format has no column grid).
    let ci_provider_override = repo.configured_forge_platform();

    // Output follows `wt list --format=json`: schema 1 is a bare
    // single-item array, schema 2 a single-item envelope.
    if json_schema == 2 {
        // `populate_item` resolved the default branch for its counts, so
        // this read is a cache hit, never a fresh detection.
        let default_branch = repo.default_branch();
        let json_item = list::json_v2::JsonItemV2::from_list_item(
            &item,
            &mut all_vars,
            default_branch.as_deref(),
            collected,
            ci_provider_override.as_deref(),
            &[],
        );
        let envelope =
            list::json_v2::envelope_with_items(&repo, default_branch, collected, vec![json_item]);
        print_json(&envelope)
    } else {
        let repo_metadata = repo.repo_info();
        let json_item = json_output::JsonItem::from_list_item(
            &item,
            &mut all_vars,
            repo_metadata.as_ref(),
            ci_provider_override.as_deref(),
            &[],
        );
        print_json(&[json_item])
    }
}

/// Omit a branch visible in a directory whose configured path still names it.
/// Keep it when the checkout no longer matches that configured path, and in
/// the main worktree, whose name was never derived from its current branch.
fn filter_redundant_branch(
    segments: Vec<StatuslineSegment>,
    dir: &str,
    repo: &Repository,
    branch: &str,
    path: &Path,
) -> Vec<StatuslineSegment> {
    use super::list::columns::ColumnKind;

    let linked_worktree = repo
        .repo_path()
        .is_ok_and(|repo_path| !worktrunk::path::paths_match(path, repo_path));
    let expected_path = linked_worktree
        && super::worktree::compute_worktree_path(repo, branch, repo.user_config())
            .is_ok_and(|expected| worktrunk::path::paths_match(path, &expected));
    if expected_path && directory_shows_branch(dir, branch) {
        return segments
            .into_iter()
            .filter(|s| s.kind != Some(ColumnKind::Branch))
            .collect();
    }

    segments
}

/// Check only the final displayed component; parent names may be abbreviated.
fn directory_shows_branch(dir: &str, branch: &str) -> bool {
    let normalized_branch = worktrunk::config::sanitize_branch_name(branch);
    let name = dir.rsplit('/').next().unwrap_or(dir);
    name.match_indices(&normalized_branch).any(|(start, _)| {
        let end = start + normalized_branch.len();
        let before = name[..start].chars().next_back();
        let after = name[end..].chars().next();
        before.is_none_or(|c| !c.is_alphanumeric()) && after.is_none_or(|c| !c.is_alphanumeric())
    })
}

/// Get git status as prioritized segments for the current worktree.
///
/// CI status and the dev-server URL render as underlined OSC 8 hyperlinks.
fn git_status_segments(
    worktree: &WorkingTree,
    visible_dir: Option<&str>,
) -> Result<Vec<StatuslineSegment>> {
    use super::list::columns::ColumnKind;

    let repo = worktree.repo();

    let Some(mut item) = current_worktree_item(worktree)? else {
        // Not in a worktree - just show branch name as a segment
        if let Ok(Some(branch)) = worktree.branch() {
            return Ok(vec![StatuslineSegment::from_column(
                branch.to_string(),
                ColumnKind::Branch,
            )]);
        }
        return Ok(vec![]);
    };

    // If we can't determine the default branch, just show current branch
    if repo.default_branch().is_none() {
        return Ok(vec![StatuslineSegment::from_column(
            item.branch().unwrap_or("HEAD").to_string(),
            ColumnKind::Branch,
        )]);
    }

    // Populate computed fields (parallel git operations) — the full plan gives
    // complete status symbols.
    list::populate_item(repo, &mut item, statusline_options(repo))?;

    // Never empty: the branch segment is unconditional, so there is no
    // emptier case to fall back to.
    let segments = item.format_statusline_segments();
    // Deduplicate only an inventory worktree whose default branch was already
    // resolved above. A foreign directory's fallback must not start detection
    // (which may contact a remote) just to decide whether to hide its branch.
    Ok(match (visible_dir, item.branch(), item.worktree_path()) {
        (Some(dir), Some(branch), Some(path)) => {
            filter_redundant_branch(segments, dir, repo, branch, path)
        }
        _ => segments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ansi_str::AnsiStr;

    #[test]
    fn test_format_directory_fish_style() {
        // Test absolute paths (Unix-style paths only meaningful on Unix)
        #[cfg(unix)]
        {
            assert_eq!(
                format_directory_fish_style(Path::new("/tmp/test")),
                "/t/test"
            );
            assert_eq!(format_directory_fish_style(Path::new("/")), "/");
            assert_eq!(
                format_directory_fish_style(Path::new("/var/log/app")),
                "/v/l/app"
            );
            // A hidden directory keeps its dot plus one character
            assert_eq!(
                format_directory_fish_style(Path::new("/srv/repo/.claude/worktrees/feature")),
                "/s/r/.c/w/feature"
            );
            assert_eq!(
                format_directory_fish_style(Path::new("/srv/.config")),
                "/s/.config"
            );
        }

        // Test with actual HOME (if set)
        if let Ok(home) = env::var("HOME") {
            // Basic home substitution
            let test_path = format!("{home}/workspace/project");
            let result = format_directory_fish_style(Path::new(&test_path));
            assert!(result.starts_with("~/"), "Expected ~ prefix, got: {result}");
            assert!(
                result.ends_with("/project"),
                "Expected /project suffix, got: {result}"
            );

            // Exact HOME path should become just ~
            assert_eq!(format_directory_fish_style(Path::new(&home)), "~");

            // Path that shares HOME as string prefix but not as path component
            // e.g., /home/user vs /home/usered/nested
            let path_outside_home = format!("{home}ed/nested");
            let result = format_directory_fish_style(Path::new(&path_outside_home));
            assert!(
                !result.starts_with("~"),
                "Path sharing HOME string prefix should not use ~: {result}"
            );
        }
    }

    #[test]
    fn test_claude_code_context_parse_full() {
        // Full Claude Code context JSON (as documented)
        let json = r#"{
            "hook_event_name": "Status",
            "session_id": "abc123",
            "cwd": "/current/working/directory",
            "model": {
                "id": "claude-opus-4-1",
                "display_name": "Opus"
            },
            "workspace": {
                "current_dir": "/home/user/project",
                "project_dir": "/home/user/project"
            },
            "version": "1.0.80"
        }"#;

        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert_eq!(ctx.current_dir, "/home/user/project");
        assert_eq!(ctx.model_name, Some("Opus".to_string()));
    }

    #[test]
    fn test_claude_code_context_parse_minimal() {
        // Minimal JSON with just the fields we need
        let json = r#"{
            "workspace": {"current_dir": "/tmp/test"},
            "model": {"display_name": "Haiku"}
        }"#;

        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert_eq!(ctx.current_dir, "/tmp/test");
        assert_eq!(ctx.model_name, Some("Haiku".to_string()));
    }

    #[test]
    fn test_claude_code_context_parse_missing_model() {
        // Model is optional
        let json = r#"{"workspace": {"current_dir": "/tmp/test"}}"#;

        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert_eq!(ctx.current_dir, "/tmp/test");
        assert_eq!(ctx.model_name, None);
    }

    #[test]
    fn test_claude_code_context_parse_missing_workspace() {
        // Missing current_dir makes the JSON invalid - returns None
        let json = r#"{"model": {"display_name": "Sonnet"}}"#;

        assert!(
            ClaudeCodeContext::parse(json).is_none(),
            "Missing current_dir should return None"
        );
    }

    #[test]
    fn test_claude_code_context_parse_empty() {
        assert!(ClaudeCodeContext::parse("").is_none());
    }

    #[test]
    fn test_claude_code_context_parse_invalid_json() {
        assert!(ClaudeCodeContext::parse("not json").is_none());
        assert!(ClaudeCodeContext::parse("{invalid}").is_none());
    }

    #[rstest::rstest]
    #[case("~/w/repo.feature", "feature", false)]
    #[case("~/w/feature", "feature", false)]
    #[case("~/w/repo-feature", "feature", false)]
    #[case("~/w/feature-repo", "feature", false)]
    #[case("~/w/repo.claude-fix", "claude/fix", false)]
    #[case("~/w/repo-featured", "feature", true)]
    #[case("~/w/repo-misfeature", "feature", true)]
    #[case("~/w/repo.feature/src", "feature", true)]
    #[case("~/w/checkout", "feature", true)]
    fn test_branch_deduplication(
        #[case] dir: &str,
        #[case] branch: &str,
        #[case] keeps_branch: bool,
    ) {
        assert_eq!(!directory_shows_branch(dir, branch), keeps_branch);
    }

    /// Width fitting must never cut inside a linked segment's OSC 8 sequence.
    /// `truncate_visible` ends its cut with `\e[0m`, which resets colour but
    /// leaves a hyperlink *open*, so a severed link would make the rest of the
    /// terminal line clickable.
    ///
    /// What rules it out is that the two cuts can't meet. `fit_to_width` drops
    /// whole segments, worst priority first, and stops at one; character
    /// truncation only ever reaches that lone survivor, which is always a
    /// best-priority segment — Directory (0), Branch or Model (1). Every
    /// link-bearing segment is strictly worse — CI (5), URL (9) — so each is
    /// dropped entire long before the survivor is cut into.
    ///
    /// The sweep covers both, and they leave at different pressures: URL is
    /// the worst priority in the table, so it goes before CI.
    #[test]
    fn test_statusline_fitting_never_splits_a_hyperlink() {
        use super::super::list::columns::ColumnKind;
        use super::super::list::layout::{LinkStyle, format_url_cell};

        let ci = StatuslineSegment::from_column(
            format!(
                "{}#3550{}",
                osc8::Hyperlink::new("https://github.com/max-sixty/worktrunk/pull/3550"),
                osc8::Hyperlink::END
            ),
            ColumnKind::CiStatus,
        );
        let url = StatuslineSegment::from_column(
            format_url_cell("http://127.0.0.1:17913", LinkStyle::Linked),
            ColumnKind::Url,
        );
        let segments = vec![
            StatuslineSegment::from_column(
                "statusline-osc8-hyperlinks".to_string(),
                ColumnKind::Branch,
            ),
            ci,
            url,
        ];

        // Count of intact links seen at each width, so the sweep can prove it
        // exercised every drop stage rather than only the roomy ones.
        let mut seen_link_counts = std::collections::BTreeSet::new();
        for max_width in 1usize..=90 {
            let fitted =
                StatuslineSegment::fit_to_width(segments.clone(), max_width.saturating_sub(1));
            let joined = StatuslineSegment::join(&fitted);
            let out = truncate_visible(&format!("{} {joined}", anstyle::Reset), max_width);

            // Opener and closer both begin `\e]8;;`, so every surviving link
            // contributes exactly two markers. An odd total is a link the cut
            // landed inside.
            let markers = out.matches("\u{1b}]8;;").count();
            assert_eq!(
                markers % 2,
                0,
                "severed hyperlink at width {max_width} ({markers} markers): {out:?}"
            );
            seen_link_counts.insert(markers / 2);

            // When only one link is left it must be CI's: the URL is the
            // worst priority in the table, so it is the first to go.
            if markers / 2 == 1 {
                assert!(
                    out.contains("/pull/3550") && !out.contains("127.0.0.1"),
                    "URL should drop before CI, got {out:?}"
                );
            }
        }

        // Both links, then one, then none — if fitting stopped dropping them
        // the sweep would silently cover only one regime.
        assert_eq!(
            seen_link_counts,
            [0, 1, 2].into_iter().collect(),
            "sweep should span every drop stage"
        );
    }

    #[test]
    fn test_statusline_truncation() {
        use color_print::cformat;

        // Simulate a long statusline with styled content
        let long_line =
            cformat!("main  <cyan>?</><dim>^</>  http://very-long-branch-name.localhost:3000");

        // Truncate to 30 visible characters
        let truncated = truncate_visible(&long_line, 30);

        // Should end with ellipsis and be shorter
        assert!(
            truncated.contains('…'),
            "Truncated line should contain ellipsis: {truncated}"
        );

        // Visible width should be <= 30
        let visible: String = truncated
            .chars()
            .filter(|c| !c.is_ascii_control())
            .collect();
        // Simple check: the truncated output should be shorter than original
        let original_visible: String = long_line
            .chars()
            .filter(|c| !c.is_ascii_control())
            .collect();
        assert!(
            visible.len() < original_visible.len(),
            "Truncated should be shorter: {} vs {}",
            visible.len(),
            original_visible.len()
        );
    }

    #[test]
    fn test_context_gauge_formatting() {
        // Test boundary values for each moon phase symbol (waning - darker as context fills)
        // Thresholds use exponential halving: ratio 16:8:4:2:1, normalized to 100%
        assert_eq!(format_context_gauge(0.0), "🌕 0%");
        assert_eq!(format_context_gauge(51.0), "🌕 51%");
        assert_eq!(format_context_gauge(52.0), "🌔 52%");
        assert_eq!(format_context_gauge(77.0), "🌔 77%");
        assert_eq!(format_context_gauge(78.0), "🌓 78%");
        assert_eq!(format_context_gauge(90.0), "🌓 90%");
        assert_eq!(format_context_gauge(91.0), "🌒 91%");
        assert_eq!(format_context_gauge(97.0), "🌒 97%");
        assert_eq!(format_context_gauge(98.0), "🌑 98%");
        assert_eq!(format_context_gauge(100.0), "🌑 100%");
    }

    #[test]
    fn test_context_gauge_fractional_percentages() {
        // Fractional values are rounded (per {:.0} format specifier)
        // Rust uses banker's rounding (round half to even)
        assert_eq!(format_context_gauge(42.7), "🌕 43%"); // 43% is in 0-51% range
        assert_eq!(format_context_gauge(0.4), "🌕 0%");
        assert_eq!(format_context_gauge(0.5), "🌕 0%"); // banker's rounding: 0.5 rounds to even (0)
        assert_eq!(format_context_gauge(1.5), "🌕 2%"); // banker's rounding: 1.5 rounds to even (2)
        assert_eq!(format_context_gauge(99.9), "🌑 100%");
    }

    #[test]
    fn test_context_gauge_edge_cases() {
        // Negative values: symbol clamps to bright (low usage), but display shows original value
        assert_eq!(format_context_gauge(-5.0), "🌕 -5%");
        assert_eq!(format_context_gauge(-0.1), "🌕 -0%"); // rounds to -0%

        // Values over 100%: symbol clamps to dark (high usage), but display shows original value
        assert_eq!(format_context_gauge(105.0), "🌑 105%");
        assert_eq!(format_context_gauge(150.0), "🌑 150%");
    }

    #[test]
    fn test_claude_code_context_parse_with_context_window() {
        let json = r#"{
            "workspace": {"current_dir": "/tmp/test"},
            "model": {"display_name": "Opus"},
            "context_window": {"used_percentage": 42.5}
        }"#;

        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert_eq!(ctx.current_dir, "/tmp/test");
        assert_eq!(ctx.model_name, Some("Opus".to_string()));
        assert_eq!(ctx.context_used_percentage, Some(42.5));
    }

    #[test]
    fn test_claude_code_context_parse_missing_context_window() {
        // context_window is optional
        let json = r#"{
            "workspace": {"current_dir": "/tmp/test"},
            "model": {"display_name": "Opus"}
        }"#;

        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert_eq!(ctx.context_used_percentage, None);
    }

    #[test]
    fn test_claude_code_context_parse_context_window_missing_percentage() {
        // context_window can exist without used_percentage
        let json = r#"{
            "workspace": {"current_dir": "/tmp/test"},
            "context_window": {}
        }"#;

        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert_eq!(ctx.context_used_percentage, None);
    }

    // --- Rate-limit pace prediction ---

    #[test]
    fn test_erf_matches_reference_values() {
        // Reference values from Abramowitz & Stegun Table 7.1; A&S 7.1.26
        // claims |error| < 1.5e-7.
        let cases = [
            (0.0, 0.0),
            (0.5, 0.520_499_877_8),
            (1.0, 0.842_700_792_9),
            (2.0, 0.995_322_265_0),
            (-1.0, -0.842_700_792_9),
        ];
        for (x, expected) in cases {
            assert!(
                (erf(x) - expected).abs() < 1e-6,
                "erf({x}): expected {expected}, got {}",
                erf(x)
            );
        }
        // Tail saturates.
        assert!((erf(5.0) - 1.0).abs() < 1e-7);
        assert!((erf(-5.0) + 1.0).abs() < 1e-7);
    }

    #[test]
    fn test_standard_normal_cdf_known_points() {
        let cases = [
            (0.0, 0.5),
            (1.0, 0.841_344_746),
            (-1.0, 0.158_655_254),
            (1.96, 0.975_002_105),
            (-1.96, 0.024_997_895),
        ];
        for (z, expected) in cases {
            assert!(
                (standard_normal_cdf(z) - expected).abs() < 1e-5,
                "phi({z}): expected {expected}, got {}",
                standard_normal_cdf(z)
            );
        }
    }

    #[test]
    fn test_p_over_boundary_cases() {
        // t = 1: deterministic.
        assert_eq!(p_over(0.5, 1.0, &FIVE_HOUR_PRIORS), 0.0);
        assert_eq!(p_over(1.0, 1.0, &FIVE_HOUR_PRIORS), 1.0);
        assert_eq!(p_over(1.5, 1.0, &FIVE_HOUR_PRIORS), 1.0);

        // t = 0: predictive is the prior, so u doesn't matter.
        let p0 = p_over(0.0, 0.0, &FIVE_HOUR_PRIORS);
        let p1 = p_over(0.9, 0.0, &FIVE_HOUR_PRIORS);
        assert!((p0 - p1).abs() < 1e-9);
        // m0 < 1 means the prior expects to come in under the cap.
        assert!(p0 < 0.5);
    }

    #[test]
    fn test_p_over_matches_prototype_values() {
        // Values computed by the Python prototype (.tmp/rate_limit_pace.py)
        // with the same priors. Tolerance covers the A&S erf error and
        // round-off in either implementation.
        let cases: &[(f64, f64, &WindowPriors, f64, &str)] = &[
            (0.05, 0.03, &FIVE_HOUR_PRIORS, 0.415, "5%@3% on 5h"),
            (0.30, 0.20, &FIVE_HOUR_PRIORS, 0.59, "30%@20% on 5h"),
            (0.50, 0.40, &FIVE_HOUR_PRIORS, 0.61, "50%@40% on 5h"),
            (0.80, 0.60, &FIVE_HOUR_PRIORS, 0.82, "80%@60% on 5h"),
            (0.50, 0.30, &SEVEN_DAY_PRIORS, 0.83, "50%@30% on 7d"),
            (0.30, 0.20, &SEVEN_DAY_PRIORS, 0.63, "30%@20% on 7d"),
        ];
        for &(u, t, p, expected, label) in cases {
            let got = p_over(u, t, p);
            assert!(
                (got - expected).abs() < 0.02,
                "{label}: expected ~{expected:.3}, got {got:.3}"
            );
        }
    }

    #[test]
    fn test_p_over_monotonic_in_u() {
        // Holding t and priors fixed, P(over) is non-decreasing in u.
        let mut prev = 0.0;
        for u_pct in 0..=100 {
            let u = u_pct as f64 / 100.0;
            let p = p_over(u, 0.5, &FIVE_HOUR_PRIORS);
            assert!(
                p >= prev - 1e-9,
                "non-monotone at u={u}: prev={prev}, p={p}"
            );
            prev = p;
        }
    }

    #[test]
    fn test_format_clock_renders_12h_and_elides_zero_minutes() {
        use chrono::TimeZone;
        let cases: &[(u32, u32, &str)] = &[
            (15, 0, "3pm"),
            (17, 45, "5:45pm"),
            (0, 0, "12am"),
            (12, 0, "12pm"),
            (1, 5, "1:05am"),
            (23, 59, "11:59pm"),
        ];
        for &(h, m, expected) in cases {
            let d = chrono::Utc.with_ymd_and_hms(2026, 5, 23, h, m, 0).unwrap();
            assert_eq!(format_clock(&d, ClockFormat::H12), expected, "h={h} m={m}");
        }
    }

    #[test]
    fn test_format_clock_renders_24h_always_with_minutes_and_zero_pad() {
        use chrono::TimeZone;
        // 24h never elides minutes (`15:00`, not `15`) and zero-pads the hour
        // (`09:00`, not `9:00`) so the digit count stays constant — both are
        // the everyday written form in 24h locales.
        let cases: &[(u32, u32, &str)] = &[
            (15, 0, "15:00"),
            (17, 45, "17:45"),
            (0, 0, "00:00"),
            (9, 5, "09:05"),
            (23, 59, "23:59"),
        ];
        for &(h, m, expected) in cases {
            let d = chrono::Utc.with_ymd_and_hms(2026, 5, 23, h, m, 0).unwrap();
            assert_eq!(format_clock(&d, ClockFormat::H24), expected, "h={h} m={m}");
        }
    }

    #[test]
    fn test_classify_locale_picks_12h_for_us_canada_philippines_only() {
        // The small set where 12h is the everyday written form.
        for loc in [
            "en_US",
            "en_US.UTF-8",
            "en_PH.UTF-8",
            "en_CA.UTF-8",
            "en_US.UTF-8@posix",
        ] {
            assert_eq!(classify_locale(loc), ClockFormat::H12, "{loc}");
        }
        // Everything else — other English variants, other languages, POSIX
        // C, and unset — falls through to 24h.
        for loc in [
            "en_GB",
            "en_GB.UTF-8",
            "en_AU.UTF-8",
            "fr_FR.UTF-8",
            "de_DE.UTF-8",
            "ja_JP.UTF-8",
            "C",
            "POSIX",
            "",
        ] {
            assert_eq!(classify_locale(loc), ClockFormat::H24, "{loc}");
        }
    }

    #[test]
    fn test_format_window_bounds_five_hour_is_clock_only() {
        use chrono::TimeZone;
        // resets_at = 2026-05-23 15:00 UTC, window = 5h → start = 10:00 UTC.
        let resets_at = chrono::Utc
            .with_ymd_and_hms(2026, 5, 23, 15, 0, 0)
            .unwrap()
            .timestamp();
        assert_eq!(
            format_window_bounds(resets_at, FIVE_HOUR_SECS, &chrono::Utc, ClockFormat::H12),
            "10am\u{2013}3pm"
        );
        assert_eq!(
            format_window_bounds(resets_at, FIVE_HOUR_SECS, &chrono::Utc, ClockFormat::H24),
            "10:00\u{2013}15:00"
        );
    }

    #[test]
    fn test_format_window_bounds_seven_day_is_weekday_with_end_time() {
        use chrono::TimeZone;
        // 2026-01-05 is a Monday; resets Mon 15:00 UTC, window 7d → start
        // prev Mon 15:00 UTC. Both endpoints are Monday.
        let resets_at = chrono::Utc
            .with_ymd_and_hms(2026, 1, 5, 15, 0, 0)
            .unwrap()
            .timestamp();
        assert_eq!(
            format_window_bounds(resets_at, SEVEN_DAY_SECS, &chrono::Utc, ClockFormat::H12),
            "Mon\u{2013}Mon 3pm"
        );
        assert_eq!(
            format_window_bounds(resets_at, SEVEN_DAY_SECS, &chrono::Utc, ClockFormat::H24),
            "Mon\u{2013}Mon 15:00"
        );
    }

    fn make_reading(
        used_pct: f64,
        t_elapsed: f64,
        priors: &'static WindowPriors,
        now: i64,
        window_secs: i64,
    ) -> RateLimitReading {
        let resets_at = now + ((1.0 - t_elapsed) * window_secs as f64).round() as i64;
        RateLimitReading {
            name: if window_secs == FIVE_HOUR_SECS {
                "five_hour"
            } else {
                "seven_day"
            },
            used_percentage: used_pct,
            resets_at,
            window_secs,
            priors,
        }
    }

    #[test]
    fn test_select_binding_window_empty() {
        assert!(select_binding_window(&[], 1_700_000_000).is_none());
    }

    #[test]
    fn test_select_binding_window_below_threshold_hides() {
        let now = 1_700_000_000_i64;
        // 5%@3% on the 5h window: P ~ 42%, below the 50% trigger.
        let r = make_reading(5.0, 0.03, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS);
        assert!(select_binding_window(&[r], now).is_none());
    }

    #[test]
    fn test_select_binding_window_visible_single() {
        let now = 1_700_000_000_i64;
        // 80%@60% on 5h: P ~ 82%, above threshold.
        let r = make_reading(80.0, 0.60, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS);
        let sel = select_binding_window(std::slice::from_ref(&r), now);
        assert!(sel.is_some());
        assert_eq!(sel.unwrap().used_percentage, 80.0);
    }

    #[test]
    fn test_select_binding_window_logs_at_debug() {
        use tracing::Subscriber;
        use tracing_subscriber::Registry;
        use tracing_subscriber::layer::{Layer, SubscriberExt};

        // The per-window debug line's format args are lazily skipped unless a
        // DEBUG-level subscriber is active; installing one forces them to
        // evaluate. The not-yet-started window (negative elapsed, clamped to
        // 0) is the case the `t.max(0.001)` division guard exists for.
        struct Sink;
        impl<S: Subscriber> Layer<S> for Sink {}

        let now = 1_700_000_000_i64;
        let readings = [
            make_reading(80.0, 0.60, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS),
            make_reading(5.0, -0.10, &SEVEN_DAY_PRIORS, now, SEVEN_DAY_SECS),
        ];
        let subscriber = Registry::default().with(Sink);
        let sel =
            tracing::subscriber::with_default(subscriber, || select_binding_window(&readings, now));
        assert_eq!(sel.unwrap().used_percentage, 80.0);
    }

    #[test]
    fn test_select_binding_window_picks_worse_of_two() {
        let now = 1_700_000_000_i64;
        let readings = [
            make_reading(50.0, 0.30, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS),
            make_reading(80.0, 0.40, &SEVEN_DAY_PRIORS, now, SEVEN_DAY_SECS),
        ];
        let sel = select_binding_window(&readings, now);
        assert!(sel.is_some());
        // 7d is worse-projected — wins.
        assert_eq!(sel.unwrap().used_percentage, 80.0);
    }

    #[test]
    fn test_select_binding_window_filters_below_threshold() {
        let now = 1_700_000_000_i64;
        let readings = [
            make_reading(5.0, 0.03, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS),
            make_reading(50.0, 0.30, &SEVEN_DAY_PRIORS, now, SEVEN_DAY_SECS),
        ];
        let sel = select_binding_window(&readings, now);
        assert!(sel.is_some());
        assert_eq!(sel.unwrap().used_percentage, 50.0);
    }

    #[test]
    fn test_format_rate_limit_segment_format_string() {
        let now = 1_700_000_000_i64;
        // u=0.8 used over t=0.6 of the window ⇒ pace = u/t ≈ 1.33 → "1.3×".
        let r = make_reading(80.0, 0.60, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS);
        let out =
            format_rate_limit_segment(std::slice::from_ref(&r), now).expect("should be visible");
        // Strip ANSI before asserting on the visible characters — the segment
        // is colour-wrapped (the depth grades severity; see
        // `test_pace_color_deepens_with_lockout`).
        let visible = out.ansi_strip();
        assert!(
            visible.starts_with("1.3×(") && visible.ends_with(')'),
            "unexpected format: {visible:?}"
        );
    }

    #[test]
    fn test_format_rate_limit_segment_near_cap_shows_used_pct() {
        let now = 1_700_000_000_i64;
        // Above 90% used the displayed number switches from pace to used %:
        // remaining headroom, not speed, is the actionable quantity there.
        let r = make_reading(95.0, 0.60, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS);
        let out =
            format_rate_limit_segment(std::slice::from_ref(&r), now).expect("should be visible");
        let visible = out.ansi_strip();
        assert!(
            visible.starts_with("95%(") && visible.ends_with(')'),
            "unexpected format: {visible:?}"
        );
        // Exactly 90% stays on the pace form — the switch is strictly above.
        let r = make_reading(90.0, 0.60, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS);
        let out =
            format_rate_limit_segment(std::slice::from_ref(&r), now).expect("should be visible");
        let visible = out.ansi_strip();
        assert!(
            visible.starts_with("1.5×("),
            "unexpected format: {visible:?}"
        );
    }

    #[test]
    fn test_format_rate_limit_segment_hidden() {
        let now = 1_700_000_000_i64;
        let r = make_reading(5.0, 0.03, &FIVE_HOUR_PRIORS, now, FIVE_HOUR_SECS);
        assert!(format_rate_limit_segment(&[r], now).is_none());
    }

    #[test]
    fn test_expected_lockout_bounds_and_monotonicity() {
        // A fraction of the window is always in [0, 1].
        for &(u, t) in &[
            (0.10, 0.10),
            (0.50, 0.40),
            (0.80, 0.60),
            (0.95, 0.90),
            (0.99, 0.99),
        ] {
            let l = expected_lockout(u, t, &SEVEN_DAY_PRIORS);
            assert!(
                (0.0..=1.0).contains(&l),
                "lockout out of range at u={u}, t={t}: {l}"
            );
        }
        // More used at the same elapsed ⇒ higher posterior rate and less
        // headroom ⇒ earlier projected cross ⇒ strictly more lockout.
        let lo = expected_lockout(0.40, 0.50, &SEVEN_DAY_PRIORS);
        let hi = expected_lockout(0.80, 0.50, &SEVEN_DAY_PRIORS);
        assert!(
            hi > lo,
            "expected more lockout at higher usage: {lo} vs {hi}"
        );
        // Past the reset there is nothing left to lock out.
        assert_eq!(expected_lockout(1.2, 1.0, &SEVEN_DAY_PRIORS), 0.0);
    }

    #[test]
    fn test_expected_lockout_small_for_marginal_cross() {
        // At the show boundary (P(over) ≈ 0.5) the projected cross lands near
        // the reset, so the lockout *fraction* stays modest — the metric
        // tracks confidence rather than screaming, the same on either window.
        // (Whether that reads as mild then depends on the window via
        // `lockout_cost`.) A 30%@20% seven-day reading is just over the gate.
        let l = expected_lockout(0.30, 0.20, &SEVEN_DAY_PRIORS);
        assert!(
            l < 0.20,
            "a marginal cross should give a small lockout fraction: {l}"
        );
    }

    #[test]
    fn test_pace_color_deepens_with_lockout() {
        // Anchor on the 5-hour window, where `lockout_cost`'s weight is 1, so
        // cost equals the fraction and the tier cutoffs are 0.10 / 0.30.
        let dim = colorize_pace("X", 0.05, FIVE_HOUR_SECS);
        let dim_yellow = colorize_pace("X", 0.20, FIVE_HOUR_SECS);
        let yellow = colorize_pace("X", 0.50, FIVE_HOUR_SECS);
        // Three distinct renderings of the same text, deepening with severity.
        assert_ne!(dim, dim_yellow);
        assert_ne!(dim_yellow, yellow);
        for s in [&dim, &dim_yellow, &yellow] {
            assert_eq!(s.ansi_strip(), "X");
        }
        // Yellow fg is SGR 33; the faint attribute is SGR 2. The bottom tier
        // is faint with no colour; the top tier is yellow; the middle is both.
        assert!(
            !dim.contains("33"),
            "dim tier should carry no colour: {dim:?}"
        );
        assert!(
            yellow.contains("33"),
            "top tier should be yellow: {yellow:?}"
        );
        assert!(
            dim_yellow.contains("33"),
            "middle tier should be yellow too: {dim_yellow:?}"
        );
    }

    #[test]
    fn test_pace_cost_weights_longer_window_heavier() {
        // The same lockout fraction is more severe on the longer window. The
        // 5h window keeps weight 1; the 7d window's √(7d/5h) ≈ 5.8 weight lifts
        // a fraction that's merely dim on 5h to full yellow on the week.
        let frac = 0.06;
        let five_h = colorize_pace("x", frac, FIVE_HOUR_SECS);
        let seven_d = colorize_pace("x", frac, SEVEN_DAY_SECS);
        // 5h: cost = 0.06 < 0.10 → dim (no colour). 7d: cost ≈ 0.35 → yellow.
        assert!(
            !five_h.contains("33"),
            "0.06 on 5h should be dim: {five_h:?}"
        );
        assert!(
            seven_d.contains("33"),
            "0.06 on 7d should be coloured: {seven_d:?}"
        );
        // Cost is monotonic in window length, and the 5h anchor is unweighted.
        assert!(lockout_cost(frac, SEVEN_DAY_SECS) > lockout_cost(frac, FIVE_HOUR_SECS));
        assert_eq!(lockout_cost(0.3, FIVE_HOUR_SECS), 0.3);
    }

    #[test]
    fn test_parse_rate_limits_both_windows() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{
                "rate_limits": {
                    "five_hour": {"used_percentage": 23.5, "resets_at": 1738425600},
                    "seven_day": {"used_percentage": 41.2, "resets_at": 1738857600}
                }
            }"#,
        )
        .unwrap();
        let limits = parse_rate_limits(&v);
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].used_percentage, 23.5);
        assert_eq!(limits[0].resets_at, 1738425600);
        assert_eq!(limits[0].window_secs, FIVE_HOUR_SECS);
        assert_eq!(limits[1].used_percentage, 41.2);
        assert_eq!(limits[1].resets_at, 1738857600);
        assert_eq!(limits[1].window_secs, SEVEN_DAY_SECS);
    }

    #[test]
    fn test_parse_rate_limits_one_window_present() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{
                "rate_limits": {
                    "five_hour": {"used_percentage": 23.5, "resets_at": 1738425600}
                }
            }"#,
        )
        .unwrap();
        let limits = parse_rate_limits(&v);
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].window_secs, FIVE_HOUR_SECS);
    }

    #[test]
    fn test_parse_rate_limits_absent() {
        let v: serde_json::Value = serde_json::from_str(r#"{}"#).unwrap();
        assert!(parse_rate_limits(&v).is_empty());
    }

    #[test]
    fn test_parse_rate_limits_partial_window_dropped() {
        // Each window needs both used_percentage and resets_at; otherwise
        // it's treated as absent rather than half-parsed.
        let v: serde_json::Value = serde_json::from_str(
            r#"{
                "rate_limits": {
                    "five_hour": {"used_percentage": 23.5},
                    "seven_day": {"resets_at": 1738857600}
                }
            }"#,
        )
        .unwrap();
        assert!(parse_rate_limits(&v).is_empty());
    }

    #[test]
    fn test_claude_code_context_parse_with_rate_limits() {
        let json = r#"{
            "workspace": {"current_dir": "/tmp/test"},
            "rate_limits": {
                "five_hour": {"used_percentage": 23.5, "resets_at": 1738425600},
                "seven_day": {"used_percentage": 41.2, "resets_at": 1738857600}
            }
        }"#;
        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert_eq!(ctx.rate_limits.len(), 2);
    }

    #[test]
    fn test_claude_code_context_parse_no_rate_limits() {
        let json = r#"{"workspace": {"current_dir": "/tmp/test"}}"#;
        let ctx = ClaudeCodeContext::parse(json).expect("should parse");
        assert!(ctx.rate_limits.is_empty());
    }
}
