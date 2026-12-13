//! Application state: the single source of truth that the Slint UI renders.

use std::collections::HashMap;
use std::fmt::Display;
use std::rc::Rc;

use crate::backend::BackendError;
use crate::editor::{Draft, ParticipantEditor, default_rows, participants_incomplete};
use crate::login::REAUTH_MESSAGE;
use chrono::{DateTime, FixedOffset, Local, NaiveDate, TimeDelta, TimeZone, Timelike};
use log::{debug, error, info, warn};
use schisaciaccole_core::api::{
    Me, Meeting, MeetingPreference, PersonKind, PutPreferenceRequest, error_codes,
};
use schisaciaccole_core::{
    DEFAULT_OPTION_COUNT, DailyRound, EditorEntry, QuarterOption, SpeakingTurn, TickOutcome,
    TimeError, abbreviate_name, evaluate, looks_daily, max_turn_minutes, normalize_title,
    quarter_options, shuffled, start_names,
};
use slint::{ComponentHandle, LogicalSize, Model, ModelRc, SharedString, VecModel};

use crate::ui::{EditorRow, MainWindow, MeetingRow, Page, StopType, TimeOption, TurnView};

/// Login page status while the browser login is in progress.
pub const LOGIN_WAITING_STATUS: &str = "Completa l'accesso nel browser…";
/// Manual page notice when the backend cannot be reached at startup.
pub const OFFLINE_NOTICE: &str = "Server non raggiungibile: modalità locale";
/// Manual page notice when the backend client cannot be created.
pub const LOCAL_MODE_NOTICE: &str = "Accesso non disponibile: modalità locale";
/// Manual page notice while the logout runs.
pub const LOGOUT_NOTICE: &str = "Disconnessione…";

/// Editor notice while a preference save runs.
const PREFERENCE_SAVING_NOTICE: &str = "Salvataggio…";
/// Editor notice after a preference save.
const PREFERENCE_SAVED_NOTICE: &str = "Preferenza salvata";
/// Editor notice when the backend rejects the preference as invalid.
const PREFERENCE_INVALID_NOTICE: &str = "Preferenza non valida";
/// Editor notice when a preference save fails for any other reason.
const PREFERENCE_SAVE_FAILED_NOTICE: &str = "Salvataggio non riuscito";
/// Editor notice when there is no person to save and no preference to delete.
const NOTHING_TO_SAVE_NOTICE: &str = "Niente da salvare";
/// Editor notice while a preference deletion runs.
const PREFERENCE_DELETING_NOTICE: &str = "Eliminazione…";
/// Editor notice after a preference deletion.
const PREFERENCE_DELETED_NOTICE: &str = "Preferenza eliminata";
/// Editor notice when a preference deletion fails.
const PREFERENCE_DELETE_FAILED_NOTICE: &str = "Eliminazione non riuscita";
/// Editor notice when "Avvia" is pressed after the meeting ended.
const MEETING_OVER_NOTICE: &str = "Il meeting è già terminato";

/// Minutes a speaking turn starts with.
const DEFAULT_TURN_MINUTES: u32 = 5;
const MINUTE_MS: i64 = 60_000;
/// Name shown by the Daily screen once everybody has spoken.
const DAILY_FINISHED_NAME: &str = "Tutti hanno parlato";

/// Sound the caller must play after a state update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickSound {
    /// No sound.
    None,
    /// The meeting or countdown finished: the finish sound.
    MeetingEnd,
    /// The running speaking turn ran out: the soft beep.
    TurnEnd,
}

/// What the meetings page shows besides the rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MeetingsStatus {
    /// The meetings are being fetched.
    Loading,
    /// The rows are up to date; an empty list means no meeting left today.
    Ready,
    /// The last fetch failed; the message explains why.
    Failed(&'static str),
}

/// Where the running countdown was started from, so leaving it goes back there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerOrigin {
    /// A slot picked on the manual page.
    Manual,
    /// A meeting picked on the meetings page.
    Meeting,
}

/// Size of the window while a countdown shows.
const TIMER_WINDOW_SIZE: LogicalSize = LogicalSize::new(360.0, 240.0);

/// Window geometry to bring back when the countdown screens are left.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SavedWindow {
    size: LogicalSize,
    on_top: bool,
}

/// What [`AppState::render`] must do to the window size and on-top state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowStep {
    /// The window already matches the page.
    Keep,
    /// A countdown screen just opened: shrink the window and keep it on top.
    Enter,
    /// The countdown screens were left: restore the window.
    Leave,
}

/// Preference save the caller must send; see [`AppState::start_preference_save`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferenceSave {
    /// Meeting of the editor that asked for the save; its result must come back with it.
    pub event_id: String,
    /// Preference to save.
    pub request: PutPreferenceRequest,
}

/// Preference deletion the caller must send; see [`AppState::start_preference_delete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferenceDelete {
    /// Meeting of the editor that asked for the deletion; its result must come back with it.
    pub event_id: String,
    /// Id of the preference to delete.
    pub preference_id: String,
}

/// Request the caller must send after [`AppState::start_preference_save`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferenceAction {
    /// Save the preference.
    Save(PreferenceSave),
    /// Nothing is left to save and a preference exists: delete it.
    Delete(PreferenceDelete),
}

/// Editor page open on one meeting. Its rows are the [`Draft`] of the meeting.
struct OpenEditor {
    editor: ParticipantEditor,
    /// True while a preference save or deletion runs.
    busy: bool,
    /// Status line of the editor page; empty when there is none.
    notice: &'static str,
}

/// Last values pushed to Slint. Created only when a window is first rendered.
#[derive(Default)]
struct RenderedUi {
    page: Option<Page>,
    running: Option<bool>,
    timer: Option<(i64, bool, bool)>,
    current_minute: Option<(u32, u32)>,
    target: Option<Option<DateTime<Local>>>,
    timer_end: Option<String>,
    finish_seed: Option<i32>,
    selected_slot: Option<i32>,
    signed_in: Option<bool>,
    account: Option<String>,
    notice: Option<String>,
    login_status: Option<String>,
    login_waiting: Option<bool>,
    groups_reconnect: Option<bool>,
    meetings_loading: Option<bool>,
    meetings_error: Option<String>,
    turn_available: Option<bool>,
    turn_view: Option<TurnView>,
    turn_selected: Option<i32>,
    turn_minutes: Option<i32>,
    turn_max_minutes: Option<i32>,
    turn_speaker: Option<String>,
    turn_left: Option<(i64, bool, bool)>,
    turn_can_add: Option<bool>,
    daily_key: Option<DailyRenderKey>,
    daily: Option<DailyView>,
    daily_upcoming: Vec<String>,
    editor_title: Option<String>,
    editor_times: Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)>,
    editor_time_range: Option<String>,
    editor_minutes: Option<i64>,
    editor_duration: Option<String>,
    editor_attendees_warning: Option<bool>,
    editor_groups_reconnect: Option<bool>,
    editor_busy: Option<bool>,
    editor_notice: Option<String>,
    editor_has_preference: Option<bool>,
    editor_daily_start: Option<bool>,
}

/// Allocation-free Daily display key; speaker text is compared against the cached view.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DailyRenderKey {
    paused: bool,
    finished: bool,
    can_add: bool,
    can_remove: bool,
    countdown: (i64, bool, bool),
    share_seconds: i64,
    upcoming_len: usize,
}

/// Everything the main window shows, owned by Rust and pushed to Slint by [`AppState::render`].
pub struct AppState {
    page: Page,
    editor: Option<OpenEditor>,
    editor_model: Rc<VecModel<EditorRow>>,
    /// Editor rows per calendar event id, for the events still listed and the open editor.
    drafts: HashMap<String, Draft>,
    options: Vec<DateTime<Local>>,
    options_bucket: Option<(NaiveDate, u32, u32, i32)>,
    /// End instant of the slot picked on the manual page; `None` when no slot is picked.
    selected: Option<DateTime<Local>>,
    target: Option<DateTime<Local>>,
    timer_ms: i64,
    options_model: Rc<VecModel<TimeOption>>,
    /// Label of the signed-in account; `None` when not signed in.
    account: Option<String>,
    /// Status line of the manual page; empty when there is none.
    notice: &'static str,
    /// Status line of the login page; empty when there is none.
    login_status: &'static str,
    login_waiting: bool,
    /// Meetings of the last successful fetch, as received.
    meetings: Vec<Meeting>,
    /// Meetings shown on the meetings page, in row order: what a click on row `i` selects.
    shown: Vec<Meeting>,
    /// Usable participant counts in shown-row order, refreshed with drafts and meeting data.
    shown_counts: Vec<usize>,
    shown_timing: Vec<MeetingTiming>,
    meetings_model: Rc<VecModel<MeetingRow>>,
    /// True once a fetch succeeded for the current account.
    meetings_loaded: bool,
    meetings_status: MeetingsStatus,
    /// Origin of the running countdown, kept while the finished page shows.
    origin: Option<TimerOrigin>,
    /// View of the meeting countdown: plain, turn settings or a running turn.
    turn_view: TurnView,
    /// Names of the participants of the running meeting countdown, in the select order.
    turn_names: Vec<String>,
    turn_names_model: Rc<VecModel<SharedString>>,
    /// Position of the chosen participant in `turn_names`.
    turn_selected: usize,
    /// Minutes the next turn will last.
    turn_minutes: u32,
    /// The running speaking turn; `Some` only in [`TurnView::Running`].
    turn: Option<SpeakingTurn>,
    /// Daily switch set by the user, per calendar event id, for the events still listed.
    daily_choices: HashMap<String, bool>,
    /// The Daily round; `Some` only in [`TurnView::Daily`].
    daily: Option<DailyRound>,
    /// Chips last pushed to the window, to avoid rebuilding them every tick.
    daily_chips: Vec<String>,
    daily_chips_model: Rc<VecModel<SharedString>>,
    /// Random number the finished page turns into its first caption.
    finish_seed: i32,
    /// True while the window is in its countdown shape (small and on top).
    timer_window: bool,
    /// Window geometry before the countdown shape; `None` when it was not changed.
    saved_window: Option<SavedWindow>,
    rendered: Option<RenderedUi>,
}

impl AppState {
    /// Creates the state on the manual page, with options computed from the current time.
    ///
    /// # Errors
    ///
    /// Returns the [`TimeError`] of [`quarter_options`] when the options cannot
    /// be computed (time arithmetic out of range).
    pub fn new() -> Result<Self, TimeError> {
        let now = Local::now();
        let (options, rows) = split_options(quarter_options(&now, DEFAULT_OPTION_COUNT)?);

        Ok(Self {
            page: Page::ManualPage,
            editor: None,
            editor_model: Rc::new(VecModel::from(Vec::new())),
            drafts: HashMap::new(),
            options,
            options_bucket: Some(options_bucket(&now)?),
            selected: None,
            target: None,
            timer_ms: 0,
            options_model: Rc::new(VecModel::from(rows)),
            account: None,
            notice: "",
            login_status: "",
            login_waiting: false,
            meetings: Vec::new(),
            shown: Vec::new(),
            shown_counts: Vec::new(),
            shown_timing: Vec::new(),
            meetings_model: Rc::new(VecModel::from(Vec::new())),
            meetings_loaded: false,
            meetings_status: MeetingsStatus::Loading,
            origin: None,
            finish_seed: 0,
            turn_view: TurnView::Plain,
            turn_names: Vec::new(),
            turn_names_model: Rc::new(VecModel::from(Vec::new())),
            turn_selected: 0,
            turn_minutes: DEFAULT_TURN_MINUTES,
            turn: None,
            daily_choices: HashMap::new(),
            daily: None,
            daily_chips: Vec::new(),
            daily_chips_model: Rc::new(VecModel::from(Vec::new())),
            timer_window: false,
            saved_window: None,
            rendered: None,
        })
    }

    /// Refreshes selectable end times and meeting timing from one clock reading.
    ///
    /// Unchanged rows are kept. The pick is cleared when no longer offered, even in a cached
    /// minute. On time-arithmetic errors, the previous options and selection are kept.
    pub fn refresh_options(&mut self) {
        self.refresh_options_at(&Local::now());
    }

    /// Refreshes at `now`; a shifted minute includes the lead and local UTC offset.
    ///
    /// On arithmetic errors, options and selection are kept; meeting timing still refreshes.
    fn refresh_options_at(&mut self, now: &DateTime<Local>) {
        self.refresh_meeting_rows(now);
        debug!("refresh_options at {}", now.format("%H:%M:%S"));
        let bucket = match options_bucket(now) {
            Ok(bucket) => bucket,
            Err(err) => {
                error!("refresh_options failed, keeping previous options: {err}");
                return;
            }
        };
        if self.options_bucket == Some(bucket) && !self.options.is_empty() {
            self.selected = retain_selection(self.selected, &self.options);
            return;
        }
        match quarter_options(now, DEFAULT_OPTION_COUNT) {
            Ok(options) => {
                let (options, rows) = split_options(options);
                debug!("refresh_options refreshed {} options", rows.len());
                self.selected = retain_selection(self.selected, &options);
                self.options = options;
                self.options_bucket = Some(bucket);
                if self.options_model.row_count() != rows.len() {
                    self.options_model.set_vec(rows);
                } else {
                    for (position, row) in rows.into_iter().enumerate() {
                        if self.options_model.row_data(position).as_ref() != Some(&row) {
                            self.options_model.set_row_data(position, row);
                        }
                    }
                }
            }
            Err(err) => error!("refresh_options failed, keeping previous options: {err}"),
        }
    }

    /// Picks the option at `index` on the manual page; the countdown does not start.
    ///
    /// Picking another option replaces the previous pick.
    ///
    /// Edge cases: a negative `index` or one out of range is logged and ignored; the pick does
    /// not change.
    pub fn select_slot(&mut self, index: i32) {
        let Ok(position) = usize::try_from(index) else {
            warn!("select_slot: ignoring negative option index {index}");
            return;
        };
        let Some(end) = self.options.get(position) else {
            warn!("select_slot: ignoring out of range option index {index}");
            return;
        };
        self.selected = Some(*end);
    }

    /// Starts the countdown to the picked option and moves to the timer page.
    ///
    /// The pick is consumed and any running meeting is forgotten. Returns the sound of the first
    /// update (see [`AppState::tick`]).
    ///
    /// Edge cases: without a pick nothing changes. A pick whose end has already passed (the
    /// options were not refreshed yet) is dropped after refreshing the options, and nothing
    /// starts. Both return [`TickSound::None`].
    #[must_use]
    pub fn start_selected(&mut self) -> TickSound {
        let Some(target) = self.selected else {
            return TickSound::None;
        };
        let now = Local::now();
        if target <= now {
            warn!("start_selected: the picked end has passed, refreshing the options");
            self.refresh_options();
            return TickSound::None;
        }

        info!(
            "start_selected: target={} remaining={}s",
            target.format("%H:%M"),
            target.signed_duration_since(now).num_seconds()
        );

        self.selected = None;
        self.origin = Some(TimerOrigin::Manual);
        self.reset_turns(Vec::new());
        self.page = Page::TimerPage;
        self.target = Some(target);
        self.tick()
    }

    /// Starts the countdown to the end of the meeting in row `index` and moves to the timer page.
    ///
    /// Works for a meeting in progress and for one that has not started. The people are the start
    /// names of the meeting (see [`AppState::start_names_for`]). With the Daily switch of the row
    /// on and at least one person the Daily screen starts (see [`AppState::set_daily`]);
    /// otherwise the countdown is plain, with optional speaking turns. Returns the sound of the
    /// first update (see [`AppState::tick`]), which is [`TickSound::MeetingEnd`] only if the end
    /// is reached at once. Drafts are kept.
    ///
    /// Edge cases: a negative `index` or one out of range is logged and ignored; the state does
    /// not change and [`TickSound::None`] is returned.
    #[must_use]
    pub fn select_meeting(&mut self, index: i32) -> TickSound {
        let Ok(position) = usize::try_from(index) else {
            warn!("select_meeting: ignoring negative meeting index {index}");
            return TickSound::None;
        };
        let Some(meeting) = self.shown.get(position).cloned() else {
            warn!("select_meeting: ignoring out of range meeting index {index}");
            return TickSound::None;
        };
        self.start_meeting(&meeting)
    }

    /// Starts the countdown to the end of `meeting`: Daily when its switch is on and there are
    /// start names, plain countdown with speaking turns otherwise. Closes the editor.
    fn start_meeting(&mut self, meeting: &Meeting) -> TickSound {
        let target = meeting.end.with_timezone(&Local);
        let names = self.start_names_for(meeting);
        info!(
            "start_meeting: target={} names={}",
            target.format("%H:%M"),
            names.len()
        );
        let use_daily = self.daily_on(meeting) && !names.is_empty();
        self.editor = None;
        self.reset_turns(names.clone());
        if use_daily {
            let round = DailyRound::new(
                shuffled(names, random_u64()),
                target.timestamp_millis(),
                Local::now().timestamp_millis(),
            );
            self.daily = Some(round);
            self.turn_view = TurnView::Daily;
        }
        self.origin = Some(TimerOrigin::Meeting);
        self.page = Page::TimerPage;
        self.target = Some(target);
        self.tick()
    }

    /// Names a start of `meeting` offers: the included rows of its draft, or without a draft
    /// those of the Calendar participants and the saved preference (see [`default_rows`]).
    ///
    /// Edge cases: no usable row gives an empty list.
    fn start_names_for(&self, meeting: &Meeting) -> Vec<String> {
        match self.drafts.get(&meeting.event_id) {
            Some(draft) => draft.start_names(),
            None => start_names(&default_rows(meeting)),
        }
    }

    /// Counts usable start names without allocating a name vector.
    ///
    /// Without a draft, default editor rows are built; blank and excluded rows do not count.
    fn start_names_count_for(&self, meeting: &Meeting) -> usize {
        match self.drafts.get(&meeting.event_id) {
            Some(draft) => draft.start_names_count(),
            None => schisaciaccole_core::start_names_count(&default_rows(meeting)),
        }
    }

    /// Opens the participant editor on the meeting in row `index` and moves to the editor page.
    ///
    /// Purely local: the rows are the draft of the event, created from [`default_rows`] when
    /// there is none.
    ///
    /// Edge cases: a negative `index` or one out of range is logged and ignored; the state does
    /// not change.
    pub fn open_editor(&mut self, index: i32) {
        let Ok(position) = usize::try_from(index) else {
            warn!("open_editor: ignoring negative meeting index {index}");
            return;
        };
        let Some(meeting) = self.shown.get(position) else {
            warn!("open_editor: ignoring out of range meeting index {index}");
            return;
        };

        let meeting = meeting.clone();
        self.drafts
            .entry(meeting.event_id.clone())
            .or_insert_with(|| Draft::from_meeting(&meeting));
        self.editor = Some(OpenEditor {
            editor: ParticipantEditor::new(meeting),
            busy: false,
            notice: "",
        });
        self.page = Page::EditorPage;
    }

