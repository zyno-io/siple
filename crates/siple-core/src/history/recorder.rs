//! Turns SIP events into history entries. Called from the SIP-to-events bridge for every event;
//! the only state is a small per-call tracker for what the final `Ended` snapshot has lost.

use std::collections::{HashMap, VecDeque};

use siple_config::Config;
use siple_sip::{CallDirection, CallInfo, CallState, SipEvent, TransferRole};

use super::{
    HistoryEnd, HistoryEntry, HistoryOutcome, HistoryStore, HistoryVia, RefusedReason, classify,
    clip,
};

const MAX_TRACKED: usize = 512;
const RECENT_RECORDED: usize = 64;
const MAX_URI: usize = 1024;
const MAX_DISPLAY: usize = 256;
const MAX_REASON: usize = 256;

/// What the recorder remembers about a live call.
#[derive(Debug, Default)]
struct Track {
    /// Outbound: the URI as first seen (redirects and PAI overwrite `remote_uri` later).
    target: Option<String>,
    /// An outbound call received a provisional response.
    rang: bool,
}

#[derive(Debug, Default)]
pub(super) struct Tracker {
    calls: HashMap<String, Track>,
    /// Calls recorded lately with their entry id (`None` while recording was off): a call is
    /// never recorded twice, and a late change of its end can amend the entry.
    recorded: VecDeque<(String, Option<u64>)>,
}

/// What [`HistoryStore::observe`] stored.
pub(crate) enum Recorded {
    /// A new entry (`history.added`).
    Added(HistoryEntry),
    /// An entry changed after the fact (`history.updated`).
    Updated(HistoryEntry),
}

