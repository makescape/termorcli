//! What a session spent, as OpenCode's sidebar shows it: the tokens of its context, the
//! share of the model's context window they fill, what it cost, and the tool calls made.
//! Read from the journal of the task (`harness_journal`) after each turn and when a past
//! session opens.
use serde_json::{json, Value};

/// The kinds of journal events the activity is read from.
pub const KINDS: [&str; 15] = [
    "budget.usage",
    "engine.codex.usage",
    "engine.claude.usage",
    "engine.claude.context",
    "engine.grok.usage",
    "engine.openrouter.usage",
    "engine.openai-compatible.usage",
    "engine.claude.init",
    "engine.claude.model_ran",
    "task.engine_changed",
    "runtime.compacted",
    "engine.claude.compacted",
    "engine.codex.compacted",
    "turn.started",
    "tool.requested",
];

/// Events of one task read at most: a long session's tool calls all count.
const LIMIT: u64 = 10_000;

/// What the sidebar's Context section says; `None`: not known (yet).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Activity {
    /// Tokens in the context of the last call to the model.
    pub tokens: Option<u64>,
    /// The model's context window, in tokens.
    pub window: Option<u64>,
    /// The actual session can differ from its catalog's default.
    pub catalog_window: bool,
    /// What the task cost so far, in US dollars.
    pub usd: Option<f64>,
    /// Tool calls the task made (`tool.requested`).
    pub tools: Option<usize>,
    pub claude_init: Option<ClaudeModel>,
    pub claude_response: Option<ClaudeResponse>,
    pub turn_start_seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeModel {
    pub id: String,
    pub seq: u64,
    pub at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeResponse {
    pub model: ClaudeModel,
    pub default_requested: bool,
    pub differs_from_catalog: bool,
}

/// The parameters of `harness_journal` for the activity of `task`.
pub fn params(task: &str, engine: Option<&str>) -> Value {
    // The host accepts at most sixteen kinds. Only the current engine can add
    // a compaction boundary or a measured ACP context after the last switch.
    let mut kinds = KINDS.to_vec();
    let extra;
    match engine {
        Some(id @ ("grok" | "openrouter" | "openai-compatible")) => {
            extra = format!("engine.{id}.context_compacted");
            kinds.push(&extra);
        }
        Some(id @ ("opencode" | "agy")) => {
            extra = format!("engine.{id}.context");
            kinds.push(&extra);
        }
        _ => {}
    }
    json!({ "taskId": task, "kinds": kinds, "limit": LIMIT })
}

/// Direct engines produce a budget row and then a per-request report. On older
/// sessions only the budget row identifies the model. Never assume the first
/// catalog row, a similarly named model, or a cumulative budget is this request.
fn catalog_limit(
    engine: &str,
    model: Option<&str>,
    current: Option<&str>,
    catalog: &[Value],
) -> Option<u64> {
    if current != Some(engine) {
        return None;
    }
    let id = model?;
    let mut matches = catalog.iter().filter(|row| row["id"].as_str() == Some(id));
    let window = matches.next()?["contextWindow"].as_u64()?;
    (window > 0 && matches.next().is_none()).then_some(window)
}

fn budget_model<'a>(payload: &'a Value, engine: &str, tokens: u64) -> Option<&'a str> {
    if payload["engine"].as_str()?.strip_prefix("orcharness-")? != engine
        || payload["added"]["tokens"].as_u64()? != tokens
    {
        return None;
    }
    let [model] = payload["models"].as_array()?.as_slice() else {
        return None;
    };
    model["model"].as_str()
}

