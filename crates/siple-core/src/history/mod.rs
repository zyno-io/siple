//! Call history ("Recent calls"): one entry per finished call, kept in `history.jsonl` next to
//! `config.toml`.
//!
//! * [`recorder`] turns the SIP event stream into entries (called from the SIP-to-events bridge).
//! * [`store`] keeps the entries in memory and mirrors them to the file through one writer thread.
//! * [`methods`] is the control API (`history.list`, `history.delete`, `history.clear`,
//!   `history.mark_seen`).
//!
//! Privacy: the file is created with mode 0600, deleting rewrites it before the call returns and
//! this module never logs a phone number or address, only counts.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use siple_sip::{CallDirection, CallInfo, EndCause, EndedBy};

mod methods;
mod recorder;
mod store;

pub(crate) use methods::HISTORY_METHODS;
pub use methods::history_methods;
pub(crate) use recorder::Recorded;
pub(crate) use store::{ClearScope, Query, StoreOptions};
pub use store::{HistoryStore, HistorySummary};

/// File name inside the config directory.
pub const HISTORY_FILE: &str = "history.jsonl";

/// What became of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOutcome {
    /// Answered (whoever hung up first).
    Answered,
    /// Answered, then handed over by a transfer (or replaced).
    Transferred,
    /// Incoming call that rang and was not answered.
    Missed,
    /// Incoming call refused without ringing: do-not-disturb or the line limit.
    Refused,
    /// We declined an incoming call, or the remote declined ours (603 and friends).
    Declined,
    /// Incoming call another device answered (ring group, CANCEL with cause 200).
    AnsweredElsewhere,
    /// Our call met a busy line.
    Busy,
    /// Our call rang and nobody answered.
    NoAnswer,
    /// We hung up our call before it was answered.
    Cancelled,
    /// Our call failed; `end.problem` says why.
    Failed,
}

impl HistoryOutcome {
    /// Every outcome, in documentation order.
    pub const ALL: [Self; 10] = [
        Self::Answered,
        Self::Transferred,
        Self::Missed,
        Self::Refused,
        Self::Declined,
        Self::AnsweredElsewhere,
        Self::Busy,
        Self::NoAnswer,
        Self::Cancelled,
        Self::Failed,
    ];

    /// The snake_case name used on the wire and in the file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Transferred => "transferred",
            Self::Missed => "missed",
            Self::Refused => "refused",
            Self::Declined => "declined",
            Self::AnsweredElsewhere => "answered_elsewhere",
            Self::Busy => "busy",
            Self::NoAnswer => "no_answer",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    /// Calls the user did not get: counted by the missed-call badge.
    pub fn is_missed(self) -> bool {
        matches!(self, Self::Missed | Self::Refused)
    }
}

/// How a call came about when it was not a plain dial or ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryVia {
    /// The consult leg of a transfer we made.
    Consult,
    /// The remote party transferred the call to us (REFER).
    Refer,
    /// An INVITE with `Replaces` took over another call.
    Replaces,
}

/// Why an incoming call was refused without ringing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusedReason {
    /// Do-not-disturb.
    Dnd,
    /// `max_calls` reached.
    MaxCalls,
}

/// How the call ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEnd {
    /// SIP status.
    pub code: u16,
    /// Reason phrase or short reason.
    pub reason: String,
    /// Which side ended it.
    pub by: EndedBy,
    /// Stable category.
    pub cause: EndCause,
    /// Q.850 cause from a `Reason` header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q850_cause: Option<u16>,
    /// Problem kind id in the file; the API renders `{kind, title, hint}`. The deserializer
    /// accepts either a string or an object with `kind`, so API JSON parses too.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "problem_kind"
    )]
    pub problem: Option<String>,
}

fn problem_kind<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Kind {
        Id(String),
        Obj { kind: String },
    }
    Ok(Option::<Kind>::deserialize(d)?.map(|k| match k {
        Kind::Id(s) | Kind::Obj { kind: s } => s,
    }))
}

fn one() -> u8 {
    1
}

