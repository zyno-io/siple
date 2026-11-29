//! The history store: an in-memory list that is authoritative for every query, mirrored to
//! `history.jsonl` by one writer thread.
//!
//! Ordering rules that keep the file consistent with memory:
//!
//! * Every mutation takes `state`, changes memory, bumps `rev`, then enqueues its [`Op`] before
//!   releasing the lock, so channel order equals mutation order.
//! * A [`Op::Rewrite`] carries `through_id` (the newest id its snapshot contains). The writer
//!   skips every [`Op::Append`] with `id <= ` the last rewrite's `through_id`: that entry is
//!   already in the snapshot. Without this, an append queued before a rewrite would be written
//!   twice.
//! * Ids only grow (`max(now_ms, last_id + 1)`), also across a clear-all and a clock step back.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;
use siple_config::HistoryConfig;
use siple_sip::CallDirection;

use super::{HISTORY_FILE, HistoryEntry, HistoryOutcome, user_part};
use crate::events::EventLog;
use crate::state::StateStore;

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

const DEFAULT_FIRST_TICK: Duration = Duration::from_secs(600);
const DEFAULT_TICK: Duration = Duration::from_secs(3600);
const PERSIST_WAIT: Duration = Duration::from_secs(5);

/// What the GUI snapshot carries about the history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct HistorySummary {
    /// `[history] enabled`.
    pub enabled: bool,
    /// Changes whenever the list or the seen marker changes.
    pub rev: u64,
    /// Entries stored.
    pub total: usize,
    /// Missed (and refused) calls newer than the seen marker.
    pub unseen_missed: usize,
    /// The seen marker.
    pub seen_through: u64,
}

/// How the store is opened.
pub(crate) struct StoreOptions {
    pub dir: PathBuf,
    pub cfg: HistoryConfig,
    pub events: Arc<EventLog>,
    #[doc(hidden)]
    pub clock: Clock,
    /// Delay of the first maintenance tick (age prune).
    #[doc(hidden)]
    pub first_tick: Duration,
    /// Delay between later ticks.
    #[doc(hidden)]
    pub tick: Duration,
}

impl StoreOptions {
    pub(crate) fn new(dir: &std::path::Path, cfg: &HistoryConfig, events: Arc<EventLog>) -> Self {
        Self {
            dir: dir.to_path_buf(),
            cfg: cfg.clone(),
            events,
            clock: Arc::new(Utc::now),
            first_tick: DEFAULT_FIRST_TICK,
            tick: DEFAULT_TICK,
        }
    }
}

/// A `history.list` query.
#[derive(Debug, Default, Clone)]
pub(crate) struct Query {
    pub direction: Option<CallDirection>,
    pub outcomes: Option<Vec<HistoryOutcome>>,
    pub account: Option<String>,
    pub text: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: usize,
    /// `(started_ms, id)`: only entries strictly older are returned.
    pub cursor: Option<(i64, u64)>,
}

/// The answer to a [`Query`].
pub(crate) struct Page {
    pub entries: Vec<HistoryEntry>,
    pub total: usize,
    pub next_cursor: Option<String>,
    pub summary: HistorySummary,
    pub error: Option<String>,
}

/// What a delete or clear did.
#[derive(Debug)]
pub(crate) struct Removal {
    pub count: usize,
    pub missing: Vec<u64>,
    pub persisted: bool,
    pub error: Option<String>,
}

/// Which entries `clear` removes (conditions combine with AND).
#[derive(Debug, Clone)]
pub(crate) enum ClearScope {
    All,
    Filter {
        account: Option<String>,
        before: Option<DateTime<Utc>>,
    },
}

type Done = tokio::sync::oneshot::Sender<Result<(), String>>;

pub(super) enum Op {
    Append {
        id: u64,
        line: String,
    },
    Rewrite {
        through_id: u64,
        lines: Vec<String>,
        done: Option<Done>,
    },
    Seen(u64),
    Flush(tokio::sync::oneshot::Sender<()>),
}

struct State {
    cfg: HistoryConfig,
    /// Sorted ascending by `(started_at ms, id)`.
    entries: Vec<HistoryEntry>,
    last_id: u64,
    /// Lines the file holds (or will hold once the queue is processed).
    file_lines: usize,
    seen_through: u64,
    rev: u64,
    unseen_missed: usize,
    stopping: bool,
    /// A write failed: rewrite the whole file at the next opportunity.
    dirty: bool,
    io_broken: Option<String>,
    clock_warned: bool,
}

fn key(e: &HistoryEntry) -> (i64, u64) {
    (e.started_at.timestamp_millis(), e.id)
}

impl State {
    /// Call after any change to `entries` or `seen_through`.
    fn changed(&mut self) {
        self.unseen_missed = self
            .entries
            .iter()
            .filter(|e| e.outcome.is_missed() && e.id > self.seen_through)
            .count();
        self.rev += 1;
    }

    fn lines(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(|e| serde_json::to_string(e).ok())
            .collect()
    }

    /// A rewrite of the whole file from memory.
    fn rewrite_op(&mut self, done: Option<Done>) -> Op {
        self.file_lines = self.entries.len();
        self.dirty = false;
        Op::Rewrite {
            through_id: self.last_id,
            lines: self.lines(),
            done,
        }
    }

    fn summary(&self) -> HistorySummary {
        HistorySummary {
            enabled: self.cfg.enabled,
            rev: self.rev,
            total: self.entries.len(),
            unseen_missed: self.unseen_missed,
            seen_through: self.seen_through,
        }
    }
}

