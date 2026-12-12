//! What a session spent, as OpenCode's sidebar shows it: the tokens of its context, the
//! share of the model's context window they fill, what it cost, and the tool calls made.
//! Read from the journal of the task (`harness_journal`) after each turn and when a past
//! session opens.
use serde_json::{json, Value};

/// The kinds of journal events the activity is read from.
pub const KINDS: [&str; 11] = [
    "budget.usage",
    "engine.codex.usage",
    "engine.claude.usage",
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
pub fn params(task: &str) -> Value {
    json!({ "taskId": task, "kinds": KINDS, "limit": LIMIT })
}

/// Newest first. A provider reports usage before the matching budget entry, so
/// never pair its window with an older request or a different provider's count.
fn context_counts(events: &[&Value], after: u64) -> (Option<u64>, Option<u64>) {
    let mut added = None;
    for event in events {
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
            "budget.usage" if added.is_none() => added = Some(&payload["added"]["tokens"]),
            "engine.codex.usage" => {
                let usage = &payload["tokenUsage"];
                let tokens = usage["last"]["totalTokens"]
                    .as_u64()
                    .or_else(|| added?.as_u64());
                return (tokens, usage["modelContextWindow"].as_u64());
            }
            "engine.claude.usage" => {
                let window = payload["modelUsage"].as_object().and_then(|models| {
                    let mut windows = models
                        .values()
                        .filter_map(|model| model["contextWindow"].as_u64());
                    let first = windows.next()?;
                    windows.all(|other| other == first).then_some(first)
                });
                return (added.and_then(Value::as_u64), window);
            }
            _ => {}
        }
    }
    (added.and_then(Value::as_u64), None)
}

impl Activity {
    /// The activity of a task from its journal events, in whatever order they come.
    ///
    /// - context: Codex's `engine.codex.usage` (`tokenUsage.last.totalTokens`, the tokens of
    ///   the last request, over `tokenUsage.modelContextWindow`); else the last call that
    ///   `budget.usage` counted (`added.tokens`). Claude Code's `engine.claude.usage` gives
    ///   the window when its `modelUsage` names one (`contextWindow`).
    /// - cost: the task's running total of the last `budget.usage` (`usd`).
    /// - tools: every `tool.requested` journaled under the task.
    pub fn read(events: &Value) -> Self {
        Self::from_events(events.as_array().map_or(&[], Vec::as_slice), 0)
    }

    pub(super) fn from_events(events: &[Value], context_after: u64) -> Self {
        let mut events: Vec<_> = events.iter().collect();
        // Newest first, whatever order the journal answered in.
        events.sort_by_key(|event| std::cmp::Reverse(event["seq"].as_u64().unwrap_or(0)));
        let last = |kind: &str| events.iter().find(|event| event["kind"] == kind).copied();
        let budget = last("budget.usage").map(|event| &event["payload"]);
        let (tokens, window) = context_counts(&events, context_after);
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