/// One finished call. No `deny_unknown_fields`: a newer build's file stays readable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Format version of the line.
    #[serde(default = "one")]
    pub v: u8,
    /// Strictly increasing (milliseconds-based), unique in practice; the handle for delete.
    pub id: u64,
    /// Who called whom.
    pub direction: CallDirection,
    /// What became of the call.
    pub outcome: HistoryOutcome,
    /// Account id at record time.
    pub account: String,
    /// The account's display name at record time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    /// Our address, or the inbound `To` (which number was called).
    #[serde(default)]
    pub local_uri: String,
    /// The final identity of the other side.
    pub remote_uri: String,
    /// Display name of the other side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_display: Option<String>,
    /// Outbound: the URI as dialed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// When the call was created (dialed or started ringing).
    pub started_at: DateTime<Utc>,
    /// When it was answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<DateTime<Utc>>,
    /// When it ended.
    pub ended_at: DateTime<Utc>,
    /// How it ended.
    pub end: HistoryEnd,
    /// Transfer provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<HistoryVia>,
    /// Transferred calls: where we sent the other party.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferred_to: Option<String>,
    /// Refused calls: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<RefusedReason>,
    /// SIP Call-ID (works with `call.sip_trace` while the trace is kept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sip_call_id: Option<String>,
}

impl HistoryEntry {
    /// Seconds from the start to the answer (or the end when never answered).
    pub fn ring_secs(&self) -> i64 {
        (self.answered_at.unwrap_or(self.ended_at) - self.started_at)
            .num_seconds()
            .max(0)
    }

    /// Seconds of conversation; 0 when never answered.
    pub fn talk_secs(&self) -> i64 {
        self.answered_at
            .map(|a| (self.ended_at - a).num_seconds().max(0))
            .unwrap_or(0)
    }

    /// What to dial to call the other side back, `None` when the number was withheld.
    pub fn callback(&self) -> Option<String> {
        let src = match self.direction {
            CallDirection::Outbound => self.target.as_deref().unwrap_or(&self.remote_uri),
            CallDirection::Inbound => &self.remote_uri,
        };
        callback_of(src)
    }

    /// The API shape: every field (nulls included, no `v`) plus `callback`, `ring_secs` and
    /// `talk_secs`; `end.problem` rendered as `{kind, title, hint}`.
    pub fn to_api(&self) -> Value {
        let mut end = json!({
            "code": self.end.code,
            "reason": self.end.reason,
            "by": self.end.by,
            "cause": self.end.cause,
            "q850_cause": self.end.q850_cause,
        });
        if let Some(p) = self
            .end
            .problem
            .as_deref()
            .and_then(siple_sip::Problem::from_id)
        {
            end["problem"] = serde_json::to_value(p).unwrap_or(Value::Null);
        }
        json!({
            "id": self.id,
            "direction": self.direction,
            "outcome": self.outcome,
            "account": self.account,
            "account_name": self.account_name,
            "local_uri": self.local_uri,
            "remote_uri": self.remote_uri,
            "remote_display": self.remote_display,
            "target": self.target,
            "callback": self.callback(),
            "started_at": self.started_at,
            "answered_at": self.answered_at,
            "ended_at": self.ended_at,
            "ring_secs": self.ring_secs(),
            "talk_secs": self.talk_secs(),
            "end": end,
            "via": self.via,
            "transferred_to": self.transferred_to,
            "refused": self.refused,
            "sip_call_id": self.sip_call_id,
        })
    }
}

/// The user part of a SIP/tel URI and its host, both unparsed beyond parameters and ports.
fn split_uri(uri: &str) -> (Option<&str>, String, &str) {
    let mut s = uri.trim();
    if let (Some(a), Some(b)) = (s.find('<'), s.rfind('>'))
        && a < b
    {
        s = &s[a + 1..b];
    }
    let (scheme, rest) = match s.split_once(':') {
        Some((sc, r)) if sc.chars().all(|c| c.is_ascii_alphabetic()) && !sc.is_empty() => {
            (Some(sc), r)
        }
        _ => (None, s),
    };
    let (user, host) = match rest.split_once('@') {
        Some((u, h)) => (u, h),
        None if scheme.is_some_and(|sc| sc.eq_ignore_ascii_case("tel")) => (rest, ""),
        None if scheme.is_none() => (rest, ""),
        None => ("", rest),
    };
    let user = user.split([';', ':']).next().unwrap_or("");
    let host_raw = host.split([';', '?']).next().unwrap_or("");
    let host = match host_raw.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host_raw,
    }
    .to_ascii_lowercase();
    (scheme, host, user)
}

