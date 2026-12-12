//! The four tabs of /status: the session, the settings, the quotas and usage, and the
//! history of the last weeks. Everything is read from the daemon; nothing is edited here.
use super::theme::{self, BLUE, FAINT, GREEN, HINT, MUTED, RED, STRONG, TEXT, YELLOW};
use super::wrap::{pad, truncate, width, wrap};
use super::{activity, app::App, chrome, dialog, sessions};
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use serde_json::Value;
use std::collections::BTreeMap;

pub const SLOT_MS: i64 = 15 * 60_000;
pub const DAY_MS: i64 = 24 * 60 * 60_000;
/// What /status reads of the past: fourteen whole weeks, under the daemon's 100 days.
pub const HISTORY_DAYS: i64 = 98;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StatusRead {
    Account,
    Usage,
    Journal,
    /// The engine's last breakdown of its context (`engine.<id>.context`).
    Context,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Tab {
    #[default]
    Status,
    Config,
    Usage,
    Stats,
}

const TABS: [Tab; 4] = [Tab::Status, Tab::Config, Tab::Usage, Tab::Stats];

impl Tab {
    fn name(self) -> &'static str {
        match self {
            Tab::Status => tr!("Status", "État"),
            Tab::Config => tr!("Config", "Réglages"),
            Tab::Usage => tr!("Usage", "Usage"),
            Tab::Stats => tr!("Stats", "Stats"),
        }
    }
}

/// The days the numbers of the Stats tab count.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Period {
    #[default]
    All,
    Week,
    Month,
}

impl Period {
    fn days(self) -> i64 {
        match self {
            Period::All => HISTORY_DAYS,
            Period::Week => 7,
            Period::Month => 30,
        }
    }

    fn name(self) -> String {
        match self {
            Period::All => trf!("Last {HISTORY_DAYS} days", "{HISTORY_DAYS} derniers jours"),
            Period::Week => tr!("Last 7 days", "7 derniers jours").to_owned(),
            Period::Month => tr!("Last 30 days", "30 derniers jours").to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusReport {
    pub id: u64,
    pub pending: usize,
    pub account: Value,
    pub usage: Value,
    pub journal: Value,
    pub context: Value,
    pub tab: Tab,
    pub period: Period,
}

type Spans = Vec<Span<'static>>;

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.is_empty())
}

fn said(text: impl Into<String>, color: Color) -> Spans {
    vec![Span::styled(text.into(), theme::on_canvas(color))]
}

fn heading(title: &str) -> Line<'static> {
    Line::styled(
        title.to_owned(),
        theme::on_canvas(TEXT).add_modifier(Modifier::BOLD),
    )
}

/// Rows `label  value`, the values in one column. A row without a label nor a value is a
/// blank one, between two groups.
fn fields(rows: Vec<(String, Spans)>) -> Vec<Line<'static>> {
    fields_within(rows, usize::MAX)
}

/// As [`fields`], a value of one span wider than what `room` columns leave it wrapped at
/// its spaces onto the rows under it, in its column: the box neither wraps nor scrolls
/// sideways, and its vertical scroll counts those rows.
fn fields_within(rows: Vec<(String, Spans)>, room: usize) -> Vec<Line<'static>> {
    let column = rows.iter().map(|row| width(&row.0)).max().unwrap_or(0) + 2;
    let mut lines = Vec::new();
    for (label, value) in rows {
        if label.is_empty() && value.is_empty() {
            lines.push(Line::default());
            continue;
        }
        let label = Span::styled(
            pad(&label, column),
            theme::on_canvas(TEXT).add_modifier(Modifier::BOLD),
        );
        let left = room.saturating_sub(column).max(1);
        match value.as_slice() {
            [span] if span.width() > left => {
                for (at, part) in wrap(&span.content, left).into_iter().enumerate() {
                    let label = match at {
                        0 => label.clone(),
                        _ => Span::raw(" ".repeat(column)),
                    };
                    lines.push(Line::from(vec![label, Span::styled(part, span.style)]));
                }
            }
            _ => lines.push(Line::from([vec![label], value].concat())),
        }
    }
    lines
}

fn group(lines: &mut Vec<Line<'static>>, title: Option<&str>, rows: Vec<Line<'static>>) {
    if rows.is_empty() {
        return;
    }
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    lines.extend(title.map(heading));
    lines.extend(rows);
}

/// A gauge of `cells` cells, `used` percent of it filled: red from 90, yellow from 70.
fn bar(used: f64, cells: usize) -> Spans {
    let color = match used {
        used if used >= 90.0 => RED,
        used if used >= 70.0 => YELLOW,
        _ => MUTED,
    };
    gauge(used, cells, color)
}

pub(super) fn gauge(percent: f64, cells: usize, color: Color) -> Spans {
    let filled = (percent.clamp(0.0, 100.0) / 100.0 * cells as f64).round() as usize;
    vec![
        Span::styled("█".repeat(filled), theme::on_canvas(color)),
        Span::styled("░".repeat(cells - filled), theme::on_canvas(FAINT)),
    ]
}

/// `1.2k`, `3.4M`, `5.6B`: a count in three figures.
fn short(value: u64) -> String {
    let (scaled, unit) = match value {
        0..=999 => return value.to_string(),
        1_000..=999_999 => (value as f64 / 1e3, "k"),
        1_000_000..=999_999_999 => (value as f64 / 1e6, "M"),
        _ => (value as f64 / 1e9, tr!("B", "Md")),
    };
    let figure = format!("{scaled:.1}");
    let figure = figure
        .strip_suffix(".0")
        .unwrap_or(&figure)
        .replace('.', tr!(".", ","));
    trf!("{figure}{unit}", "{figure} {unit}")
}