/// Newest first. Keep the two numbers from the same request, and distinguish
/// a catalog capacity from a window explicitly measured by the session.
fn context_counts(
    events: &[&Value],
    after: u64,
    current: Option<&str>,
    catalog: &[Value],
) -> (Option<u64>, Option<u64>, bool) {
    let mut added = None;
    for (at, event) in events.iter().enumerate() {
        if event["seq"].as_u64().is_some_and(|seq| seq <= after) {
            break;
        }
        let payload = &event["payload"];
        match event["kind"].as_str().unwrap_or_default() {
            "task.engine_changed"
            | "runtime.compacted"
            | "engine.claude.compacted"
            | "engine.codex.compacted"
            | "engine.claude.init"
            | "engine.claude.model_ran" => break,
            kind if kind.ends_with(".context_compacted") => break,
            "budget.usage" if added.is_none() => {
                added = payload["added"]["tokens"].as_u64();
                if matches!(
                    payload["engine"].as_str(),
                    Some(
                        "orcharness-grok"
                            | "orcharness-openrouter"
                            | "orcharness-openai-compatible"
                    )
                ) {
                    // This direct request has arrived ahead of its usage event.
                    // The preceding usage event belongs to a different request.
                    return (added, None, false);
                }
            }
            "engine.codex.usage" => {
                let usage = &payload["tokenUsage"];
                let tokens = usage["last"]["totalTokens"].as_u64().or(added);
                return (tokens, usage["modelContextWindow"].as_u64(), false);
            }
            "engine.claude.context" => {
                let tokens = payload["usedTokens"]
                    .as_u64()
                    .or_else(|| payload["totalTokens"].as_u64());
                if tokens.is_some() {
                    return (tokens, payload["maxTokens"].as_u64(), false);
                }
            }
            "engine.opencode.context" | "engine.agy.context" => {
                if payload["measured"] != true {
                    return (None, None, false);
                }
                return (payload["used"].as_u64(), payload["size"].as_u64(), false);
            }
            kind @ ("engine.grok.usage"
            | "engine.openrouter.usage"
            | "engine.openai-compatible.usage") => {
                let engine = kind.split('.').nth(1).unwrap_or_default();
                if current.is_some_and(|id| id != engine) {
                    return (None, None, false);
                }
                let usage = &payload["usage"];
                let tokens = usage["requestTokens"]
                    .as_u64()
                    .or_else(|| usage["totalTokens"].as_u64());
                let window = usage["contextWindow"].as_u64().or_else(|| {
                    let model = usage["model"].as_str().or_else(|| {
                        let previous = events.get(at + 1)?;
                        if previous["kind"] != "budget.usage"
                            || previous["turn"].as_u64()? != event["turn"].as_u64()?
                            || previous["seq"].as_u64()? <= after
                        {
                            return None;
                        }
                        budget_model(&previous["payload"], engine, tokens?)
                    });
                    catalog_limit(engine, model, current, catalog)
                });
                return (tokens, window, window.is_some_and(|n| n > 0));
            }
            "engine.claude.usage" => {
                let window = payload["modelUsage"].as_object().and_then(|models| {
                    let mut windows = models
                        .values()
                        .filter_map(|model| model["contextWindow"].as_u64());
                    let first = windows.next()?;
                    windows.all(|other| other == first).then_some(first)
                });
                return (added, window, false);
            }
            _ => {}
        }
    }
    (added, None, false)
}

impl Activity {
    /// The activity of a task from its journal events, in whatever order they come.
    ///
    /// - context: the latest request or reported session context, with the budget's
    ///   last increment as a fallback. Only a known window allows a percentage.
    /// - cost: the task's running total of the last `budget.usage` (`usd`).
    /// - tools: every `tool.requested` journaled under the task.
    pub fn read(events: &Value) -> Self {
        Self::from_events(events.as_array().map_or(&[], Vec::as_slice), 0, None, &[])
    }

    pub(super) fn from_events(
        events: &[Value],
        context_after: u64,
        engine: Option<&str>,
        models: &[Value],
    ) -> Self {
        let mut events: Vec<_> = events.iter().collect();
        // Newest first, whatever order the journal answered in.
        events.sort_by_key(|event| std::cmp::Reverse(event["seq"].as_u64().unwrap_or(0)));
        let last = |kind: &str| events.iter().find(|event| event["kind"] == kind).copied();
        let budget = last("budget.usage").map(|event| &event["payload"]);
        let (tokens, window, catalog_window) =
            context_counts(&events, context_after, engine, models);
        let usd = budget.and_then(|budget| budget["usd"].as_f64());
        let tools = events
            .iter()
            .filter(|event| event["kind"] == "tool.requested")
            .count();
        let switched_at = last("task.engine_changed")
            .and_then(|event| event["seq"].as_u64())
            .unwrap_or(0);
        let reported = |kind: &str| {
            events.iter().find_map(|event| {
                if event["kind"] != kind {
                    return None;
                }
                let seq = event["seq"].as_u64().filter(|seq| *seq > switched_at)?;
                let payload = &event["payload"];
                let id = payload["model"].as_str()?.trim();
                if id.is_empty() || id == "<synthetic>" {
                    return None;
                }
                let model = ClaudeModel {
                    id: id.to_owned(),
                    seq,
                    at_ms: event["tsMs"].as_u64(),
                };
                Some((model, payload))
            })
        };
        let claude_init = reported("engine.claude.init").map(|(model, _)| model);
        let claude_response =
            reported("engine.claude.model_ran").map(|(model, payload)| ClaudeResponse {
                default_requested: payload["requested"].is_null()
                    || payload["requested"] == "default",
                differs_from_catalog: payload["advertised"]
                    .as_str()
                    .is_some_and(|id| id != model.id),
                model,
            });
        Self {
            tokens,
            window: window.filter(|window| *window > 0),
            catalog_window,
            usd,
            tools: Some(tools),
            claude_init,
            claude_response,
            turn_start_seq: last("turn.started")
                .and_then(|event| event["seq"].as_u64())
                .unwrap_or(0),
        }
    }

