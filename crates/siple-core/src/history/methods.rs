//! The control-API face of the call history: `history.list`, `history.delete`,
//! `history.clear`, `history.mark_seen`.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use siple_config::echo;
use siple_sip::CallDirection;

use super::{ClearScope, HistoryOutcome, Query};
use crate::backend::AppBackend;
use crate::control::ApiError;
use crate::control::methods::{MethodInfo, parse_params};

/// Names served by [`AppBackend::history_method`].
pub(crate) const HISTORY_METHODS: &[&str] = &[
    "history.list",
    "history.delete",
    "history.clear",
    "history.mark_seen",
];

const MAX_LIMIT: u64 = 500;
const MAX_QUERY_CHARS: usize = 128;
const MAX_DELETE_IDS: usize = 500;

const LIST_DOC: &str = "Call history, newest first (by start time): one entry per finished call, and per incoming call refused for do-not-disturb or the line limit. Filters combine with AND; `outcome` takes one value or a list (`[\"missed\",\"refused\"]` = calls you did not get). `query` matches name, address and number case-insensitively; digits also match numbers written with separators. Entry: {id, direction, outcome (answered|transferred|missed|refused|declined|answered_elsewhere|busy|no_answer|cancelled|failed), account, account_name, local_uri, remote_uri, remote_display, target (outbound: as dialed), callback (pass as `call.dial` target on the same account to call back; null when the number was withheld), started_at, answered_at, ended_at, ring_secs, talk_secs, end {code, reason, by, cause, q850_cause, problem?}, via (consult|refer|replaces|null), transferred_to, refused (dnd|max_calls|null), sip_call_id (works with `call.sip_trace` while the trace is kept)}. The entry is in the list before its call's `call.state` ended event is logged, and `history.added` follows that event. `call.wait_for` can return a moment earlier, so wait for `history.added`. A transfer whose result arrives after the call ended amends the entry (`answered` becomes `transferred`) and emits `history.updated`. `limit` 0 returns only the counts; `next_cursor` (null on the last page) goes into `cursor` for the next page. Result {entries, total (matches, ignoring `cursor`), next_cursor, enabled, unseen_missed, seen_through, rev, error? (the file could not be read: the list is in memory only), event_seq}. Stored locally in history.jsonl; kept per [history] retention_days / max_entries.";