/// What fills the context, one row a category the engine named, as its last report after
/// a turn says it (Claude Code's `/context`): `◆ Messages  1.3k tokens (0.5%)`, the share
/// of the window it gave. Nothing when the journal has no such report, or it names no
/// category: an engine that reports a total only (Codex, ACP agents) is not split here.
fn context_breakdown(journal: &Value) -> Vec<Line<'static>> {
    let event = match journal {
        Value::Array(rows) => rows.first().unwrap_or(&Value::Null),
        other => other,
    };
    let report = &event["payload"];
    let most = report["maxTokens"].as_f64().filter(|most| *most > 0.0);
    let mut rows = Vec::new();
    for category in report["categories"].as_array().into_iter().flatten() {
        let (Some(name), Some(tokens)) = (
            text(category, "name").or_else(|| text(category, "id")),
            category["tokens"].as_u64(),
        ) else {
            continue;
        };
        let mut value = said(trf!("{} tokens", "{} jetons", short(tokens)), TEXT);
        if let Some(most) = most {
            let share = tokens as f64 * 100.0 / most;
            let share = format!("{share:.1}").replace('.', tr!(".", ","));
            value.extend(said(trf!("  ({share}%)", "  ({share} %)"), MUTED));
        }
        rows.push((format!("◆ {name}"), value));
    }
    fields(rows)
}

fn reset(at: i64, now: i64) -> String {
    if at <= now {
        let ago = sessions::ago(at, now);
        return trf!("reset {ago}", "réinitialisé {ago}");
    }
    let minutes = at.saturating_sub(now).saturating_add(59_999) / 60_000;
    let (days, hours, minutes) = (minutes / 1440, minutes % 1440 / 60, minutes % 60);
    match (days, hours) {
        (0, 0) => trf!(
            "resets in {minutes} min",
            "réinitialisation dans {minutes} min"
        ),
        (0, _) => trf!(
            "resets in {hours} h {minutes:02} min",
            "réinitialisation dans {hours} h {minutes:02} min"
        ),
        _ => trf!(
            "resets in {days} d {hours} h",
            "réinitialisation dans {days} j {hours} h"
        ),
    }
}

/// A quota window in three rows: its name, a gauge of `cells` cells with the share used, and
/// when it resets. `named` replaces its name (the rate limit notice in words, in its colour).
/// Nothing for a window with neither a share nor a reset time; no share once it reset.
fn window_lines(
    window: &Value,
    named: Option<(String, Color)>,
    cells: usize,
    now: i64,
) -> Vec<Line<'static>> {
    let Some(name) = text(window, "limit").or_else(|| text(window, "id")) else {
        return Vec::new();
    };
    let at = window["resetsAtMs"].as_i64();
    let used = window["used"]
        .as_f64()
        .filter(|_| at.is_none_or(|at| at > now));
    if used.is_none() && at.is_none() {
        return Vec::new();
    }
    let mut lines = vec![match named {
        Some((said, color)) => {
            Line::styled(said, theme::on_canvas(color).add_modifier(Modifier::BOLD))
        }
        None => heading(&limit_name(name)),
    }];
    if let Some(used) = used {
        let mut gauge = bar(used, cells);
        let shown = used.clamp(0.0, 100.0);
        gauge.extend(said(
            trf!("  {shown:.0}% used", "  {shown:.0} % utilisé"),
            TEXT,
        ));
        lines.push(Line::from(gauge));
    }
    if let Some(at) = at {
        let mut text = reset(at, now);
        if let Some(first) = text.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        lines.push(Line::from(said(text, MUTED)));
    }
    lines
}

/// The engine's last rate limit notice (`seven_day: allowed_warning`) in words: the window by
/// its name, then how far it is used up. The raw text when it does not parse.
pub fn limit_words(raw: &str) -> String {
    let Some((window, state)) = raw.split_once(": ") else {
        return raw.to_owned();
    };
    let state = match state {
        "allowed_warning" => tr!("almost used up", "presque épuisée"),
        "rejected" => tr!("used up", "épuisée"),
        _ => return raw.to_owned(),
    };
    format!("{} {state}", limit_name(window))
}

/// The most-used reported quota window that is still current.
pub(super) fn status_quota(account: &Value, now: i64) -> Option<String> {
    let (name, used) = account["windows"]
        .as_array()?
        .iter()
        .filter(|window| window["resetsAtMs"].as_i64().is_none_or(|at| at > now))
        .filter_map(|window| {
            let name = text(window, "limit").or_else(|| text(window, "id"))?;
            Some((name, window["used"].as_f64()?.clamp(0.0, 100.0)))
        })
        .max_by(|(_, a), (_, b)| a.total_cmp(b))?;
    let name = limit_name(name);
    Some(trf!(
        "{name}: {used:.0}% used",
        "{name} : {used:.0} % utilisé"
    ))
}

/// The sidebar's Quotas group, `room` columns wide: the account's windows as read after the
/// engine's last rate limit notice, the window it named in its words and colour (`YELLOW`,
/// `RED` once refused). The notice alone while that read is missing or names no such window.
pub fn quota_lines(account: &Value, limit: &str, room: usize, now: i64) -> Vec<Line<'static>> {
    let color = match limit.contains("rejected") {
        true => RED,
        false => YELLOW,
    };
    let noticed = limit.split_once(": ").map(|(window, _)| window);
    let cells = room.saturating_sub(16).clamp(6, 20);
    let mut rows = Vec::new();
    let mut matched = false;
    for window in account["windows"].as_array().into_iter().flatten() {
        let named = (noticed.is_some() && text(window, "limit") == noticed)
            .then(|| (truncate(&limit_words(limit), room), color));
        let lines = window_lines(window, named.clone(), cells, now);
        matched |= named.is_some() && !lines.is_empty();
        rows.extend(lines);
    }
    let mut lines = vec![heading(tr!("Quotas", "Quotas"))];
    if !matched {
        lines.push(Line::styled(
            truncate(&limit_words(limit), room),
            theme::on_canvas(color),
        ));
    }
    lines.extend(rows);
    lines
}