    /// The share of the context window used, rounded, in percent.
    pub fn percent(&self) -> Option<u64> {
        let (tokens, window) = (self.tokens?, self.window?);
        tokens
            .checked_mul(100)?
            .checked_add(window / 2)?
            .checked_div(window)
    }
}

/// The tokens the model sent after the event `after` (its `seq`), as the engines report
/// them: each of Codex's requests (`tokenUsage.last.outputTokens`) and each of Claude
/// Code's turns (`modelUsage.*.outputTokens`). `None` while no event after it says any.
pub fn received(events: &[Value], after: u64) -> Option<u64> {
    let mut total = None;
    for event in events {
        if event["seq"].as_u64().is_none_or(|seq| seq <= after) {
            continue;
        }
        let payload = &event["payload"];
        let tokens = match event["kind"].as_str() {
            Some("engine.codex.usage") => payload["tokenUsage"]["last"]["outputTokens"].as_u64(),
            Some("engine.claude.usage") => payload["modelUsage"].as_object().map(|models| {
                models
                    .values()
                    .filter_map(|model| model["outputTokens"].as_u64())
                    .sum()
            }),
            _ => None,
        };
        if let Some(tokens) = tokens {
            total = Some(total.unwrap_or(0) + tokens);
        }
    }
    total
}

/// `12,345` in English, `12 345` in French.
pub fn count(value: u64) -> String {
    let digits = value.to_string();
    let separator = tr!(",", " ");
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push_str(separator);
        }
        out.push(digit);
    }
    out
}