    /// Leaves the editor for the meetings page (see [`AppState::show_home`]). The draft stays;
    /// results still on their way for the editor are ignored when they arrive.
    pub fn close_editor(&mut self) {
        self.editor = None;
        self.page = self.home_page();
    }

    /// Sets the label of editor row `index`; see [`Draft::set_label`].
    ///
    /// Edge cases: ignored without an editor or for a negative or out of range index (logged).
    pub fn editor_set_label(&mut self, index: i32, label: &str) {
        if let (Some(row), Some(draft)) = (row_index(index), self.editor_draft()) {
            draft.set_label(row, label);
            self.refresh_edited_meeting_row();
        }
    }

    /// Includes or excludes editor row `index`, of any kind; see [`Draft::set_included`].
    ///
    /// Edge cases: as for [`AppState::editor_set_label`].
    pub fn editor_set_included(&mut self, index: i32, included: bool) {
        if let (Some(row), Some(draft)) = (row_index(index), self.editor_draft()) {
            draft.set_included(row, included);
            self.refresh_edited_meeting_row();
        }
    }

    /// Removes editor row `index` when it was added by hand; see [`Draft::remove_row`].
    ///
    /// Edge cases: as for [`AppState::editor_set_label`]; attendee rows are kept.
    pub fn editor_remove_row(&mut self, index: i32) {
        if let (Some(row), Some(draft)) = (row_index(index), self.editor_draft()) {
            draft.remove_row(row);
            self.refresh_edited_meeting_row();
        }
    }

    /// Appends a manual row to the editor; see [`Draft::add_manual_row`].
    ///
    /// Edge cases: ignored without an editor or at the row limit.
    pub fn editor_add_row(&mut self) {
        if let Some(draft) = self.editor_draft() {
            draft.add_manual_row();
            self.refresh_edited_meeting_row();
        }
    }

    /// Rebuilds the editor rows from the current meeting snapshot (Calendar participants and
    /// saved preference, all included); see [`Draft::reset`].
    ///
    /// Edge cases: ignored without an editor.
    pub fn editor_reset_participants(&mut self) {
        let Some(open) = self.editor.as_ref() else {
            return;
        };
        let meeting = open.editor.meeting().clone();
        if let Some(draft) = self.drafts.get_mut(&meeting.event_id) {
            draft.reset(&meeting);
            self.refresh_edited_meeting_row();
        }
    }

    /// Starts the countdown of the edited meeting and moves to the timer page, as
    /// [`AppState::select_meeting`] does for the same meeting: Daily when its switch is on, with
    /// the included rows of the draft. Returns the sound of the first update (see
    /// [`AppState::tick`]).
    ///
    /// Edge cases: without an editor nothing happens. When the meeting is already over the editor
    /// stays open with a notice. Without usable names the countdown starts without speaking
    /// turns.
    #[must_use]
    pub fn start_from_editor(&mut self) -> TickSound {
        let now = Local::now();
        let Some(open) = self.editor.as_mut() else {
            debug!("start_from_editor: no editor");
            return TickSound::None;
        };
        if open.editor.meeting().end <= now {
            warn!("start_from_editor: the meeting is over");
            open.notice = MEETING_OVER_NOTICE;
            return TickSound::None;
        }
        let meeting = open.editor.meeting().clone();
        self.start_meeting(&meeting)
    }

    /// Starts saving the editor rows as the preference of the meeting title.
    ///
    /// The people come from [`Draft::preference_people`]. With some, returns
    /// [`PreferenceAction::Save`]; its result goes to [`AppState::on_preference_saved`]. With none
    /// and a saved preference it behaves as [`AppState::start_preference_delete`] and returns
    /// [`PreferenceAction::Delete`]. Until the result the editor is busy.
    ///
    /// Edge cases: returns `None` and changes nothing without an editor or while another save or
    /// deletion runs. With no people and no preference returns `None` with the notice "Niente da
    /// salvare" and sends nothing.
    pub fn start_preference_save(&mut self) -> Option<PreferenceAction> {
        let open = self.idle_editor()?;
        let meeting = open.editor.meeting().clone();
        let people = match self.drafts.get(&meeting.event_id) {
            Some(draft) => draft.preference_people(&meeting),
            None => Vec::new(),
        };
        if people.is_empty() {
            if meeting.preference.is_some() {
                return self.start_preference_delete().map(PreferenceAction::Delete);
            }
            if let Some(open) = self.editor.as_mut() {
                open.notice = NOTHING_TO_SAVE_NOTICE;
            }
            return None;
        }
        let open = self.editor.as_mut()?;
        open.busy = true;
        open.notice = PREFERENCE_SAVING_NOTICE;
        Some(PreferenceAction::Save(PreferenceSave {
            event_id: meeting.event_id,
            request: PutPreferenceRequest {
                meeting_title: meeting.title,
                people,
            },
        }))
    }

    /// Applies the result of the preference save started for `event_id`.
    ///
    /// On success the returned preference is set on every listed meeting with the same
    /// normalized title and on the editor, and a notice confirms it. The draft is kept as it is
    /// and the list is not fetched again. On error the rows are kept: a missing or dead session
    /// ends it as a meetings fetch does (login page), a 400 shows "invalid", anything else a
    /// failure notice.
    ///
    /// Edge cases: the result is dropped when the editor is no longer open on `event_id` or no
    /// request runs for it.
    pub fn on_preference_saved(
        &mut self,
        event_id: &str,
        result: Result<MeetingPreference, BackendError>,
    ) {
        let Some(open) = self.busy_editor(event_id) else {
            debug!("on_preference_saved: editor gone or not saving, dropping the result");
            return;
        };
        open.busy = false;
        match result {
            Ok(preference) => {
                open.notice = PREFERENCE_SAVED_NOTICE;
                let key = normalize_title(&preference.meeting_title);
                self.set_preference(&key, Some(preference));
            }
            Err(err) => {
                self.on_preference_failed(
                    err,
                    PREFERENCE_INVALID_NOTICE,
                    PREFERENCE_SAVE_FAILED_NOTICE,
                );
            }
        }
    }

    /// Starts deleting the saved preference of the edited meeting.
    ///
    /// Returns what the caller must send; its result goes to
    /// [`AppState::on_preference_deleted`]. Until then the editor is busy.
    ///
    /// Edge cases: returns `None` and changes nothing without an editor, without a saved
    /// preference, or while another save or deletion runs.
    pub fn start_preference_delete(&mut self) -> Option<PreferenceDelete> {
        let open = self.idle_editor()?;
        let preference_id = open.editor.meeting().preference.as_ref()?.id.clone();
        open.busy = true;
        open.notice = PREFERENCE_DELETING_NOTICE;
        Some(PreferenceDelete {
            event_id: open.editor.event_id().to_string(),
            preference_id,
        })
    }

    /// Applies the result of the preference deletion started for `event_id`.
    ///
    /// On success, or when the preference was already gone (404 `not_found`), the preference is
    /// removed from every listed meeting with the same normalized title and from the editor, the
    /// draft goes back to the Calendar participants (all included) and a notice confirms it. The
    /// list is not fetched again. Other errors are handled as for
    /// [`AppState::on_preference_saved`], with a deletion failure notice.
    ///
    /// Edge cases: the result is dropped when the editor is no longer open on `event_id` or no
    /// request runs for it.
    pub fn on_preference_deleted(&mut self, event_id: &str, result: Result<(), BackendError>) {
        let Some(open) = self.busy_editor(event_id) else {
            debug!("on_preference_deleted: editor gone or not deleting, dropping the result");
            return;
        };
        open.busy = false;
        match result {
            Err(err) if !is_not_found(&err) => {
                self.on_preference_failed(
                    err,
                    PREFERENCE_DELETE_FAILED_NOTICE,
                    PREFERENCE_DELETE_FAILED_NOTICE,
                );
            }
            _ => {
                open.notice = PREFERENCE_DELETED_NOTICE;
                let key = normalize_title(&open.editor.meeting().title);
                self.set_preference(&key, None);
                let Some(meeting) = self.editor.as_ref().map(|open| open.editor.meeting()) else {
                    return;
                };
                let meeting = meeting.clone();
                if let Some(draft) = self.drafts.get_mut(&meeting.event_id) {
                    draft.reset(&meeting);
                }
                self.rebuild_meeting_rows();
            }
        }
    }

    /// Sets `preference` on every listed meeting whose normalized title is `key` and on the
    /// snapshot of the open editor, then rebuilds the meeting rows.
    fn set_preference(&mut self, key: &str, preference: Option<MeetingPreference>) {
        for meeting in &mut self.meetings {
            if normalize_title(&meeting.title) == key {
                meeting.preference = preference.clone();
            }
        }
        if let Some(open) = self.editor.as_mut() {
            open.editor.set_preference(preference);
        }
        self.rebuild_meeting_rows();
    }

    /// Handles a failed preference request: a missing or dead session is lost (login page), a
    /// 400 shows `invalid` on the editor and any other error shows `failed`.
    fn on_preference_failed(
        &mut self,
        error: BackendError,
        invalid: &'static str,
        failed: &'static str,
    ) {
        match error {
            BackendError::NotLoggedIn => self.on_session_lost(""),
            BackendError::ReauthRequired => self.on_session_lost(REAUTH_MESSAGE),
            other => {
                warn!("Preference request failed: {other}");
                let notice = match other {
                    BackendError::Server { status: 400, .. } => invalid,
                    _ => failed,
                };
                if let Some(open) = self.editor.as_mut() {
                    open.notice = notice;
                }
            }
        }
    }

    /// Open editor on the meeting `event_id`, if any.
    fn editor_on(&mut self, event_id: &str) -> Option<&mut OpenEditor> {
        self.editor
            .as_mut()
            .filter(|open| open.editor.event_id() == event_id)
    }

    /// Open editor on the meeting `event_id` while one of its requests runs, if any.
    fn busy_editor(&mut self, event_id: &str) -> Option<&mut OpenEditor> {
        self.editor_on(event_id).filter(|open| open.busy)
    }

    /// Open editor that may send a request: no request running.
    fn idle_editor(&mut self) -> Option<&mut OpenEditor> {
        self.editor.as_mut().filter(|open| !open.busy)
    }

    /// Draft of the open editor, if any.
    fn editor_draft(&mut self) -> Option<&mut Draft> {
        let event_id = self.editor.as_ref()?.editor.event_id();
        let draft = self.drafts.get_mut(event_id);
        if draft.is_none() {
            debug!("Editor without a draft, ignoring the change");
        }
        draft
    }

    /// Updates the countdown against the current time.
    ///
    /// While the target is ahead, stores the remaining milliseconds. When the target has just
    /// been reached, stops with [`StopType::TimerFinished`] and returns [`TickSound::MeetingEnd`].
    /// When it passed more than the grace period ago (e.g. after a suspend), stops with
    /// [`StopType::UserStopped`] without sound.
    ///
    /// While a turn runs, also checks whether it ran out and returns [`TickSound::TurnEnd`] once;
    /// in the turn settings it keeps the minutes within the time the meeting has left.
    ///
    /// Edge cases: without a running countdown nothing changes and [`TickSound::None`] is
    /// returned.
    #[must_use]
    pub fn tick(&mut self) -> TickSound {
        let Some(target) = self.target else {
            return TickSound::None;
        };
        let now = Local::now();

        match evaluate(&target, &now) {
            TickOutcome::Running { remaining_ms } => {
                self.timer_ms = remaining_ms;
                debug!("Remaining: {remaining_ms}");
                self.tick_turns(now.timestamp_millis(), target.timestamp_millis())
            }
            TickOutcome::Finished => {
                self.stop(StopType::TimerFinished);
                TickSound::MeetingEnd
            }
            TickOutcome::Expired => {
                self.stop(StopType::UserStopped);
                TickSound::None
            }
        }
    }

    /// Ends the countdown: refreshes the options, clears the target and the timer.
    ///
    /// Moves to the finished page for [`StopType::TimerFinished`], which remembers where the
    /// countdown came from, and to the page the countdown was started from for
    /// [`StopType::UserStopped`] (see [`AppState::show_home`]). Calling it without a running
    /// countdown still refreshes the options and changes the page.
    pub fn stop(&mut self, stop_type: StopType) {
        info!("stop: timer stopped");

        self.refresh_options();
        self.target = None;
        self.timer_ms = 0;
        self.reset_turns(Vec::new());
        match stop_type {
            StopType::TimerFinished => {
                self.finish_seed = random_seed();
                self.page = Page::TimerFinished;
            }
            StopType::UserStopped => self.show_home(),
        }
    }

    /// True when the running countdown is a meeting with at least one participant, so speaking
    /// turns can be used.
    pub fn turns_available(&self) -> bool {
        self.target.is_some()
            && self.origin == Some(TimerOrigin::Meeting)
            && !self.turn_names.is_empty()
    }

    /// Opens the turn settings from the plain countdown view.
    ///
    /// Edge cases: ignored when turns are not available or the view is not the plain one.
    pub fn show_turns(&mut self) {
        if !self.turns_available() || self.turn_view != TurnView::Plain {
            return;
        }
        self.turn_view = TurnView::Settings;
        self.fit_turn_minutes();
    }

    /// Hides the turn settings and goes back to the plain countdown view; the countdown keeps
    /// running.
    ///
    /// Edge cases: ignored outside the turn settings (a running turn is ended with
    /// [`AppState::end_turn`]).
    pub fn hide_turns(&mut self) {
        if self.turn_view == TurnView::Settings {
            self.turn_view = TurnView::Plain;
        }
    }

    /// Chooses the participant at `index` for the next turn.
    ///
    /// Edge cases: a negative or out of range `index` is logged and ignored.
    pub fn select_turner(&mut self, index: i32) {
        let position = usize::try_from(index).unwrap_or(usize::MAX);
        if position >= self.turn_names.len() {
            warn!("select_turner: ignoring participant index {index}");
            return;
        }
        self.turn_selected = position;
    }

    /// Moves the minutes of the next turn by `delta`, between 1 and the longest turn that fits in
    /// the meeting (see [`max_turn_minutes`]).
    ///
    /// Edge cases: ignored outside the turn settings or without a running countdown.
    pub fn adjust_turn_minutes(&mut self, delta: i32) {
        let Some((now_ms, end_ms)) = self.turn_clock() else {
            return;
        };
        if self.turn_view != TurnView::Settings {
            return;
        }
        let moved = i64::from(self.turn_minutes).saturating_add(i64::from(delta));
        let moved = u32::try_from(moved.max(1)).unwrap_or(u32::MAX);
        self.turn_minutes = clamp_turn_minutes(moved, now_ms, end_ms);
    }

    /// Starts a turn of the chosen participant and the chosen minutes, capped at the meeting end.
    ///
    /// Edge cases: ignored outside the turn settings or without a running countdown.
    pub fn start_turn(&mut self) {
        let Some((now_ms, end_ms)) = self.turn_clock() else {
            return;
        };
        if self.turn_view != TurnView::Settings {
            return;
        }
        let Some(name) = self.turn_names.get(self.turn_selected) else {
            return;
        };
        self.turn = Some(SpeakingTurn::new(
            name.clone(),
            self.turn_minutes,
            now_ms,
            end_ms,
        ));
        self.turn_view = TurnView::Running;
    }

    /// Adds `delta_minutes` (negative to remove) to the running turn, never past the meeting end
    /// and never below zero. Adding time re-arms the end-of-turn beep.
    ///
    /// Edge cases: ignored when no turn runs.
    pub fn adjust_turn_time(&mut self, delta_minutes: i32) {
        let Some((now_ms, end_ms)) = self.turn_clock() else {
            return;
        };
        if let Some(turn) = self.turn.as_mut() {
            turn.adjust(i64::from(delta_minutes) * MINUTE_MS, now_ms, end_ms);
        }
    }

    /// Ends the running turn and goes back to the turn settings.
    ///
    /// Edge cases: ignored when no turn runs.
    pub fn end_turn(&mut self) {
        if self.turn_view == TurnView::Running {
            self.turn = None;
            self.turn_view = TurnView::Settings;
            self.fit_turn_minutes();
        }
    }

    /// Sets the Daily switch of the meeting in row `index` and remembers it for that calendar
    /// event while the app runs.
    ///
    /// Edge cases: a negative or out of range `index` is logged and ignored.
    pub fn set_daily(&mut self, index: i32, on: bool) {
        let Ok(position) = usize::try_from(index) else {
            warn!("set_daily: ignoring negative meeting index {index}");
            return;
        };
        let Some(meeting) = self.shown.get(position) else {
            warn!("set_daily: ignoring out of range meeting index {index}");
            return;
        };
        self.daily_choices.insert(meeting.event_id.clone(), on);
        let row = meeting_row(
            meeting,
            &Local::now().fixed_offset(),
            &Local,
            self.daily_choices.get(&meeting.event_id).copied(),
            self.shown_counts.get(position).copied().unwrap_or_default(),
        );
        self.meetings_model.set_row_data(position, row);
    }

    /// True when the Daily switch of `meeting` is on: the user's choice when there is one,
    /// otherwise whether the title looks like a daily.
    fn daily_on(&self, meeting: &Meeting) -> bool {
        match self.daily_choices.get(&meeting.event_id) {
            Some(choice) => *choice,
            None => looks_daily(&meeting.title),
        }
    }

    /// Pauses the Daily speaker, or resumes them.
    ///
    /// Edge cases: ignored outside the Daily screen and when everybody has spoken.
    pub fn toggle_daily_pause(&mut self) {
        let now_ms = Local::now().timestamp_millis();
        if let Some(round) = self.daily.as_mut() {
            round.toggle_pause(now_ms);
        }
    }

    /// Passes the word to the next Daily speaker.
    ///
    /// Edge cases: ignored outside the Daily screen and when everybody has spoken.
    pub fn next_daily_speaker(&mut self) {
        let now_ms = Local::now().timestamp_millis();
        if let Some(round) = self.daily.as_mut() {
            round.next(now_ms);
        }
    }