/// A quota window as the provider names it, said in words when orcli knows it.
fn limit_name(raw: &str) -> String {
    let model = |model: &str| {
        let mut name = model.replace('_', " ");
        if let Some(first) = name.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        name
    };
    match raw {
        "five_hour" | "primary" => tr!("5-hour limit", "Limite sur 5 heures").to_owned(),
        "seven_day" | "secondary" => tr!("Weekly limit", "Limite de la semaine").to_owned(),
        raw => match raw.strip_prefix("seven_day_") {
            Some(of) => {
                let model = model(of);
                trf!("Weekly limit ({model})", "Limite de la semaine ({model})")
            }
            None => raw.to_owned(),
        },
    }
}

/// Days since 1970-01-01 as `(year, month, day)`, in the proleptic Gregorian calendar.
fn civil(days: i64) -> (i64, usize, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month as usize, day)
}

fn month(month: usize) -> &'static str {
    let names: [&str; 12] = match crate::i18n::lang() {
        crate::i18n::Lang::En => [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ],
        crate::i18n::Lang::Fr => [
            "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
            "nov.", "déc.",
        ],
    };
    names[(month + 11) % 12]
}

fn date(days: i64) -> String {
    let (_, at, day) = civil(days);
    let month = month(at);
    trf!("{month} {day}", "{day} {month}")
}

/// What a period used: per provider, then per model under it.
struct Used {
    label: String,
    model: bool,
    input: u64,
    output: u64,
    usd: Option<f64>,
}

/// `only`: the one provider to count, the engine's own; `None` counts every provider.
fn used(usage: &Value, days: i64, only: Option<&str>) -> Vec<Used> {
    let Some(until) = usage["untilMs"].as_i64() else {
        return Vec::new();
    };
    let from = until.saturating_sub(days * DAY_MS);
    // Per provider (no model), then per model of a provider: input, output, cost.
    type Totals<'a> = BTreeMap<(&'a str, Option<&'a str>), (u64, u64, Option<f64>)>;
    let mut totals: Totals = BTreeMap::new();
    for bucket in usage["buckets"].as_array().into_iter().flatten() {
        let (Some(slot), Some(provider), Some(input), Some(output)) = (
            bucket["slotStartMs"].as_i64(),
            text(bucket, "provider"),
            bucket["input"].as_u64(),
            bucket["output"].as_u64(),
        ) else {
            continue;
        };
        if !(from..until).contains(&slot) || only.is_some_and(|only| only != provider) {
            continue;
        }
        // The daemon separates cached prompt tokens from the uncached input.
        let Some(input) = ["cacheRead", "cacheWrite", "cacheWriteLong"]
            .into_iter()
            .try_fold(input, |input, field| {
                bucket[field]
                    .as_u64()
                    .map(|cached| input.saturating_add(cached))
            })
        else {
            continue;
        };
        let model = text(bucket, "model");
        for key in [(provider, None)]
            .into_iter()
            .chain(model.map(|model| (provider, Some(model))))
        {
            let total = totals.entry(key).or_default();
            total.0 = total.0.saturating_add(input);
            total.1 = total.1.saturating_add(output);
            if let Some(usd) = bucket["costUsd"].as_f64() {
                total.2 = Some(total.2.unwrap_or(0.0) + usd);
            }
        }
    }
    totals
        .into_iter()
        .map(|((provider, model), (input, output, usd))| Used {
            label: model.unwrap_or(provider).to_owned(),
            model: model.is_some(),
            input,
            output,
            usd,
        })
        .collect()
}

fn used_rows(usage: &Value, days: i64, only: Option<&str>) -> Vec<Line<'static>> {
    let mut used = used(usage, days, only);
    if only.is_some() {
        // One provider: its models, then their total when there are several.
        let models = used.iter().filter(|row| row.model).count();
        used.retain(|row| row.model || models > 1);
        used.sort_by_key(|row| !row.model);
        for row in &mut used {
            if !row.model {
                row.label = tr!("Total", "Total").to_owned();
            }
            row.model = models > 1 && row.model;
        }
    }
    let rows = used
        .into_iter()
        .map(|row| {
            let label = match row.model && only.is_none() {
                true => format!("  {}", row.label),
                false => row.label,
            };
            let (input, output) = (short(row.input), short(row.output));
            let mut value = said(
                trf!(
                    "{input} in · {output} out",
                    "{input} entrants · {output} sortants"
                ),
                if row.model { MUTED } else { TEXT },
            );
            if let Some(usd) = row.usd {
                let cost = activity::dollars(usd);
                value.extend(said(format!(" · {cost}"), MUTED));
            }
            (label, value)
        })
        .collect();
    fields(rows)
}

impl StatusReport {
    /// The next tab, or the previous one, around the ends.
    pub fn turn(&mut self, forward: bool) {
        let at = TABS.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        let step = if forward { 1 } else { TABS.len() - 1 };
        self.tab = TABS[(at + step) % TABS.len()];
    }

    /// The next period of the Stats tab; the other tabs have none.
    pub fn next_period(&mut self) {
        if self.tab == Tab::Stats {
            self.period = match self.period {
                Period::All => Period::Week,
                Period::Week => Period::Month,
                Period::Month => Period::All,
            };
        }
    }

    pub fn on_stats(&self) -> bool {
        self.tab == Tab::Stats
    }