struct Shared {
    dir: PathBuf,
    path: PathBuf,
    events: Arc<EventLog>,
    clock: Clock,
    opened: (Instant, DateTime<Utc>),
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Cap and age limits; returns the rewrite to run when the file is out of step. `guard` skips
    /// the age prune when the wall clock jumped during this run.
    fn prune(&self, now: DateTime<Utc>, guard: bool) -> Option<Op> {
        let (op, removed) = {
            let mut st = self.lock();
            let mut removed = 0usize;
            let max = st.cfg.max_entries as usize;
            if st.entries.len() > max {
                let n = st.entries.len() - max;
                st.entries.drain(..n);
                removed += n;
            }
            if st.cfg.retention_days > 0 {
                let elapsed =
                    chrono::Duration::from_std(self.opened.0.elapsed()).unwrap_or_default();
                let drift = (now - (self.opened.1 + elapsed)).abs();
                if guard && drift > chrono::Duration::days(1) {
                    if !st.clock_warned {
                        st.clock_warned = true;
                        tracing::warn!("system clock jumped; call history age limit skipped");
                    }
                } else {
                    let cutoff = now - chrono::Duration::days(i64::from(st.cfg.retention_days));
                    let before = st.entries.len();
                    st.entries.retain(|e| e.started_at >= cutoff);
                    removed += before - st.entries.len();
                }
            }
            if removed > 0 {
                st.changed();
            }
            let op = (st.file_lines > st.entries.len() || st.dirty).then(|| st.rewrite_op(None));
            (op, removed)
        };
        if removed > 0 {
            tracing::info!(count = removed, "call history entries expired");
            self.events.emit(
                "history.removed",
                None,
                None,
                json!({ "reason": "retention", "count": removed }),
            );
        }
        op
    }
}

/// The call history. Cheap to share; see the module docs for the ordering rules.
pub struct HistoryStore {
    shared: Arc<Shared>,
    tx: Sender<Op>,
    pub(super) tracker: Mutex<super::recorder::Tracker>,
}