/// The user part of `uri`, empty when there is none.
pub(crate) fn user_part(uri: &str) -> &str {
    split_uri(uri).2
}

fn dialable(user: &str) -> bool {
    user.chars().any(|c| c.is_ascii_digit())
        && user
            .chars()
            .all(|c| c.is_ascii_digit() || "+*#-.() ".contains(c))
}

/// The callback rule (mirrors the GUI's `short_uri`): a dialable number loses its separators;
/// anything else comes back as the plain URI; withheld numbers give `None`.
fn callback_of(uri: &str) -> Option<String> {
    let (scheme, host, user) = split_uri(uri);
    let user = user.trim();
    if user.is_empty() || user.eq_ignore_ascii_case("anonymous") || host.ends_with(".invalid") {
        return None;
    }
    let numeric_scheme = scheme.is_none_or(|s| {
        ["sip", "sips", "tel"]
            .iter()
            .any(|k| s.eq_ignore_ascii_case(k))
    });
    if numeric_scheme && dialable(user) {
        return Some(user.chars().filter(|c| !"-.() ".contains(*c)).collect());
    }
    let t = uri.trim();
    let bare = match (t.find('<'), t.rfind('>')) {
        (Some(a), Some(b)) if a < b => &t[a + 1..b],
        _ => t,
    };
    Some(bare.to_string())
}