    /// The row of tabs, as Grok's: the open one bold `TEXT`, the others `HINT`.
    pub fn tabs(&self) -> Line<'static> {
        let mut spans = Vec::new();
        for tab in TABS {
            let style = match tab == self.tab {
                true => theme::bold(TEXT).bg(theme::color(theme::CANVAS)),
                false => theme::on_canvas(HINT),
            };
            spans.push(Span::styled(" ", theme::on_canvas(HINT)));
            spans.push(Span::styled(tab.name(), style));
            spans.push(Span::styled(" ", theme::on_canvas(HINT)));
        }
        Line::from(spans)
    }

    /// The open tab, for a box `room` columns wide.
    pub fn rows(&self, app: &App, now: i64, room: usize) -> Vec<Line<'static>> {
        let mut lines = match self.tab {
            Tab::Status => self.status_tab(app, room),
            Tab::Config => config_tab(app),
            Tab::Usage => self.usage_tab(app, now, room),
            Tab::Stats => self.stats_tab(),
        };
        if self.pending > 0 && self.tab != Tab::Config {
            lines.push(Line::default());
            lines.push(Line::from(said(
                tr!("asking the harness…", "interrogation du harness…"),
                MUTED,
            )));
        }
        lines
    }

    fn status_tab(&self, app: &App, room: usize) -> Vec<Line<'static>> {
        let [model, effort, speed] = app.status_selection(&self.journal);
        let placement = match app.settings.placement.as_deref() {
            _ if app.own_folder.is_some() => Some(tr!(
                "no project, a folder of its own",
                "sans projet, un dossier à part"
            )),
            Some("worktree") => Some(tr!("isolated worktree", "worktree isolé")),
            Some("folder") => Some(tr!("in the folder itself", "dans le dossier lui-même")),
            other => other,
        };
        let harness = app.harness_version.as_deref().unwrap_or("?");
        let mut session = vec![
            (
                tr!("Version", "Version").to_owned(),
                said(
                    format!("orcli {} · harness {harness}", env!("CARGO_PKG_VERSION")),
                    TEXT,
                ),
            ),
            (
                tr!("Session", "Session").to_owned(),
                match app.title.as_deref().filter(|title| !title.is_empty()) {
                    Some(title) => said(title, TEXT),
                    None => said(
                        tr!("/rename to add a name", "/rename pour lui donner un nom"),
                        MUTED,
                    ),
                },
            ),
            (
                tr!("Session ID", "Identifiant").to_owned(),
                match &app.task {
                    Some(task) => said(task.clone(), TEXT),
                    None => said(
                        tr!(
                            "starts with the first message",
                            "commence au premier message"
                        ),
                        MUTED,
                    ),
                },
            ),
            (
                tr!("Folder", "Dossier").to_owned(),
                said(
                    match app.own_folder.as_ref().and_then(|own| own.path.clone()) {
                        Some(path) => path,
                        None => app.settings.folder.display().to_string(),
                    },
                    TEXT,
                ),
            ),
        ];
        for (index, path) in app.extra_directories.iter().enumerate() {
            session.push((
                if index == 0 {
                    tr!("Extra directories", "Dossiers supplémentaires").to_owned()
                } else {
                    String::new()
                },
                said(
                    path.chars()
                        .filter(|ch| !ch.is_control())
                        .collect::<String>(),
                    TEXT,
                ),
            ));
        }
        if let Some(placement) = placement {
            session.push((
                tr!("Placement", "Emplacement").to_owned(),
                said(placement, TEXT),
            ));
        }
        // Why the session has no project: the harness's refusal of the folder, whole.
        if let Some(own) = &app.own_folder {
            session.push((
                tr!("Why", "Pourquoi").to_owned(),
                said(own.reason.replace('\n', " "), MUTED),
            ));
        }
        let mut engine = Vec::new();
        if app.settings.engine.is_some() {
            engine.push((
                tr!("Engine", "Moteur").to_owned(),
                said(app.engine_name(), TEXT),
            ));
        }
        let chosen: Vec<String> = [model, effort, speed].into_iter().flatten().collect();
        if !chosen.is_empty() {
            engine.push((
                tr!("Model", "Modèle").to_owned(),
                said(chosen.join(" · "), TEXT),
            ));
        }
        if let Some(model) = app.running_claude_model() {
            engine.push((
                tr!("Running model", "Modèle en cours").to_owned(),
                said(super::app::claude_model_name(model), TEXT),
            ));
        }
        if let Some(report) = app.last_claude_response() {
            engine.push((
                tr!("Last response", "Dernière réponse").to_owned(),
                said(
                    report.model.id.clone(),
                    if report.differs_from_catalog {
                        YELLOW
                    } else {
                        TEXT
                    },
                ),
            ));
        }
        let mode = dialog::modes(app.bash_harness)
            .into_iter()
            .find(|mode| mode.0 == app.settings.mode);
        let mut permissions = said(mode.map_or(app.settings.mode.as_str(), |mode| mode.1), TEXT);
        if let Some(mode) = mode {
            permissions.extend(said(format!(" · {}", mode.2), MUTED));
        }
        engine.push((tr!("Mode", "Mode").to_owned(), permissions));
        if let Some(used) = app.activity.percent() {
            let mut context = bar(used as f64, 20);
            let detail = match (app.activity.tokens, app.activity.window) {
                (Some(tokens), Some(window)) => {
                    let (tokens, window) = (short(tokens), short(window));
                    format!(" ({tokens} / {window})")
                }
                _ => String::new(),
            };
            let estimate = if app.activity.catalog_window {
                "≈"
            } else {
                ""
            };
            context.extend(said(
                trf!(
                    "  {estimate}{used}% used{detail}",
                    "  {estimate}{used} % utilisé{detail}"
                ),
                TEXT,
            ));
            engine.push((tr!("Context", "Contexte").to_owned(), context));
        }
        let identity = |field| text(&self.account, field).map(str::to_owned);
        let mut account = Vec::new();
        if let Some(name) = identity("email").or_else(|| identity("account")) {
            let mut value = said(name, TEXT);
            if let Some(plan) = identity("plan") {
                value.extend(said(format!(" ({plan})"), MUTED));
            }
            account.push((tr!("Account", "Compte").to_owned(), value));
        }
        if let Some(organization) = identity("organization") {
            account.push((
                tr!("Organization", "Organisation").to_owned(),
                said(organization, TEXT),
            ));
        }
        if let Some(limit) = app.transcript.limit.as_deref() {
            account.push((
                tr!("Limit notice", "Avis de quota").to_owned(),
                said(limit_words(limit), YELLOW),
            ));
        }
        let mut rows = Vec::new();
        for group in [session, engine, account] {
            if !rows.is_empty() && !group.is_empty() {
                rows.push((String::new(), Vec::new()));
            }
            rows.extend(group);
        }
        let mut lines = fields_within(rows, room);
        if let Some(note) = identity("note") {
            lines.push(Line::from(said(note, MUTED)));
        }
        group(
            &mut lines,
            Some(tr!("What fills the context", "Ce qui remplit le contexte")),
            context_breakdown(&self.context),
        );
        lines
    }

    fn usage_tab(&self, app: &App, now: i64, room: usize) -> Vec<Line<'static>> {
        // Everything here is the engine in use and its account: its quota, and what was
        // used on its provider. Another engine has its own, seen from a session on it.
        let only = app.engine_provider();
        let mut lines = Vec::new();
        if only.is_some() {
            let mut whose = vec![Span::styled(
                app.engine_name(),
                theme::on_canvas(STRONG).add_modifier(Modifier::BOLD),
            )];
            let identity = |field| text(&self.account, field);
            let account = identity("email").or_else(|| identity("account"));
            let known = [account, identity("plan")].into_iter().flatten();
            for part in known {
                whose.extend(said(format!(" · {part}"), MUTED));
            }
            lines.push(Line::from(whose));
        }
        let mut session = Vec::new();
        if let Some(usd) = app.activity.usd {
            session.push((
                tr!("Estimated cost", "Coût estimé").to_owned(),
                said(activity::dollars(usd), TEXT),
            ));
        }
        if let Some(tokens) = app.activity.tokens {
            let tokens = activity::count(tokens);
            let of = app.activity.window.map(activity::count);
            let value = match of {
                Some(window) => {
                    let estimate = if app.activity.catalog_window {
                        "≈"
                    } else {
                        ""
                    };
                    trf!(
                        "{tokens} / {estimate}{window} tokens",
                        "{tokens} / {estimate}{window} jetons"
                    )
                }
                None => trf!("{tokens} tokens", "{tokens} jetons"),
            };
            session.push((tr!("Context", "Contexte").to_owned(), said(value, TEXT)));
        }
        if let Some(tools) = app.activity.tools {
            session.push((
                tr!("Tool calls", "Appels d’outils").to_owned(),
                said(tools.to_string(), TEXT),
            ));
        }
        group(&mut lines, Some(tr!("Session", "Session")), fields(session));

        let cells = room.saturating_sub(18).clamp(10, 50);
        let mut limits = Vec::new();
        for window in self.account["windows"].as_array().into_iter().flatten() {
            let rows = window_lines(window, None, cells, now);
            if !limits.is_empty() && !rows.is_empty() {
                limits.push(Line::default());
            }
            limits.extend(rows);
        }
        if !limits.is_empty() && self.account["live"] == false {
            if let Some(observed) = self.account["observedAtMs"].as_i64() {
                let ago = sessions::ago(observed, now);
                limits.push(Line::from(said(
                    trf!("Quotas observed {ago}", "Quotas relevés {ago}"),
                    MUTED,
                )));
            }
        }
        group(&mut lines, None, limits);

        for (days, title) in [
            (1, tr!("Last 24 hours", "Dernières 24 heures")),
            (7, tr!("Last 7 days", "7 derniers jours")),
            (30, tr!("Last 30 days", "30 derniers jours")),
        ] {
            group(&mut lines, Some(title), used_rows(&self.usage, days, only));
        }
        if lines.len() <= 1 && self.pending == 0 {
            lines.push(Line::from(said(
                tr!("nothing used yet", "rien de consommé pour l’instant"),
                MUTED,
            )));
        }
        if only.is_some() {
            let engine = app.engine_name();
            lines.push(Line::default());
            lines.push(Line::from(said(
                trf!(
                    "{engine} only. Stats counts every engine.",
                    "{engine} seulement. Stats compte tous les moteurs."
                ),
                FAINT,
            )));
        }
        lines
    }

    fn stats_tab(&self) -> Vec<Line<'static>> {
        let Some(until) = self.usage["untilMs"].as_i64() else {
            return Vec::new();
        };
        let today = (until - 1).div_euclid(DAY_MS);
        let first = today - HISTORY_DAYS + 1;
        let since = today - self.period.days() + 1;
        let mut days: BTreeMap<i64, u64> = BTreeMap::new();
        let mut models: BTreeMap<&str, u64> = BTreeMap::new();
        let (mut input, mut output, mut read, mut written) = (0u64, 0u64, 0u64, 0u64);
        let mut usd: Option<f64> = None;
        for bucket in self.usage["buckets"].as_array().into_iter().flatten() {
            let Some(day) = bucket["slotStartMs"]
                .as_i64()
                .map(|slot| slot.div_euclid(DAY_MS))
                .filter(|day| (first..=today).contains(day))
            else {
                continue;
            };
            let count = |field: &str| bucket[field].as_u64().unwrap_or(0);
            let parts = [
                count("input"),
                count("output"),
                count("cacheRead"),
                count("cacheWrite") + count("cacheWriteLong"),
            ];
            let tokens: u64 = parts.iter().sum();
            *days.entry(day).or_default() += tokens;
            if day < since {
                continue;
            }
            input += parts[0];
            output += parts[1];
            read += parts[2];
            written += parts[3];
            if let Some(model) = text(bucket, "model") {
                *models.entry(model).or_default() += tokens;
            }
            if let Some(cost) = bucket["costUsd"].as_f64() {
                usd = Some(usd.unwrap_or(0.0) + cost);
            }
        }
        let mut lines = heatmap(&days, first, today);

        let mut periods = Vec::new();
        for period in [Period::All, Period::Week, Period::Month] {
            if !periods.is_empty() {
                periods.extend(said(" · ", FAINT));
            }
            let style = match period == self.period {
                true => theme::on_canvas(STRONG).add_modifier(Modifier::BOLD),
                false => theme::on_canvas(MUTED),
            };
            periods.push(Span::styled(period.name(), style));
        }
        lines.push(Line::default());
        lines.push(Line::from(periods));

        let active: Vec<(i64, u64)> = (since..=today)
            .filter_map(|day| Some((day, *days.get(&day).filter(|tokens| **tokens > 0)?)))
            .collect();
        let used = |day: i64| days.get(&day).is_some_and(|tokens| *tokens > 0);
        let mut longest = 0;
        let mut run = 0;
        for day in since..=today {
            run = if used(day) { run + 1 } else { 0 };
            longest = longest.max(run);
        }
        // A day not started yet does not break the run that ended yesterday.
        let last = if used(today) { today } else { today - 1 };
        let current = (first..=last).rev().take_while(|day| used(*day)).count();
        let streak = |days: usize| match days {
            1 => tr!("1 day", "1 jour").to_owned(),
            days => trf!("{days} days", "{days} jours"),
        };
        let figure = |text: String| said(text, STRONG);
        let mut numbers = Vec::new();
        if let Some((model, _)) = models.iter().max_by_key(|(_, tokens)| **tokens) {
            numbers.push((
                tr!("Favorite model", "Modèle préféré").to_owned(),
                figure((*model).to_owned()),
            ));
        }
        numbers.push((
            tr!("Total tokens", "Jetons au total").to_owned(),
            figure(short(input + output + read + written)),
        ));
        if let Some(usd) = usd {
            numbers.push((
                tr!("Estimated cost", "Coût estimé").to_owned(),
                figure(activity::dollars(usd)),
            ));
        }
        let span = self.period.days();
        numbers.push((
            tr!("Active days", "Jours actifs").to_owned(),
            figure(format!("{}/{span}", active.len())),
        ));
        if let Some((day, _)) = active.iter().max_by_key(|(_, tokens)| *tokens) {
            numbers.push((
                tr!("Most active day", "Jour le plus actif").to_owned(),
                figure(date(*day)),
            ));
        }
        numbers.push((
            tr!("Longest streak", "Plus longue série").to_owned(),
            figure(streak(longest)),
        ));
        numbers.push((
            tr!("Current streak", "Série en cours").to_owned(),
            figure(streak(current)),
        ));
        if self.period == Period::All {
            let tasks: u64 = self.usage["providers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|provider| provider["tasks"].as_u64())
                .sum();
            if tasks > 0 {
                numbers.push((
                    tr!("Sessions", "Sessions").to_owned(),
                    figure(tasks.to_string()),
                ));
            }
        }
        lines.push(Line::default());
        lines.extend(fields(numbers));
        let (input, output, read, written) =
            (short(input), short(output), short(read), short(written));
        lines.push(Line::from(said(
            trf!(
                "Input {input} · Output {output} · Cache read {read} · Cache write {written}",
                "Entrée {input} · Sortie {output} · Cache lu {read} · Cache écrit {written}"
            ),
            MUTED,
        )));
        lines.push(Line::from(said(
            tr!(
                "Every engine, from this machine's harness only. Days are counted in UTC.",
                "Tous les moteurs, d’après le harness de cette machine seulement. Jours comptés en UTC."
            ),
            FAINT,
        )));
        lines
    }
}