impl HistoryStore {
    /// Loads `history.jsonl` and starts the writer thread. Synchronous: call after the instance
    /// lock is held and before accounts start.
    pub(crate) fn open(o: StoreOptions) -> Arc<Self> {
        let dir = o.dir.clone();
        let path = dir.join(HISTORY_FILE);
        remove_stale_temps(&dir);

        let mut needs_rewrite = false;
        let mut io_broken = None;
        let mut entries: Vec<HistoryEntry> = Vec::new();
        match fs::read(&path) {
            Ok(bytes) => {
                let mut by_id: HashMap<u64, HistoryEntry> = HashMap::new();
                let mut parsed = 0usize;
                let mut bad_middle = false;
                let lines: Vec<&[u8]> = bytes
                    .split(|b| *b == b'\n')
                    .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
                    .collect();
                for (i, l) in lines.iter().enumerate() {
                    match serde_json::from_slice::<HistoryEntry>(l) {
                        Ok(e) => {
                            parsed += 1;
                            by_id.insert(e.id, e);
                        }
                        // A torn last line is an interrupted append; stay quiet.
                        Err(_) if i + 1 == lines.len() => needs_rewrite = true,
                        Err(_) => bad_middle = true,
                    }
                }
                if bad_middle {
                    needs_rewrite = true;
                    let bad = dir.join(format!("{HISTORY_FILE}.bad"));
                    match fs::copy(&path, &bad) {
                        Ok(_) => {
                            set_private(&bad);
                            tracing::warn!(
                                "call history had unreadable lines; backed up as history.jsonl.bad"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "cannot back up the unreadable call history")
                        }
                    }
                }
                if by_id.len() != parsed {
                    needs_rewrite = true;
                }
                // The file must end with a newline or the next append would join two entries.
                if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
                    needs_rewrite = true;
                }
                entries = by_id.into_values().collect();
                entries.sort_by_key(key);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::error!(error = %e, "cannot read the call history; keeping it in memory only");
                io_broken = Some(format!("cannot read history.jsonl: {e}"));
            }
        }
        #[cfg(unix)]
        if io_broken.is_none() {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = fs::metadata(&path)
                && m.permissions().mode() & 0o077 != 0
            {
                set_private(&path);
            }
        }
        let max = o.cfg.max_entries as usize;
        if entries.len() > max {
            let n = entries.len() - max;
            entries.drain(..n);
            needs_rewrite = true;
        }
        let seen_through = StateStore::open(&dir).history_seen_through().unwrap_or(0);
        let last_id = entries
            .iter()
            .map(|e| e.id)
            .max()
            .unwrap_or(0)
            .max(seen_through);
        let mut st = State {
            cfg: o.cfg,
            file_lines: entries.len(),
            entries,
            last_id,
            seen_through,
            rev: 1,
            unseen_missed: 0,
            stopping: false,
            dirty: false,
            io_broken: io_broken.clone(),
            clock_warned: false,
        };
        st.changed();
        let (tx, rx) = mpsc::channel();
        let first_op = (needs_rewrite && io_broken.is_none()).then(|| st.rewrite_op(None));
        tracing::info!(entries = st.entries.len(), "call history loaded");
        let shared = Arc::new(Shared {
            dir,
            path,
            events: o.events,
            opened: (Instant::now(), (o.clock)()),
            clock: o.clock,
            state: Mutex::new(st),
        });
        if let Some(op) = first_op {
            let _ = tx.send(op);
        }
        let w = Writer {
            shared: shared.clone(),
            file: None,
            last_rewrite_through: 0,
            broken: io_broken,
            last_error_log: None,
        };
        let (first, tick) = (o.first_tick, o.tick);
        let spawned = std::thread::Builder::new()
            .name("siple-history".into())
            .spawn(move || w.run(&rx, first, tick));
        if let Err(e) = spawned {
            tracing::error!(error = %e, "cannot start the call history writer");
        }
        Arc::new(Self {
            shared,
            tx,
            tracker: Mutex::new(Default::default()),
        })
    }

    /// Applies a changed `[history]` section: the cap and the (guarded) age limit at once.
    pub(crate) fn apply_config(&self, cfg: &HistoryConfig) {
        {
            let mut st = self.shared.lock();
            if st.cfg == *cfg {
                return;
            }
            let enabled_changed = st.cfg.enabled != cfg.enabled;
            st.cfg = cfg.clone();
            if enabled_changed {
                st.rev += 1;
            }
        }
        if let Some(op) = self.shared.prune((self.shared.clock)(), true) {
            let _ = self.tx.send(op);
        }
    }

    /// Stores an entry (assigning its id); `None` while recording is off.
    pub(crate) fn insert(&self, mut e: HistoryEntry) -> Option<HistoryEntry> {
        let mut st = self.shared.lock();
        if !st.cfg.enabled {
            return None;
        }
        let now_ms = u64::try_from((self.shared.clock)().timestamp_millis()).unwrap_or(0);
        e.id = now_ms.max(st.last_id + 1);
        st.last_id = e.id;
        let line = serde_json::to_string(&e).ok()?;
        let at = st.entries.partition_point(|x| key(x) <= key(&e));
        st.entries.insert(at, e.clone());
        let broken = st.io_broken.is_some();
        if !broken {
            let _ = self.tx.send(Op::Append { id: e.id, line });
            st.file_lines += 1;
        }
        let max = st.cfg.max_entries as usize;
        if st.entries.len() > max {
            let n = st.entries.len() - max;
            st.entries.drain(..n);
        }
        if !broken && st.file_lines > max + (max / 10).max(20) {
            let op = st.rewrite_op(None);
            let _ = self.tx.send(op);
        }
        st.changed();
        Some(e)
    }

    /// Runs a query, newest first.
    pub(crate) fn query(&self, q: &Query) -> Page {
        let st = self.shared.lock();
        let text = q.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
        let needle = text.map(str::to_lowercase);
        let digits = text.and_then(query_digits);
        let mut entries = Vec::new();
        let mut total = 0usize;
        let mut more = false;
        let mut last_key = None;
        for e in st.entries.iter().rev() {
            if !q.matches(e, needle.as_deref(), digits.as_deref()) {
                continue;
            }
            total += 1;
            let k = key(e);
            if q.cursor.is_some_and(|c| k >= c) {
                continue;
            }
            if entries.len() < q.limit {
                entries.push(e.clone());
                last_key = Some(k);
            } else {
                more = true;
            }
        }
        Page {
            entries,
            total,
            next_cursor: last_key
                .filter(|_| more)
                .map(|(ms, id)| format!("{ms}:{id}")),
            summary: st.summary(),
            error: st.io_broken.clone(),
        }
    }

    /// Deletes entries by id; returns after the file was rewritten (at most 5 s).
    pub(crate) async fn delete(&self, ids: &[u64]) -> Removal {
        let want: HashSet<u64> = ids.iter().copied().collect();
        let (removed, rx) = {
            let mut st = self.shared.lock();
            let (gone, keep): (Vec<_>, Vec<_>) =
                st.entries.drain(..).partition(|e| want.contains(&e.id));
            st.entries = keep;
            let rx = self.after_removal(&mut st, !gone.is_empty());
            (gone, rx)
        };
        let found: HashSet<u64> = removed.iter().map(|e| e.id).collect();
        let missing: Vec<u64> = ids.iter().copied().filter(|i| !found.contains(i)).collect();
        let (persisted, error) = self.persist(rx).await;
        if !removed.is_empty() {
            self.shared.events.emit(
                "history.removed",
                None,
                None,
                json!({ "reason": "delete", "count": removed.len(),
                        "ids": removed.iter().map(|e| e.id).collect::<Vec<_>>() }),
            );
        }
        Removal {
            count: removed.len(),
            missing,
            persisted,
            error,
        }
    }

    /// Deletes by scope; returns after the file was rewritten (at most 5 s).
    pub(crate) async fn clear(&self, scope: ClearScope) -> Removal {
        let (count, rx) = {
            let mut st = self.shared.lock();
            let n_before = st.entries.len();
            match &scope {
                ClearScope::All => st.entries.clear(),
                ClearScope::Filter { account, before } => st.entries.retain(|e| {
                    let hit = account.as_ref().is_none_or(|a| *a == e.account)
                        && before.is_none_or(|b| e.started_at < b);
                    !hit
                }),
            }
            let count = n_before - st.entries.len();
            let rx = self.after_removal(&mut st, count > 0);
            (count, rx)
        };
        let (persisted, error) = self.persist(rx).await;
        if matches!(scope, ClearScope::All) {
            let _ = fs::remove_file(self.shared.dir.join(format!("{HISTORY_FILE}.bad")));
        }
        if count > 0 {
            let (account, before) = match &scope {
                ClearScope::All => (None, None),
                ClearScope::Filter { account, before } => (account.clone(), *before),
            };
            let mut data = json!({ "reason": "clear", "count": count });
            if let Some(a) = &account {
                data["account"] = json!(a);
            }
            if let Some(b) = before {
                data["before"] = json!(b);
            }
            self.shared
                .events
                .emit("history.removed", account.as_deref(), None, data);
        }
        Removal {
            count,
            missing: Vec::new(),
            persisted,
            error,
        }
    }

    /// Bumps the state after entries were removed and queues the rewrite.
    fn after_removal(
        &self,
        st: &mut State,
        removed: bool,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<(), String>>> {
        if !removed {
            return None;
        }
        st.changed();
        let (done, rx) = tokio::sync::oneshot::channel();
        let op = st.rewrite_op(Some(done));
        let _ = self.tx.send(op);
        Some(rx)
    }

    async fn persist(
        &self,
        rx: Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
    ) -> (bool, Option<String>) {
        let Some(rx) = rx else {
            return (true, None);
        };
        match tokio::time::timeout(PERSIST_WAIT, rx).await {
            Ok(Ok(Ok(()))) => (true, None),
            Ok(Ok(Err(e))) => (false, Some(e)),
            Ok(Err(_)) => (false, Some("the history writer stopped".into())),
            Err(_) => (false, Some("timed out writing the history file".into())),
        }
    }

    /// Marks missed calls up to `through` (default: the newest entry) as seen; returns
    /// `(seen_through, unseen_missed)`. Never moves backwards.
    pub(crate) fn mark_seen(&self, through: Option<u64>) -> (u64, usize) {
        let moved = {
            let mut st = self.shared.lock();
            let newest = st.entries.iter().map(|e| e.id).max().unwrap_or(0);
            let target = through.unwrap_or(newest).min(st.last_id);
            if target > st.seen_through {
                st.seen_through = target;
                st.changed();
                let _ = self.tx.send(Op::Seen(target));
                Some((st.seen_through, st.unseen_missed))
            } else {
                None
            }
        };
        match moved {
            Some((seen, unseen)) => {
                self.shared.events.emit(
                    "history.seen",
                    None,
                    None,
                    json!({ "seen_through": seen, "unseen_missed": unseen }),
                );
                (seen, unseen)
            }
            None => {
                let st = self.shared.lock();
                (st.seen_through, st.unseen_missed)
            }
        }
    }

    /// The numbers the GUI snapshot shows.
    pub fn summary(&self) -> HistorySummary {
        self.shared.lock().summary()
    }

    /// The app is shutting down: inbound calls that end from now on are missed, not declined.
    pub(crate) fn set_stopping(&self) {
        self.shared.lock().stopping = true;
    }

    pub(super) fn stopping(&self) -> bool {
        self.shared.lock().stopping
    }

    pub(super) fn now(&self) -> DateTime<Utc> {
        (self.shared.clock)()
    }

    /// Waits (bounded) until everything queued so far is on disk.
    pub(crate) async fn flush(&self, wait: Duration) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(Op::Flush(tx)).is_ok() {
            let _ = tokio::time::timeout(wait, rx).await;
        }
    }

    /// Test hook: the maintenance tick at a chosen time, without the clock-jump guard.
    #[cfg(test)]
    pub(crate) fn prune_at(&self, now: DateTime<Utc>) {
        if let Some(op) = self.shared.prune(now, false) {
            let _ = self.tx.send(op);
        }
    }

    /// Test hook: the maintenance tick with the clock-jump guard, at a chosen wall time.
    #[cfg(test)]
    pub(crate) fn tick_at(&self, now: DateTime<Utc>) {
        if let Some(op) = self.shared.prune(now, true) {
            let _ = self.tx.send(op);
        }
    }

    /// Test hook: queues a rewrite and an append out of order, as a race would.
    #[cfg(test)]
    pub(super) fn send_raw(&self, op: Op) {
        let _ = self.tx.send(op);
    }
}