    /// Adds `delta_minutes` (negative to remove) to the Daily speaker, within what the core round
    /// allows.
    ///
    /// Edge cases: ignored outside the Daily screen and when everybody has spoken.
    pub fn adjust_daily_time(&mut self, delta_minutes: i32) {
        let now_ms = Local::now().timestamp_millis();
        if let Some(round) = self.daily.as_mut() {
            round.adjust(now_ms, i64::from(delta_minutes) * MINUTE_MS);
        }
    }

    /// Forgets every turn setting and installs `names` as the participants of a new countdown:
    /// plain view, first participant chosen, default minutes.
    fn reset_turns(&mut self, names: Vec<String>) {
        let rows: Vec<SharedString> = names.iter().map(|name| name.as_str().into()).collect();
        self.turn_names_model.set_vec(rows);
        self.turn_names = names;
        self.turn_view = TurnView::Plain;
        self.turn_selected = 0;
        self.turn_minutes = DEFAULT_TURN_MINUTES;
        self.turn = None;
        self.daily = None;
        if let Some(rendered) = self.rendered.as_mut() {
            rendered.daily_key = None;
        }
    }

    /// Current time and countdown end in milliseconds; `None` without a running countdown.
    fn turn_clock(&self) -> Option<(i64, i64)> {
        let target = self.target?;
        Some((Local::now().timestamp_millis(), target.timestamp_millis()))
    }

    /// Lowers the minutes of the next turn to what the meeting still allows.
    fn fit_turn_minutes(&mut self) {
        if let Some((now_ms, end_ms)) = self.turn_clock() {
            self.turn_minutes = clamp_turn_minutes(self.turn_minutes, now_ms, end_ms);
        }
    }

    /// Turn part of a tick: keeps the settings minutes valid, or checks whether the running turn
    /// ran out.
    fn tick_turns(&mut self, now_ms: i64, end_ms: i64) -> TickSound {
        match self.turn_view {
            TurnView::Plain => TickSound::None,
            TurnView::Settings => {
                self.turn_minutes = clamp_turn_minutes(self.turn_minutes, now_ms, end_ms);
                TickSound::None
            }
            TurnView::Daily => {
                let Some(round) = self.daily.as_mut() else {
                    return TickSound::None;
                };
                if round.tick(now_ms) {
                    TickSound::TurnEnd
                } else {
                    TickSound::None
                }
            }
            TurnView::Running => {
                let Some(turn) = self.turn.as_mut() else {
                    return TickSound::None;
                };
                if turn.tick(now_ms, end_ms) {
                    TickSound::TurnEnd
                } else {
                    TickSound::None
                }
            }
        }
    }

    /// Moves to the manual page without touching the countdown or the options.
    pub fn show_manual_page(&mut self) {
        self.page = Page::ManualPage;
    }

    /// Moves to the meetings page, keeping the meetings already loaded. Without an account it moves to
    /// the manual page instead.
    pub fn show_meetings_page(&mut self) {
        self.page = self.home_page();
    }

    /// Leaves the countdown screens for the page the countdown was started from: the manual page
    /// after a manual countdown, the meetings page after a meeting countdown. The origin is
    /// forgotten.
    ///
    /// Edge cases: after a meeting countdown without an account it moves to the manual page.
    /// Without any origin it behaves like [`AppState::show_meetings_page`].
    pub fn show_home(&mut self) {
        self.page = match self.origin.take() {
            Some(TimerOrigin::Manual) => Page::ManualPage,
            Some(TimerOrigin::Meeting) | None => self.home_page(),
        };
    }

    /// Replaces the meetings with those of a successful fetch and shows them.
    ///
    /// The Daily choices and the drafts of events no longer listed are dropped, except the draft
    /// of the event the editor is open on. Each remaining draft is merged with its fresh meeting
    /// (see [`Draft::merge_fresh`]) and the open editor takes the fresh meeting as its snapshot.
    ///
    /// Edge cases: an open editor whose event left the list keeps its old snapshot and draft.
    pub fn on_meetings_loaded(&mut self, meetings: Vec<Meeting>) {
        self.daily_choices
            .retain(|id, _| meetings.iter().any(|meeting| meeting.event_id == *id));
        let open_event = self
            .editor
            .as_ref()
            .map(|open| open.editor.event_id().to_string());
        self.drafts.retain(|id, _| {
            open_event.as_deref() == Some(id.as_str())
                || meetings.iter().any(|meeting| meeting.event_id == *id)
        });
        for meeting in &meetings {
            if let Some(draft) = self.drafts.get_mut(&meeting.event_id) {
                draft.merge_fresh(meeting);
            }
        }
        if let Some(open) = self.editor.as_mut() {
            let fresh = meetings
                .iter()
                .find(|meeting| meeting.event_id == open.editor.event_id());
            if let Some(fresh) = fresh {
                open.editor.replace_meeting(fresh.clone());
            }
        }
        self.meetings = meetings;
        self.meetings_loaded = true;
        self.meetings_status = MeetingsStatus::Ready;
        self.rebuild_meeting_rows();
    }

    /// Shows `message` on the meetings page: as a notice above the list when meetings were
    /// already loaded (the list is kept), in place of the list otherwise.
    pub fn on_meetings_failed(&mut self, message: &'static str) {
        self.meetings_status = MeetingsStatus::Failed(message);
    }

    /// The session is gone: stops any countdown and moves to the login page with `status`
    /// (empty for none).
    pub fn on_session_lost(&mut self, status: &'static str) {
        self.target = None;
        self.timer_ms = 0;
        self.origin = None;
        self.reset_turns(Vec::new());
        self.on_login_required(status);
    }

    /// Drops the loaded meetings, so the next visit to the meetings page starts loading.
    fn forget_meetings(&mut self) {
        self.editor = None;
        self.drafts.clear();
        self.meetings.clear();
        self.shown.clear();
        self.shown_counts.clear();
        self.shown_timing.clear();
        self.meetings_model.set_vec(Vec::new());
        self.meetings_loaded = false;
        self.meetings_status = MeetingsStatus::Loading;
    }

    /// Pushes changed turn fields only. Without a target the turn clock is zero, as on startup.
    fn render_turns(
        &mut self,
        window: &MainWindow,
        rendered: &mut RenderedUi,
        now: &DateTime<Local>,
    ) {
        let (now_ms, end_ms) = self.target.map_or((0, 0), |end| {
            (now.timestamp_millis(), end.timestamp_millis())
        });
        set_changed(
            &mut rendered.turn_available,
            self.turns_available(),
            |value| window.set_turn_available(value),
        );
        set_changed(&mut rendered.turn_view, self.turn_view, |value| {
            window.set_turn_view(value)
        });
        set_changed(
            &mut rendered.turn_selected,
            i32::try_from(self.turn_selected).unwrap_or(0),
            |value| window.set_turn_selected(value),
        );
        set_changed(
            &mut rendered.turn_minutes,
            i32::try_from(self.turn_minutes).unwrap_or(i32::MAX),
            |value| window.set_turn_minutes(value),
        );
        let max = max_turn_minutes(now_ms, end_ms);
        set_changed(
            &mut rendered.turn_max_minutes,
            i32::try_from(max).unwrap_or(i32::MAX),
            |value| window.set_turn_max_minutes(value),
        );
        let (name, left, can_add) = match &self.turn {
            Some(turn) => (
                turn.name(),
                turn.left_ms(now_ms, end_ms),
                turn.can_add(end_ms),
            ),
            None => ("", 0, false),
        };
        set_changed_text(&mut rendered.turn_speaker, name, |value| {
            window.set_turn_speaker(value)
        });
        set_changed(
            &mut rendered.turn_left,
            countdown_display_key(left, 60_000),
            |_| window.set_turn_left(left),
        );
        set_changed(&mut rendered.turn_can_add, can_add, |value| {
            window.set_turn_can_add(value)
        });
        self.render_daily(window, rendered, now_ms);
    }

    /// Builds the Daily view only after a visible change, including subsecond color thresholds.
    /// An absent round pushes its empty state once; replacing a round invalidates its key.
    fn render_daily(&mut self, window: &MainWindow, rendered: &mut RenderedUi, now_ms: i64) {
        let (key, view) = match &self.daily {
            Some(round) => {
                let key = DailyRenderKey {
                    paused: round.is_paused(),
                    finished: round.is_finished(),
                    can_add: round.can_add(now_ms),
                    can_remove: round.can_remove(now_ms),
                    countdown: countdown_display_key(round.current_left_ms(now_ms), 30_000),
                    share_seconds: rounded_seconds(round.share_ms()),
                    upcoming_len: round.upcoming().len(),
                };
                let name = round.current().unwrap_or(DAILY_FINISHED_NAME);
                if rendered.daily_key == Some(key)
                    && rendered.daily_upcoming.as_slice() == round.upcoming()
                    && rendered
                        .daily
                        .as_ref()
                        .is_some_and(|view| view.name == name)
                {
                    return;
                }
                (Some(key), daily_view(round, now_ms))
            }
            None => {
                if rendered.daily_key.is_none()
                    && rendered
                        .daily
                        .as_ref()
                        .is_some_and(|view| view.name.is_empty())
                {
                    return;
                }
                (None, DailyView::default())
            }
        };
        let previous = rendered.daily.as_ref();
        if previous.is_none_or(|old| old.name != view.name) {
            window.set_daily_name(view.name.as_str().into());
        }
        if previous.is_none_or(|old| old.short_name != view.short_name) {
            window.set_daily_short_name(view.short_name.as_str().into());
        }
        if previous.is_none_or(|old| {
            countdown_display_key(old.left_ms, 30_000)
                != countdown_display_key(view.left_ms, 30_000)
        }) {
            window.set_daily_left(view.left_ms);
        }
        if previous.is_none_or(|old| old.paused != view.paused) {
            window.set_daily_paused(view.paused);
        }
        if previous.is_none_or(|old| old.finished != view.finished) {
            window.set_daily_finished(view.finished);
        }
        if previous.is_none_or(|old| old.can_add != view.can_add) {
            window.set_daily_can_add(view.can_add);
        }
        if previous.is_none_or(|old| old.can_remove != view.can_remove) {
            window.set_daily_can_remove(view.can_remove);
        }
        if previous.is_none_or(|old| old.remaining != view.remaining) {
            window.set_daily_remaining(view.remaining.as_str().into());
        }
        if self.daily_chips != view.chips {
            let rows: Vec<SharedString> =
                view.chips.iter().map(|chip| chip.as_str().into()).collect();
            self.daily_chips_model.set_vec(rows);
            self.daily_chips.clone_from(&view.chips);
        }
        rendered.daily_key = key;
        rendered.daily = Some(view);
        rendered.daily_upcoming.clear();
        if let Some(round) = &self.daily {
            rendered
                .daily_upcoming
                .extend(round.upcoming().iter().cloned());
        }
    }

    /// Shrinks the window to the countdown shape when the countdown screens open and restores it
    /// when they close.
    ///
    /// The previous size and on-top state are saved on entering and put back on leaving, so a
    /// change of the on-top state during the countdown does not stick. A fullscreen window is
    /// neither resized nor made on top. The resize is queued on the event loop so the new
    /// minimum size is in force first.
    fn sync_window(&mut self, window: &MainWindow) {
        let wants_timer = shows_countdown(self.page);
        match window_step(self.timer_window, wants_timer) {
            WindowStep::Keep => {}
            WindowStep::Enter => {
                self.timer_window = true;
                window.set_timer_mode(true);
                if window.window().is_fullscreen() {
                    self.saved_window = None;
                    return;
                }
                let size = window.window().size();
                self.saved_window = Some(SavedWindow {
                    size: size.to_logical(window.window().scale_factor()),
                    on_top: window.get_on_top(),
                });
                window.set_on_top(true);
                resize_later(window, TIMER_WINDOW_SIZE);
            }
            WindowStep::Leave => {
                self.timer_window = false;
                window.set_timer_mode(false);
                if let Some(saved) = self.saved_window.take() {
                    window.set_on_top(saved.on_top);
                    resize_later(window, saved.size);
                }
            }
        }
    }

    /// Position of the picked slot among the options, or -1 when none is picked.
    fn selected_index(&self) -> i32 {
        let Some(selected) = self.selected else {
            return -1;
        };
        match self.options.iter().position(|end| *end == selected) {
            Some(position) => i32::try_from(position).unwrap_or(-1),
            None => -1,
        }
    }

    /// True when an account is signed in.
    pub fn is_signed_in(&self) -> bool {
        self.account.is_some()
    }

    /// Page a finished or stopped countdown returns to: the meetings page when signed in (marked
    /// as loading only when no meetings were loaded yet), the manual page otherwise.
    fn home_page(&mut self) -> Page {
        if self.account.is_some() {
            if !self.meetings_loaded {
                self.meetings_status = MeetingsStatus::Loading;
            }
            Page::MeetingsPage
        } else {
            Page::ManualPage
        }
    }

    /// Rebuilds shown meetings, participant counts and timing after meeting data changes.
    ///
    /// Ended meetings are omitted; an empty input clears every row cache.
    fn rebuild_meeting_rows(&mut self) {
        self.rebuild_meeting_rows_at(&Local::now());
    }

    /// Rebuilds every row at the supplied instant, including when a periodic refresh changes
    /// visibility. Empty lists clear the model and both row caches.
    fn rebuild_meeting_rows_at(&mut self, now: &DateTime<Local>) {
        let now = now.fixed_offset();
        let shown = visible_meetings(&self.meetings, &now);
        let mut rows = Vec::with_capacity(shown.len());
        let mut counts = Vec::with_capacity(shown.len());
        let mut timing = Vec::with_capacity(shown.len());
        for meeting in &shown {
            let choice = self.daily_choices.get(&meeting.event_id).copied();
            let people = self.start_names_count_for(meeting);
            rows.push(meeting_row(meeting, &now, &Local, choice, people));
            counts.push(people);
            timing.push(meeting_timing(meeting, &now));
        }
        self.shown = shown;
        self.shown_counts = counts;
        self.shown_timing = timing;
        self.meetings_model.set_vec(rows);
    }

    /// Refreshes only changed timing, without cloning meetings or rebuilding participant rows.
    ///
    /// Visibility changes trigger a full rebuild. Loaded meeting data always rebuilds immediately,
    /// so equal visible counts, no ended shown rows and sorted shown keys preserve event order.
    /// A backwards clock jump can make an omitted meeting visible again and also rebuilds.
    fn refresh_meeting_rows(&mut self, now: &DateTime<Local>) {
        let fixed = now.fixed_offset();
        let visible_count = self
            .meetings
            .iter()
            .filter(|meeting| meeting.end > fixed)
            .count();
        let same_visible = visible_count == self.shown.len()
            && self.shown.iter().all(|meeting| meeting.end > fixed)
            && self.shown.windows(2).all(|pair| match pair {
                [left, right] => {
                    (!is_in_progress(left, &fixed), left.start)
                        <= (!is_in_progress(right, &fixed), right.start)
                }
                _ => true,
            });
        if !same_visible {
            self.rebuild_meeting_rows_at(now);
            return;
        }
        for (position, (meeting, timing)) in
            self.shown.iter().zip(&mut self.shown_timing).enumerate()
        {
            let next = meeting_timing(meeting, &fixed);
            if *timing == next {
                continue;
            }
            *timing = next;
            if let (Some(count), Some(mut row)) = (
                self.shown_counts.get(position),
                self.meetings_model.row_data(position),
            ) {
                row.meta = meeting_meta(meeting, &fixed, *count).into();
                row.in_progress = next.in_progress;
                self.meetings_model.set_row_data(position, row);
            }
        }
    }

    /// Updates the edited meeting's count only when its usable draft names changed.
    ///
    /// Missing editors, drafts or shown rows are ignored, including an editor kept after its
    /// event disappears. Renaming a usable row leaves the meeting model untouched.
    fn refresh_edited_meeting_row(&mut self) {
        let Some(open) = self.editor.as_ref() else {
            return;
        };
        let event_id = open.editor.event_id();
        let Some(position) = self
            .shown
            .iter()
            .position(|meeting| meeting.event_id == event_id)
        else {
            return;
        };
        let Some(draft) = self.drafts.get(event_id) else {
            return;
        };
        let count = draft.start_names_count();
        let Some(previous) = self.shown_counts.get_mut(position) else {
            return;
        };
        if *previous == count {
            return;
        }
        *previous = count;
        if let (Some(meeting), Some(mut row)) = (
            self.shown.get(position),
            self.meetings_model.row_data(position),
        ) {
            let now = Local::now().fixed_offset();
            let timing = meeting_timing(meeting, &now);
            row.meta = meeting_meta(meeting, &now, count).into();
            row.in_progress = timing.in_progress;
            if let Some(previous) = self.shown_timing.get_mut(position) {
                *previous = timing;
            }
            self.meetings_model.set_row_data(position, row);
        }
    }

    /// Moves to the loading page shown while the saved session is checked.
    pub fn show_loading(&mut self) {
        self.page = Page::LoadingPage;
    }

    /// Records the signed-in account and moves to the meetings page, waiting for a fetch..
    pub fn on_signed_in(&mut self, me: &Me) {
        self.account = Some(account_label(me));
        self.notice = "";
        self.login_status = "";
        self.login_waiting = false;
        self.forget_meetings();
        self.page = Page::MeetingsPage;
    }

    /// Moves to the idle login page with `status` (empty for none), forgetting any account.
    pub fn on_login_required(&mut self, status: &'static str) {
        self.forget_meetings();
        self.account = None;
        self.login_status = status;
        self.login_waiting = false;
        self.page = Page::LoginPage;
    }

    /// Moves to the manual page without an account, showing `notice` (empty for none)..
    pub fn on_local_mode(&mut self, notice: &'static str) {
        self.account = None;
        self.notice = notice;
        self.login_waiting = false;
        self.page = Page::ManualPage;
    }

    /// Shows the login page as waiting for the browser.
    pub fn on_login_started(&mut self) {
        self.login_status = LOGIN_WAITING_STATUS;
        self.login_waiting = true;
    }

    /// Ends the wait on the login page and shows `message`.
    pub fn on_login_failed(&mut self, message: &'static str) {
        self.login_status = message;
        self.login_waiting = false;
    }

    /// Ends the wait on the login page without a message.
    pub fn on_login_cancelled(&mut self) {
        self.login_status = "";
        self.login_waiting = false;
    }

    /// Hides the account (and its meetings) while the logout runs and tells the user it is in progress, on the
    /// manual page.
    pub fn on_logout_started(&mut self) {
        self.forget_meetings();
        self.account = None;
        self.notice = LOGOUT_NOTICE;
        self.page = Page::ManualPage;
    }