/// One column a week, one row a weekday from Monday: the tokens of each day, in four
/// shades of the busiest one.
fn heatmap(days: &BTreeMap<i64, u64>, first: i64, today: i64) -> Vec<Line<'static>> {
    const LABELS: usize = 5;
    // 1970-01-01 was a Thursday: Monday is 0.
    let monday = first - (first + 3).rem_euclid(7);
    let weeks = ((today - monday) / 7 + 1) as usize;
    let most = days.values().copied().max().unwrap_or(0);

    let mut months = vec![' '; LABELS + weeks * 2];
    let mut free = 0;
    for week in 0..weeks {
        let (_, at, day) = civil(monday + week as i64 * 7);
        let column = LABELS + week * 2;
        // The first column names its month when enough of it follows to hold the name.
        if (day <= 7 || (week == 0 && day <= 14)) && column >= free {
            let name = month(at);
            for (offset, letter) in name.chars().enumerate() {
                if let Some(cell) = months.get_mut(column + offset) {
                    *cell = letter;
                }
            }
            free = column + name.chars().count() + 1;
        }
    }
    let months: String = months.into_iter().collect();
    let mut lines = vec![Line::from(said(months.trim_end().to_owned(), MUTED))];

    let names = [
        tr!("Mon", "lun."),
        "",
        tr!("Wed", "mer."),
        "",
        tr!("Fri", "ven."),
        "",
        "",
    ];
    for (weekday, name) in names.into_iter().enumerate() {
        let mut spans = said(pad(name, LABELS), MUTED);
        for week in 0..weeks {
            let day = monday + (week * 7 + weekday) as i64;
            let tokens = days.get(&day).copied().unwrap_or(0);
            let (cell, color) = match () {
                () if day < first || day > today => ("  ", FAINT),
                () if tokens == 0 => ("· ", FAINT),
                () => (shade(tokens, most), BLUE),
            };
            spans.push(Span::styled(cell, theme::on_canvas(color)));
        }
        lines.push(Line::from(spans));
    }
    let mut legend = said(
        format!("{}{} ", " ".repeat(LABELS), tr!("Less", "Moins")),
        MUTED,
    );
    for cell in ["░░", "▒▒", "▓▓", "██"] {
        legend.push(Span::styled(cell, theme::on_canvas(BLUE)));
        legend.extend(said(" ", MUTED));
    }
    legend.extend(said(tr!("More", "Plus"), MUTED));
    lines.push(Line::default());
    lines.push(Line::from(legend));
    lines
}