impl Query {
    fn matches(&self, e: &HistoryEntry, needle: Option<&str>, digits: Option<&str>) -> bool {
        if self.direction.is_some_and(|d| d != e.direction) {
            return false;
        }
        if self
            .outcomes
            .as_ref()
            .is_some_and(|o| !o.contains(&e.outcome))
        {
            return false;
        }
        if self.account.as_ref().is_some_and(|a| *a != e.account) {
            return false;
        }
        if self.since.is_some_and(|s| e.started_at < s)
            || self.until.is_some_and(|u| e.started_at >= u)
        {
            return false;
        }
        let Some(needle) = needle else {
            return true;
        };
        let callback = e.callback();
        let fields = [
            e.remote_display.as_deref(),
            Some(e.remote_uri.as_str()),
            e.target.as_deref(),
            callback.as_deref(),
        ];
        if fields
            .iter()
            .flatten()
            .any(|f| f.to_lowercase().contains(needle))
        {
            return true;
        }
        digits.is_some_and(|d| {
            [Some(e.remote_uri.as_str()), e.target.as_deref()]
                .into_iter()
                .flatten()
                .map(user_part)
                .chain(callback.as_deref())
                .any(|f| only_digits(f).contains(d))
        })
    }
}

fn only_digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

/// The digits of a query that looks like a phone number (at least two digits, only digits and
/// the usual separators).
fn query_digits(q: &str) -> Option<String> {
    let number_like = q
        .chars()
        .all(|c| c.is_ascii_digit() || "+-.() ".contains(c));
    let d = only_digits(q);
    (number_like && d.len() >= 2).then_some(d)
}

