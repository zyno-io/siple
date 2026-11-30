//! Recent calls: the call history, in the stage's place. The snapshot only carries a small
//! [`HistorySummary`]; the list is fetched on demand with `history.list` (see [`super::rpc`]),
//! again whenever the filters or the history's `rev` change. A reply is dropped when its
//! generation is stale, so a slow answer never overwrites a newer one.
//!
//! Rows show the outcome as glyph, color and words (never color alone), who and which line,
//! when and how long. Call back never happens by clicking a row: the phone button is explicit.

use std::time::Duration;

use chrono::{Datelike, NaiveDate};
use eframe::egui::{self, Align, Color32, CornerRadius, Layout, Margin, RichText, Sense, Stroke};
use serde_json::{Value, json};
use siple_core::config::edit::EditValue;
use siple_core::history::{HistoryEntry, HistoryOutcome, HistorySummary, RefusedReason};
use siple_sip::CallDirection;
use siple_sip::problem::Problem;

use super::form::{message_box, small_button};
use super::rpc::{self, RpcReply, RpcTag};
use super::{Cx, Tz, UiAction, UiState, combo_icon, short_uri};
use crate::snapshot::format_duration;
use crate::theme::{FS_BODY, FS_MICRO, FS_SMALL, FS_TITLE, Palette, R_MD, SP_S, SP_XS, icon as ic};
use crate::widgets::{hairline, icon, icon_fill, panel, soft_button, strong};

/// Entries asked for per page ("Show older" asks for the next one).
const PAGE: usize = 100;
/// `history.list` takes at most this many.
const MAX_PAGE: usize = 500;
/// The search text is applied this long after the last keystroke.
const QUERY_DEBOUNCE: f64 = 0.25;
const ROW_H: f32 = 56.0;
const GLYPH_W: f32 = 26.0;
const TIME_W: f32 = 52.0;

/// Filter chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecentsChip {
    #[default]
    All,
    /// Missed and refused (do not disturb, line limit): the calls you did not get.
    Missed,
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FilterKey {
    query: String,
    chip: RecentsChip,
    account: Option<String>,
}

impl FilterKey {
    /// `history.list` parameters of this filter (and a cursor for "Show older").
    fn params(&self, limit: usize, cursor: Option<&str>) -> Value {
        let mut p = json!({ "limit": limit });
        match self.chip {
            RecentsChip::All => {}
            RecentsChip::Missed => p["outcome"] = json!(["missed", "refused"]),
            RecentsChip::Incoming => p["direction"] = json!("inbound"),
            RecentsChip::Outgoing => p["direction"] = json!("outbound"),
        }
        if let Some(a) = &self.account {
            p["account"] = json!(a);
        }
        if !self.query.is_empty() {
            p["query"] = json!(self.query);
        }
        if let Some(c) = cursor {
            p["cursor"] = json!(c);
        }
        p
    }

    fn filtered(&self) -> bool {
        !self.query.is_empty() || self.chip != RecentsChip::All || self.account.is_some()
    }
}

/// What a "Clear…" confirm deletes: one account's calls or all, as asked when it opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearScope {
    account: Option<String>,
    /// How many calls go, when known.
    count: Option<usize>,
    /// The filter at that time: the confirm is dropped when it changes.
    filter: FilterKey,
}

/// State of the view; lives in [`UiState`].
#[derive(Debug, Default)]
pub struct RecentsState {
    pub open: bool,
    /// The search field as typed; [`Self::applied_query`] follows after the debounce.
    pub query: String,
    pub chip: RecentsChip,
    pub account: Option<String>,
    /// The query the list was last asked for.
    applied_query: String,
    /// The field's text as of the last frame (detects an edit).
    typed: String,
    edited_at: Option<f64>,
    pub entries: Vec<HistoryEntry>,
    /// Entries matching the filter (not only the loaded ones).
    pub total: usize,
    pub next_cursor: Option<String>,
    /// Bumped with every new list request; a reply of an older one is ignored.
    pub generation: u64,
    pub loading: bool,
    /// The list has been answered at least once since the view opened.
    loaded: bool,
    /// What the list was last requested for: the filter and the history `rev`.
    requested: Option<(FilterKey, u64)>,
    /// Why the list could not be loaded (the engine's `error`, or a failed call).
    pub error: Option<String>,
    /// Why the last delete or clear failed or was not saved.
    pub edit_error: Option<String>,
    /// What the open "Clear…" confirm will delete, fixed when it opened.
    pub confirm_clear: Option<ClearScope>,
    /// Popups hold ids of rows that were replaced: close them on the next frame.
    close_menus: bool,
    /// The view was open in the last frame (detects the opening).
    active: bool,
    /// The `rev` `history.mark_seen` was last asked for (one ask per `rev`).
    seen_sent_rev: Option<u64>,
    /// Missed calls newer than this were unseen when the view opened: they get the "new" dot.
    pub new_after: Option<u64>,
}