fn shade(tokens: u64, most: u64) -> &'static str {
    match tokens.saturating_mul(4).div_ceil(most.max(1)) {
        0 | 1 => "░░",
        2 => "▒▒",
        3 => "▓▓",
        _ => "██",
    }
}

fn kernel_state(status: &Value) -> Option<String> {
    let state = &status["kernelState"];
    let limit = activity::count(state["limitBytes"].as_u64()?);
    Some(if let Some(used) = state["usedBytes"].as_u64() {
        let used = activity::count(used);
        trf!(
            "{used} / {limit} bytes used",
            "{used} / {limit} octets utilisés"
        )
    } else {
        trf!(
            "Usage unavailable · limit {limit} bytes",
            "Occupation indisponible · limite de {limit} octets"
        )
    })
}

/// The settings in effect, as `config.json` and its profile gave them.
fn config_tab(app: &App) -> Vec<Line<'static>> {
    let chrome = &app.settings.chrome;
    let default = tr!(" (default)", " (par défaut)");
    let value = |set: Option<&str>, otherwise: &str| match set {
        Some(set) => said(set.to_owned(), TEXT),
        None => [said(otherwise.to_owned(), TEXT), said(default, FAINT)].concat(),
    };
    let switch = |set: Option<bool>, otherwise: bool| {
        let name = |on: bool| {
            if on {
                tr!("on", "oui")
            } else {
                tr!("off", "non")
            }
        };
        let mut spans = value(set.map(name), name(otherwise));
        let on = set.unwrap_or(otherwise);
        spans[0].style = theme::on_canvas(if on { GREEN } else { MUTED });
        spans
    };
    let mut rows = vec![
        (
            tr!("Language", "Langue").to_owned(),
            said(tr!("English", "Français"), TEXT),
        ),
        (
            tr!("Theme", "Thème").to_owned(),
            value(
                chrome.theme.as_ref().map(|theme| match theme {
                    theme::Preference::Auto => "auto",
                    theme::Preference::Dark => tr!("dark", "sombre"),
                    theme::Preference::Light => tr!("light", "clair"),
                    theme::Preference::Custom(theme) => theme.name.as_str(),
                }),
                "auto",
            ),
        ),
        (
            tr!("Alerts", "Alertes").to_owned(),
            value(
                chrome.alerts.map(|alerts| match alerts {
                    chrome::Alerts::Desktop => tr!("desktop", "bureau"),
                    chrome::Alerts::Bell => tr!("bell", "cloche"),
                    chrome::Alerts::Off => tr!("off", "aucune"),
                }),
                tr!("desktop", "bureau"),
            ),
        ),
        (
            tr!("Terminal title", "Titre du terminal").to_owned(),
            switch(chrome.terminal_title, true),
        ),
        (
            tr!("Reduced motion", "Animations réduites").to_owned(),
            switch(chrome.reduced_motion, false),
        ),
        (
            tr!("Mouse", "Souris").to_owned(),
            switch(chrome.mouse, true),
        ),
        (
            tr!(
                "Queue a message during a turn",
                "Mettre en file pendant un tour"
            )
            .to_owned(),
            switch(chrome.queue_during_turn, false),
        ),
        (
            tr!("Composer context", "Contexte dans la saisie").to_owned(),
            switch(chrome.composer_context, true),
        ),
        (
            tr!("Message times", "Heure des messages").to_owned(),
            switch(chrome.timestamps, true),
        ),
        (
            tr!("Tool density", "Densité des outils").to_owned(),
            value(
                chrome.density.map(chrome::Density::name),
                chrome::Density::default().name(),
            ),
        ),
        (
            tr!("Prompt to the top on send", "Message en haut à l’envoi").to_owned(),
            switch(chrome.snap_prompt_to_top, true),
        ),
        (
            tr!("Remapped keys", "Touches reconfigurées").to_owned(),
            said(chrome.keys.len().to_string(), TEXT),
        ),
    ];
    if let Some(state) = kernel_state(&app.status) {
        rows.push((
            tr!("Kernel state", "État du noyau").to_owned(),
            said(state, TEXT),
        ));
    }
    let mut lines = fields(rows);
    let path = crate::config::path().map_or_else(
        |_| "~/.orcli/config.json".to_owned(),
        |path| path.display().to_string(),
    );
    lines.push(Line::default());
    lines.push(Line::from(said(
        trf!(
            "Edit {path}, then restart orcli.",
            "Modifie {path}, puis relance orcli."
        ),
        MUTED,
    )));
    lines
}