    /// Stops any countdown, forgets the account and moves to the idle login page.
    pub fn on_logged_out(&mut self) {
        self.target = None;
        self.timer_ms = 0;
        self.origin = None;
        self.reset_turns(Vec::new());
        self.notice = "";
        self.on_login_required("");
    }

    /// Whether a shown meeting needs an explicit Google grant update for groups.
    ///
    /// An empty list has no reconnect action. This never starts a browser login.
    fn groups_reconnect_required(&self) -> bool {
        self.shown
            .iter()
            .any(|meeting| meeting.participant_resolution.reauthorization_required)
    }

    /// Binds the shared options model to `window`; call once after creating the window.
    ///
    /// Later option refreshes update the same model, so the UI follows without rebinding.
    pub fn bind_options(&self, window: &MainWindow) {
        window.set_options(ModelRc::from(self.options_model.clone()));
    }

    /// Binds the shared meeting rows model to `window`; call once after creating the window.
    pub fn bind_meetings(&self, window: &MainWindow) {
        window.set_meetings(ModelRc::from(self.meetings_model.clone()));
    }

    /// Binds the shared editor rows model to `window`; call once after creating the window.
    pub fn bind_editor_rows(&self, window: &MainWindow) {
        window.set_editor_rows(ModelRc::from(self.editor_model.clone()));
    }

    /// Pushes the editor header, rows and status to `window`. Without an editor the
    /// rows are emptied and the other editor properties are left as they are (not shown).
    fn render_editor(&self, window: &MainWindow, rendered: &mut RenderedUi) {
        let Some(open) = self.editor.as_ref() else {
            if self.editor_model.row_count() > 0 {
                self.editor_model.set_vec(Vec::new());
            }
            return;
        };
        let editor = &open.editor;
        let meeting = editor.meeting();
        let rows = self
            .drafts
            .get(&meeting.event_id)
            .map_or(&[][..], Draft::rows);
        sync_editor_rows(&self.editor_model, rows);
        set_changed_text(&mut rendered.editor_title, &meeting.title, |value| {
            window.set_editor_title(value)
        });
        let times = (meeting.start, meeting.end);
        if rendered.editor_times != Some(times) {
            set_changed_text(
                &mut rendered.editor_time_range,
                &time_range(meeting, &Local),
                |value| window.set_editor_time_range(value),
            );
            rendered.editor_times = Some(times);
        }
        let minutes = editor.duration_minutes();
        if rendered.editor_minutes != Some(minutes) {
            set_changed_text(
                &mut rendered.editor_duration,
                &format!("Durata {minutes} min"),
                |value| window.set_editor_duration(value),
            );
            rendered.editor_minutes = Some(minutes);
        }
        set_changed(
            &mut rendered.editor_attendees_warning,
            participants_incomplete(meeting),
            |value| window.set_editor_attendees_warning(value),
        );
        set_changed(
            &mut rendered.editor_groups_reconnect,
            meeting.participant_resolution.reauthorization_required,
            |value| window.set_editor_groups_reconnect(value),
        );
        set_changed(&mut rendered.editor_busy, open.busy, |value| {
            window.set_editor_busy(value)
        });
        set_changed_text(&mut rendered.editor_notice, open.notice, |value| {
            window.set_editor_notice(value)
        });
        set_changed(
            &mut rendered.editor_has_preference,
            meeting.preference.is_some(),
            |value| window.set_editor_has_preference(value),
        );
        set_changed(
            &mut rendered.editor_daily_start,
            self.daily_on(meeting),
            |value| window.set_editor_daily_start(value),
        );
    }

    /// Binds the shared participant names model to `window`; call once after creating the window.
    pub fn bind_turns(&self, window: &MainWindow) {
        window.set_turn_names(ModelRc::from(self.turn_names_model.clone()));
        window.set_daily_chips(ModelRc::from(self.daily_chips_model.clone()));
    }

    /// Pushes page, running state, timer, account and status lines to `window`, and fits the
    /// window shape to the page (see [`window_step`]).
    pub fn render(&mut self, window: &MainWindow) {
        self.sync_window(window);
        let now = Local::now();
        let mut rendered = self.rendered.take().unwrap_or_default();
        set_changed(&mut rendered.page, self.page, |value| {
            window.set_page(value)
        });
        set_changed(&mut rendered.running, self.target.is_some(), |value| {
            window.set_running_state(value)
        });
        set_changed(
            &mut rendered.timer,
            countdown_display_key(self.timer_ms, 150_000),
            |_| window.set_timer_time(self.timer_ms),
        );
        let minute = (now.hour(), now.minute());
        if rendered.current_minute != Some(minute) {
            window.set_current_time(now.format("%H:%M").to_string().into());
            rendered.current_minute = Some(minute);
        }
        if rendered.target != Some(self.target) {
            let end = self
                .target
                .map_or_else(String::new, |target| target.format("%H:%M").to_string());
            set_changed_text(&mut rendered.timer_end, &end, |value| {
                window.set_timer_end(value)
            });
            rendered.target = Some(self.target);
        }
        set_changed(&mut rendered.finish_seed, self.finish_seed, |value| {
            window.set_finish_seed(value)
        });
        self.render_turns(window, &mut rendered, &now);
        self.render_editor(window, &mut rendered);
        set_changed(
            &mut rendered.selected_slot,
            self.selected_index(),
            |value| window.set_selected_slot(value),
        );
        set_changed(&mut rendered.signed_in, self.account.is_some(), |value| {
            window.set_signed_in(value)
        });
        set_changed_text(
            &mut rendered.account,
            self.account.as_deref().unwrap_or_default(),
            |value| window.set_account_name(value),
        );
        set_changed_text(&mut rendered.notice, self.notice, |value| {
            window.set_notice(value)
        });
        set_changed_text(&mut rendered.login_status, self.login_status, |value| {
            window.set_login_status(value)
        });
        set_changed(&mut rendered.login_waiting, self.login_waiting, |value| {
            window.set_login_waiting(value)
        });
        set_changed(
            &mut rendered.groups_reconnect,
            self.groups_reconnect_required(),
            |value| window.set_groups_reconnect(value),
        );
        set_changed(
            &mut rendered.meetings_loading,
            self.meetings_status == MeetingsStatus::Loading,
            |value| window.set_meetings_loading(value),
        );
        let error = match self.meetings_status {
            MeetingsStatus::Failed(message) => message,
            MeetingsStatus::Loading | MeetingsStatus::Ready => "",
        };
        set_changed_text(&mut rendered.meetings_error, error, |value| {
            window.set_meetings_error(value)
        });
        self.rendered = Some(rendered);
    }
}

/// Pushes a copyable property on its first render and subsequent changes only.
/// Equal values leave both the cache and the UI untouched.
fn set_changed<T: Copy + PartialEq>(previous: &mut Option<T>, value: T, set: impl FnOnce(T)) {
    if *previous != Some(value) {
        set(value);
        *previous = Some(value);
    }
}

/// Pushes changed text without allocating strings for unchanged values.
/// Empty text is pushed on first render, just like nonempty text.
fn set_changed_text(previous: &mut Option<String>, value: &str, set: impl FnOnce(SharedString)) {
    if previous.as_deref() != Some(value) {
        set(value.into());
        *previous = Some(value.to_string());
    }
}

/// Displayed ceiling seconds and exact expired/warning color states.
/// Negative times display zero; threshold flags still use the original milliseconds.
fn countdown_display_key(ms: i64, warn_ms: i64) -> (i64, bool, bool) {
    let positive = ms.max(0);
    let seconds = positive / 1000 + i64::from(positive % 1000 != 0);
    (seconds, ms <= 0, ms < warn_ms)
}

/// Converts a negative row index from the UI into `None` (logged).
fn row_index(index: i32) -> Option<usize> {
    match usize::try_from(index) {
        Ok(row) => Some(row),
        Err(_) => {
            debug!("Ignoring negative editor row {index}");
            None
        }
    }
}

/// True when `error` says the requested resource does not exist (404 `not_found`).
fn is_not_found(error: &BackendError) -> bool {
    matches!(
        error,
        BackendError::Server { status: 404, code, .. } if code == error_codes::NOT_FOUND
    )
}

/// Builds the UI row of an editor entry.
fn editor_row(entry: &EditorEntry) -> EditorRow {
    EditorRow {
        label: entry.label.as_str().into(),
        included: entry.included,
        attendee: entry.kind == PersonKind::Attendee,
        email: entry.email.as_deref().unwrap_or_default().into(),
    }
}

/// Makes `model` show `entries`. When the row count is the same only the rows that differ are
/// replaced, so a row being edited keeps its focus; otherwise the whole model is replaced.
fn sync_editor_rows(model: &VecModel<EditorRow>, entries: &[EditorEntry]) {
    if model.row_count() != entries.len() {
        model.set_vec(entries.iter().map(editor_row).collect::<Vec<_>>());
        return;
    }
    for (position, entry) in entries.iter().enumerate() {
        let unchanged = model.row_data(position).is_some_and(|row| {
            row.label.as_str() == entry.label.as_str()
                && row.included == entry.included
                && row.attendee == (entry.kind == PersonKind::Attendee)
                && row.email.as_str() == entry.email.as_deref().unwrap_or_default()
        });
        if !unchanged {
            model.set_row_data(position, editor_row(entry));
        }
    }
}

#[cfg(test)]
impl AppState {
    /// Page currently shown.
    pub fn page(&self) -> Page {
        self.page
    }

    /// Label of the signed-in account.
    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }

    /// Status line of the login page.
    pub fn login_status(&self) -> &'static str {
        self.login_status
    }

    /// True when the meetings page shows an error.
    pub fn has_meetings_error(&self) -> bool {
        matches!(self.meetings_status, MeetingsStatus::Failed(_))
    }

    /// True while the login page waits for the browser.
    pub fn is_login_waiting(&self) -> bool {
        self.login_waiting
    }
}

/// Name shown for the signed-in account: the display name, or the email when the display name
/// is missing or blank.
fn account_label(me: &Me) -> String {
    match me.display_name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => me.email.clone(),
    }
}

/// Minute bucket used by quarter options after applying their lead.
///
/// # Errors
/// Returns [`TimeError::Overflow`] when adding the lead exceeds the date range.
fn options_bucket(now: &DateTime<Local>) -> Result<(NaiveDate, u32, u32, i32), TimeError> {
    let shifted = now
        .checked_add_signed(TimeDelta::seconds(schisaciaccole_core::LEAD_SECONDS))
        .ok_or(TimeError::Overflow)?;
    Ok((
        shifted.date_naive(),
        shifted.hour(),
        shifted.minute(),
        shifted.offset().local_minus_utc(),
    ))
}

/// Timing that changes a meeting row; in-progress rows have no start countdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MeetingTiming {
    in_progress: bool,
    starts_in_minutes: i64,
}

/// Extracts visible timing without allocations. Future starts round up to at least one minute;
/// in-progress starts use zero because their meta text contains no start countdown.
fn meeting_timing(meeting: &Meeting, now: &DateTime<FixedOffset>) -> MeetingTiming {
    let in_progress = is_in_progress(meeting, now);
    let seconds = meeting.start.signed_duration_since(*now).num_seconds();
    MeetingTiming {
        in_progress,
        starts_in_minutes: if in_progress {
            0
        } else {
            seconds.saturating_add(59).div_euclid(60).max(1)
        },
    }
}

/// True when `meeting` has started and not ended at `now`.
fn is_in_progress(meeting: &Meeting, now: &DateTime<FixedOffset>) -> bool {
    meeting.start <= *now && *now < meeting.end
}

/// Meetings worth showing at `now`: those not ended yet, the one in progress first and the rest
/// in start order.
///
/// Edge cases: with several meetings in progress they are ordered by start among themselves;
/// an empty input gives an empty list.
fn visible_meetings(meetings: &[Meeting], now: &DateTime<FixedOffset>) -> Vec<Meeting> {
    let mut shown = Vec::with_capacity(meetings.len());
    for meeting in meetings {
        if meeting.end > *now {
            shown.push(meeting.clone());
        }
    }
    shown.sort_by_key(|meeting| (!is_in_progress(meeting, now), meeting.start));
    shown
}

/// Longest value `minutes` can take for a turn started at `now_ms` in a meeting ending at
/// `end_ms`: it is lowered to [`max_turn_minutes`] and never goes below 1.
fn clamp_turn_minutes(minutes: u32, now_ms: i64, end_ms: i64) -> u32 {
    minutes.min(max_turn_minutes(now_ms, end_ms)).max(1)
}

/// True for the pages that show a countdown: the running one and the finished one.
fn shows_countdown(page: Page) -> bool {
    matches!(page, Page::TimerPage | Page::TimerFinished)
}

/// Decides how the window shape must change when the shown page moves from `in_timer_shape` to
/// one that does (`wants_timer`) or does not show a countdown.
fn window_step(in_timer_shape: bool, wants_timer: bool) -> WindowStep {
    match (in_timer_shape, wants_timer) {
        (false, true) => WindowStep::Enter,
        (true, false) => WindowStep::Leave,
        _ => WindowStep::Keep,
    }
}

/// Queues a resize of `window` to `size` on the event loop.
fn resize_later(window: &MainWindow, size: LogicalSize) {
    let weak = window.as_weak();
    if let Err(err) = slint::invoke_from_event_loop(move || {
        if let Some(window) = weak.upgrade() {
            window.window().set_size(size);
        }
    }) {
        warn!("resize_later: cannot queue the resize: {err}");
    }
}

/// Random non-negative number for the first caption of the finished page; 0 when the system
/// source of randomness fails.
fn random_seed() -> i32 {
    let mut bytes = [0u8; 2];
    if getrandom::fill(&mut bytes).is_err() {
        return 0;
    }
    i32::from(u16::from_le_bytes(bytes))
}

/// Random seed for the Daily speaking order; 0 when the system source of randomness fails (the
/// order is then the same every time, but still a valid permutation).
fn random_u64() -> u64 {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return 0;
    }
    u64::from_le_bytes(bytes)
}

/// What the Daily screen shows for a round at one instant.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DailyView {
    /// Full name of the speaker, or the finished text.
    name: String,
    /// Speaker name shortened for the compact layout.
    short_name: String,
    left_ms: i64,
    paused: bool,
    finished: bool,
    can_add: bool,
    can_remove: bool,
    /// One "Name ~mm:ss" per upcoming person, in speaking order.
    chips: Vec<String>,
    /// Compact line under the speaker bar: "3 persone ~ 03:08", "Ultimo turno" or empty.
    remaining: String,
}

/// Builds the [`DailyView`] of `round` at `now_ms`.
///
/// Edge cases: a finished round has the finished name, no chips, no remaining line and nothing
/// enabled. The estimate is rounded to the nearest second.
fn daily_view(round: &DailyRound, now_ms: i64) -> DailyView {
    let share = format_minutes_seconds(round.share_ms());
    let mut chips = Vec::with_capacity(round.upcoming().len());
    for name in round.upcoming() {
        chips.push(format!("{name} ~{share}"));
    }
    let remaining = match round.upcoming().len() {
        0 if round.is_finished() => String::new(),
        0 => "Ultimo turno".to_string(),
        1 => format!("1 persona ~ {share}"),
        count => format!("{count} persone ~ {share}"),
    };
    let (name, short_name) = match round.current() {
        Some(name) => (name.to_string(), abbreviate_name(name, 1)),
        None => (
            DAILY_FINISHED_NAME.to_string(),
            DAILY_FINISHED_NAME.to_string(),
        ),
    };
    DailyView {
        name,
        short_name,
        left_ms: round.current_left_ms(now_ms),
        paused: round.is_paused(),
        finished: round.is_finished(),
        can_add: round.can_add(now_ms),
        can_remove: round.can_remove(now_ms),
        chips,
        remaining,
    }
}