impl RecentsState {
    /// Notes whether the view just opened (anything may set `open`): the dots of this visit are
    /// fixed, and the list is fetched anew.
    pub(super) fn sync_open(&mut self, h: &HistorySummary) {
        if self.open && !self.active {
            self.active = true;
            self.new_after = Some(h.seen_through);
            self.seen_sent_rev = None;
            self.requested = None;
            self.loaded = false;
            self.error = None;
            self.edit_error = None;
        } else if !self.open {
            self.active = false;
            self.confirm_clear = None;
        }
    }

    fn key(&self) -> FilterKey {
        FilterKey {
            query: self.applied_query.clone(),
            chip: self.chip,
            account: self.account.clone(),
        }
    }

    /// Debounces the search text, fetches the list when the filter or the history changed, and
    /// marks the missed calls seen.
    fn drive(&mut self, ui: &egui::Ui, h: &HistorySummary, out: &mut Vec<UiAction>) {
        let now = ui.input(|i| i.time);
        if self.query != self.typed {
            self.typed = self.query.clone();
            self.edited_at = Some(now);
        }
        if let Some(t) = self.edited_at {
            let wait = QUERY_DEBOUNCE - (now - t);
            if wait <= 0.0 {
                self.applied_query = self.query.trim().to_string();
                self.edited_at = None;
            } else {
                ui.ctx()
                    .request_repaint_after(Duration::from_secs_f64(wait.max(0.01)));
            }
        }
        let want = (self.key(), h.rev);
        if self.requested.as_ref() != Some(&want) {
            // A new `rev` alone keeps as many entries as are loaded; a new filter starts over.
            let same_filter = self.requested.as_ref().is_some_and(|(k, _)| *k == want.0);
            let limit = if same_filter {
                self.entries.len().clamp(PAGE, MAX_PAGE)
            } else {
                PAGE
            };
            self.generation += 1;
            self.loading = true;
            out.push(rpc::history_list(
                self.generation,
                false,
                want.0.params(limit, None),
            ));
            self.requested = Some(want);
        }
        if h.unseen_missed > 0 && self.seen_sent_rev != Some(h.rev) {
            self.seen_sent_rev = Some(h.rev);
            out.push(rpc::history_mark_seen());
        }
    }

    /// "Show older": the next page after the last loaded entry.
    fn show_older(&mut self, out: &mut Vec<UiAction>) {
        let (Some(cursor), Some((key, _))) = (self.next_cursor.clone(), self.requested.as_ref())
        else {
            return;
        };
        self.loading = true;
        out.push(rpc::history_list(
            self.generation,
            true,
            key.params(PAGE, Some(&cursor)),
        ));
    }

    /// The answer of a history call.
    pub fn on_reply(&mut self, reply: RpcReply) {
        match (reply.tag, reply.result) {
            (RpcTag::HistoryList { generation, append }, result) => {
                if generation != self.generation {
                    return;
                }
                self.loading = false;
                match result {
                    Ok(v) => {
                        let page: Vec<HistoryEntry> = v["entries"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|e| serde_json::from_value(e.clone()).ok())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if append {
                            self.entries.extend(page);
                        } else {
                            self.entries = page;
                            self.close_menus = true;
                        }
                        self.total = v["total"].as_u64().unwrap_or(0) as usize;
                        self.next_cursor = v["next_cursor"].as_str().map(str::to_string);
                        self.error = v["error"].as_str().map(str::to_string);
                        self.loaded = true;
                    }
                    Err(e) => self.error = Some(e.message),
                }
            }
            (RpcTag::HistoryEdit, Ok(v)) => {
                self.edit_error = (v["persisted"] == json!(false)).then(|| {
                    "Deleted from the list, but the history file could not be updated yet; Siple retries."
                        .to_string()
                });
            }
            (RpcTag::HistoryEdit, Err(e)) => self.edit_error = Some(e.message),
            _ => {}
        }
    }
}