/// `$0.12` in English, `0,12 $` in French. Under a cent, two significant digits
/// (`$0.0017`): a turn whose prompt is cached costs a fraction of a cent, and `$0.00`
/// would say it was free.
pub fn dollars(usd: f64) -> String {
    let amount = match usd > 0.0 && usd < 0.005 {
        true => {
            let decimals = (1 - usd.log10().floor() as i32).clamp(3, 6) as usize;
            format!("{usd:.decimals$}")
        }
        false => format!("{usd:.2}"),
    };
    match crate::i18n::lang() {
        crate::i18n::Lang::En => format!("${amount}"),
        crate::i18n::Lang::Fr => format!("{} $", amount.replace('.', ",")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Lang};

    #[test]
    fn journal_queries_fit_the_host_limit_and_include_the_current_engines_boundary() {
        for (engine, extra) in [
            ("grok", "engine.grok.context_compacted"),
            ("openrouter", "engine.openrouter.context_compacted"),
            (
                "openai-compatible",
                "engine.openai-compatible.context_compacted",
            ),
            ("opencode", "engine.opencode.context"),
            ("agy", "engine.agy.context"),
        ] {
            let query = params("desk", Some(engine));
            let kinds = query["kinds"].as_array().unwrap();
            assert!(kinds.len() <= 16);
            assert!(kinds.contains(&json!(extra)));
            assert_eq!(
                kinds.iter().filter(|kind| **kind == "turn.started").count(),
                1
            );
        }
    }

    #[test]
    fn direct_engines_report_one_request_until_a_compaction_or_new_budget() {
        for engine in ["openrouter", "openai-compatible", "grok"] {
            let mut events = vec![json!({"seq":1, "kind":format!("engine.{engine}.usage"),
                "payload":{"usage":{"requestTokens":7038, "totalTokens":35, "contextWindow":256000}}})];
            let read = |rows: &[Value]| Activity::from_events(rows, 0, Some(engine), &[]);
            let first = read(&events);
            assert_eq!(
                (first.tokens, first.window, first.catalog_window),
                (Some(7038), Some(256000), true)
            );
            events.push(json!({"seq":2, "kind":"budget.usage",
                "payload":{"engine":format!("orcharness-{engine}"), "added":{"tokens":4242}}}));
            let next = read(&events);
            assert_eq!((next.tokens, next.window), (Some(4242), None));
            events.push(json!({"seq":3, "kind":format!("engine.{engine}.context_compacted")}));
            assert_eq!(read(&events).tokens, None);
        }
    }

    #[test]
    fn catalog_fallback_requires_the_same_engine_turn_and_one_unambiguous_model() {
        let rows = [
            json!({"seq":1,"kind":"budget.usage","turn":1,"payload":{
            "engine":"orcharness-grok","added":{"tokens":7038},"models":[{"model":"exact"}]}}),
            json!({"seq":2,"kind":"engine.grok.usage","turn":1,"payload":{"usage":{"totalTokens":7038}}}),
        ];
        let catalog = [
            json!({"id":"exact","contextWindow":256000}),
            json!({"id":"exact","contextWindow":500000}),
        ];
        let read = |events: &[Value], engine, count| {
            Activity::from_events(events, 0, Some(engine), &catalog[..count])
        };
        assert_eq!(read(&rows, "grok", 1).window, Some(256000));
        assert_eq!(read(&rows, "grok", 2).window, None);
        assert_eq!(read(&rows, "openrouter", 1).window, None);
        for (path, value) in [
            ("/turn", json!(2)),
            ("/turn", Value::Null),
            ("/payload/engine", json!("orcharness-openrouter")),
            ("/payload/added/tokens", json!(7037)),
            (
                "/payload/models",
                json!([{"model":"exact"},{"model":"other"}]),
            ),
        ] {
            let mut invalid = rows.clone();
            *invalid[0].pointer_mut(path).unwrap() = value;
            assert_eq!(read(&invalid, "grok", 1).window, None);
        }
    }

    #[test]
    fn newer_partial_context_never_inherits_a_previous_limit() {
        for (kind, measured, partial, tokens) in [
            (
                "engine.claude.context",
                json!({"totalTokens":17199,"maxTokens":1000000}),
                json!({"usedTokens":258}),
                Some(258),
            ),
            (
                "engine.opencode.context",
                json!({"measured":true, "used":17199,"size":1000000}),
                json!({"measured":false}),
                None,
            ),
        ] {
            let mut events = json!([{"seq":1, "kind":kind, "payload":measured}]);
            let first = Activity::read(&events);
            assert_eq!(
                (first.tokens, first.window, first.catalog_window),
                (Some(17199), Some(1000000), false)
            );
            events
                .as_array_mut()
                .unwrap()
                .push(json!({"seq":2, "kind":kind, "payload":partial}));
            let second = Activity::read(&events);
            assert_eq!((second.tokens, second.window), (tokens, None));
        }
    }

    #[test]
    fn the_context_comes_from_codex_s_last_request_and_the_cost_from_the_budget() {
        // As the journal answers: newest first.
        let events = json!([
            { "kind": "budget.usage", "seq": 158, "payload": {
                "added": { "tokens": 10794, "usd": 0.0014504 }, "tokens": 21530, "usd": 0.0236104 } },
            { "kind": "engine.codex.usage", "seq": 157, "payload": { "tokenUsage": {
                "last": { "totalTokens": 10794 }, "total": { "totalTokens": 21530 },
                "modelContextWindow": 475000 } } },
            { "kind": "budget.usage", "seq": 155, "payload": { "added": { "tokens": 10736 },
                "tokens": 10736, "usd": 0.02216 } },
            { "kind": "tool.requested", "seq": 147, "payload": { "name": "run_code" } },
            { "kind": "tool.requested", "seq": 120, "payload": { "name": "run_code" } },
        ]);
        let activity = Activity::read(&events);
        assert_eq!(
            activity,
            Activity {
                tokens: Some(10794),
                window: Some(475000),
                usd: Some(0.0236104),
                tools: Some(2),
                ..Activity::default()
            }
        );
        assert_eq!(activity.percent(), Some(2));
    }

    #[test]
    fn without_codex_the_budget_gives_the_tokens_and_claude_the_window() {
        let events = json!([
            { "kind": "engine.claude.usage", "seq": 3, "payload": {
                "modelUsage": {
                    "claude-small": { "contextWindow": 200000, "outputTokens": 300 },
                    "claude-x": { "contextWindow": 200000, "outputTokens": 632 } } } },
            { "kind": "budget.usage", "seq": 4, "payload": { "added": { "tokens": 50000 }, "usd": 1.5 } },
        ]);
        let activity = Activity::read(&events);
        assert!(activity.claude_response.is_none());
        assert_eq!(
            (activity.tokens, activity.window, activity.percent()),
            (Some(50000), Some(200000), Some(25))
        );
        // Nothing journaled yet: nothing known but the tools, none.
        let empty = Activity::read(&json!([]));
        assert_eq!(
            (empty.tokens, empty.usd, empty.percent()),
            (None, None, None)
        );
        assert_eq!(empty.tools, Some(0));
    }

    #[test]
    fn claude_response_identity_wins_over_auxiliary_usage_and_older_reports() {
        let reported = Activity::read(&json!([
            { "kind": "engine.claude.model_ran", "seq": 5, "payload": { "model": "claude-current", "source": "message" } },
            { "kind": "engine.claude.usage", "seq": 6, "payload": {
                "modelUsage": { "claude-auxiliary": { "outputTokens": 999 } } } },
            { "kind": "engine.claude.model_ran", "seq": 2, "payload": { "model": "claude-earlier" } },
            { "kind": "engine.claude.model_ran", "seq": 8, "payload": { "model": "" } }
        ]));
        assert_eq!(
            reported
                .claude_response
                .as_ref()
                .map(|report| report.model.id.as_str()),
            Some("claude-current")
        );
        assert!(KINDS.contains(&"engine.claude.model_ran"));
    }

    #[test]
    fn status_context_never_combines_usage_across_an_engine_or_model_change() {
        let history = json!([
            {"seq":1, "kind":"engine.codex.usage", "payload":{"tokenUsage":{
                "last":{"totalTokens":64000}, "modelContextWindow":256000}}},
            {"seq":2, "kind":"budget.usage", "payload":{"added":{"tokens":64000}, "usd":1.5}},
            {"seq":3, "kind":"task.engine_changed", "payload":{"to":"claude"}},
            {"seq":4, "kind":"engine.claude.init", "payload":{"model":"first"}},
            {"seq":5, "kind":"engine.claude.usage", "payload":{"modelUsage":{"first":{"contextWindow":200000}}}},
            {"seq":6, "kind":"budget.usage", "payload":{"added":{"tokens":20000}, "usd":2.0}},
            {"seq":7, "kind":"engine.claude.init", "payload":{"model":"second"}}
        ]);
        let at = |count: usize| Activity::read(&json!(&history.as_array().unwrap()[..count]));
        assert_eq!(at(3).percent(), None);
        assert_eq!(at(5).percent(), None);
        assert_eq!(at(5).usd, Some(1.5));
        assert_eq!(at(6).percent(), Some(10));
        assert_eq!(at(7).percent(), None);
        assert_eq!(at(7).usd, Some(2.0));
    }

    #[test]
    fn cumulative_tokens_and_conflicting_model_windows_leave_context_unknown() {
        let activity = Activity::read(&json!([
            { "kind": "engine.codex.usage", "payload": {
                "tokenUsage": { "total": { "totalTokens": 21_530 } }
            } },
            { "kind": "engine.claude.usage", "payload": { "modelUsage": {
                "first": { "contextWindow": 200_000 },
                "second": { "contextWindow": 1_000_000 }
            } } }
        ]));
        assert_eq!(
            (activity.tokens, activity.window, activity.percent()),
            (None, None, None)
        );
    }

    #[test]
    fn the_tokens_received_count_only_what_the_engine_reported_after_the_turn_began() {
        let events = [
            json!({ "kind": "engine.codex.usage", "seq": 3, "payload": {
                "tokenUsage": { "last": { "outputTokens": 900 } } } }),
            json!({ "kind": "engine.codex.usage", "seq": 7, "payload": {
                "tokenUsage": { "last": { "outputTokens": 120 } } } }),
            json!({ "kind": "engine.claude.usage", "seq": 8, "payload": { "modelUsage": {
                "a": { "outputTokens": 30 }, "b": { "outputTokens": 2 } } } }),
            json!({ "kind": "tool.requested", "seq": 9, "payload": {} }),
        ];
        assert_eq!(received(&events, 3), Some(152));
        assert_eq!(received(&events, 0), Some(1052));
        // Nothing reported since: unknown, never zero.
        assert_eq!(received(&events, 8), None);
        assert_eq!(received(&[], 0), None);
    }

    #[test]
    fn counts_and_dollars_follow_the_language() {
        assert_eq!(with(Lang::En, || count(1234567)), "1,234,567");
        assert_eq!(with(Lang::Fr, || count(12345)), "12 345");
        assert_eq!(with(Lang::En, || count(999)), "999");
        assert_eq!(with(Lang::En, || dollars(0.1234)), "$0.12");
        assert_eq!(with(Lang::Fr, || dollars(3.0)), "3,00 $");
        // A cached turn costs a fraction of a cent: it is not shown as free.
        assert_eq!(with(Lang::En, || dollars(0.0017)), "$0.0017");
        assert_eq!(with(Lang::En, || dollars(0.000_123)), "$0.00012");
        assert_eq!(with(Lang::Fr, || dollars(0.0015756)), "0,0016 $");
        assert_eq!(with(Lang::En, || dollars(0.0)), "$0.00");
        assert_eq!(with(Lang::En, || dollars(0.0225)), "$0.02");
    }
}