/// Formats milliseconds as `MM:SS` rounded to the nearest second; minutes can pass 59.
fn format_minutes_seconds(ms: i64) -> String {
    let total = rounded_seconds(ms);
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// Rounds nonnegative milliseconds to the nearest second, with half-seconds rounding up.
/// Negative values give zero; splitting quotient and remainder avoids overflow at `i64::MAX`.
fn rounded_seconds(ms: i64) -> i64 {
    let ms = ms.max(0);
    ms / 1000 + i64::from(ms % 1000 >= 500)
}

/// Builds the row of `meeting`: times in `tz` as `HH:MM–HH:MM`, the title, the meta line (see
/// [`meeting_meta`], `people` is the participant count) and the Daily switch: `daily_choice`
/// when the user set it, otherwise on for a title that looks like a daily. `daily_auto` tells
/// that the title looks like a daily.
fn meeting_row<Tz: TimeZone>(
    meeting: &Meeting,
    now: &DateTime<FixedOffset>,
    tz: &Tz,
    daily_choice: Option<bool>,
    people: usize,
) -> MeetingRow
where
    Tz::Offset: Display,
{
    let daily_auto = looks_daily(&meeting.title);
    MeetingRow {
        daily_on: daily_choice.unwrap_or(daily_auto),
        daily_auto,
        time_range: time_range(meeting, tz).into(),
        title: meeting.title.as_str().into(),
        meta: meeting_meta(meeting, now, people).into(),
        in_progress: is_in_progress(meeting, now),
        attendees_warning: participants_incomplete(meeting),
    }
}

/// Meta line of a meeting row: "In corso" or the time to the start, then the participant count.
///
/// `count` is the number of start names of the meeting (see [`AppState::start_names_for`]):
/// excluded and declined people are not counted and the attendees the calendar omitted are not
/// known. One participant is singular, any other count (zero included) is plural.
fn meeting_meta(meeting: &Meeting, now: &DateTime<FixedOffset>, count: usize) -> String {
    let people = if count == 1 {
        "1 partecipante".to_string()
    } else {
        format!("{count} partecipanti")
    };

    if is_in_progress(meeting, now) {
        return format!("In corso · {people}");
    }
    let seconds = meeting.start.signed_duration_since(*now).num_seconds();
    let minutes = seconds.saturating_add(59).div_euclid(60).max(1);
    format!("{} · {people}", starts_in_text(minutes))
}

/// Text for a start `minutes` away: "Tra 52 min", "Tra 1 h", "Tra 1 h 20 min".
///
/// Hours are used from 60 minutes on; a whole number of hours omits the minutes.
fn starts_in_text(minutes: i64) -> String {
    if minutes < 60 {
        return format!("Tra {minutes} min");
    }
    let hours = minutes / 60;
    let rest = minutes % 60;
    if rest == 0 {
        format!("Tra {hours} h")
    } else {
        format!("Tra {hours} h {rest} min")
    }
}

/// Keeps `selected` only while `options` still offers that end instant.
fn retain_selection<Tz: TimeZone>(
    selected: Option<DateTime<Tz>>,
    options: &[DateTime<Tz>],
) -> Option<DateTime<Tz>> {
    let selected = selected?;
    if options.contains(&selected) {
        Some(selected)
    } else {
        None
    }
}

/// Formats the start and end of `meeting` in `tz` as `HH:MM–HH:MM`.
fn time_range<Tz: TimeZone>(meeting: &Meeting, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let start = meeting.start.with_timezone(tz);
    let end = meeting.end.with_timezone(tz);
    format!("{}–{}", start.format("%H:%M"), end.format("%H:%M"))
}

/// Splits quarter options into their end times and the rows the UI shows.
///
/// Each row has the end time as `HH:MM` and the minutes left as a decimal
/// number. Order is preserved; an empty input gives two empty vectors.
fn split_options<Tz: TimeZone>(
    options: Vec<QuarterOption<Tz>>,
) -> (Vec<DateTime<Tz>>, Vec<TimeOption>)
where
    Tz::Offset: Display,
{
    let mut ends = Vec::with_capacity(options.len());
    let mut rows = Vec::with_capacity(options.len());

    for option in options {
        rows.push(TimeOption {
            time: option.end.format("%H:%M").to_string().into(),
            minutes: option.minutes_until.to_string().into(),
        });
        ends.push(option.end);
    }

    (ends, rows)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use chrono::{NaiveDate, Utc};
    use schisaciaccole_core::api::{Attendee, PreferencePerson, ResponseStatus};
    use schisaciaccole_core::participants;
    use slint::Model;

    #[derive(Default)]
    struct ModelChanges {
        rows: std::cell::RefCell<Vec<usize>>,
        resets: std::cell::Cell<usize>,
    }

    impl i_slint_core::model::ModelChangeListener for ModelChanges {
        fn row_changed(self: std::pin::Pin<&Self>, row: usize) {
            self.rows.borrow_mut().push(row);
        }

        fn row_added(self: std::pin::Pin<&Self>, _index: usize, _count: usize) {
            self.resets.set(self.resets.get() + 1);
        }

        fn row_removed(self: std::pin::Pin<&Self>, _index: usize, _count: usize) {
            self.resets.set(self.resets.get() + 1);
        }

        fn reset(self: std::pin::Pin<&Self>) {
            self.resets.set(self.resets.get() + 1);
        }
    }

    fn observe_model<T: Clone + 'static>(
        model: &VecModel<T>,
    ) -> std::pin::Pin<Box<i_slint_core::model::ModelChangeListenerContainer<ModelChanges>>> {
        let changes = Box::pin(i_slint_core::model::ModelChangeListenerContainer::new(
            ModelChanges::default(),
        ));
        model
            .model_tracker()
            .attach_peer(changes.as_ref().model_peer());
        changes
    }

    /// Meeting without attendees, resolution flags or preference.
    pub fn blank_meeting(
        event_id: &str,
        title: &str,
        start: DateTime<FixedOffset>,
        end: DateTime<FixedOffset>,
    ) -> Meeting {
        Meeting {
            event_id: event_id.to_string(),
            title: title.to_string(),
            start,
            end,
            attendees: Vec::new(),
            attendees_omitted: false,
            participant_resolution: Default::default(),
            recurring_event_id: None,
            preference: None,
        }
    }

    /// State on the manual page, as at startup without a backend.
    pub fn sample_state() -> AppState {
        AppState::new().unwrap()
    }

    fn me(display_name: Option<&str>) -> Me {
        Me {
            email: "ada@x.it".to_string(),
            display_name: display_name.map(str::to_string),
        }
    }

    fn utc(hour: u32, minute: u32) -> DateTime<Utc> {
        NaiveDate::from_ymd_opt(2026, 3, 10)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
            .and_utc()
    }

    #[test]
    fn split_formats_time_and_minutes() {
        let options = vec![QuarterOption {
            end: utc(9, 5),
            minutes_until: 8,
        }];

        let (_, rows) = split_options(options);

        assert_eq!(rows[0].time, "09:05");
        assert_eq!(rows[0].minutes, "8");
    }

    #[test]
    fn split_keeps_end_times_in_order() {
        let options = vec![
            QuarterOption {
                end: utc(9, 15),
                minutes_until: 8,
            },
            QuarterOption {
                end: utc(9, 30),
                minutes_until: 23,
            },
        ];

        let (ends, rows) = split_options(options);

        assert_eq!(ends, vec![utc(9, 15), utc(9, 30)]);
        assert_eq!(rows[1].time, "09:30");
        assert_eq!(rows[1].minutes, "23");
    }

    #[test]
    fn split_empty_gives_empty_vectors() {
        let (ends, rows) = split_options::<Utc>(Vec::new());

        assert!(ends.is_empty());
        assert!(rows.is_empty());
    }

    fn at(hour: u32, minute: u32) -> DateTime<FixedOffset> {
        utc(hour, minute).fixed_offset()
    }

    fn meeting(title: &str, start: DateTime<FixedOffset>, end: DateTime<FixedOffset>) -> Meeting {
        blank_meeting(title, title, start, end)
    }

    fn attendees(count: usize) -> Vec<Attendee> {
        let attendee = Attendee {
            email: "a@x.it".to_string(),
            name: "A".to_string(),
            is_self: false,
            optional: false,
            response: ResponseStatus::Accepted,
        };
        vec![attendee; count]
    }

    fn titles(meetings: &[Meeting]) -> Vec<&str> {
        meetings.iter().map(|m| m.title.as_str()).collect()
    }

    #[test]
    fn visible_puts_the_meeting_in_progress_first() {
        let meetings = vec![
            meeting("later", at(15, 0), at(16, 0)),
            meeting("now", at(9, 0), at(11, 0)),
            meeting("soon", at(12, 0), at(13, 0)),
        ];

        let shown = visible_meetings(&meetings, &at(10, 0));

        assert_eq!(titles(&shown), vec!["now", "soon", "later"]);
    }

    #[test]
    fn visible_drops_ended_meetings() {
        let meetings = vec![
            meeting("over", at(8, 0), at(9, 0)),
            meeting("ends-now", at(9, 0), at(10, 0)),
            meeting("next", at(11, 0), at(12, 0)),
        ];

        let shown = visible_meetings(&meetings, &at(10, 0));

        assert_eq!(titles(&shown), vec!["next"]);
    }

    #[test]
    fn visible_orders_overlapping_in_progress_by_start() {
        let meetings = vec![
            meeting("b", at(9, 30), at(11, 0)),
            meeting("a", at(9, 0), at(11, 0)),
        ];

        let shown = visible_meetings(&meetings, &at(10, 0));

        assert_eq!(titles(&shown), vec!["a", "b"]);
    }

    #[test]
    fn visible_of_nothing_is_empty() {
        assert!(visible_meetings(&[], &at(10, 0)).is_empty());
    }

    #[test]
    fn row_formats_times_in_the_given_zone() {
        let plus_two = FixedOffset::east_opt(2 * 3600).unwrap();
        let meeting = meeting("Daily", at(7, 5), at(7, 20));

        let row = meeting_row(&meeting, &at(6, 0), &plus_two, None, 0);

        assert_eq!(row.time_range, "09:05–09:20");
        assert_eq!(row.title, "Daily");
    }

    #[test]
    fn row_marks_the_meeting_in_progress() {
        let meeting = meeting("Daily", at(9, 0), at(10, 0));

        assert!(meeting_row(&meeting, &at(9, 0), &Utc, None, 0).in_progress);
        assert!(!meeting_row(&meeting, &at(8, 59), &Utc, None, 0).in_progress);
        assert!(!meeting_row(&meeting, &at(10, 0), &Utc, None, 0).in_progress);
    }

    /// Meta line counting the Calendar participants of `meeting`.
    fn meta(meeting: &Meeting, now: DateTime<FixedOffset>) -> String {
        meeting_meta(meeting, &now, participants(meeting).len())
    }

    #[test]
    fn meta_of_a_running_meeting_says_in_corso() {
        let mut meeting = meeting("Review", at(9, 0), at(10, 0));
        meeting.attendees = attendees(3);

        assert_eq!(meta(&meeting, at(9, 30)), "In corso · 3 partecipanti");
    }

    #[test]
    fn meta_of_a_future_meeting_counts_minutes() {
        let mut meeting = meeting("Retro", at(9, 52), at(10, 30));
        meeting.attendees = attendees(7);

        assert_eq!(meta(&meeting, at(9, 0)), "Tra 52 min · 7 partecipanti");
    }

    #[test]
    fn meta_rounds_a_partial_minute_up() {
        let meeting = meeting("Retro", at(9, 0), at(10, 0));
        let now = at(8, 57) + chrono::Duration::seconds(30);

        assert!(meta(&meeting, now).starts_with("Tra 3 min"));
    }

    #[test]
    fn meta_switches_to_hours_from_sixty_minutes() {
        let meeting = meeting("Retro", at(10, 20), at(11, 0));

        assert!(meta(&meeting, at(9, 0)).starts_with("Tra 1 h 20 min · "));
        assert!(meta(&meeting, at(9, 20)).starts_with("Tra 1 h · "));
    }

    #[test]
    fn meta_uses_the_singular_for_one_participant() {
        let mut meeting = meeting("1:1", at(9, 0), at(10, 0));
        meeting.attendees = attendees(1);

        assert_eq!(meta(&meeting, at(9, 10)), "In corso · 1 partecipante");
    }

    #[test]
    fn meta_uses_the_plural_for_no_participants() {
        let meeting = meeting("Solo", at(9, 0), at(10, 0));

        assert!(meta(&meeting, at(8, 59)).ends_with("0 partecipanti"));
    }

    #[test]
    fn meta_does_not_count_declined_attendees() {
        let mut meeting = meeting("Review", at(9, 0), at(10, 0));
        meeting.attendees = attendees(2);
        meeting.attendees[0].response = ResponseStatus::Declined;

        assert!(meta(&meeting, at(9, 10)).ends_with("1 partecipante"));
    }

    fn state_with_meetings() -> AppState {
        let now = Local::now().fixed_offset();
        let hour = chrono::Duration::hours(1);
        let mut state = sample_state();
        state.on_signed_in(&me(None));
        state.on_meetings_loaded(vec![
            meeting("later", now + hour, now + hour * 2),
            meeting("now", now - hour, now + hour),
        ]);
        state
    }

    #[test]
    fn loaded_meetings_fill_the_rows_in_order() {
        let state = state_with_meetings();

        assert_eq!(titles(&state.shown), vec!["now", "later"]);
        assert_eq!(state.meetings_model.row_count(), 2);
        assert_eq!(state.meetings_status, MeetingsStatus::Ready);
    }

    #[test]
    fn selecting_a_meeting_counts_down_to_its_end() {
        let mut state = state_with_meetings();
        let end = state.shown[0].end;

        let sound = state.select_meeting(0);

        assert_eq!(sound, TickSound::None);
        assert_eq!(state.page, Page::TimerPage);
        assert_eq!(state.target, Some(end.with_timezone(&Local)));
        assert!(state.timer_ms > 0);
    }

    #[test]
    fn a_future_meeting_can_be_started() {
        let mut state = state_with_meetings();
        assert!(!is_in_progress(
            &state.shown[1],
            &Local::now().fixed_offset()
        ));
        let end = state.shown[1].end;

        let sound = state.select_meeting(1);

        assert_eq!(sound, TickSound::None);
        assert_eq!(state.page, Page::TimerPage);
        assert_eq!(state.target, Some(end.with_timezone(&Local)));
    }

    #[test]
    fn selecting_a_slot_does_not_start_the_timer() {
        let mut state = sample_state();

        state.select_slot(2);

        assert_eq!(state.page, Page::ManualPage);
        assert_eq!(state.target, None);
        assert_eq!(state.selected, Some(state.options[2]));
        assert_eq!(state.selected_index(), 2);
    }

    #[test]
    fn selecting_another_slot_replaces_the_pick() {
        let mut state = sample_state();
        state.select_slot(2);

        state.select_slot(5);

        assert_eq!(state.selected_index(), 5);
    }

    #[test]
    fn selecting_an_invalid_slot_keeps_the_pick() {
        let mut state = sample_state();
        state.select_slot(1);

        state.select_slot(-1);
        state.select_slot(99);

        assert_eq!(state.selected_index(), 1);
    }

    #[test]
    fn starting_without_a_pick_does_nothing() {
        let mut state = sample_state();

        let sound = state.start_selected();

        assert_eq!(sound, TickSound::None);
        assert_eq!(state.page, Page::ManualPage);
        assert_eq!(state.target, None);
    }

    #[test]
    fn starting_uses_the_picked_end() {
        let mut state = sample_state();
        state.select_slot(3);
        let end = state.options[3];

        let sound = state.start_selected();

        assert_eq!(sound, TickSound::None);
        assert_eq!(state.page, Page::TimerPage);
        assert_eq!(state.target, Some(end));
        assert!(state.timer_ms > 0);
        assert_eq!(state.selected, None);
    }

    #[test]
    fn starting_a_pick_that_has_passed_drops_it() {
        let mut state = sample_state();
        state.selected = Some(Local::now() - chrono::Duration::minutes(1));

        let sound = state.start_selected();

        assert_eq!(sound, TickSound::None);
        assert_eq!(state.page, Page::ManualPage);
        assert_eq!(state.target, None);
        assert_eq!(state.selected, None);
    }

    #[test]
    fn refresh_keeps_a_pick_that_is_still_offered() {
        let mut state = sample_state();
        state.select_slot(4);
        let end = state.options[4];

        state.refresh_options();

        assert_eq!(state.selected, Some(end));
        assert_eq!(state.selected_index(), 4);
    }

    #[test]
    fn refresh_clears_a_pick_that_is_no_longer_offered() {
        let mut state = sample_state();
        state.selected = Some(Local::now() - chrono::Duration::minutes(30));

        state.refresh_options();

        assert_eq!(state.selected, None);
        assert_eq!(state.selected_index(), -1);
    }

    #[test]
    fn same_minute_refresh_preserves_models_and_clears_an_unoffered_pick() {
        let now = utc(9, 7).with_timezone(&Local);
        let mut state = sample_state();
        state.meetings = vec![meeting("Planning", at(9, 0), at(10, 0))];
        state.rebuild_meeting_rows_at(&now);
        state.refresh_options_at(&now);
        state.selected = Some(now - TimeDelta::minutes(30));
        let options = observe_model(state.options_model.as_ref());
        let meetings = observe_model(state.meetings_model.as_ref());
        let shown = state.shown.as_ptr();

        state.refresh_options_at(&(now + TimeDelta::seconds(3)));

        assert_eq!(state.selected, None);
        assert_eq!(state.shown.as_ptr(), shown);
        assert_eq!(options.resets.get(), 0);
        assert!(options.rows.borrow().is_empty());
        assert_eq!(meetings.resets.get(), 0);
        assert!(meetings.rows.borrow().is_empty());
    }

    #[test]
    fn option_refresh_advances_at_the_lead_threshold_without_resetting_rows() {
        let now = utc(9, 14).with_timezone(&Local);
        let mut state = sample_state();
        state.refresh_options_at(&(now + TimeDelta::seconds(54)));
        state.select_slot(0);
        let previous = state.options[0];
        let options = observe_model(state.options_model.as_ref());

        state.refresh_options_at(&(now + TimeDelta::seconds(55)));

        assert_eq!(state.options[0], previous + TimeDelta::minutes(15));
        assert_eq!(state.selected, None);
        assert_eq!(options.resets.get(), 0);
        assert_eq!(
            *options.rows.borrow(),
            (0..DEFAULT_OPTION_COUNT).collect::<Vec<_>>()
        );
    }

    #[test]
    fn meeting_refresh_changes_only_timing_rows_until_a_meeting_ends() {
        let now = utc(9, 0).with_timezone(&Local);
        let mut state = sample_state();
        state.meetings = vec![
            meeting("Running", at(8, 0), at(10, 0)),
            meeting("Future", at(9, 2), at(11, 0)),
        ];
        state.rebuild_meeting_rows_at(&now);
        let changes = observe_model(state.meetings_model.as_ref());
        let shown = state.shown.as_ptr();

        state.refresh_meeting_rows(&(now + TimeDelta::minutes(1)));
        state.refresh_meeting_rows(&(now + TimeDelta::minutes(2)));

        assert_eq!(state.shown.as_ptr(), shown);
        assert_eq!(changes.resets.get(), 0);
        assert_eq!(*changes.rows.borrow(), vec![1, 1]);
        assert!(row(&state, 1).in_progress);
        assert_eq!(state.shown_counts, vec![0, 0]);

        state.refresh_meeting_rows(&(now + TimeDelta::hours(1)));

        assert_eq!(changes.resets.get(), 1);
        assert_eq!(state.shown.len(), 1);
        assert_eq!(state.shown[0].event_id, "Future");
        assert_eq!(state.shown_counts, vec![0]);
    }

    #[test]
    fn countdown_display_key_preserves_digit_and_color_boundaries() {
        for warn_ms in [30_000, 60_000, 150_000] {
            assert_eq!(countdown_display_key(-1, warn_ms), (0, true, true));
            assert_eq!(countdown_display_key(0, warn_ms), (0, true, true));
            assert_eq!(countdown_display_key(1, warn_ms), (1, false, true));
            assert_eq!(countdown_display_key(1000, warn_ms), (1, false, true));
            assert_eq!(countdown_display_key(1001, warn_ms), (2, false, true));
            assert_eq!(
                countdown_display_key(warn_ms - 1, warn_ms),
                (warn_ms / 1000, false, true)
            );
            assert_eq!(
                countdown_display_key(warn_ms, warn_ms),
                (warn_ms / 1000, false, false)
            );
        }
        assert_eq!(
            countdown_display_key(i64::MAX, 60_000),
            (i64::MAX / 1000 + 1, false, false)
        );
    }

    #[test]
    fn retain_selection_follows_the_offered_options() {
        let options = vec![utc(9, 15), utc(9, 30)];

        assert_eq!(
            retain_selection(Some(utc(9, 30)), &options),
            Some(utc(9, 30))
        );
        assert_eq!(retain_selection(Some(utc(9, 0)), &options), None);
        assert_eq!(retain_selection(None, &options), None);
    }

    #[test]
    fn selecting_an_out_of_range_meeting_changes_nothing() {
        let mut state = state_with_meetings();

        let past_the_end = state.select_meeting(2);
        let negative = state.select_meeting(-1);

        assert_eq!(past_the_end, TickSound::None);
        assert_eq!(negative, TickSound::None);

        assert_eq!(state.page, Page::MeetingsPage);
        assert_eq!(state.target, None);
    }

    #[test]
    fn stop_returns_to_meetings_when_signed_in() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(0);

        state.stop(StopType::UserStopped);

        assert_eq!(state.page, Page::MeetingsPage);
        assert_eq!(state.meetings_status, MeetingsStatus::Ready);
        assert_eq!(state.shown.len(), 2);
    }

    #[test]
    fn entering_meetings_without_data_shows_loading() {
        let mut state = sample_state();
        state.on_signed_in(&me(None));
        state.page = Page::ManualPage;

        state.show_meetings_page();

        assert_eq!(state.meetings_status, MeetingsStatus::Loading);
    }

    #[test]
    fn entering_meetings_with_data_keeps_the_list() {
        let mut state = state_with_meetings();
        state.page = Page::ManualPage;

        state.show_meetings_page();

        assert_eq!(state.page, Page::MeetingsPage);
        assert_eq!(state.meetings_status, MeetingsStatus::Ready);
        assert_eq!(state.meetings_model.row_count(), 2);
    }

    #[test]
    fn failed_refresh_keeps_the_list() {
        let mut state = state_with_meetings();

        state.on_meetings_failed("errore");

        assert_eq!(state.meetings_model.row_count(), 2);
        assert_eq!(state.meetings_status, MeetingsStatus::Failed("errore"));
    }

    #[test]
    fn successful_refresh_clears_the_error() {
        let mut state = state_with_meetings();
        state.on_meetings_failed("errore");

        state.on_meetings_loaded(Vec::new());

        assert_eq!(state.meetings_status, MeetingsStatus::Ready);
    }

    #[test]
    fn signing_in_again_forgets_the_old_meetings() {
        let mut state = state_with_meetings();
        state.on_logged_out();

        state.on_signed_in(&me(None));

        assert_eq!(state.meetings_status, MeetingsStatus::Loading);
        assert_eq!(state.meetings_model.row_count(), 0);
    }

    #[test]
    fn stopping_a_manual_timer_returns_to_the_manual_page_even_when_signed_in() {
        let mut state = state_with_meetings();
        state.select_slot(1);
        let _ = state.start_selected();

        state.stop(StopType::UserStopped);

        assert_eq!(state.page, Page::ManualPage);
        assert_eq!(state.origin, None);
    }

    #[test]
    fn stopping_a_meeting_timer_returns_to_the_meetings_page() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(1);

        state.stop(StopType::UserStopped);

        assert_eq!(state.page, Page::MeetingsPage);
        assert_eq!(state.origin, None);
    }

    #[test]
    fn finishing_keeps_the_origin_until_leaving_the_finished_page() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(0);

        state.stop(StopType::TimerFinished);

        assert_eq!(state.page, Page::TimerFinished);
        assert_eq!(state.origin, Some(TimerOrigin::Meeting));
        assert_eq!(state.target, None);
        assert!(state.finish_seed >= 0);
    }

    #[test]
    fn leaving_the_finished_page_after_a_manual_timer_goes_to_the_manual_page() {
        let mut state = state_with_meetings();
        state.select_slot(0);
        let _ = state.start_selected();
        state.stop(StopType::TimerFinished);

        state.show_home();

        assert_eq!(state.page, Page::ManualPage);
        assert_eq!(state.origin, None);
    }

    #[test]
    fn leaving_the_finished_page_after_a_meeting_timer_goes_to_the_meetings_page() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(0);
        state.stop(StopType::TimerFinished);

        state.show_home();

        assert_eq!(state.page, Page::MeetingsPage);
        assert_eq!(state.origin, None);
    }

    #[test]
    fn a_meeting_timer_without_account_goes_to_the_manual_page() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(0);
        state.account = None;

        state.stop(StopType::UserStopped);

        assert_eq!(state.page, Page::ManualPage);
    }

    #[test]
    fn session_lost_forgets_the_origin() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(0);

        state.on_session_lost("");

        assert_eq!(state.origin, None);
    }

    #[test]
    fn only_countdown_pages_use_the_timer_window() {
        assert!(shows_countdown(Page::TimerPage));
        assert!(shows_countdown(Page::TimerFinished));
        assert!(!shows_countdown(Page::ManualPage));
        assert!(!shows_countdown(Page::MeetingsPage));
        assert!(!shows_countdown(Page::LoginPage));
        assert!(!shows_countdown(Page::LoadingPage));
    }

    #[test]
    fn window_shape_changes_only_when_crossing_into_or_out_of_the_countdown() {
        assert_eq!(window_step(false, true), WindowStep::Enter);
        assert_eq!(window_step(true, false), WindowStep::Leave);
        assert_eq!(window_step(true, true), WindowStep::Keep);
        assert_eq!(window_step(false, false), WindowStep::Keep);
    }

    #[test]
    fn random_seed_is_never_negative() {
        assert!(random_seed() >= 0);
    }

    fn person(name: &str) -> Attendee {
        Attendee {
            email: format!("{}@x.it", name.to_lowercase()),
            name: name.to_string(),
            is_self: false,
            optional: false,
            response: ResponseStatus::Accepted,
        }
    }

    /// State whose meeting timer runs for a meeting of Zoe, Ann and Bob that ends in 10 minutes.
    fn state_with_turns() -> AppState {
        let now = Local::now().fixed_offset();
        let mut state = sample_state();
        state.on_signed_in(&me(None));
        let mut talk = meeting(
            "Planning",
            now - chrono::Duration::minutes(1),
            now + chrono::Duration::minutes(10),
        );
        talk.attendees = vec![person("Zoe"), person("Ann"), person("Bob")];
        state.on_meetings_loaded(vec![talk]);
        let _ = state.select_meeting(0);
        state
    }

    fn ends_in(state: &mut AppState, minutes: i64, seconds: i64) {
        state.target = Some(
            Local::now() + chrono::Duration::minutes(minutes) + chrono::Duration::seconds(seconds),
        );
    }

    #[test]
    fn turns_are_not_available_for_a_manual_timer() {
        let mut state = sample_state();
        state.select_slot(1);
        let _ = state.start_selected();

        assert!(!state.turns_available());
        state.show_turns();
        assert_eq!(state.turn_view, TurnView::Plain);
    }

    #[test]
    fn turns_are_not_available_without_participants() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(0);

        assert!(!state.turns_available());
        state.show_turns();
        assert_eq!(state.turn_view, TurnView::Plain);
    }

    #[test]
    fn turns_are_available_for_a_meeting_with_participants() {
        let state = state_with_turns();

        assert!(state.turns_available());
        assert_eq!(state.turn_names, vec!["Ann", "Bob", "Zoe"]);
        assert_eq!(state.turn_names_model.row_count(), 3);
    }

    #[test]
    fn a_new_meeting_timer_starts_plain_with_defaults() {
        let mut state = state_with_turns();
        state.show_turns();
        state.select_turner(2);
        state.adjust_turn_minutes(2);
        state.start_turn();
        state.stop(StopType::UserStopped);

        let _ = state.select_meeting(0);

        assert_eq!(state.turn_view, TurnView::Plain);
        assert_eq!(state.turn_selected, 0);
        assert_eq!(state.turn_minutes, DEFAULT_TURN_MINUTES);
        assert!(state.turn.is_none());
    }

    #[test]
    fn showing_the_settings_keeps_the_defaults_and_hiding_goes_back_to_plain() {
        let mut state = state_with_turns();

        state.show_turns();

        assert_eq!(state.turn_view, TurnView::Settings);
        assert_eq!(state.turn_selected, 0);
        assert_eq!(state.turn_minutes, 5);

        state.hide_turns();

        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.target.is_some());
    }

    #[test]
    fn the_chosen_participant_is_remembered_across_hiding() {
        let mut state = state_with_turns();
        state.show_turns();
        state.select_turner(2);

        state.hide_turns();
        state.show_turns();

        assert_eq!(state.turn_selected, 2);
    }

    #[test]
    fn choosing_an_invalid_participant_is_ignored() {
        let mut state = state_with_turns();
        state.show_turns();
        state.select_turner(1);

        state.select_turner(-1);
        state.select_turner(3);

        assert_eq!(state.turn_selected, 1);
    }

    #[test]
    fn minutes_stay_between_one_and_the_time_left() {
        let mut state = state_with_turns();
        ends_in(&mut state, 7, 30);
        state.show_turns();

        state.adjust_turn_minutes(10);
        assert_eq!(state.turn_minutes, 7);

        state.adjust_turn_minutes(-10);
        assert_eq!(state.turn_minutes, 1);
    }

    #[test]
    fn showing_the_settings_lowers_the_default_to_the_time_left() {
        let mut state = state_with_turns();
        ends_in(&mut state, 3, 30);

        state.show_turns();

        assert_eq!(state.turn_minutes, 3);
    }

    #[test]
    fn minutes_follow_the_meeting_running_out() {
        let mut state = state_with_turns();
        state.show_turns();
        let now = Local::now().timestamp_millis();

        let sound = state.tick_turns(now, now + 2 * MINUTE_MS + 10_000);

        assert_eq!(sound, TickSound::None);
        assert_eq!(state.turn_minutes, 2);
    }

    #[test]
    fn minutes_cannot_change_outside_the_settings() {
        let mut state = state_with_turns();

        state.adjust_turn_minutes(1);

        assert_eq!(state.turn_minutes, 5);
    }

    #[test]
    fn starting_a_turn_uses_the_chosen_participant_and_minutes() {
        let mut state = state_with_turns();
        state.show_turns();
        state.select_turner(1);
        state.adjust_turn_minutes(-2);

        state.start_turn();

        assert_eq!(state.turn_view, TurnView::Running);
        let turn = state.turn.as_ref().unwrap();
        assert_eq!(turn.name(), "Bob");
        let end_ms = state.target.unwrap().timestamp_millis();
        let left = turn.left_ms(Local::now().timestamp_millis(), end_ms);
        assert!(left > 2 * MINUTE_MS + 50_000 && left <= 3 * MINUTE_MS);
    }

    #[test]
    fn a_turn_cannot_start_from_the_plain_view() {
        let mut state = state_with_turns();

        state.start_turn();

        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.turn.is_none());
    }

    #[test]
    fn turn_time_moves_a_minute_at_a_time_within_bounds() {
        let mut state = state_with_turns();
        state.show_turns();
        state.adjust_turn_minutes(-4);
        state.start_turn();
        let end_ms = state.target.unwrap().timestamp_millis();

        state.adjust_turn_time(-1);
        let now_ms = Local::now().timestamp_millis();
        assert!(state.turn.as_ref().unwrap().left_ms(now_ms, end_ms) < 1_000);

        state.adjust_turn_time(60);
        let now_ms = Local::now().timestamp_millis();
        let left = state.turn.as_ref().unwrap().left_ms(now_ms, end_ms);
        assert!(left <= end_ms - now_ms);
        assert!(!state.turn.as_ref().unwrap().can_add(end_ms));
    }

    #[test]
    fn the_beep_plays_once_and_again_after_adding_time() {
        let mut state = state_with_turns();
        state.show_turns();
        state.adjust_turn_minutes(-4);
        state.start_turn();
        let now = Local::now().timestamp_millis();
        let end_ms = state.target.unwrap().timestamp_millis();

        assert_eq!(state.tick_turns(now + 30_000, end_ms), TickSound::None);
        assert_eq!(state.tick_turns(now + 61_000, end_ms), TickSound::TurnEnd);
        assert_eq!(state.tick_turns(now + 62_000, end_ms), TickSound::None);

        state.adjust_turn_time(1);

        assert_eq!(state.tick_turns(now + 63_000, end_ms), TickSound::None);
        assert_eq!(state.tick_turns(now + 121_000, end_ms), TickSound::TurnEnd);
    }

    #[test]
    fn no_beep_when_the_meeting_is_over() {
        let mut state = state_with_turns();
        state.show_turns();
        state.start_turn();
        let end_ms = state.target.unwrap().timestamp_millis();

        assert_eq!(state.tick_turns(end_ms, end_ms), TickSound::None);
    }

    #[test]
    fn ending_a_turn_returns_to_the_settings() {
        let mut state = state_with_turns();
        state.show_turns();
        state.select_turner(2);
        state.start_turn();

        state.end_turn();

        assert_eq!(state.turn_view, TurnView::Settings);
        assert!(state.turn.is_none());
        assert_eq!(state.turn_selected, 2);
    }

    #[test]
    fn stopping_resets_the_turns() {
        let mut state = state_with_turns();
        state.show_turns();
        state.start_turn();

        state.stop(StopType::UserStopped);

        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.turn.is_none());
        assert!(state.turn_names.is_empty());
        assert!(!state.turns_available());
    }

    #[test]
    fn the_meeting_ending_resets_the_turns() {
        let mut state = state_with_turns();
        state.show_turns();
        state.start_turn();

        state.stop(StopType::TimerFinished);

        assert_eq!(state.page, Page::TimerFinished);
        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.turn.is_none());
    }

    /// State with one meeting of `names` that ends in 10 minutes, listed on the meetings page.
    fn state_with_one_meeting(title: &str, names: &[&str]) -> AppState {
        let now = Local::now().fixed_offset();
        let mut state = sample_state();
        state.on_signed_in(&me(None));
        let mut talk = meeting(
            title,
            now - chrono::Duration::minutes(1),
            now + chrono::Duration::minutes(10),
        );
        talk.attendees = names.iter().map(|name| person(name)).collect();
        state.on_meetings_loaded(vec![talk]);
        state
    }

    fn row(state: &AppState, index: usize) -> MeetingRow {
        state.meetings_model.row_data(index).unwrap()
    }

    fn daily_state() -> AppState {
        let mut state = state_with_one_meeting("Daily PMO", &["Zoe", "Ann", "Bob"]);
        let _ = state.select_meeting(0);
        state
    }

    fn round_of(names: &[&str]) -> DailyRound {
        let order = names.iter().map(|name| name.to_string()).collect();
        DailyRound::new(order, 600_000, 0)
    }

    #[test]
    fn the_switch_starts_on_for_a_daily_title_only() {
        let daily = state_with_one_meeting("Daily PMO", &["Ann"]);
        let other = state_with_one_meeting("Retro", &["Ann"]);

        assert!(row(&daily, 0).daily_on);
        assert!(row(&daily, 0).daily_auto);
        assert!(!row(&other, 0).daily_on);
        assert!(!row(&other, 0).daily_auto);
    }

    #[test]
    fn the_auto_badge_condition_survives_switching_off() {
        let mut state = state_with_one_meeting("Daily PMO", &["Ann"]);

        state.set_daily(0, false);

        assert!(!row(&state, 0).daily_on);
        assert!(row(&state, 0).daily_auto);
    }

    #[test]
    fn the_user_choice_survives_a_refresh_of_the_list() {
        let mut state = state_with_one_meeting("Retro", &["Ann"]);
        state.set_daily(0, true);
        let listed = state.meetings.clone();

        state.on_meetings_loaded(listed);

        assert!(row(&state, 0).daily_on);
    }

    #[test]
    fn the_choice_is_dropped_when_the_event_is_no_longer_listed() {
        let mut state = state_with_one_meeting("Retro", &["Ann"]);
        state.set_daily(0, true);

        state.on_meetings_loaded(Vec::new());

        assert!(state.daily_choices.is_empty());
    }

    #[test]
    fn setting_the_switch_of_an_invalid_row_is_ignored() {
        let mut state = state_with_one_meeting("Retro", &["Ann"]);

        state.set_daily(-1, true);
        state.set_daily(5, true);

        assert!(state.daily_choices.is_empty());
    }

    #[test]
    fn starting_with_the_switch_on_opens_the_daily_screen() {
        let state = daily_state();

        assert_eq!(state.turn_view, TurnView::Daily);
        assert_eq!(state.page, Page::TimerPage);
        assert!(state.daily.is_some());
    }

    #[test]
    fn starting_with_the_switch_on_but_nobody_to_hear_is_a_plain_timer() {
        let mut state = state_with_one_meeting("Daily PMO", &[]);

        let _ = state.select_meeting(0);

        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.daily.is_none());
    }

    #[test]
    fn starting_with_the_switch_off_is_a_plain_timer() {
        let mut state = state_with_one_meeting("Daily PMO", &["Ann", "Bob"]);
        state.set_daily(0, false);

        let _ = state.select_meeting(0);

        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.daily.is_none());
        assert!(state.turns_available());
    }

    #[test]
    fn the_switch_on_makes_a_non_daily_title_start_the_daily() {
        let mut state = state_with_one_meeting("Retro", &["Ann", "Bob"]);
        state.set_daily(0, true);

        let _ = state.select_meeting(0);

        assert_eq!(state.turn_view, TurnView::Daily);
    }

    #[test]
    fn the_speaking_order_is_a_permutation_of_the_participants() {
        let state = daily_state();
        let round = state.daily.as_ref().unwrap();

        let mut order = vec![round.current().unwrap().to_string()];
        order.extend(round.upcoming().iter().cloned());
        order.sort();

        assert_eq!(order, vec!["Ann", "Bob", "Zoe"]);
    }

    #[test]
    fn pause_and_resume_reach_the_round() {
        let mut state = daily_state();

        state.toggle_daily_pause();
        assert!(state.daily.as_ref().unwrap().is_paused());

        state.toggle_daily_pause();
        assert!(!state.daily.as_ref().unwrap().is_paused());
    }

    #[test]
    fn passing_the_word_moves_to_the_next_speaker() {
        let mut state = daily_state();
        let first = state.daily.as_ref().unwrap().current().unwrap().to_string();

        state.next_daily_speaker();

        let round = state.daily.as_ref().unwrap();
        assert_ne!(round.current().unwrap(), first);
        assert_eq!(round.upcoming().len(), 1);
    }

    #[test]
    fn adjusting_the_time_changes_the_speaker_time() {
        let mut state = daily_state();
        let now = Local::now().timestamp_millis();
        let before = state.daily.as_ref().unwrap().current_left_ms(now);

        state.adjust_daily_time(-1);

        let now = Local::now().timestamp_millis();
        let after = state.daily.as_ref().unwrap().current_left_ms(now);
        assert!(after < before);
    }

    #[test]
    fn the_beep_plays_on_the_automatic_hand_over() {
        let mut state = daily_state();
        let now = Local::now().timestamp_millis();
        let end_ms = state.target.unwrap().timestamp_millis();
        let first = state.daily.as_ref().unwrap().current().unwrap().to_string();

        let sound = state.tick_turns(now + 4 * MINUTE_MS, end_ms);

        assert_eq!(sound, TickSound::TurnEnd);
        assert_ne!(state.daily.as_ref().unwrap().current().unwrap(), first);
    }

    #[test]
    fn no_beep_while_the_speaker_still_has_time() {
        let mut state = daily_state();
        let now = Local::now().timestamp_millis();
        let end_ms = state.target.unwrap().timestamp_millis();

        assert_eq!(state.tick_turns(now + 1_000, end_ms), TickSound::None);
    }

    #[test]
    fn the_view_of_a_running_round_lists_the_upcoming_people() {
        let round = round_of(&["Andrea Zanella", "Giulia Ferri", "Luca Rossi"]);

        let view = daily_view(&round, 0);

        assert_eq!(view.name, "Andrea Zanella");
        assert_eq!(view.chips, vec!["Giulia Ferri ~03:20", "Luca Rossi ~03:20"]);
        assert!(!view.finished);
        assert!(!view.paused);
        assert!(view.can_remove);
    }

    #[test]
    fn the_compact_name_is_abbreviated_and_the_full_one_is_kept() {
        let round = round_of(&["Andrea Zanella Rossi"]);

        let view = daily_view(&round, 0);

        assert_eq!(view.name, "Andrea Zanella Rossi");
        assert_eq!(view.short_name, "Andrea Z. R.");
    }

    #[test]
    fn the_remaining_line_counts_people() {
        let three = daily_view(&round_of(&["a", "b", "c", "d"]), 0);
        let one = daily_view(&round_of(&["a", "b"]), 0);

        assert_eq!(three.remaining, "3 persone ~ 02:30");
        assert_eq!(one.remaining, "1 persona ~ 05:00");
    }

    #[test]
    fn the_last_speaker_sees_ultimo_turno() {
        let view = daily_view(&round_of(&["a"]), 0);

        assert_eq!(view.remaining, "Ultimo turno");
        assert!(view.chips.is_empty());
    }

    #[test]
    fn when_everybody_spoke_the_screen_says_so_and_disables_the_controls() {
        let mut round = round_of(&["a"]);
        round.next(0);

        let view = daily_view(&round, 0);

        assert_eq!(view.name, "Tutti hanno parlato");
        assert_eq!(view.short_name, "Tutti hanno parlato");
        assert!(view.finished);
        assert_eq!(view.left_ms, 0);
        assert!(!view.can_add);
        assert!(!view.can_remove);
        assert_eq!(view.remaining, "");
        assert!(view.chips.is_empty());
    }

    #[test]
    fn a_paused_round_is_reported_paused() {
        let mut round = round_of(&["a", "b"]);
        round.toggle_pause(0);

        assert!(daily_view(&round, 1_000).paused);
    }

    #[test]
    fn estimates_are_formatted_as_minutes_and_seconds() {
        assert_eq!(format_minutes_seconds(0), "00:00");
        assert_eq!(format_minutes_seconds(188_400), "03:08");
        assert_eq!(format_minutes_seconds(3_660_000), "61:00");
        assert_eq!(format_minutes_seconds(-5), "00:00");
    }

    #[test]
    fn stopping_clears_the_daily_state() {
        let mut state = daily_state();

        state.stop(StopType::UserStopped);

        assert!(state.daily.is_none());
        assert_eq!(state.turn_view, TurnView::Plain);
        assert_eq!(state.page, Page::MeetingsPage);
    }

    #[test]
    fn the_meeting_ending_clears_the_daily_state() {
        let mut state = daily_state();

        state.stop(StopType::TimerFinished);

        assert!(state.daily.is_none());
        assert_eq!(state.turn_view, TurnView::Plain);
        assert_eq!(state.page, Page::TimerFinished);
    }

    #[test]
    fn turns_cannot_be_opened_from_the_daily_screen() {
        let mut state = daily_state();

        state.show_turns();

        assert_eq!(state.turn_view, TurnView::Daily);
    }

    #[test]
    fn stop_returns_to_selection_when_not_signed_in() {
        let mut state = sample_state();
        state.target = Some(Local::now());

        state.stop(StopType::UserStopped);

        assert_eq!(state.page, Page::ManualPage);
    }

    #[test]
    fn leaving_the_finished_page_goes_home() {
        let mut signed_in = state_with_meetings();
        signed_in.page = Page::TimerFinished;
        signed_in.show_home();
        assert_eq!(signed_in.page, Page::MeetingsPage);

        let mut local = sample_state();
        local.page = Page::TimerFinished;
        local.show_home();
        assert_eq!(local.page, Page::ManualPage);
    }

    #[test]
    fn meetings_failure_is_kept_for_the_page() {
        let mut state = state_with_meetings();

        state.on_meetings_failed("errore");

        assert_eq!(state.meetings_status, MeetingsStatus::Failed("errore"));
    }

    #[test]
    fn session_lost_stops_the_timer_and_shows_login() {
        let mut state = state_with_meetings();
        let _ = state.select_meeting(0);

        state.on_session_lost("msg");

        assert_eq!(state.page, Page::LoginPage);
        assert_eq!(state.target, None);
        assert_eq!(state.login_status, "msg");
        assert!(!state.is_signed_in());
    }

    #[test]
    fn label_prefers_the_display_name() {
        assert_eq!(account_label(&me(Some("Ada Lovelace"))), "Ada Lovelace");
    }

    #[test]
    fn label_falls_back_to_the_email() {
        assert_eq!(account_label(&me(None)), "ada@x.it");
        assert_eq!(account_label(&me(Some("  "))), "ada@x.it");
    }

    #[test]
    fn loading_shows_the_loading_page() {
        let mut state = sample_state();
        state.show_loading();
        assert_eq!(state.page, Page::LoadingPage);
    }

    #[test]
    fn signed_in_shows_meetings_with_account() {
        let mut state = sample_state();
        state.on_login_required("");
        state.on_login_started();

        state.on_signed_in(&me(Some("Ada")));

        assert_eq!(state.page, Page::MeetingsPage);
        assert_eq!(state.account.as_deref(), Some("Ada"));
        assert!(!state.login_waiting);
        assert_eq!(state.login_status, "");
        assert_eq!(state.notice, "");
    }

    #[test]
    fn login_required_shows_login_page_with_status() {
        let mut state = sample_state();
        state.on_signed_in(&me(None));

        state.on_login_required("msg");

        assert_eq!(state.page, Page::LoginPage);
        assert_eq!(state.account, None);
        assert_eq!(state.login_status, "msg");
    }

    #[test]
    fn local_mode_shows_selection_with_notice() {
        let mut state = sample_state();
        state.show_loading();

        state.on_local_mode(OFFLINE_NOTICE);

        assert_eq!(state.page, Page::ManualPage);
        assert_eq!(state.account, None);
        assert_eq!(state.notice, OFFLINE_NOTICE);
    }

    #[test]
    fn login_started_waits_for_the_browser() {
        let mut state = sample_state();
        state.on_login_required("");

        state.on_login_started();

        assert!(state.login_waiting);
        assert_eq!(state.login_status, LOGIN_WAITING_STATUS);
        assert_eq!(state.page, Page::LoginPage);
    }

    #[test]
    fn login_failed_stops_waiting_and_shows_message() {
        let mut state = sample_state();
        state.on_login_required("");
        state.on_login_started();

        state.on_login_failed("errore");

        assert!(!state.login_waiting);
        assert_eq!(state.login_status, "errore");
        assert_eq!(state.page, Page::LoginPage);
    }

    #[test]
    fn login_cancelled_clears_the_status() {
        let mut state = sample_state();
        state.on_login_required("");
        state.on_login_started();

        state.on_login_cancelled();

        assert!(!state.login_waiting);
        assert_eq!(state.login_status, "");
    }

    #[test]
    fn logout_started_hides_the_account() {
        let mut state = sample_state();
        state.on_signed_in(&me(None));

        state.on_logout_started();

        assert_eq!(state.account, None);
        assert_eq!(state.notice, LOGOUT_NOTICE);
        assert_eq!(state.page, Page::ManualPage);
    }

    #[test]
    fn logged_out_stops_the_timer_and_shows_login() {
        let mut state = sample_state();
        state.on_signed_in(&me(None));
        state.target = Some(Local::now());
        state.timer_ms = 1000;
        state.on_logout_started();

        state.on_logged_out();

        assert_eq!(state.page, Page::LoginPage);
        assert_eq!(state.target, None);
        assert_eq!(state.timer_ms, 0);
        assert_eq!(state.account, None);
        assert_eq!(state.notice, "");
        assert_eq!(state.login_status, "");
    }
    /// A meeting in progress that ends in 10 minutes, with the given attendee names.
    fn talk(title: &str, names: &[&str]) -> Meeting {
        let now = Local::now().fixed_offset();
        let mut talk = meeting(
            title,
            now - chrono::Duration::minutes(1),
            now + chrono::Duration::minutes(10),
        );
        talk.attendees = names.iter().map(|name| person(name)).collect();
        talk
    }

    fn state_with(meetings: Vec<Meeting>) -> AppState {
        let mut state = sample_state();
        state.on_signed_in(&me(None));
        state.on_meetings_loaded(meetings);
        state
    }

    fn preference(id: &str, title: &str, people: Vec<PreferencePerson>) -> MeetingPreference {
        MeetingPreference {
            id: id.to_string(),
            meeting_title: title.to_string(),
            people,
        }
    }

    fn rename(name: &str, label: &str) -> PreferencePerson {
        PreferencePerson {
            kind: PersonKind::Attendee,
            email: Some(format!("{}@x.it", name.to_lowercase())),
            label: label.to_string(),
        }
    }

    fn manual_person(label: &str) -> PreferencePerson {
        PreferencePerson {
            kind: PersonKind::Manual,
            email: None,
            label: label.to_string(),
        }
    }

    /// State with one meeting "Planning" of Ann and Bob, editor not open.
    fn planning_state() -> AppState {
        state_with(vec![talk("Planning", &["Ann", "Bob"])])
    }

    /// State with the editor open on "Planning" of Ann and Bob.
    fn editing_meeting() -> AppState {
        let mut state = planning_state();
        state.open_editor(0);
        state
    }

    fn draft_labels(state: &AppState, event_id: &str) -> Vec<String> {
        let draft = state.drafts.get(event_id).unwrap();
        draft.rows().iter().map(|row| row.label.clone()).collect()
    }

    fn notice(state: &AppState) -> &'static str {
        state.editor.as_ref().unwrap().notice
    }

    #[test]
    fn editor_opens_without_starting_countdown() {
        let mut state = planning_state();

        state.open_editor(0);

        assert_eq!(state.page, Page::EditorPage);
        assert!(state.target.is_none());
        assert!(!state.editor.as_ref().unwrap().busy);
    }

    #[test]
    fn invalid_editor_row_keeps_meetings_page() {
        let mut state = planning_state();

        state.open_editor(-1);
        state.open_editor(99);

        assert_eq!(state.page, Page::MeetingsPage);
        assert!(state.editor.is_none());
        assert!(state.drafts.is_empty());
    }

    #[test]
    fn open_editor_builds_rows_from_calendar_preference_and_manual_people_locally() {
        let mut planning = talk("Planning", &["Ann", "Bob"]);
        planning.preference = Some(preference(
            "p1",
            "Planning",
            vec![rename("Bob", "Roberto"), manual_person("Marco")],
        ));
        let mut state = state_with(vec![planning]);

        state.open_editor(0);

        assert_eq!(
            draft_labels(&state, "Planning"),
            vec!["Ann", "Roberto", "Marco"]
        );
        assert!(
            state.drafts["Planning"]
                .rows()
                .iter()
                .all(|row| row.included)
        );
        assert!(!state.editor.as_ref().unwrap().busy);
        assert_eq!(state.editor.as_ref().unwrap().notice, "");
    }

    #[test]
    fn editor_edits_update_the_draft_and_the_rows() {
        let mut state = editing_meeting();

        state.editor_set_label(0, "Anna");
        state.editor_add_row();
        state.editor_set_label(2, "Marco");

        assert_eq!(
            draft_labels(&state, "Planning"),
            vec!["Anna", "Bob", "Marco"]
        );
    }

    #[test]
    fn editor_updates_only_its_meeting_row_when_the_usable_count_changes() {
        let mut state = state_with(vec![
            talk("Planning", &["Ann", "Bob"]),
            talk("Review", &["Carl"]),
        ]);
        state.open_editor(0);
        let changes = observe_model(state.meetings_model.as_ref());
        let other = row(&state, 1);
        let shown = state.shown.as_ptr();

        state.editor_set_label(0, "Anna");
        state.editor_add_row();
        state.editor_set_label(2, "   ");

        assert!(changes.rows.borrow().is_empty());
        assert_eq!(changes.resets.get(), 0);
        assert_eq!(state.shown_counts, vec![2, 1]);

        state.editor_set_label(2, "Marco");
        assert_eq!(state.shown_counts, vec![3, 1]);
        state.editor_set_included(0, false);
        assert_eq!(state.shown_counts, vec![2, 1]);
        assert_eq!(*changes.rows.borrow(), vec![0, 0]);
        assert_eq!(changes.resets.get(), 0);
        assert_eq!(state.shown.as_ptr(), shown);
        assert_eq!(row(&state, 1), other);
        assert!(row(&state, 0).meta.ends_with("2 partecipanti"));
    }

    #[test]
    fn draft_is_kept_after_back_and_reused_on_reopen() {
        let mut state = editing_meeting();
        state.editor_set_label(0, "Anna");
        state.editor_set_included(1, false);

        state.close_editor();
        state.open_editor(0);

        assert_eq!(state.page, Page::EditorPage);
        assert_eq!(draft_labels(&state, "Planning"), vec!["Anna", "Bob"]);
        assert!(!state.drafts["Planning"].rows()[1].included);
    }

    #[test]
    fn list_start_uses_the_draft_names() {
        let mut state = editing_meeting();
        state.editor_set_label(0, "Anna");
        state.editor_set_included(1, false);
        state.close_editor();

        let _ = state.select_meeting(0);

        assert_eq!(state.turn_names, vec!["Anna"]);
        assert!(state.drafts.contains_key("Planning"));
    }

    #[test]
    fn list_start_without_a_draft_uses_calendar_and_preference() {
        let mut planning = talk("Planning", &["Ann", "Bob"]);
        planning.preference = Some(preference(
            "p1",
            "Planning",
            vec![rename("Bob", "Roberto"), manual_person("Marco")],
        ));
        let mut state = state_with(vec![planning]);

        let _ = state.select_meeting(0);

        assert_eq!(state.turn_names, vec!["Ann", "Roberto", "Marco"]);
        assert!(state.drafts.is_empty());
    }

    #[test]
    fn editor_start_is_a_daily_when_the_switch_is_on() {
        let mut state = editing_meeting();
        state.close_editor();
        state.set_daily(0, true);
        state.open_editor(0);
        state.editor_set_included(0, false);
        let target = state.editor.as_ref().unwrap().editor.meeting().end;

        assert_eq!(state.start_from_editor(), TickSound::None);

        assert_eq!(state.page, Page::TimerPage);
        assert_eq!(state.target, Some(target.with_timezone(&Local)));
        assert_eq!(state.turn_view, TurnView::Daily);
        assert_eq!(state.turn_names, vec!["Bob"]);
        assert!(state.editor.is_none());
        assert!(state.drafts.contains_key("Planning"));
    }

    #[test]
    fn editor_start_is_a_plain_countdown_when_the_switch_is_off() {
        let mut state = editing_meeting();
        state.editor_add_row();
        state.editor_set_label(2, " C ");
        state.editor_set_included(0, false);

        assert_eq!(state.start_from_editor(), TickSound::None);

        assert_eq!(state.page, Page::TimerPage);
        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.daily.is_none());
        assert_eq!(state.turn_names, vec!["Bob", "C"]);
        assert!(state.turns_available());
    }

    #[test]
    fn editor_start_with_the_switch_on_but_nobody_active_is_plain() {
        let mut state = state_with(vec![talk("Daily PMO", &["Ann"])]);
        state.open_editor(0);
        state.editor_set_included(0, false);

        let _ = state.start_from_editor();

        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.daily.is_none());
    }

    #[test]
    fn manual_row_can_be_excluded_and_is_not_a_start_name() {
        let mut state = editing_meeting();
        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        state.editor_set_included(2, false);

        assert!(!state.drafts["Planning"].rows()[2].included);
        let _ = state.start_from_editor();

        assert_eq!(state.turn_names, vec!["Ann", "Bob"]);
    }

    #[test]
    fn editor_start_rejects_expired_meeting() {
        let mut state = editing_meeting();
        let mut expired = state.editor.as_ref().unwrap().editor.meeting().clone();
        expired.end = Local::now().fixed_offset() - chrono::Duration::seconds(1);
        state
            .editor
            .as_mut()
            .unwrap()
            .editor
            .replace_meeting(expired);

        assert_eq!(state.start_from_editor(), TickSound::None);

        assert!(state.target.is_none());
        assert_eq!(state.page, Page::EditorPage);
        assert_eq!(notice(&state), MEETING_OVER_NOTICE);
    }

    #[test]
    fn editor_without_participants_starts_without_turns() {
        let mut state = state_with_meetings();
        state.open_editor(0);

        let _ = state.start_from_editor();

        assert!(state.target.is_some());
        assert_eq!(state.turn_view, TurnView::Plain);
        assert!(state.turn_names.is_empty());
        assert!(!state.turns_available());
    }

    #[test]
    fn editor_started_countdown_opens_the_turn_settings_with_the_editor_names() {
        let mut state = editing_meeting();
        state.editor_set_included(0, false);
        let _ = state.start_from_editor();

        state.show_turns();

        assert_eq!(state.turn_view, TurnView::Settings);
        assert_eq!(state.turn_names, vec!["Bob"]);
    }

    #[test]
    fn editor_stop_returns_to_meetings() {
        let mut state = editing_meeting();
        let _ = state.start_from_editor();

        state.stop(StopType::UserStopped);

        assert!(state.turn_names.is_empty());
        assert_eq!(state.page, Page::MeetingsPage);
    }

    #[test]
    fn editor_meeting_finish_keeps_return_origin() {
        let mut state = editing_meeting();
        let _ = state.start_from_editor();
        state.target = Some(Local::now() - chrono::Duration::milliseconds(1));

        assert_eq!(state.tick(), TickSound::MeetingEnd);

        assert_eq!(state.page, Page::TimerFinished);
        state.show_home();
        assert_eq!(state.page, Page::MeetingsPage);
    }

    #[test]
    fn reset_rebuilds_the_rows_from_calendar_and_preference() {
        let mut planning = talk("Planning", &["Ann", "Bob"]);
        planning.preference = Some(preference(
            "p1",
            "Planning",
            vec![rename("Bob", "Roberto"), manual_person("Marco")],
        ));
        let mut state = state_with(vec![planning]);
        state.open_editor(0);
        state.editor_set_included(0, false);
        state.editor_set_label(1, "X");
        state.editor_add_row();

        state.editor_reset_participants();

        assert_eq!(
            draft_labels(&state, "Planning"),
            vec!["Ann", "Roberto", "Marco"]
        );
        assert!(
            state.drafts["Planning"]
                .rows()
                .iter()
                .all(|row| row.included)
        );
    }

    #[test]
    fn calendar_omission_warns_in_the_meeting_row() {
        let mut talk = meeting("Review", at(9, 0), at(10, 0));
        talk.attendees_omitted = true;

        let row = meeting_row(&talk, &at(9, 30), &Utc, None, 0);

        assert!(row.attendees_warning);
    }

    #[test]
    fn incomplete_group_warns_without_calendar_omission() {
        let mut talk = meeting("Review", at(9, 0), at(10, 0));
        talk.participant_resolution.incomplete = true;

        let row = meeting_row(&talk, &at(9, 30), &Utc, None, 0);

        assert!(row.attendees_warning);
    }

    #[test]
    fn needs_action_members_have_a_neutral_participant_count() {
        let mut talk = meeting("Review", at(9, 0), at(10, 0));
        talk.attendees = attendees(2);
        for attendee in &mut talk.attendees {
            attendee.response = ResponseStatus::NeedsAction;
        }

        assert_eq!(meta(&talk, at(9, 30)), "In corso · 2 partecipanti");
    }

    #[test]
    fn meeting_meta_counts_the_given_people() {
        let talk = meeting("Review", at(9, 0), at(10, 0));

        assert_eq!(
            meeting_meta(&talk, &at(9, 30), 4),
            "In corso · 4 partecipanti"
        );
    }

    #[test]
    fn meeting_row_counts_start_names_of_the_draft() {
        let mut state = state_with(vec![talk("Planning", &["Ann", "Bob", "Carl"])]);
        assert!(row(&state, 0).meta.ends_with("3 partecipanti"));
        state.open_editor(0);
        state.editor_set_included(0, false);
        state.editor_add_row();
        state.editor_set_label(3, "Marco");
        state.editor_add_row();
        state.close_editor();

        assert!(row(&state, 0).meta.ends_with("3 partecipanti"));
        state.open_editor(0);
        state.editor_set_included(1, false);

        assert!(row(&state, 0).meta.ends_with("2 partecipanti"));
    }

    #[test]
    fn meeting_row_counts_saved_manual_people_without_a_draft() {
        let mut planning = talk("Planning", &["Ann"]);
        planning.preference = Some(preference("p1", "Planning", vec![manual_person("Marco")]));

        let state = state_with(vec![planning]);

        assert!(row(&state, 0).meta.ends_with("2 partecipanti"));
    }

    #[test]
    fn reload_merges_a_new_participant_into_the_draft_and_drops_a_removed_one() {
        let mut state = editing_meeting();
        state.editor_set_included(0, false);
        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        state.close_editor();

        state.on_meetings_loaded(vec![talk("Planning", &["Ann", "Dario"])]);

        assert_eq!(
            draft_labels(&state, "Planning"),
            vec!["Ann", "Dario", "Marco"]
        );
        let included: Vec<bool> = state.drafts["Planning"]
            .rows()
            .iter()
            .map(|row| row.included)
            .collect();
        assert_eq!(included, vec![false, true, true]);
    }

    #[test]
    fn reload_with_a_complete_draft_and_an_incomplete_list_keeps_the_draft() {
        let mut state = editing_meeting();
        state.editor_set_included(0, false);
        state.close_editor();
        let mut fresh = talk("Planning", &["Group"]);
        fresh.participant_resolution.incomplete = true;

        state.on_meetings_loaded(vec![fresh]);

        assert_eq!(draft_labels(&state, "Planning"), vec!["Ann", "Bob"]);
        assert!(!state.drafts["Planning"].rows()[0].included);
        assert!(state.drafts["Planning"].is_complete());
    }

    #[test]
    fn reload_with_an_incomplete_draft_and_a_complete_list_merges() {
        let mut incomplete = talk("Planning", &["Group"]);
        incomplete.participant_resolution.incomplete = true;
        let mut state = state_with(vec![incomplete]);
        state.open_editor(0);
        state.close_editor();
        assert!(!state.drafts["Planning"].is_complete());

        state.on_meetings_loaded(vec![talk("Planning", &["Ann", "Bob"])]);

        assert_eq!(draft_labels(&state, "Planning"), vec!["Ann", "Bob"]);
        assert!(state.drafts["Planning"].is_complete());
    }

    #[test]
    fn reload_replaces_the_snapshot_of_the_open_editor_and_its_rows() {
        let mut state = editing_meeting();
        let mut fresh = talk("Planning", &["Ann", "Bob", "Carl"]);
        fresh.participant_resolution.incomplete = true;
        fresh.participant_resolution.reauthorization_required = true;
        fresh.preference = Some(preference("p9", "Planning", vec![manual_person("Marco")]));
        let mut complete = fresh.clone();
        complete.participant_resolution = Default::default();

        state.on_meetings_loaded(vec![complete]);

        let open = state.editor.as_ref().unwrap();
        assert_eq!(open.editor.meeting().attendees.len(), 3);
        assert_eq!(open.editor.meeting().preference.as_ref().unwrap().id, "p9");
        assert_eq!(draft_labels(&state, "Planning"), vec!["Ann", "Bob", "Carl"]);
        assert_eq!(state.page, Page::EditorPage);
    }

    #[test]
    fn reload_incomplete_snapshot_shows_the_warning_state() {
        let mut state = editing_meeting();
        let mut fresh = talk("Planning", &["Ann", "Bob"]);
        fresh.participant_resolution.incomplete = true;
        fresh.participant_resolution.reauthorization_required = true;

        state.on_meetings_loaded(vec![fresh]);

        let open = state.editor.as_ref().unwrap();
        assert!(participants_incomplete(open.editor.meeting()));
        assert!(state.groups_reconnect_required());
        assert!(row(&state, 0).attendees_warning);
        assert_eq!(state.page, Page::EditorPage);
        assert!(!state.login_waiting);
    }

    #[test]
    fn draft_of_the_open_editor_survives_its_event_leaving_the_list() {
        let mut state = editing_meeting();
        state.editor_set_label(0, "Anna");

        state.on_meetings_loaded(Vec::new());

        assert_eq!(draft_labels(&state, "Planning"), vec!["Anna", "Bob"]);
        assert!(state.editor.is_some());
    }

    #[test]
    fn draft_of_a_closed_editor_is_dropped_when_its_event_leaves_the_list() {
        let mut state = editing_meeting();
        state.close_editor();

        state.on_meetings_loaded(Vec::new());

        assert!(state.drafts.is_empty());
    }

    #[test]
    fn logout_and_lost_session_clear_the_drafts() {
        let mut state = editing_meeting();
        state.close_editor();
        state.on_session_lost("");
        assert!(state.drafts.is_empty());

        let mut state = editing_meeting();
        state.on_logout_started();
        assert!(state.drafts.is_empty());
    }

    #[test]
    fn save_sends_the_renames_and_manual_people_and_marks_the_editor_busy() {
        let mut state = editing_meeting();
        state.editor_set_label(1, "Roberto");
        state.editor_set_included(0, false);
        state.editor_add_row();
        state.editor_set_label(2, "Marco");

        let action = state.start_preference_save().unwrap();

        let PreferenceAction::Save(save) = action else {
            panic!("expected a save");
        };
        assert_eq!(save.event_id, "Planning");
        assert_eq!(save.request.meeting_title, "Planning");
        assert_eq!(
            save.request.people,
            vec![rename("Bob", "Roberto"), manual_person("Marco")]
        );
        assert!(state.editor.as_ref().unwrap().busy);
        assert_eq!(notice(&state), PREFERENCE_SAVING_NOTICE);
        assert!(state.start_preference_save().is_none());
    }

    #[test]
    fn save_with_nothing_to_keep_and_a_preference_starts_a_delete() {
        let mut planning = talk("Planning", &["Ann", "Bob"]);
        planning.preference = Some(preference("p1", "Planning", vec![manual_person("Marco")]));
        let mut state = state_with(vec![planning]);
        state.open_editor(0);
        state.editor_remove_row(2);

        let action = state.start_preference_save().unwrap();

        assert_eq!(
            action,
            PreferenceAction::Delete(PreferenceDelete {
                event_id: "Planning".to_string(),
                preference_id: "p1".to_string(),
            })
        );
        assert!(state.editor.as_ref().unwrap().busy);
        assert_eq!(notice(&state), PREFERENCE_DELETING_NOTICE);
    }

    #[test]
    fn save_with_nothing_to_keep_and_no_preference_sends_nothing() {
        let mut state = editing_meeting();

        assert!(state.start_preference_save().is_none());

        assert_eq!(notice(&state), NOTHING_TO_SAVE_NOTICE);
        assert!(!state.editor.as_ref().unwrap().busy);
    }

    #[test]
    fn successful_save_updates_meetings_with_the_same_title_and_keeps_the_draft() {
        let mut other = talk("  planning ", &["Ann"]);
        other.event_id = "other".to_string();
        let mut unrelated = talk("Retro", &["Ann"]);
        unrelated.event_id = "retro".to_string();
        let mut state = state_with(vec![talk("Planning", &["Ann", "Bob"]), other, unrelated]);
        let index = state
            .shown
            .iter()
            .position(|meeting| meeting.event_id == "Planning")
            .unwrap();
        state.open_editor(i32::try_from(index).unwrap());
        state.editor_set_included(0, false);
        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        let _ = state.start_preference_save().unwrap();
        let saved = preference("p1", "Planning", vec![manual_person("Marco")]);

        state.on_preference_saved("Planning", Ok(saved.clone()));

        assert_eq!(notice(&state), PREFERENCE_SAVED_NOTICE);
        assert!(!state.editor.as_ref().unwrap().busy);
        for meeting in &state.meetings {
            let expected = if meeting.event_id == "retro" {
                None
            } else {
                Some(saved.clone())
            };
            assert_eq!(meeting.preference, expected, "{}", meeting.event_id);
        }
        assert_eq!(
            state.editor.as_ref().unwrap().editor.meeting().preference,
            Some(saved)
        );
        assert_eq!(
            draft_labels(&state, "Planning"),
            vec!["Ann", "Bob", "Marco"]
        );
        assert!(!state.drafts["Planning"].rows()[0].included);
        assert!(!state.drafts.contains_key("other"));
    }

    #[test]
    fn save_result_is_dropped_when_not_busy_or_editor_closed() {
        let mut state = editing_meeting();
        let saved = preference("p1", "Planning", vec![manual_person("Marco")]);

        state.on_preference_saved("Planning", Ok(saved.clone()));
        assert!(state.meetings[0].preference.is_none());

        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        let _ = state.start_preference_save().unwrap();
        state.close_editor();
        state.on_preference_saved("Planning", Ok(saved));

        assert!(state.meetings[0].preference.is_none());
        assert!(state.editor.is_none());
        assert_eq!(state.page, Page::MeetingsPage);
    }

    #[test]
    fn duplicate_save_result_is_ignored() {
        let mut state = editing_meeting();
        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        let _ = state.start_preference_save().unwrap();

        state.on_preference_saved("Planning", Ok(preference("p1", "Planning", Vec::new())));
        state.on_preference_saved("Planning", Err(BackendError::NotLoggedIn));

        assert!(state.is_signed_in());
        assert_eq!(notice(&state), PREFERENCE_SAVED_NOTICE);
    }

    #[test]
    fn invalid_save_shows_the_invalid_notice_and_keeps_the_rows() {
        let mut state = editing_meeting();
        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        let _ = state.start_preference_save().unwrap();

        state.on_preference_saved(
            "Planning",
            Err(BackendError::Server {
                status: 400,
                code: error_codes::INVALID_REQUEST.to_string(),
                message: String::new(),
            }),
        );

        assert_eq!(notice(&state), PREFERENCE_INVALID_NOTICE);
        assert!(!state.editor.as_ref().unwrap().busy);
        assert_eq!(
            draft_labels(&state, "Planning"),
            vec!["Ann", "Bob", "Marco"]
        );
    }

    #[test]
    fn failed_save_shows_the_failure_notice() {
        let mut state = editing_meeting();
        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        let _ = state.start_preference_save().unwrap();

        state.on_preference_saved("Planning", Err(BackendError::Unreachable));

        assert_eq!(notice(&state), PREFERENCE_SAVE_FAILED_NOTICE);
    }

    #[test]
    fn save_with_a_lost_session_shows_the_login_page() {
        let mut state = editing_meeting();
        state.editor_add_row();
        state.editor_set_label(2, "Marco");
        let _ = state.start_preference_save().unwrap();

        state.on_preference_saved("Planning", Err(BackendError::ReauthRequired));

        assert_eq!(state.page, Page::LoginPage);
        assert_eq!(state.login_status, REAUTH_MESSAGE);
        assert!(state.editor.is_none());
        assert!(state.drafts.is_empty());
    }

    /// State with the editor open on "Planning" (Ann, Bob) with a saved preference "p1".
    fn editing_with_preference() -> AppState {
        let mut planning = talk("Planning", &["Ann", "Bob"]);
        planning.preference = Some(preference(
            "p1",
            "Planning",
            vec![rename("Bob", "Roberto"), manual_person("Marco")],
        ));
        let mut state = state_with(vec![planning]);
        state.open_editor(0);
        state
    }

    #[test]
    fn delete_is_only_offered_with_a_preference() {
        let mut state = editing_meeting();

        assert!(state.start_preference_delete().is_none());
        assert!(!state.editor.as_ref().unwrap().busy);
    }

    #[test]
    fn delete_resets_the_rows_to_the_calendar_participants() {
        let mut state = editing_with_preference();
        state.editor_set_included(0, false);
        let delete = state.start_preference_delete().unwrap();
        assert_eq!(delete.preference_id, "p1");

        state.on_preference_deleted(&delete.event_id, Ok(()));

        assert_eq!(notice(&state), PREFERENCE_DELETED_NOTICE);
        assert_eq!(draft_labels(&state, "Planning"), vec!["Ann", "Bob"]);
        assert!(
            state.drafts["Planning"]
                .rows()
                .iter()
                .all(|row| row.included)
        );
        assert!(state.meetings[0].preference.is_none());
        assert!(
            state
                .editor
                .as_ref()
                .unwrap()
                .editor
                .meeting()
                .preference
                .is_none()
        );
    }

    #[test]
    fn delete_not_found_is_a_success() {
        let mut state = editing_with_preference();
        let delete = state.start_preference_delete().unwrap();

        state.on_preference_deleted(
            &delete.event_id,
            Err(BackendError::Server {
                status: 404,
                code: error_codes::NOT_FOUND.to_string(),
                message: String::new(),
            }),
        );

        assert_eq!(notice(&state), PREFERENCE_DELETED_NOTICE);
        assert!(state.meetings[0].preference.is_none());
    }

    #[test]
    fn failed_delete_keeps_the_preference() {
        let mut state = editing_with_preference();
        let delete = state.start_preference_delete().unwrap();

        state.on_preference_deleted(&delete.event_id, Err(BackendError::Unreachable));

        assert_eq!(notice(&state), PREFERENCE_DELETE_FAILED_NOTICE);
        assert!(state.meetings[0].preference.is_some());
        assert!(!state.editor.as_ref().unwrap().busy);
    }

    #[test]
    fn invalid_delete_shows_the_deletion_failure() {
        let mut state = editing_with_preference();
        let delete = state.start_preference_delete().unwrap();

        state.on_preference_deleted(
            &delete.event_id,
            Err(BackendError::Server {
                status: 400,
                code: error_codes::INVALID_REQUEST.to_string(),
                message: String::new(),
            }),
        );

        assert_eq!(notice(&state), PREFERENCE_DELETE_FAILED_NOTICE);
    }

    #[test]
    fn delete_result_after_closing_the_editor_is_dropped() {
        let mut state = editing_with_preference();
        let delete = state.start_preference_delete().unwrap();
        state.close_editor();

        state.on_preference_deleted(&delete.event_id, Ok(()));

        assert!(state.meetings[0].preference.is_some());
    }

    #[test]
    fn missing_group_grant_does_not_start_login_on_refresh() {
        let mut state = state_with_one_meeting("Review", &["Group"]);
        let mut meetings = state.meetings.clone();
        for meeting in &mut meetings {
            meeting.participant_resolution.incomplete = true;
            meeting.participant_resolution.reauthorization_required = true;
        }

        state.on_meetings_loaded(meetings.clone());
        state.on_meetings_loaded(meetings);

        assert!(state.groups_reconnect_required());
        assert!(!state.login_waiting);
        assert_eq!(state.page, Page::MeetingsPage);
        let _ = state.select_meeting(0);
        assert_eq!(state.page, Page::TimerPage);
    }

    #[test]
    fn reconnect_failure_preserves_calendar_meetings() {
        let mut state = state_with_one_meeting("Review", &["Group"]);
        let account = state.account.clone();
        state.on_login_started();

        state.on_login_failed("Accesso non riuscito");

        assert_eq!(state.page, Page::MeetingsPage);
        assert_eq!(state.account, account);
        assert_eq!(state.shown.len(), 1);
        assert!(!state.login_waiting);
        assert_eq!(state.login_status, "Accesso non riuscito");
    }

    #[test]
    fn reconnect_cancel_keeps_editor_and_start_usable() {
        let mut state = editing_meeting();
        state.on_login_started();

        state.on_login_cancelled();

        assert_eq!(state.page, Page::EditorPage);
        assert!(state.is_signed_in());
        assert!(!state.login_waiting);
        let _ = state.start_from_editor();
        assert_eq!(state.page, Page::TimerPage);
    }
}