impl HistoryStore {
    /// Looks at one SIP event; returns the entry it stored, if any. Must be called before the
    /// event is announced (see `bridge_sip_events`).
    pub(crate) fn observe(
        &self,
        ev: &SipEvent,
        cfg: &Config,
        stack: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Recorded> {
        match ev {
            // The end of a blind transfer can be settled after the call was recorded.
            SipEvent::CallUpdated { call } if call.state == CallState::Ended => {
                self.amended(call, stack).map(Recorded::Updated)
            }
            SipEvent::CallIncoming { call } | SipEvent::CallUpdated { call } => {
                self.note(call);
                None
            }
            SipEvent::CallState { call } if call.state != CallState::Ended => {
                self.note(call);
                None
            }
            SipEvent::CallState { call } => self.ended(call, cfg, stack).map(Recorded::Added),
            SipEvent::CallRejected {
                account,
                from,
                from_display,
                code,
                reason,
                call_id: None,
            } => {
                let why = match reason.as_str() {
                    "dnd" => RefusedReason::Dnd,
                    "max_calls" => RefusedReason::MaxCalls,
                    _ => return None,
                };
                let now = self.now();
                let acct = cfg.accounts.iter().find(|a| a.id == *account);
                let entry = HistoryEntry {
                    v: 1,
                    id: 0,
                    direction: CallDirection::Inbound,
                    outcome: HistoryOutcome::Refused,
                    account: account.clone(),
                    account_name: acct
                        .map(|a| a.display_name.clone())
                        .filter(|n| !n.is_empty()),
                    local_uri: acct.map(|a| clip(&a.aor(), MAX_URI)).unwrap_or_default(),
                    remote_uri: clip(from, MAX_URI),
                    remote_display: from_display.as_deref().map(|d| clip(d, MAX_DISPLAY)),
                    target: None,
                    started_at: now,
                    answered_at: None,
                    ended_at: now,
                    end: HistoryEnd {
                        code: *code,
                        reason: clip(reason, MAX_REASON),
                        by: siple_sip::EndedBy::Local,
                        cause: siple_sip::EndCause::Rejected,
                        q850_cause: None,
                        problem: None,
                    },
                    via: None,
                    transferred_to: None,
                    refused: Some(why),
                    sip_call_id: None,
                };
                self.insert(entry).map(Recorded::Added)
            }
            _ => None,
        }
    }

    fn tracker(&self) -> std::sync::MutexGuard<'_, Tracker> {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A call that has not ended: remember what the end snapshot will not know.
    fn note(&self, call: &CallInfo) {
        let mut t = self.tracker();
        if !t.calls.contains_key(&call.id) && t.calls.len() >= MAX_TRACKED {
            // Only leaks when an Ended event was lost; drop an arbitrary old one.
            if let Some(k) = t.calls.keys().next().cloned() {
                t.calls.remove(&k);
            }
        }
        let track = t.calls.entry(call.id.clone()).or_default();
        if call.direction == CallDirection::Outbound && track.target.is_none() {
            track.target = Some(call.remote_uri.clone());
        }
        if call.state == CallState::Early {
            track.rang = true;
        }
    }

    fn ended(
        &self,
        call: &CallInfo,
        cfg: &Config,
        stack: &dyn Fn(&str) -> Option<String>,
    ) -> Option<HistoryEntry> {
        let track = {
            let mut t = self.tracker();
            if t.recorded.iter().any(|(c, _)| *c == call.id) {
                return None;
            }
            t.calls.remove(&call.id).unwrap_or_default()
        };
        let end = call.end.as_ref()?;
        let outcome = classify(call, track.rang, self.stopping());
        let acct = cfg.accounts.iter().find(|a| a.id == call.account);
        let via = match &call.transfer {
            Some(t) if t.role == TransferRole::Consult => Some(HistoryVia::Consult),
            _ if call.transferred_from.is_some() => Some(HistoryVia::Refer),
            _ if call.replaces.is_some() => Some(HistoryVia::Replaces),
            _ => None,
        };
        let transferred_to = if outcome == HistoryOutcome::Transferred {
            transferred_to(call, stack)
        } else {
            None
        };
        let target = match call.direction {
            CallDirection::Outbound => track.target.or_else(|| Some(call.remote_uri.clone())),
            CallDirection::Inbound => None,
        };
        let entry = HistoryEntry {
            v: 1,
            id: 0,
            direction: call.direction,
            outcome,
            account: call.account.clone(),
            account_name: acct
                .map(|a| a.display_name.clone())
                .filter(|n| !n.is_empty()),
            local_uri: clip(&call.local_uri, MAX_URI),
            remote_uri: clip(&call.remote_uri, MAX_URI),
            remote_display: call
                .remote_display
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| clip(d, MAX_DISPLAY)),
            target: target.map(|t| clip(&t, MAX_URI)),
            started_at: call.created_at,
            answered_at: call.answered_at,
            ended_at: call.ended_at.unwrap_or_else(|| self.now()),
            end: HistoryEnd {
                code: end.code,
                reason: clip(&end.reason, MAX_REASON),
                by: end.by,
                cause: end.cause,
                q850_cause: end.q850_cause,
                problem: end.problem().map(|p| p.id().to_string()),
            },
            via,
            transferred_to,
            refused: None,
            sip_call_id: Some(clip(&call.sip_call_id, MAX_URI)).filter(|s| !s.is_empty()),
        };
        let stored = self.insert(entry);
        let mut t = self.tracker();
        t.recorded
            .push_back((call.id.clone(), stored.as_ref().map(|e| e.id)));
        while t.recorded.len() > RECENT_RECORDED {
            t.recorded.pop_front();
        }
        stored
    }