/// Longest `s` clipped to `max` characters (on a char boundary).
pub(crate) fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// The outcome of a finished call. `rang` = an outbound call saw a provisional response;
/// `stopping` = the app is shutting down (a call that ended because we quit while it rang is
/// missed, not declined).
pub(crate) fn classify(info: &CallInfo, rang: bool, stopping: bool) -> HistoryOutcome {
    use HistoryOutcome as O;
    let Some(end) = &info.end else {
        return O::Failed;
    };
    if info.answered_at.is_some() {
        return if matches!(end.cause, EndCause::Transferred | EndCause::Replaced) {
            O::Transferred
        } else {
            O::Answered
        };
    }
    match info.direction {
        CallDirection::Inbound => match (end.cause, end.by) {
            (EndCause::Cancelled, EndedBy::Remote) => O::AnsweredElsewhere,
            (EndCause::Rejected | EndCause::Hangup | EndCause::Cancelled, EndedBy::Local)
                if !stopping =>
            {
                O::Declined
            }
            _ => O::Missed,
        },
        CallDirection::Outbound => match (end.cause, end.by, end.code) {
            (EndCause::Cancelled | EndCause::Hangup, EndedBy::Local, _) => O::Cancelled,
            (_, _, 486 | 600) => O::Busy,
            (_, _, 603 | 607 | 608) => O::Declined,
            (EndCause::Cancelled, EndedBy::Remote, _) => O::NoAnswer,
            (_, _, 408 | 480) if rang => O::NoAnswer,
            _ => O::Failed,
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use siple_sip::{CallEnd, CallState};

    pub(crate) fn info(
        dir: CallDirection,
        answered: bool,
        end: (EndCause, EndedBy, u16),
    ) -> CallInfo {
        let now = Utc::now();
        CallInfo {
            id: "c1".into(),
            account: "a".into(),
            direction: dir,
            state: CallState::Ended,
            remote_uri: "sip:1003@pbx.example.test".into(),
            remote_display: None,
            local_uri: "sip:1001@pbx.example.test".into(),
            sip_call_id: "abc".into(),
            created_at: now,
            answered_at: answered.then_some(now),
            ended_at: Some(now),
            end: Some(CallEnd {
                code: end.2,
                reason: "x".into(),
                by: end.1,
                missed: false,
                q850_cause: None,
                cause: end.0,
            }),
            hold: Default::default(),
            hold_changed_at: None,
            pending: None,
            muted: false,
            negotiated: None,
            early_media: false,
            alert_info: None,
            pai: None,
            rpid: None,
            srtp_fallback: false,
            transferred_from: None,
            replaces: None,
            transfer: None,
            reconnecting: false,
        }
    }

    #[test]
    fn classify_table() {
        use CallDirection::{Inbound, Outbound};
        use EndCause as C;
        use EndedBy::{Local, Remote};
        use HistoryOutcome as O;
        type Case = (CallDirection, bool, (EndCause, EndedBy, u16), bool, bool, O);
        let cases: &[Case] = &[
            (
                Inbound,
                true,
                (C::Hangup, Local, 200),
                false,
                false,
                O::Answered,
            ),
            (
                Inbound,
                true,
                (C::RemoteHangup, Remote, 200),
                false,
                false,
                O::Answered,
            ),
            (
                Outbound,
                true,
                (C::Transferred, Local, 200),
                false,
                false,
                O::Transferred,
            ),
            (
                Inbound,
                true,
                (C::Replaced, Remote, 200),
                false,
                false,
                O::Transferred,
            ),
            (
                Inbound,
                false,
                (C::Cancelled, Remote, 487),
                false,
                false,
                O::AnsweredElsewhere,
            ),
            (
                Inbound,
                false,
                (C::Rejected, Local, 486),
                false,
                false,
                O::Declined,
            ),
            (
                Inbound,
                false,
                (C::Hangup, Local, 486),
                false,
                false,
                O::Declined,
            ),
            (
                Inbound,
                false,
                (C::Rejected, Local, 603),
                false,
                true,
                O::Missed,
            ),
            (
                Inbound,
                false,
                (C::Missed, Remote, 487),
                false,
                false,
                O::Missed,
            ),
            (
                Inbound,
                false,
                (C::Failed, Remote, 408),
                false,
                false,
                O::Missed,
            ),
            (
                Outbound,
                false,
                (C::Hangup, Local, 487),
                false,
                false,
                O::Cancelled,
            ),
            (
                Outbound,
                false,
                (C::Cancelled, Local, 487),
                true,
                false,
                O::Cancelled,
            ),
            (
                Outbound,
                false,
                (C::Rejected, Remote, 486),
                false,
                false,
                O::Busy,
            ),
            (
                Outbound,
                false,
                (C::Rejected, Remote, 600),
                false,
                false,
                O::Busy,
            ),
            (
                Outbound,
                false,
                (C::Rejected, Remote, 603),
                false,
                false,
                O::Declined,
            ),
            (
                Outbound,
                false,
                (C::Rejected, Remote, 607),
                false,
                false,
                O::Declined,
            ),
            (
                Outbound,
                false,
                (C::Cancelled, Remote, 487),
                true,
                false,
                O::NoAnswer,
            ),
            (
                Outbound,
                false,
                (C::Failed, Remote, 408),
                true,
                false,
                O::NoAnswer,
            ),
            (
                Outbound,
                false,
                (C::Failed, Remote, 480),
                true,
                false,
                O::NoAnswer,
            ),
            (
                Outbound,
                false,
                (C::Failed, Remote, 408),
                false,
                false,
                O::Failed,
            ),
            (
                Outbound,
                false,
                (C::Rejected, Remote, 404),
                true,
                false,
                O::Failed,
            ),
            (
                Outbound,
                false,
                (C::Failed, Remote, 503),
                true,
                false,
                O::Failed,
            ),
        ];
        for (dir, ans, end, rang, stopping, want) in cases {
            let i = info(*dir, *ans, *end);
            assert_eq!(
                classify(&i, *rang, *stopping),
                *want,
                "{dir:?} {ans} {end:?} rang={rang}"
            );
        }
    }

    fn entry(dir: CallDirection, remote: &str, target: Option<&str>) -> HistoryEntry {
        let now = Utc::now();
        HistoryEntry {
            v: 1,
            id: 1,
            direction: dir,
            outcome: HistoryOutcome::Answered,
            account: "a".into(),
            account_name: None,
            local_uri: String::new(),
            remote_uri: remote.into(),
            remote_display: None,
            target: target.map(Into::into),
            started_at: now,
            answered_at: None,
            ended_at: now,
            end: HistoryEnd {
                code: 200,
                reason: "OK".into(),
                by: EndedBy::Local,
                cause: EndCause::Hangup,
                q850_cause: None,
                problem: None,
            },
            via: None,
            transferred_to: None,
            refused: None,
            sip_call_id: None,
        }
    }

    #[test]
    fn callback_rules() {
        let cb = |s: &str| entry(CallDirection::Inbound, s, None).callback();
        assert_eq!(cb("tel:+15551234567").as_deref(), Some("+15551234567"));
        assert_eq!(
            cb("sip:+1 (555) 123-4567@pbx.example.test;user=phone").as_deref(),
            Some("+15551234567")
        );
        assert_eq!(cb("sip:1003@pbx.example.test").as_deref(), Some("1003"));
        assert_eq!(
            cb("sip:1003@pbx.example.test:5060").as_deref(),
            Some("1003")
        );
        assert_eq!(cb("<sip:1003@pbx.example.test>").as_deref(), Some("1003"));
        assert_eq!(cb("sip:*97@pbx.example.test").as_deref(), Some("*97"));
        assert_eq!(cb("sip:anonymous@anonymous.invalid"), None);
        assert_eq!(cb("sip:Anonymous@pbx.example.test"), None);
        assert_eq!(cb("sip:1003@host.invalid"), None);
        assert_eq!(cb("sip:pbx.example.test"), None);
        assert_eq!(cb("tel:"), None);
        assert_eq!(
            cb("sip:alice@example.test").as_deref(),
            Some("sip:alice@example.test")
        );
        assert_eq!(
            cb("<sip:alice@example.test>").as_deref(),
            Some("sip:alice@example.test")
        );
        // Outbound prefers the target as dialed over the final identity.
        let e = entry(
            CallDirection::Outbound,
            "sip:1005@pbx.example.test",
            Some("sip:1003@pbx.example.test"),
        );
        assert_eq!(e.callback().as_deref(), Some("1003"));
        let e = entry(CallDirection::Outbound, "sip:1005@pbx.example.test", None);
        assert_eq!(e.callback().as_deref(), Some("1005"));
        // Inbound ignores a target.
        let e = entry(
            CallDirection::Inbound,
            "sip:1005@pbx.example.test",
            Some("sip:1003@pbx.example.test"),
        );
        assert_eq!(e.callback().as_deref(), Some("1005"));
    }

    #[test]
    fn to_api_key_set() {
        let mut e = entry(CallDirection::Outbound, "sip:1003@pbx.example.test", None);
        e.end.problem = Some("busy".into());
        let v = e.to_api();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut want = vec![
            "id",
            "direction",
            "outcome",
            "account",
            "account_name",
            "local_uri",
            "remote_uri",
            "remote_display",
            "target",
            "callback",
            "started_at",
            "answered_at",
            "ended_at",
            "ring_secs",
            "talk_secs",
            "end",
            "via",
            "transferred_to",
            "refused",
            "sip_call_id",
        ];
        want.sort_unstable();
        assert_eq!(keys, want);
        assert_eq!(v["end"]["problem"]["kind"], "busy");
        assert_eq!(v["direction"], "outbound");
        assert_eq!(v["outcome"], "answered");
        assert!(v["target"].is_null());
        let mut end_keys: Vec<&str> = v["end"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        end_keys.sort_unstable();
        assert_eq!(
            end_keys,
            ["by", "cause", "code", "problem", "q850_cause", "reason"]
        );
        e.end.problem = None;
        assert!(e.to_api()["end"].get("problem").is_none());
    }

    #[test]
    fn problem_kind_accepts_string_and_object() {
        let base = |p: &str| {
            let mut v =
                serde_json::to_value(entry(CallDirection::Inbound, "sip:1@x.test", None)).unwrap();
            v["end"]["problem"] = serde_json::from_str(p).unwrap();
            serde_json::from_value::<HistoryEntry>(v).unwrap()
        };
        assert_eq!(base("\"busy\"").end.problem.as_deref(), Some("busy"));
        assert_eq!(
            base(r#"{"kind":"busy","title":"Busy","hint":"x"}"#)
                .end
                .problem
                .as_deref(),
            Some("busy")
        );
        assert_eq!(base("null").end.problem, None);
    }

    #[test]
    fn durations_clamp_and_clip_is_char_safe() {
        let mut e = entry(CallDirection::Inbound, "sip:1@x.test", None);
        e.answered_at = Some(e.started_at + chrono::Duration::seconds(5));
        e.ended_at = e.started_at + chrono::Duration::seconds(65);
        assert_eq!((e.ring_secs(), e.talk_secs()), (5, 60));
        e.ended_at = e.started_at - chrono::Duration::seconds(10);
        assert_eq!((e.ring_secs(), e.talk_secs()), (5, 0));
        e.answered_at = None;
        assert_eq!((e.ring_secs(), e.talk_secs()), (0, 0));
        assert_eq!(clip("héllo", 2), "hé");
        assert_eq!(clip("abc", 10), "abc");
    }
}