/// Schemas of [`HISTORY_METHODS`], chained into `backend_methods()`.
pub fn history_methods() -> Vec<MethodInfo> {
    let outcomes: Vec<&str> = HistoryOutcome::ALL.iter().map(|o| o.name()).collect();
    vec![
        MethodInfo::new(
            "history.list",
            LIST_DOC,
            json!({"type":"object","properties":{
                "direction":{"type":"string","enum":["inbound","outbound"]},
                "outcome":{"oneOf":[
                    {"type":"string","enum":outcomes},
                    {"type":"array","items":{"type":"string","enum":outcomes},"minItems":1}
                ],"description":"One outcome or a list of them."},
                "account":{"type":"string","description":"Account id."},
                "query":{"type":"string","maxLength":MAX_QUERY_CHARS,"description":"Name, address or number."},
                "since":{"type":"string","format":"date-time","description":"RFC 3339; entries that started at or after it."},
                "until":{"type":"string","format":"date-time","description":"RFC 3339; entries that started before it."},
                "limit":{"type":"integer","minimum":0,"maximum":MAX_LIMIT,"description":"Default 50; 0 = counts only."},
                "cursor":{"type":"string","description":"`next_cursor` of the previous page."}
            },"additionalProperties":false}),
        ),
        MethodInfo::new(
            "history.delete",
            "Deletes entries by id. The file is rewritten without them before the call returns (`persisted: false` and `error` when that failed; it is retried). Unknown ids are listed in `missing`. Cannot be undone. Emits `history.removed`. Result {deleted, missing, persisted, error?, event_seq}.",
            json!({"type":"object","properties":{
                "ids":{"type":"array","items":{"type":"integer","minimum":1},"minItems":1,"maxItems":MAX_DELETE_IDS}
            },"required":["ids"],"additionalProperties":false}),
        ),
        MethodInfo::new(
            "history.clear",
            "Deletes the entries of `account`, those that started before `before`, both (AND), or with `all: true` everything (`all` is required without a filter, and not allowed with one). The file is rewritten before the call returns. Cannot be undone. Emits `history.removed`. Result {deleted, persisted, error?, event_seq}.",
            json!({"type":"object","properties":{
                "account":{"type":"string","description":"Account id."},
                "before":{"type":"string","format":"date-time","description":"RFC 3339; entries that started before it."},
                "all":{"const":true,"description":"Delete everything."}
            },"additionalProperties":false}),
        ),
        MethodInfo::new(
            "history.mark_seen",
            "Marks missed and refused calls up to `through_id` (default: newest) as seen. `unseen_missed` (the missed-call badge) counts only newer ones. Never moves backwards; remembered across restarts. Emits `history.seen` when the marker moved. Result {seen_through, unseen_missed, event_seq}.",
            json!({"type":"object","properties":{
                "through_id":{"type":"integer","minimum":0}
            },"additionalProperties":false}),
        ),
    ]
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParams {
    direction: Option<String>,
    outcome: Option<OneOrMany>,
    account: Option<String>,
    query: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<u64>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteParams {
    ids: Vec<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClearParams {
    account: Option<String>,
    before: Option<String>,
    all: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeenParams {
    through_id: Option<u64>,
}

fn parse_enum<T: serde::de::DeserializeOwned>(
    name: &str,
    allowed: &str,
    v: &str,
) -> Result<T, ApiError> {
    serde_json::from_value(Value::String(v.to_string())).map_err(|_| {
        ApiError::invalid_params(format!("`{name}` must be {allowed}, not {}", echo(v)))
    })
}

fn parse_time(name: &str, v: &str) -> Result<DateTime<Utc>, ApiError> {
    DateTime::parse_from_rfc3339(v)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| {
            ApiError::invalid_params(format!(
                "`{name}` must be an RFC 3339 time such as 2026-01-31T09:00:00Z, not {}",
                echo(v)
            ))
        })
}

fn parse_cursor(v: &str) -> Result<(i64, u64), ApiError> {
    v.split_once(':')
        .and_then(|(ms, id)| Some((ms.parse().ok()?, id.parse().ok()?)))
        .ok_or_else(|| {
            ApiError::invalid_params(format!(
                "`cursor` must be a `next_cursor` from history.list, not {}",
                echo(v)
            ))
        })
}

impl AppBackend {
    /// Dispatches one of [`HISTORY_METHODS`].
    pub(crate) async fn history_method(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, ApiError> {
        let h = &self.inner.history;
        let seq = self.event_seq();
        match method {
            "history.list" => {
                let p: ListParams = parse_params(params)?;
                let outcomes = match p.outcome {
                    None => None,
                    Some(OneOrMany::One(o)) => Some(vec![o]),
                    Some(OneOrMany::Many(v)) => Some(v),
                }
                .map(|v| {
                    if v.is_empty() {
                        return Err(ApiError::invalid_params("`outcome` must not be empty"));
                    }
                    v.iter()
                        .map(|o| parse_enum("outcome", &outcome_names(), o))
                        .collect::<Result<Vec<HistoryOutcome>, _>>()
                })
                .transpose()?;
                if p.query
                    .as_ref()
                    .is_some_and(|q| q.chars().count() > MAX_QUERY_CHARS)
                {
                    return Err(ApiError::invalid_params(format!(
                        "`query` is longer than {MAX_QUERY_CHARS} characters"
                    )));
                }
                let limit = p.limit.unwrap_or(50);
                if limit > MAX_LIMIT {
                    return Err(ApiError::invalid_params(format!(
                        "`limit` must be at most {MAX_LIMIT}"
                    )));
                }
                let q = Query {
                    direction: p
                        .direction
                        .as_deref()
                        .map(|d| parse_enum::<CallDirection>("direction", "inbound or outbound", d))
                        .transpose()?,
                    outcomes,
                    account: p.account,
                    text: p.query,
                    since: p
                        .since
                        .as_deref()
                        .map(|t| parse_time("since", t))
                        .transpose()?,
                    until: p
                        .until
                        .as_deref()
                        .map(|t| parse_time("until", t))
                        .transpose()?,
                    limit: limit as usize,
                    cursor: p.cursor.as_deref().map(parse_cursor).transpose()?,
                };
                let page = h.query(&q);
                let mut out = json!({
                    "entries": page.entries.iter().map(|e| e.to_api()).collect::<Vec<_>>(),
                    "total": page.total,
                    "next_cursor": page.next_cursor,
                    "enabled": page.summary.enabled,
                    "unseen_missed": page.summary.unseen_missed,
                    "seen_through": page.summary.seen_through,
                    "rev": page.summary.rev,
                    "event_seq": seq,
                });
                if let Some(e) = page.error {
                    out["error"] = json!(e);
                }
                Ok(out)
            }
            "history.delete" => {
                let p: DeleteParams = parse_params(params)?;
                if p.ids.is_empty() || p.ids.len() > MAX_DELETE_IDS {
                    return Err(ApiError::invalid_params(format!(
                        "`ids` must hold 1 to {MAX_DELETE_IDS} ids"
                    )));
                }
                if p.ids.contains(&0) {
                    return Err(ApiError::invalid_params("`ids` must be 1 or greater"));
                }
                let r = h.delete(&p.ids).await;
                let mut out = json!({
                    "deleted": r.count,
                    "missing": r.missing,
                    "persisted": r.persisted,
                    "event_seq": seq,
                });
                if let Some(e) = r.error {
                    out["error"] = json!(e);
                }
                Ok(out)
            }
            "history.clear" => {
                let p: ClearParams = parse_params(params)?;
                let filtered = p.account.is_some() || p.before.is_some();
                if p.all.is_some_and(|a| !a) {
                    return Err(ApiError::invalid_params("`all` must be true when given"));
                }
                let all = p.all == Some(true);
                if all && filtered {
                    return Err(ApiError::invalid_params(
                        "`all` cannot be combined with `account` or `before`",
                    ));
                }
                if !all && !filtered {
                    return Err(ApiError::invalid_params(
                        "give `account`, `before` or `all: true` (everything)",
                    ));
                }
                let scope = if all {
                    ClearScope::All
                } else {
                    ClearScope::Filter {
                        account: p.account,
                        before: p
                            .before
                            .as_deref()
                            .map(|t| parse_time("before", t))
                            .transpose()?,
                    }
                };
                let r = h.clear(scope).await;
                let mut out = json!({
                    "deleted": r.count,
                    "persisted": r.persisted,
                    "event_seq": seq,
                });
                if let Some(e) = r.error {
                    out["error"] = json!(e);
                }
                Ok(out)
            }
            "history.mark_seen" => {
                let p: SeenParams = parse_params(params)?;
                let (seen, unseen) = h.mark_seen(p.through_id);
                Ok(json!({ "seen_through": seen, "unseen_missed": unseen, "event_seq": seq }))
            }
            other => Err(ApiError::method_not_found(other)),
        }
    }
}

fn outcome_names() -> String {
    HistoryOutcome::ALL
        .iter()
        .map(|o| o.name())
        .collect::<Vec<_>>()
        .join(", ")
}