// ---- wording ----------------------------------------------------------------------------------

/// "Today", "Yesterday", the weekday within the last week, else the date (with the year when it
/// is not this one).
fn day_label(day: NaiveDate, today: NaiveDate) -> String {
    let age = (today - day).num_days();
    match age {
        i64::MIN..=0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => day.format("%A").to_string(),
        _ if day.year() == today.year() => day.format("%b %-d").to_string(),
        _ => day.format("%b %-d, %Y").to_string(),
    }
}

/// The name of the other party: their display name, else the number or address.
fn who(e: &HistoryEntry) -> String {
    match e.remote_display.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => d.to_string(),
        None => short_uri(&e.remote_uri).into_owned(),
    }
}

/// What happened, in words; `None` for a plain answered call.
fn outcome_label(e: &HistoryEntry) -> Option<String> {
    use HistoryOutcome as O;
    Some(match e.outcome {
        O::Answered => return None,
        O::Transferred => match e.transferred_to.as_deref() {
            Some(t) => format!("Transferred to {}", short_uri(t)),
            None => "Transferred".into(),
        },
        O::Missed => "Missed".into(),
        O::Refused => match e.refused {
            Some(RefusedReason::Dnd) => "Do not disturb".into(),
            Some(RefusedReason::MaxCalls) => "Line limit".into(),
            None => "Refused".into(),
        },
        O::Declined => "Declined".into(),
        O::AnsweredElsewhere => "Answered elsewhere".into(),
        O::Busy => "Busy".into(),
        O::NoAnswer => "No answer".into(),
        O::Cancelled => "Cancelled".into(),
        O::Failed => e
            .end
            .problem
            .as_deref()
            .and_then(Problem::from_id)
            .map_or("Failed", |p| p.title())
            .into(),
    })
}

/// Glyph and ink of an outcome.
fn glyph(p: &Palette, e: &HistoryEntry) -> (&'static str, Color32) {
    use HistoryOutcome as O;
    match e.outcome {
        O::Missed | O::Refused => (ic::PHONE_INCOMING, p.err.ink),
        O::Failed => (ic::PHONE_X, p.warn.ink),
        O::Busy | O::NoAnswer | O::Declined => (ic::PHONE_X, p.muted),
        O::Transferred => (ic::PHONE_TRANSFER, p.muted),
        O::Answered | O::AnsweredElsewhere | O::Cancelled => (
            match e.direction {
                CallDirection::Inbound => ic::PHONE_INCOMING,
                CallDirection::Outbound => ic::PHONE_OUTGOING,
            },
            p.muted,
        ),
    }
}

/// The tooltip of a row: the details the row has no room for.
fn details(e: &HistoryEntry, tz: Tz) -> String {
    let mut s = format!(
        "{}\nRang {}",
        tz.naive(e.started_at).format("%a %b %-d, %H:%M:%S"),
        format_duration(e.ring_secs())
    );
    if e.answered_at.is_some() {
        s.push_str(&format!(", talked {}", format_duration(e.talk_secs())));
    }
    s.push_str(&format!("\nAddress: {}", e.remote_uri));
    if !e.local_uri.is_empty() {
        s.push_str(&format!("\nLine: {}", e.local_uri));
    }
    let by = match e.end.by {
        siple_sip::EndedBy::Local => "by you",
        siple_sip::EndedBy::Remote => "by the other side",
    };
    let end = crate::snapshot::sip_detail(e.end.code, &e.end.reason);
    s.push_str(&format!(
        "\nEnded {by}{}",
        if end.is_empty() {
            String::new()
        } else {
            format!(": {end}")
        }
    ));
    s
}

