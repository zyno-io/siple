//! Turns SIP events into history entries. Called from the SIP-to-events bridge for every event;
//! the only state is a small per-call tracker for what the final `Ended` snapshot has lost.

use std::collections::{HashMap, VecDeque};

use siple_config::Config;
use siple_sip::{CallDirection, CallInfo, CallState, SipEvent, SipStack, TransferRole};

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
    /// Call ids recorded lately: a call is never recorded twice.
    recorded: VecDeque<String>,
}

impl HistoryStore {
    /// Looks at one SIP event; returns the entry it stored, if any. Must be called before the
    /// event is announced (see `bridge_sip_events`).
    pub(crate) fn observe(
        &self,
        ev: &SipEvent,
        cfg: &Config,
        stack: &SipStack,
    ) -> Option<HistoryEntry> {
        match ev {
            SipEvent::CallIncoming { call } | SipEvent::CallUpdated { call } => {
                self.note(call);
                None
            }
            SipEvent::CallState { call } if call.state != CallState::Ended => {
                self.note(call);
                None
            }
            SipEvent::CallState { call } => self.ended(call, cfg, stack),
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
                self.insert(entry)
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

    fn ended(&self, call: &CallInfo, cfg: &Config, stack: &SipStack) -> Option<HistoryEntry> {
        let track = {
            let mut t = self.tracker();
            if t.recorded.contains(&call.id) {
                return None;
            }
            t.recorded.push_back(call.id.clone());
            while t.recorded.len() > RECENT_RECORDED {
                t.recorded.pop_front();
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
        let transferred_to = match &call.transfer {
            Some(t)
                if outcome == HistoryOutcome::Transferred && t.role == TransferRole::Original =>
            {
                stack
                    .transfer(&t.session_id)
                    .ok()
                    .map(|s| clip(&s.target_uri, MAX_URI))
            }
            _ => None,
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
        self.insert(entry)
    }
}