    /// An already recorded call whose end was settled later: the transferee's BYE beat the
    /// final transfer NOTIFY, so it was first recorded as a plain answered call.
    fn amended(
        &self,
        call: &CallInfo,
        stack: &dyn Fn(&str) -> Option<String>,
    ) -> Option<HistoryEntry> {
        if call.end.as_ref()?.cause != siple_sip::EndCause::Transferred {
            return None;
        }
        let id = self
            .tracker()
            .recorded
            .iter()
            .find(|(c, _)| *c == call.id)?
            .1?;
        let to = transferred_to(call, stack);
        self.amend(id, |e| {
            if e.outcome != HistoryOutcome::Answered {
                return false;
            }
            e.outcome = HistoryOutcome::Transferred;
            e.end.cause = siple_sip::EndCause::Transferred;
            e.transferred_to = to;
            true
        })
    }
}

/// Where we sent the other party, for the original leg of a transfer; `stack` maps a transfer
/// session id to its target URI.
fn transferred_to(call: &CallInfo, stack: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    match &call.transfer {
        Some(t) if t.role == TransferRole::Original => {
            stack(&t.session_id).map(|u| clip(&u, MAX_URI))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::info;
    use crate::history::{HistoryStore, StoreOptions};
    use siple_sip::{EndCause, EndedBy, TransferRef};
    use std::sync::Arc;

    fn open(dir: &std::path::Path) -> Arc<HistoryStore> {
        HistoryStore::open(StoreOptions::new(
            dir,
            &Default::default(),
            Arc::new(crate::events::EventLog::default()),
        ))
    }

    #[tokio::test]
    async fn late_transfer_outcome_amends_the_entry_and_never_leaks_a_track() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        let cfg = Config::default();
        let lookup = |sid: &str| (sid == "t1").then(|| "sip:1009@pbx.example.test".to_string());

        // The transferee's BYE beat the final NOTIFY: first a plain remote hang-up...
        let mut call = info(
            CallDirection::Outbound,
            true,
            (EndCause::RemoteHangup, EndedBy::Remote, 200),
        );
        call.transfer = Some(TransferRef {
            session_id: "t1".into(),
            role: TransferRole::Original,
        });
        let r = s.observe(&SipEvent::CallState { call: call.clone() }, &cfg, &lookup);
        let Some(Recorded::Added(e)) = r else {
            panic!("expected an added entry")
        };
        assert_eq!(e.outcome, HistoryOutcome::Answered);

        // ...then the cause is patched and a CallUpdated (state Ended) follows.
        call.end.as_mut().unwrap().cause = EndCause::Transferred;
        let ev = SipEvent::CallUpdated { call };
        let Some(Recorded::Updated(u)) = s.observe(&ev, &cfg, &lookup) else {
            panic!("expected an updated entry")
        };
        assert_eq!(u.id, e.id);
        assert_eq!(u.outcome, HistoryOutcome::Transferred);
        assert_eq!(u.end.cause, EndCause::Transferred);
        assert_eq!(
            u.transferred_to.as_deref(),
            Some("sip:1009@pbx.example.test")
        );
        // Not twice, and the ended call left no tracker entry behind.
        assert!(s.observe(&ev, &cfg, &lookup).is_none());
        assert!(s.tracker().calls.is_empty());
        assert_eq!(s.query(&Default::default()).total, 1);
        s.flush(std::time::Duration::from_secs(5)).await;
        assert!(
            std::fs::read_to_string(dir.path().join("history.jsonl"))
                .unwrap()
                .contains("\"transferred\"")
        );
    }

    #[tokio::test]
    async fn ended_updates_of_ordinary_calls_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        let cfg = Config::default();
        let call = info(
            CallDirection::Inbound,
            true,
            (EndCause::RemoteHangup, EndedBy::Remote, 200),
        );
        assert!(
            s.observe(&SipEvent::CallUpdated { call: call.clone() }, &cfg, &|_| {
                None
            })
            .is_none()
        );
        assert!(
            s.tracker().calls.is_empty(),
            "an ended call is never tracked"
        );
        let _ = s.observe(&SipEvent::CallState { call: call.clone() }, &cfg, &|_| None);
        assert!(
            s.observe(&SipEvent::CallUpdated { call }, &cfg, &|_| None)
                .is_none()
        );
    }
}