// ---- view -------------------------------------------------------------------------------------

pub(super) fn show(ui: &mut egui::Ui, cx: &Cx, st: &mut UiState, out: &mut Vec<UiAction>) {
    let p = cx.p;
    let snap = cx.vm.snap;
    if st
        .recents
        .account
        .as_ref()
        .is_some_and(|a| !snap.accounts.iter().any(|x| &x.id == a))
    {
        st.recents.account = None;
    }
    // The header may have opened the view after `draw` last looked.
    st.recents.sync_open(&snap.history);
    st.recents.drive(ui, &snap.history, out);
    if std::mem::take(&mut st.recents.close_menus) {
        egui::Popup::close_all(ui.ctx());
    }
    if st
        .recents
        .confirm_clear
        .as_ref()
        .is_some_and(|c| c.filter != st.recents.key())
    {
        st.recents.confirm_clear = None;
    }
    title_row(ui, cx, st);
    if !snap.history.enabled {
        off_banner(ui, cx, out);
    }
    if let Some(e) = st.recents.edit_error.clone().or(st.recents.error.clone()) {
        message_box(ui, p.err, &e);
    }
    filters(ui, cx, st);
    if st.recents.confirm_clear.is_some() {
        confirm_clear(ui, cx, st, out);
    }
    list(ui, cx, st, out);
}

fn title_row(ui: &mut egui::Ui, cx: &Cx, st: &mut UiState) {
    let p = cx.p;
    let total = cx.vm.snap.history.total;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SP_S;
        ui.label(strong("Recent calls", FS_TITLE + 1.0).color(p.text));
        if total > 0 {
            ui.label(
                RichText::new(if total == 1 {
                    "1 call".to_string()
                } else {
                    format!("{total} calls")
                })
                .size(FS_SMALL)
                .color(p.muted),
            );
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let close = ui
                .add(egui::Button::new(icon(ic::X, 15.0).color(p.muted)).frame(false))
                .on_hover_text("Close");
            close.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Close recent calls")
            });
            if close.clicked() {
                st.recents.open = false;
            }
            if total > 0
                && st.recents.confirm_clear.is_none()
                && small_button(ui, p, "Clear\u{2026}", true).clicked()
            {
                st.recents.confirm_clear = Some(clear_scope(cx, &st.recents));
            }
        });
    });
}

fn off_banner(ui: &mut egui::Ui, cx: &Cx, out: &mut Vec<UiAction>) {
    let p = cx.p;
    egui::Frame::new()
        .fill(p.warn.soft)
        .corner_radius(CornerRadius::same(R_MD))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SP_S;
                ui.label(icon_fill(ic::WARNING, 15.0).color(p.warn.ink));
                ui.add(
                    egui::Label::new(
                        RichText::new("Call history is off; new calls are not recorded.")
                            .size(FS_SMALL)
                            .color(p.warn.ink),
                    )
                    .wrap(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_button(ui, p, "Turn on", true).clicked() {
                        out.push(rpc::set_section(
                            "history",
                            "enabled",
                            EditValue::Bool(true),
                        ));
                    }
                });
            });
        });
}