#[cfg(test)]
mod tests {
    #[test]
    fn kernel_state_distinguishes_unreported_usage_and_an_absent_capability() {
        use crate::i18n::{with, Lang};
        use serde_json::json;
        for (language, known, unknown) in [
            (
                Lang::En,
                "1,024 / 4,096 bytes used",
                "Usage unavailable · limit 4,096 bytes",
            ),
            (
                Lang::Fr,
                "1 024 / 4 096 octets utilisés",
                "Occupation indisponible · limite de 4 096 octets",
            ),
        ] {
            with(language, || {
                assert_eq!(
                    kernel_state(&json!({"kernelState":{"usedBytes":1024,"limitBytes":4096}}))
                        .as_deref(),
                    Some(known)
                );
                assert_eq!(
                    kernel_state(&json!({"kernelState":{"usedBytes":null,"limitBytes":4096}}))
                        .as_deref(),
                    Some(unknown)
                );
                assert_eq!(kernel_state(&json!({})), None);
            });
        }
    }

    use super::*;

    #[test]
    fn the_sidebar_quotas_name_the_noticed_window_in_its_colour() {
        use serde_json::json;
        let now = 1_000_000_000;
        let rows = |account: &Value, limit: &str| -> Vec<(String, Option<Color>)> {
            quota_lines(account, limit, 36, now)
                .iter()
                .map(|line| {
                    let text = line
                        .spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect();
                    let colour = line
                        .spans
                        .first()
                        .and_then(|span| span.style.fg)
                        .or(line.style.fg);
                    (text, colour)
                })
                .collect()
        };
        let account = json!({ "windows": [
            { "limit": "five_hour", "used": 31, "resetsAtMs": now + 160 * 60_000 },
            { "limit": "seven_day", "used": 100, "resetsAtMs": now + 2 * DAY_MS + 4 * 3_600_000 },
        ] });
        let said = rows(&account, "seven_day: rejected");
        let texts: Vec<&str> = said.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(texts[0], "Quotas");
        assert_eq!(texts[1], "Limite sur 5 heures");
        assert!(texts[2].ends_with("  31 % utilisé"), "{texts:?}");
        assert_eq!(texts[3], "Réinitialisation dans 2 h 40 min");
        assert_eq!(
            said[4],
            (
                "Limite de la semaine épuisée".to_owned(),
                Some(theme::color(RED))
            )
        );
        assert!(texts[5].ends_with("  100 % utilisé"), "{texts:?}");
        assert_eq!(texts[6], "Réinitialisation dans 2 j 4 h");
        // No window read yet: the notice alone, in words and in yellow for a warning.
        let said = rows(&Value::Null, "seven_day: allowed_warning");
        assert_eq!(
            said[1],
            (
                "Limite de la semaine presque épuisée".to_owned(),
                Some(theme::color(YELLOW))
            )
        );
        assert_eq!(said.len(), 2);
        // Text that does not parse is shown as received; English says it in English.
        assert_eq!(rows(&Value::Null, "soudain")[1].0, "soudain");
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(
                rows(&account, "five_hour: allowed_warning")[1].0,
                "5-hour limit almost used up"
            );
        });
    }

    #[test]
    fn a_gauge_is_grey_as_grok_s_until_it_warns() {
        let colour = |used| bar(used, 10)[0].style.fg;
        assert_eq!(colour(33.0), Some(MUTED));
        assert_eq!(colour(70.0), Some(YELLOW));
        assert_eq!(colour(95.0), Some(RED));
        let cells: String = bar(33.0, 30)
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(cells, format!("{}{}", "█".repeat(10), "░".repeat(20)));
        assert_eq!(bar(33.0, 30)[1].style.fg, Some(FAINT));
    }

    #[test]
    fn the_context_breakdown_is_only_what_the_engine_reported() {
        // Codex reports a total, not its parts: nothing is split.
        assert!(context_breakdown(&serde_json::json!([])).is_empty());
        assert!(
            context_breakdown(&serde_json::json!([{ "payload": { "used": 5, "size": 10 } }]))
                .is_empty()
        );
        crate::i18n::with(crate::i18n::Lang::En, || {
            let rows = context_breakdown(&serde_json::json!([{ "payload": {
                "categories": [{ "name": "Messages", "tokens": 2_000 }], "maxTokens": 200_000
            } }]));
            let text: String = rows[0]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(text, "◆ Messages  2k tokens  (1.0%)");
        });
    }
}
#[test]
fn calendar_days_cover_leap_day_and_the_turn_of_the_year() {
    for (unix_days, expected) in [
        (19_781, (2024, 2, 28)),
        (19_782, (2024, 2, 29)),
        (19_783, (2024, 3, 1)),
        (20_088, (2024, 12, 31)),
        (20_089, (2025, 1, 1)),
    ] {
        assert_eq!(civil(unix_days), expected);
    }
}