fn remove_stale_temps(dir: &std::path::Path) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("history.jsonl.") && name.ends_with(".tmp") {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// `chmod 0600` on unix; nothing elsewhere (the file inherits the profile directory's ACL).
fn set_private(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn open_append(path: &std::path::Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Owns every write to the file.
struct Writer {
    shared: Arc<Shared>,
    file: Option<File>,
    last_rewrite_through: u64,
    broken: Option<String>,
    last_error_log: Option<Instant>,
}

impl Writer {
    fn run(mut self, rx: &Receiver<Op>, first_tick: Duration, tick: Duration) {
        let mut next = Instant::now() + first_tick;
        loop {
            match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(op) => self.handle(op),
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(op) = self.shared.prune((self.shared.clock)(), true) {
                        self.handle(op);
                    }
                    next = Instant::now() + tick;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn handle(&mut self, op: Op) {
        match op {
            Op::Append { id, line } => {
                if id <= self.last_rewrite_through || self.broken.is_some() {
                    return;
                }
                if let Err(e) = self.append(&line) {
                    self.file = None;
                    self.shared.lock().dirty = true;
                    self.log_error("cannot append to the call history", &e);
                }
            }
            Op::Rewrite {
                through_id,
                lines,
                done,
            } => {
                let r = self.rewrite(&lines);
                match &r {
                    Ok(()) => self.last_rewrite_through = self.last_rewrite_through.max(through_id),
                    Err(e) => {
                        self.shared.lock().dirty = true;
                        self.log_error("cannot rewrite the call history", e);
                    }
                }
                if let Some(d) = done {
                    let _ = d.send(r.map_err(|e| e.to_string()));
                }
            }
            Op::Seen(id) => {
                if let Err(e) = StateStore::open(&self.shared.dir).set_history_seen_through(id) {
                    self.log_error("cannot save the missed-call marker", &e);
                }
            }
            Op::Flush(tx) => {
                let _ = tx.send(());
            }
        }
    }

    fn append(&mut self, line: &str) -> io::Result<()> {
        if self.file.is_none() {
            self.file = Some(open_append(&self.shared.path)?);
        }
        let f = self.file.as_mut().expect("opened above");
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        f.write_all(buf.as_bytes())
    }

    /// Atomic replace through a temp file in the same directory. The append handle is closed
    /// first (Windows cannot replace an open file). An empty list removes the file.
    fn rewrite(&mut self, lines: &[String]) -> io::Result<()> {
        if let Some(b) = &self.broken {
            return Err(io::Error::other(b.clone()));
        }
        self.file = None;
        if lines.is_empty() {
            return match fs::remove_file(&self.shared.path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        let mut tmp = tempfile::Builder::new()
            .prefix("history.jsonl.")
            .suffix(".tmp")
            .tempfile_in(&self.shared.dir)?;
        {
            let mut w = BufWriter::new(tmp.as_file_mut());
            for l in lines {
                w.write_all(l.as_bytes())?;
                w.write_all(b"\n")?;
            }
            w.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(&self.shared.path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Logs at most once a minute; never includes entry content.
    fn log_error(&mut self, what: &str, e: &io::Error) {
        if self
            .last_error_log
            .is_none_or(|t| t.elapsed() > Duration::from_secs(60))
        {
            self.last_error_log = Some(Instant::now());
            tracing::warn!(error = %e, "{what}; will retry");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{HistoryEnd, HistoryVia};
    use siple_sip::{EndCause, EndedBy};

    struct Rig {
        dir: tempfile::TempDir,
        events: Arc<EventLog>,
        now: Arc<Mutex<DateTime<Utc>>>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                events: Arc::new(EventLog::default()),
                now: Arc::new(Mutex::new(Utc::now())),
            }
        }

        fn open_with(&self, cfg: HistoryConfig) -> Arc<HistoryStore> {
            let now = self.now.clone();
            let mut o = StoreOptions::new(self.dir.path(), &cfg, self.events.clone());
            o.clock = Arc::new(move || *now.lock().unwrap());
            o.first_tick = Duration::from_secs(86_400);
            o.tick = Duration::from_secs(86_400);
            HistoryStore::open(o)
        }

        fn open(&self) -> Arc<HistoryStore> {
            self.open_with(HistoryConfig::default())
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join(HISTORY_FILE)
        }

        fn set_now(&self, t: DateTime<Utc>) {
            *self.now.lock().unwrap() = t;
        }

        fn now(&self) -> DateTime<Utc> {
            *self.now.lock().unwrap()
        }
    }

    fn entry(rig: &Rig, who: &str, account: &str, outcome: HistoryOutcome) -> HistoryEntry {
        let t = rig.now();
        HistoryEntry {
            v: 1,
            id: 0,
            direction: CallDirection::Inbound,
            outcome,
            account: account.into(),
            account_name: None,
            local_uri: "sip:1001@pbx.example.test".into(),
            remote_uri: format!("sip:{who}@pbx.example.test"),
            remote_display: None,
            target: None,
            started_at: t,
            answered_at: None,
            ended_at: t,
            end: HistoryEnd {
                code: 487,
                reason: "x".into(),
                by: EndedBy::Remote,
                cause: EndCause::Missed,
                q850_cause: None,
                problem: None,
            },
            via: None::<HistoryVia>,
            transferred_to: None,
            refused: None,
            sip_call_id: None,
        }
    }

    async fn insert(
        rig: &Rig,
        s: &HistoryStore,
        who: &str,
        outcome: HistoryOutcome,
    ) -> HistoryEntry {
        // Entries a second apart keep the (started_at, id) order obvious.
        rig.set_now(rig.now() + chrono::Duration::seconds(1));
        s.insert(entry(rig, who, "a", outcome)).unwrap()
    }

    fn list_all(s: &HistoryStore) -> Vec<HistoryEntry> {
        s.query(&Query {
            limit: 1000,
            ..Default::default()
        })
        .entries
    }

    #[tokio::test]
    async fn roundtrip_reopen_and_lazy_file() {
        let rig = Rig::new();
        let s = rig.open();
        assert!(!rig.path().exists(), "no file before the first write");
        let a = insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        let b = insert(&rig, &s, "1004", HistoryOutcome::Answered).await;
        assert!(b.id > a.id);
        s.flush(Duration::from_secs(5)).await;
        drop(s);
        let s = rig.open();
        let got = list_all(&s);
        assert_eq!(
            got.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![b.id, a.id]
        );
        assert_eq!(got[0], b);
    }

    #[tokio::test]
    async fn torn_last_line_is_ignored_and_repaired() {
        let rig = Rig::new();
        let s = rig.open();
        let a = insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        s.flush(Duration::from_secs(5)).await;
        drop(s);
        let mut f = OpenOptions::new().append(true).open(rig.path()).unwrap();
        f.write_all(b"{\"v\":1,\"id\":99,\"dir").unwrap();
        drop(f);
        let s = rig.open();
        assert_eq!(list_all(&s).len(), 1);
        assert!(!rig.dir.path().join("history.jsonl.bad").exists());
        // A new entry must not be glued onto the torn bytes.
        let b = insert(&rig, &s, "1004", HistoryOutcome::Missed).await;
        s.flush(Duration::from_secs(5)).await;
        drop(s);
        let text = fs::read_to_string(rig.path()).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        let s = rig.open();
        assert_eq!(
            list_all(&s).iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![b.id, a.id]
        );
    }

    #[tokio::test]
    async fn bad_middle_line_is_backed_up_and_compacted() {
        let rig = Rig::new();
        let s = rig.open();
        insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        insert(&rig, &s, "1004", HistoryOutcome::Missed).await;
        s.flush(Duration::from_secs(5)).await;
        drop(s);
        let text = fs::read_to_string(rig.path()).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.insert(1, "this is not json");
        let broken = format!("{}\n", lines.join("\n"));
        fs::write(rig.path(), &broken).unwrap();
        let s = rig.open();
        s.flush(Duration::from_secs(5)).await;
        assert_eq!(list_all(&s).len(), 2);
        assert_eq!(
            fs::read_to_string(rig.dir.path().join("history.jsonl.bad")).unwrap(),
            broken
        );
        assert_eq!(fs::read_to_string(rig.path()).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn duplicate_ids_keep_the_last() {
        let rig = Rig::new();
        let s = rig.open();
        let a = insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        s.flush(Duration::from_secs(5)).await;
        drop(s);
        let mut dup = a.clone();
        dup.remote_uri = "sip:9999@pbx.example.test".into();
        let mut f = OpenOptions::new().append(true).open(rig.path()).unwrap();
        writeln!(f, "{}", serde_json::to_string(&dup).unwrap()).unwrap();
        drop(f);
        let s = rig.open();
        s.flush(Duration::from_secs(5)).await;
        let got = list_all(&s);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].remote_uri, dup.remote_uri);
        assert_eq!(fs::read_to_string(rig.path()).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn cap_applies_at_insert_and_at_open() {
        let rig = Rig::new();
        let cfg = HistoryConfig {
            max_entries: 10,
            ..Default::default()
        };
        let s = rig.open_with(cfg.clone());
        let mut ids = Vec::new();
        for i in 0..15 {
            ids.push(
                insert(&rig, &s, &format!("10{i:02}"), HistoryOutcome::Answered)
                    .await
                    .id,
            );
        }
        assert_eq!(list_all(&s).len(), 10);
        assert_eq!(list_all(&s)[9].id, ids[5]);
        s.flush(Duration::from_secs(5)).await;
        drop(s);
        let s = rig.open_with(HistoryConfig {
            max_entries: 10,
            ..Default::default()
        });
        assert_eq!(list_all(&s).len(), 10);
        // Lowering the cap deletes at once, in memory and (after the writer) on disk.
        drop(s);
        let s = rig.open();
        s.apply_config(&HistoryConfig {
            max_entries: 10,
            ..Default::default()
        });
        s.flush(Duration::from_secs(5)).await;
        assert_eq!(fs::read_to_string(rig.path()).unwrap().lines().count(), 10);
    }

    #[tokio::test]
    async fn age_prune_and_clock_jump_guard() {
        let rig = Rig::new();
        let s = rig.open_with(HistoryConfig {
            retention_days: 30,
            ..Default::default()
        });
        let t0 = rig.now();
        rig.set_now(t0 - chrono::Duration::days(40));
        s.insert(entry(&rig, "1003", "a", HistoryOutcome::Answered))
            .unwrap();
        rig.set_now(t0);
        let keep = s
            .insert(entry(&rig, "1004", "a", HistoryOutcome::Answered))
            .unwrap();
        // The wall clock is ~now, not the 40-day-old stamp: use the test hook at t0.
        s.prune_at(t0);
        s.flush(Duration::from_secs(5)).await;
        assert_eq!(
            list_all(&s).iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![keep.id]
        );
        assert_eq!(fs::read_to_string(rig.path()).unwrap().lines().count(), 1);
        let removed = rig.events.since(
            0,
            &crate::events::EventFilter::kinds(["history.removed"]),
            10,
        );
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].data["reason"], "retention");

        // A tick whose clock is days away from where this run's clock should be is skipped.
        s.insert(entry(&rig, "1005", "a", HistoryOutcome::Answered))
            .unwrap();
        s.tick_at(t0 + chrono::Duration::days(200));
        assert_eq!(list_all(&s).len(), 2, "guarded tick must not age-prune");
        s.prune_at(t0 + chrono::Duration::days(200));
        assert_eq!(list_all(&s).len(), 0);
    }

    #[tokio::test]
    async fn retention_zero_means_no_age_limit() {
        let rig = Rig::new();
        let s = rig.open_with(HistoryConfig {
            retention_days: 0,
            ..Default::default()
        });
        s.insert(entry(&rig, "1003", "a", HistoryOutcome::Answered))
            .unwrap();
        s.prune_at(rig.now() + chrono::Duration::days(5000));
        assert_eq!(list_all(&s).len(), 1);
    }

    #[tokio::test]
    async fn ids_increase_across_clear_all_and_reopen_with_clock_moved_back() {
        let rig = Rig::new();
        let s = rig.open();
        let a = insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        s.mark_seen(None);
        s.clear(ClearScope::All).await;
        rig.set_now(rig.now() - chrono::Duration::days(30));
        let b = s
            .insert(entry(&rig, "1004", "a", HistoryOutcome::Missed))
            .unwrap();
        assert!(b.id > a.id);
        s.flush(Duration::from_secs(5)).await;
        drop(s);
        // Reopen with the entries gone but the seen marker (state.toml) remembered.
        let s = rig.open();
        s.clear(ClearScope::All).await;
        drop(s);
        let s = rig.open();
        let c = s
            .insert(entry(&rig, "1005", "a", HistoryOutcome::Missed))
            .unwrap();
        assert!(c.id > a.id, "ids stay above the seen marker");
        assert_eq!(s.summary().unseen_missed, 1);
    }

    #[tokio::test]
    async fn append_at_or_below_a_rewrites_through_id_is_skipped() {
        let rig = Rig::new();
        let s = rig.open();
        let a = insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        let b = insert(&rig, &s, "1004", HistoryOutcome::Missed).await;
        s.flush(Duration::from_secs(5)).await;
        // A rewrite whose snapshot already holds b, followed by the queued append of b.
        let lines: Vec<String> = [&a, &b]
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        s.send_raw(Op::Rewrite {
            through_id: b.id,
            lines,
            done: None,
        });
        s.send_raw(Op::Append {
            id: b.id,
            line: serde_json::to_string(&b).unwrap(),
        });
        s.flush(Duration::from_secs(5)).await;
        assert_eq!(fs::read_to_string(rig.path()).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn delete_rewrites_before_returning() {
        let rig = Rig::new();
        let s = rig.open();
        let a = insert(&rig, &s, "5551234", HistoryOutcome::Missed).await;
        let b = insert(&rig, &s, "1004", HistoryOutcome::Answered).await;
        s.flush(Duration::from_secs(5)).await;
        assert!(fs::read_to_string(rig.path()).unwrap().contains("5551234"));
        let r = s.delete(&[a.id, 12345]).await;
        assert_eq!((r.count, r.persisted), (1, true));
        assert_eq!(r.missing, vec![12345]);
        let text = fs::read_to_string(rig.path()).unwrap();
        assert!(!text.contains("5551234"), "{text}");
        assert!(text.contains("1004"));
        assert_eq!(
            list_all(&s).iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![b.id]
        );
        let ev = rig.events.since(
            0,
            &crate::events::EventFilter::kinds(["history.removed"]),
            10,
        );
        assert_eq!(ev[0].data["reason"], "delete");
        assert_eq!(ev[0].data["ids"], json!([a.id]));
        // Nothing to delete: no rewrite, no event.
        let r = s.delete(&[a.id]).await;
        assert_eq!((r.count, r.persisted), (0, true));
    }

    #[tokio::test]
    async fn clear_by_account_before_and_all() {
        let rig = Rig::new();
        let s = rig.open();
        let mk = |who: &str, acct: &str| {
            rig.set_now(rig.now() + chrono::Duration::seconds(10));
            s.insert(entry(&rig, who, acct, HistoryOutcome::Answered))
                .unwrap()
        };
        let a1 = mk("1001", "a");
        let b1 = mk("1002", "b");
        let a2 = mk("1003", "a");
        let r = s
            .clear(ClearScope::Filter {
                account: Some("a".into()),
                before: Some(a2.started_at),
            })
            .await;
        assert_eq!(r.count, 1, "AND of both filters");
        assert!(list_all(&s).iter().all(|e| e.id != a1.id));
        let r = s
            .clear(ClearScope::Filter {
                account: Some("b".into()),
                before: None,
            })
            .await;
        assert_eq!(r.count, 1);
        assert_eq!(
            list_all(&s).iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![a2.id]
        );
        let _ = b1;
        fs::write(rig.dir.path().join("history.jsonl.bad"), "x").unwrap();
        let r = s.clear(ClearScope::All).await;
        assert_eq!((r.count, r.persisted), (1, true));
        assert!(!rig.dir.path().join("history.jsonl.bad").exists());
        assert!(!rig.path().exists());
        let ev = rig.events.since(
            0,
            &crate::events::EventFilter::kinds(["history.removed"]),
            10,
        );
        assert_eq!(ev.len(), 3);
        assert_eq!(ev[0].account.as_deref(), Some("a"));
        assert_eq!(ev[2].data["reason"], "clear");
    }

    #[tokio::test]
    async fn mark_seen_drives_unseen_and_persists() {
        let rig = Rig::new();
        let s = rig.open();
        let a = insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        let _ok = insert(&rig, &s, "1004", HistoryOutcome::Answered).await;
        let c = insert(&rig, &s, "1005", HistoryOutcome::Refused).await;
        assert_eq!(s.summary().unseen_missed, 3 - 1);
        assert_eq!(s.mark_seen(Some(a.id)), (a.id, 1));
        // Never backwards.
        assert_eq!(s.mark_seen(Some(1)), (a.id, 1));
        assert_eq!(s.mark_seen(None), (c.id, 0));
        // A marker beyond the newest id is capped.
        assert_eq!(s.mark_seen(Some(u64::MAX)).0, c.id);
        s.flush(Duration::from_secs(5)).await;
        assert_eq!(
            StateStore::open(rig.dir.path()).history_seen_through(),
            Some(c.id)
        );
        drop(s);
        assert_eq!(rig.open().summary().unseen_missed, 0);
        let ev = rig
            .events
            .since(0, &crate::events::EventFilter::kinds(["history.seen"]), 10);
        assert_eq!(ev.len(), 2);
    }

    #[tokio::test]
    async fn disabled_does_not_record_but_delete_works() {
        let rig = Rig::new();
        let s = rig.open();
        let a = insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        let before = s.summary().rev;
        s.apply_config(&HistoryConfig {
            enabled: false,
            ..Default::default()
        });
        assert!(s.summary().rev > before);
        assert!(!s.summary().enabled);
        assert!(
            s.insert(entry(&rig, "1004", "a", HistoryOutcome::Missed))
                .is_none()
        );
        assert_eq!(list_all(&s).len(), 1, "turning it off keeps stored calls");
        assert_eq!(s.delete(&[a.id]).await.count, 1);
    }

    #[tokio::test]
    async fn query_filters_text_and_paging() {
        let rig = Rig::new();
        let s = rig.open();
        let mut e1 = entry(&rig, "+1 (555) 123-4567", "a", HistoryOutcome::Missed);
        e1.remote_uri = "tel:+15551234567".into();
        e1.remote_display = Some("Alice Example".into());
        rig.set_now(rig.now() + chrono::Duration::seconds(1));
        e1.started_at = rig.now();
        s.insert(e1).unwrap();
        let mut e2 = entry(&rig, "1004", "b", HistoryOutcome::Answered);
        e2.direction = CallDirection::Outbound;
        e2.target = Some("sip:1004@pbx.example.test".into());
        rig.set_now(rig.now() + chrono::Duration::seconds(1));
        e2.started_at = rig.now();
        s.insert(e2).unwrap();
        for i in 0..5 {
            insert(&rig, &s, &format!("20{i}0"), HistoryOutcome::Busy).await;
        }
        let q = |f: &dyn Fn(&mut Query)| {
            let mut q = Query {
                limit: 100,
                ..Default::default()
            };
            f(&mut q);
            s.query(&q)
        };
        assert_eq!(q(&|_| {}).total, 7);
        assert_eq!(q(&|q| q.direction = Some(CallDirection::Outbound)).total, 1);
        assert_eq!(
            q(&|q| q.outcomes = Some(vec![HistoryOutcome::Missed, HistoryOutcome::Refused])).total,
            1
        );
        assert_eq!(q(&|q| q.account = Some("b".into())).total, 1);
        assert_eq!(q(&|q| q.text = Some("ALICE".into())).total, 1);
        assert_eq!(q(&|q| q.text = Some("555-123".into())).total, 1);
        assert_eq!(q(&|q| q.text = Some("(555) 1234".into())).total, 1);
        assert_eq!(q(&|q| q.text = Some("+15551234567".into())).total, 1);
        assert_eq!(q(&|q| q.text = Some("1004".into())).total, 1);
        assert_eq!(q(&|q| q.text = Some("nobody".into())).total, 0);
        // since inclusive, until exclusive.
        let all = list_all(&s);
        let newest = all[0].started_at;
        assert_eq!(q(&|q| q.since = Some(newest)).total, 1);
        assert_eq!(q(&|q| q.until = Some(newest)).total, 6);
        // limit 0 = counts only.
        let p = q(&|q| q.limit = 0);
        assert!(p.entries.is_empty() && p.total == 7 && p.next_cursor.is_none());
        // Paging.
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let p = q(&|q| {
                q.limit = 3;
                q.cursor = cursor;
            });
            seen.extend(p.entries.iter().map(|e| e.id));
            match p.next_cursor {
                Some(c) => {
                    let (ms, id) = c.split_once(':').unwrap();
                    cursor = Some((ms.parse().unwrap(), id.parse().unwrap()));
                }
                None => break,
            }
        }
        assert_eq!(seen, all.iter().map(|e| e.id).collect::<Vec<_>>());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_mode_is_0600_on_create_and_corrected_at_open() {
        use std::os::unix::fs::PermissionsExt;
        let rig = Rig::new();
        let s = rig.open();
        insert(&rig, &s, "1003", HistoryOutcome::Missed).await;
        s.flush(Duration::from_secs(5)).await;
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&rig.path()), 0o600);
        drop(s);
        fs::set_permissions(rig.path(), fs::Permissions::from_mode(0o644)).unwrap();
        let s = rig.open();
        assert_eq!(mode(&rig.path()), 0o600);
        // A rewrite keeps it private too.
        let a = list_all(&s)[0].id;
        s.delete(&[a]).await;
        insert(&rig, &s, "1004", HistoryOutcome::Missed).await;
        s.clear(ClearScope::Filter {
            account: Some("zzz".into()),
            before: None,
        })
        .await;
        s.flush(Duration::from_secs(5)).await;
        assert_eq!(mode(&rig.path()), 0o600);
    }
}