fn filters(ui: &mut egui::Ui, cx: &Cx, st: &mut UiState) {
    let p = cx.p;
    let snap = cx.vm.snap;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let combo_w = if snap.accounts.len() > 1 { 136.0 } else { 0.0 };
        let w = ui.available_width() - 30.0 - combo_w - if combo_w > 0.0 { 6.0 } else { 0.0 };
        let edit = ui.add(
            egui::TextEdit::singleline(&mut st.recents.query)
                .id_salt("recents_query")
                .hint_text("Search name or number")
                .margin(Margin::symmetric(8, 5))
                .desired_width(w),
        );
        super::form::text_context_menu(ui, &edit, &st.recents.query, false);
        edit.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, true, "Search recent calls")
        });
        if !st.recents.query.is_empty()
            && ui
                .add(egui::Button::new(icon(ic::X, 13.0).color(p.muted)).frame(false))
                .on_hover_text("Clear search")
                .clicked()
        {
            st.recents.query.clear();
        }
        if snap.accounts.len() > 1 {
            ui.scope(|ui| {
                // The search box's height, so the two line up.
                ui.spacing_mut().interact_size.y = 28.0;
                let shown = st.recents.account.clone();
                egui::ComboBox::from_id_salt("recents_account")
                    .width(combo_w - 22.0)
                    .icon(combo_icon)
                    .selected_text(
                        RichText::new(shown.as_deref().unwrap_or("All accounts")).color(p.text),
                    )
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut st.recents.account, None, "All accounts");
                        for a in &snap.accounts {
                            ui.selectable_value(&mut st.recents.account, Some(a.id.clone()), &a.id);
                        }
                    })
                    .response
                    .on_hover_text("Show the calls of one account");
            });
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        for (chip, label) in [
            (RecentsChip::All, "All"),
            (RecentsChip::Missed, "Missed"),
            (RecentsChip::Incoming, "Incoming"),
            (RecentsChip::Outgoing, "Outgoing"),
        ] {
            let b = egui::Button::new(RichText::new(label).size(FS_SMALL).color(p.text))
                .selected(st.recents.chip == chip)
                .corner_radius(CornerRadius::same(255));
            if ui.add(b).clicked() {
                st.recents.chip = chip;
            }
        }
    });
}

/// The scope of a "Clear…" asked now.
fn clear_scope(cx: &Cx, rs: &RecentsState) -> ClearScope {
    let key = rs.key();
    // The count is only known when nothing but the account narrows the list.
    let count = match &rs.account {
        None => Some(cx.vm.snap.history.total),
        Some(_) if key.query.is_empty() && key.chip == RecentsChip::All => Some(rs.total),
        Some(_) => None,
    };
    ClearScope {
        account: rs.account.clone(),
        count,
        filter: key,
    }
}

fn confirm_clear(ui: &mut egui::Ui, cx: &Cx, st: &mut UiState, out: &mut Vec<UiAction>) {
    let p = cx.p;
    let Some(scope) = st.recents.confirm_clear.clone() else {
        return;
    };
    let text = format!(
        "Delete all {}calls{}? This cannot be undone.",
        scope.count.map_or(String::new(), |n| format!("{n} ")),
        scope
            .account
            .as_deref()
            .map_or(String::new(), |a| format!(" of {a}")),
    );
    message_box(ui, p.warn, &text);
    ui.horizontal(|ui| {
        if small_button(ui, p, "Delete", true).clicked() {
            out.push(rpc::history_clear(scope.account.as_deref()));
            st.recents.confirm_clear = None;
        }
        if small_button(ui, p, "Cancel", true).clicked() {
            st.recents.confirm_clear = None;
        }
    });
}

fn list(ui: &mut egui::Ui, cx: &Cx, st: &mut UiState, out: &mut Vec<UiAction>) {
    let p = cx.p;
    if st.recents.entries.is_empty() {
        let (title, hint) = if !st.recents.loaded {
            ("Loading\u{2026}", "")
        } else if st.recents.key().filtered() {
            ("No calls match", "Try another search or filter.")
        } else {
            (
                "No calls yet",
                "Finished and missed calls show up here, newest first.",
            )
        };
        panel(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(icon(ic::PHONE, 22.0).color(p.faint));
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(strong(title, FS_BODY).color(p.text));
                    if !hint.is_empty() {
                        ui.label(RichText::new(hint).size(FS_SMALL).color(p.muted));
                    }
                });
            });
        });
        return;
    }
    // Rows act on the whole state (call back prefills the dialer), so hold the list aside.
    let entries = std::mem::take(&mut st.recents.entries);
    let today = cx.vm.tz.naive(cx.vm.now).date();
    let mut i = 0;
    while i < entries.len() {
        let day = cx.vm.tz.naive(entries[i].started_at).date();
        let end = entries[i..]
            .iter()
            .position(|e| cx.vm.tz.naive(e.started_at).date() != day)
            .map_or(entries.len(), |n| i + n);
        ui.add_space(SP_XS);
        ui.label(strong(day_label(day, today), FS_SMALL).color(p.muted));
        panel(p).inner_margin(Margin::ZERO).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            for (k, e) in entries[i..end].iter().enumerate() {
                if k > 0 {
                    hairline(ui, p);
                }
                // Ids follow the entry, not its position: a refetch that adds a call on top must
                // not hand an open menu to the row now at that position.
                ui.scope_builder(
                    egui::UiBuilder::new().id_salt(("recents_row", e.id)),
                    |ui| row(ui, cx, st, e, out),
                );
            }
        });
        i = end;
    }
    let shown = entries.len();
    st.recents.entries = entries;
    ui.add_space(SP_XS);
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = SP_S;
        if st.recents.next_cursor.is_some()
            && soft_button(
                ui,
                p,
                ic::ARROW_RIGHT,
                "Show older",
                None,
                !st.recents.loading,
                0.0,
            )
            .clicked()
        {
            st.recents.show_older(out);
        }
        if st.recents.total > shown {
            ui.label(
                RichText::new(format!("Showing {shown} of {}", st.recents.total))
                    .size(FS_MICRO)
                    .color(p.faint),
            );
        }
    });
}