#[test]
fn usage_includes_the_start_of_the_period_and_excludes_its_end() {
    let until = 20_089 * DAY_MS;
    let bucket = |slot, input| {
        serde_json::json!({
            "slotStartMs": slot, "provider": "fixture", "input": input, "output": 1,
            "cacheRead": 2, "cacheWrite": 1, "cacheWriteLong": 0
        })
    };
    let usage = serde_json::json!({"untilMs": until, "buckets": [
        bucket(until - DAY_MS - 1, 100),
        bucket(until - DAY_MS, 10),
        bucket(until - 1, 20),
        bucket(until, 100)
    ]});
    let rows = used(&usage, 1, None);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].input, rows[0].output, rows[0].usd), (36, 2, None));
}

#[test]
fn a_gap_breaks_the_longest_and_current_streaks_at_the_right_day() {
    let until = 20_089 * DAY_MS;
    let buckets = [7, 6, 5, 3, 2].map(|days| {
        serde_json::json!({
            "slotStartMs": until - days * DAY_MS, "input": 1
        })
    });
    let usage = serde_json::json!({"untilMs": until, "buckets": buckets});
    let report = StatusReport {
        usage,
        ..StatusReport::default()
    };
    for (lang, longest, current, three, two) in [
        (
            crate::i18n::Lang::En,
            "Longest streak",
            "Current streak",
            "3 days",
            "2 days",
        ),
        (
            crate::i18n::Lang::Fr,
            "Plus longue série",
            "Série en cours",
            "3 jours",
            "2 jours",
        ),
    ] {
        crate::i18n::with(lang, || {
            let lines: Vec<String> = report
                .stats_tab()
                .iter()
                .map(|line| line.to_string())
                .collect();
            assert!(lines
                .iter()
                .any(|line| line.starts_with(longest) && line.ends_with(three)));
            assert!(lines
                .iter()
                .any(|line| line.starts_with(current) && line.ends_with(two)));
        });
    }
    assert_eq!(
        [0, 3, 6, 9, 12].map(|tokens| shade(tokens, 12)),
        ["░░", "░░", "▒▒", "▓▓", "██"]
    );
}