fn row(ui: &mut egui::Ui, cx: &Cx, st: &mut UiState, e: &HistoryEntry, out: &mut Vec<UiAction>) {
    let p = cx.p;
    let snap = cx.vm.snap;
    let name = who(e);
    let missed = e.outcome.is_missed();
    let is_new = missed && st.recents.new_after.is_some_and(|n| e.id > n);
    let (g, ink) = glyph(p, e);
    let callback = e.callback();
    let multi = snap.accounts.len() > 1;

    let (rect, bg) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_H), Sense::click());
    if bg.hovered() || bg.context_menu_opened() {
        ui.painter()
            .rect_filled(rect.shrink(1.0), CornerRadius::same(R_MD), p.inset);
    }
    let summary = {
        let mut s = format!(
            "{}{}, {}",
            if is_new { "New, " } else { "" },
            outcome_label(e).unwrap_or_else(|| match e.direction {
                CallDirection::Inbound => "Incoming call".into(),
                CallDirection::Outbound => "Outgoing call".into(),
            }),
            name
        );
        s.push_str(&format!(
            ", {}",
            cx.vm.tz.naive(e.started_at).format("%H:%M")
        ));
        s
    };
    bg.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, summary.clone()));
    let bg = bg.on_hover_text(details(e, cx.vm.tz));
    bg.context_menu(|ui| menu_items(ui, cx, st, e, out));

    if is_new {
        ui.painter().circle_filled(
            egui::pos2(rect.left() + 9.0, rect.center().y),
            3.5,
            p.err.led,
        );
    }
    let inner = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 18.0, rect.top()),
        egui::pos2(rect.right() - 10.0, rect.bottom()),
    );
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
    );
    row.spacing_mut().item_spacing.x = 8.0;
    row.allocate_ui_with_layout(
        egui::vec2(GLYPH_W, ROW_H),
        Layout::centered_and_justified(egui::Direction::LeftToRight),
        |ui| {
            ui.label(icon(g, 19.0).color(ink));
        },
    );
    // Right group: time and talk time, Call, More.
    let more_w = 30.0;
    let call_w = 34.0;
    let right_w = TIME_W + call_w + more_w + 3.0 * 8.0;
    let text_w = (inner.width() - GLYPH_W - right_w - 8.0).max(40.0);
    // egui cannot center a multi-line top-down group, so both two-line blocks (name over
    // details, time over talk time) are placed at computed rects centered on the row.
    let (name_h, sub_h, time_h, micro_h) = row.fonts_mut(|f| {
        (
            f.row_height(&egui::FontId::new(FS_BODY, crate::theme::semibold())),
            f.row_height(&egui::FontId::proportional(FS_SMALL)),
            f.row_height(&egui::FontId::proportional(FS_SMALL)),
            f.row_height(&egui::FontId::proportional(FS_MICRO)),
        )
    });
    let text_left = inner.left() + GLYPH_W + 8.0;
    let line_gap = 2.0;
    let mut text_y = rect.center().y - (name_h + line_gap + sub_h) / 2.0;
    let mut text_line = |ui: &mut egui::Ui, h: f32, label: egui::Label| {
        let r = egui::Rect::from_min_size(egui::pos2(text_left, text_y), egui::vec2(text_w, h));
        text_y += h + line_gap;
        ui.new_child(
            egui::UiBuilder::new()
                .max_rect(r)
                .layout(Layout::left_to_right(Align::Center)),
        )
        .add(label);
    };
    text_line(
        ui,
        name_h,
        egui::Label::new(strong(&name, FS_BODY).color(if missed { p.err.ink } else { p.text }))
            .truncate()
            .selectable(false),
    );
    let mut parts = Vec::new();
    let num = short_uri(&e.remote_uri).into_owned();
    if num != name {
        parts.push(num);
    }
    if multi {
        parts.push(if snap.accounts.iter().any(|a| a.id == e.account) {
            e.account.clone()
        } else {
            format!("{} (removed)", e.account)
        });
    }
    if let Some(l) = outcome_label(e) {
        parts.push(l);
    }
    text_line(
        ui,
        sub_h,
        egui::Label::new(
            RichText::new(parts.join(" \u{b7} "))
                .size(FS_SMALL)
                .color(p.muted),
        )
        .truncate()
        .selectable(false),
    );
    row.allocate_space(egui::vec2(text_w, ROW_H));
    row.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (more, _) = egui::containers::menu::MenuButton::from_button(
            egui::Button::new("")
                .frame_when_inactive(false)
                .corner_radius(CornerRadius::same(R_MD))
                .min_size(egui::vec2(more_w, 28.0)),
        )
        .ui(ui, |ui| menu_items(ui, cx, st, e, out));
        // Three dots painted on the button's center: the font's ellipsis sits on the baseline.
        let c = more.rect.center();
        for dx in [-5.0, 0.0, 5.0] {
            ui.painter()
                .circle_filled(egui::pos2(c.x + dx, c.y), 1.6, p.muted);
        }
        more.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("More actions for {name}"),
            )
        });
        more.on_hover_text("More");
        let enabled = callback.is_some();
        let call = ui.add_enabled(
            enabled,
            egui::Button::new(icon_fill(ic::PHONE, 15.0).color(if enabled {
                Color32::WHITE
            } else {
                p.faint
            }))
            .fill(if enabled { p.answer } else { p.inset })
            .stroke(if enabled {
                Stroke::NONE
            } else {
                Stroke::new(1.0, p.border)
            })
            .corner_radius(CornerRadius::same(R_MD))
            .min_size(egui::vec2(call_w, 28.0)),
        );
        call.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                enabled,
                format!("Call {name} back"),
            )
        });
        let call = if enabled {
            call.on_hover_text(format!("Call {name} back"))
        } else {
            call.on_disabled_hover_text("Number withheld")
        };
        if call.clicked() {
            call_back(cx, st, e, None, out);
        }
        let (time_rect, _) = ui.allocate_exact_size(egui::vec2(TIME_W, ROW_H), Sense::hover());
        let talk = e.answered_at.map(|_| talk_label(e.talk_secs()));
        let block_h = time_h + talk.as_ref().map_or(0.0, |_| line_gap + micro_h);
        let mut y = rect.center().y - block_h / 2.0;
        let mut time_line = |ui: &mut egui::Ui, h: f32, text: RichText| {
            let r =
                egui::Rect::from_min_size(egui::pos2(time_rect.left(), y), egui::vec2(TIME_W, h));
            y += h + line_gap;
            ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(r)
                    .layout(Layout::right_to_left(Align::Center)),
            )
            .add(egui::Label::new(text).extend().selectable(false));
        };
        time_line(
            ui,
            time_h,
            RichText::new(cx.vm.tz.naive(e.started_at).format("%H:%M").to_string())
                .size(FS_SMALL)
                .color(p.text),
        );
        if let Some(t) = talk {
            time_line(ui, micro_h, RichText::new(t).size(FS_MICRO).color(p.muted));
        }
    });
}

/// Talk time under the clock time: `45s`, `3m 21s`, `1h 02m`, so it never reads as a time of day.
fn talk_label(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Calls `e` back on `account` (default: the entry's own). When that account is gone or
/// disabled and none was asked for, the number goes to the dialer instead, which picks one.
fn call_back(
    cx: &Cx,
    st: &mut UiState,
    e: &HistoryEntry,
    account: Option<&str>,
    out: &mut Vec<UiAction>,
) {
    let Some(number) = e.callback() else {
        return;
    };
    let acc = account.unwrap_or(&e.account);
    if cx.vm.snap.accounts.iter().any(|a| a.enabled && a.id == acc) {
        out.push(UiAction::Dial(acc.to_string(), number));
    } else {
        prefill(st, number, None);
    }
    st.recents.open = false;
}

/// Puts `number` into the dialer (never dials) and focuses it.
fn prefill(st: &mut UiState, number: String, account: Option<String>) {
    st.dial_target = number;
    st.dial_account = account;
    st.new_call_open = true;
    st.focus_dial = true;
}

/// The More menu and the row's context menu.
fn menu_items(
    ui: &mut egui::Ui,
    cx: &Cx,
    st: &mut UiState,
    e: &HistoryEntry,
    out: &mut Vec<UiAction>,
) {
    let p = cx.p;
    let callback = e.callback();
    let usable: Vec<_> = cx.vm.snap.accounts.iter().filter(|a| a.enabled).collect();
    ui.add_enabled_ui(callback.is_some() && !usable.is_empty(), |ui| {
        ui.menu_button("Call from", |ui| {
            for a in &usable {
                if ui.button(&a.id).on_hover_text(&a.aor).clicked() {
                    call_back(cx, st, e, Some(&a.id), out);
                    ui.close();
                }
            }
        });
    });
    if ui
        .add_enabled(
            callback.is_some(),
            egui::Button::new("Edit number before calling"),
        )
        .clicked()
    {
        if let Some(n) = callback.clone() {
            let acc = usable
                .iter()
                .any(|a| a.id == e.account)
                .then(|| e.account.clone());
            prefill(st, n, acc);
            st.recents.open = false;
        }
        ui.close();
    }
    if ui.button("Copy number").clicked() {
        ui.ctx()
            .copy_text(callback.clone().unwrap_or_else(|| e.remote_uri.clone()));
        ui.close();
    }
    if ui.button("Copy address").clicked() {
        ui.ctx().copy_text(e.remote_uri.clone());
        ui.close();
    }
    hairline(ui, p);
    if ui
        .button(RichText::new("Delete from history").color(p.err.ink))
        .clicked()
    {
        out.push(rpc::history_delete(&[e.id]));
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn day_headers() {
        let today = d(2026, 10, 8);
        assert_eq!(day_label(d(2026, 10, 8), today), "Today");
        assert_eq!(day_label(d(2026, 10, 7), today), "Yesterday");
        assert_eq!(day_label(d(2026, 10, 5), today), "Monday");
        assert_eq!(day_label(d(2026, 10, 2), today), "Friday");
        assert_eq!(day_label(d(2026, 10, 1), today), "Oct 1");
        assert_eq!(day_label(d(2025, 12, 24), today), "Dec 24, 2025");
        // A clock that ran ahead of the entry's day reads as today, not as a weekday.
        assert_eq!(day_label(d(2026, 10, 9), today), "Today");
    }

    #[test]
    fn missed_chip_asks_for_missed_and_refused() {
        let k = FilterKey {
            query: "ann".into(),
            chip: RecentsChip::Missed,
            account: Some("desk".into()),
        };
        assert_eq!(
            k.params(100, Some("5:6")),
            json!({"limit": 100, "outcome": ["missed", "refused"], "account": "desk",
                   "query": "ann", "cursor": "5:6"})
        );
    }
}

#[cfg(test)]
mod talk_label_tests {
    #[test]
    fn talk_label_reads_as_a_duration() {
        assert_eq!(super::talk_label(0), "0s");
        assert_eq!(super::talk_label(45), "45s");
        assert_eq!(super::talk_label(201), "3m 21s");
        assert_eq!(super::talk_label(725), "12m 05s");
        assert_eq!(super::talk_label(3720), "1h 02m");
    }
}
