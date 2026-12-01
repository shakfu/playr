//! The interface's state, shared by every frontend.
//!
//! [`Model`] holds what an interface shows and edits, apart from how it is
//! drawn: the session, the view and each view's cursor, search results, the
//! list playing, the prompt or question open, the message showing, the
//! sampler's state, and a snapshot of the player taken once a frame. It
//! implements [`Frontend`], so [`dispatch`] does every action on it the same
//! way in every frontend. A frontend keeps only its drawing state, such as
//! scroll offsets, and turns its own input into calls here.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use playr_core::audio::eq::Band;
use playr_core::audio::{Cmd, Mode, Player, State, Status};
use playr_core::columns::{Column, Measures};
use playr_core::db::query::{Mark, Playlist};
use playr_core::db::Track;
use playr_core::event::{Event, EventSink, JobId};
use playr_core::notice::{Notice, Outcome, Refusal, Task};
use playr_core::samples::{Cut, Plan};
use playr_core::session::Session;
use playr_core::settings::Persist;
use rusqlite::Connection;

use crate::action::{Action, Keymap, Zoom};
use crate::command::{self, CommandLine, History};
use crate::config::{Config, Program};
use crate::dispatch::{self, Confirm, Frontend, Picks, Presentation, Prompt};
use crate::media::Media;
use crate::message::{self, Message};
use crate::mix::{Mix, Strip};
use crate::persist;
use crate::sampler::{Before, DetailRead, Kept, Sampler, Selected, Wave, DETAIL_MARGIN};
use crate::View;

/// How long a message stays showing.
pub const MESSAGE_FOR: Duration = Duration::from_secs(4);

/// Messages [`Model::log`] keeps, the oldest dropped first.
pub const LOG_LEN: usize = 500;

/// How long the meter keeps showing a peak after it passes.
pub const PEAK_HOLD: Duration = Duration::from_millis(1500);

/// How long a remembered value must hold still before it is stored.
pub const SAVE_AFTER: Duration = Duration::from_millis(500);

/// What typed input is being collected, or what is open over the view.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Input {
    #[default]
    None,
    Search(String),
    SavePlaylist(String),
    /// A new name for the playlist `from`, being typed.
    RenamePlaylist {
        from: Playlist,
        name: String,
    },
    /// Waiting for an answer before an action that cannot be undone.
    Confirm(Confirm),
    /// Asking what to do with the draft an earlier session left, which
    /// holds this many tracks. See [`Model::answer_draft`].
    Draft(usize),
    /// The key list is open.
    Help,
    /// The command list is open.
    CommandHelp,
    /// The list of the library's directories is open, read as it was opened.
    Roots(Vec<PathBuf>),
    /// What analysis measured about one track is open.
    Info(TrackInfo),
    /// The messages since start are open; [`Model::log`] holds them.
    Messages,
    /// A `:` command being typed.
    Command(CommandLine),
}

/// What the save prompt saves under the name typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Saving {
    /// The selection, or the queue in its view.
    #[default]
    List,
    /// The draft an earlier session left.
    Draft,
    /// The search shown.
    Search,
}

/// An answer to [`Input::Draft`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftAnswer {
    Overwrite,
    Append,
    /// Ask for a name to keep the old draft under.
    Save,
}

impl DraftAnswer {
    /// The answer `key` gives: `o`, `a` or `s`, the first letter of each.
    pub fn of_key(key: crate::action::Key) -> Option<DraftAnswer> {
        [
            ("o", DraftAnswer::Overwrite),
            ("a", DraftAnswer::Append),
            ("s", DraftAnswer::Save),
        ]
        .into_iter()
        .find(|(name, _)| crate::action::Key::parse(name) == Ok(key))
        .map(|(_, answer)| answer)
    }
}

/// The row under each list's cursor, if the list has rows and one is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursors {
    pub library: Option<usize>,
    pub loops: Option<usize>,
    pub selection: Option<usize>,
    pub playlists: Option<usize>,
    pub queue: Option<usize>,
}

/// What the interface shows about playback, sampled once per frame.
///
/// What `:info` shows: a track named, and label and value rows under it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackInfo {
    pub title: String,
    pub rows: Vec<(String, String)>,
}

/// Taken once and shared by everything drawn: reading the player separately
/// for each part can mix three different instants into a single frame, showing
/// a track title from before a change next to a position from after it.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub status: Status,
    pub position: Duration,
    /// The master fader's position, 0 to 1.
    pub volume: f32,
    /// Momentary loudness in LUFS; `None` for silence.
    pub loudness: Option<f32>,
    /// The highest recent sample peak in dBFS, held for [`PEAK_HOLD`].
    pub peak: Option<f32>,
    /// The mixer's meters: the player's, the tape's and the decks' peaks
    /// after their own faders, the master's as measured, then the headphone
    /// cue's after its fader, in dBFS, each held for [`PEAK_HOLD`].
    pub meters: [Option<f32>; 5],
    /// Each DJ deck's peak before its channel fader, A then B, in dBFS,
    /// held for [`PEAK_HOLD`].
    pub deck_meters: [Option<f32>; 2],
    /// Marks in the playing track, as times into it, earliest first.
    pub marks: Vec<Duration>,
    /// Each mark's label, by the marks' order.
    pub labels: Vec<Option<String>>,
    /// Loops saved in the playing track, by slot from 1, in source frames.
    pub loops: playr_core::session::Loops,
    /// The tone control's gains in dB, by band.
    pub eq: [f32; 3],
    /// Time left on the sleep timer, if set.
    pub sleep: Option<Duration>,
}

/// The interface's state. See the module documentation.
pub struct Model {
    /// The library and player, and everything done with them.
    session: Session,
    view: View,
    /// The views the frontend draws; the terminal's until [`Model::show_views`].
    views: &'static [View],
    /// Search results; when set, the library view shows these instead.
    results: Option<Vec<Track>>,
    cursors: Cursors,
    /// The tracks' revision and the path under the library cursor when last
    /// seen, so a reload keeps the cursor on its track.
    library_anchor: (u64, Option<String>),

    /// Rows for the list the player is playing from.
    playing: Vec<Track>,
    /// The queue's rows, and whether the first after the played rows is the
    /// track playing.
    queue: Vec<Track>,
    queue_playing: bool,
    /// The player list `playing` was built from, compared by identity.
    playing_source: Arc<[PathBuf]>,

    input: Input,
    /// What the save prompt open saves.
    saving: Saving,
    /// The `:sql` statement running, and what to do with its tracks.
    sql: Option<(JobId, dispatch::SqlThen)>,
    /// `:` command lines entered this session.
    history: History,
    keys: Keymap,
    /// For `:slice onsets` without a sensitivity.
    onset_sensitivity: f32,
    /// After a scan, remove missing tracks without asking.
    auto_prune: bool,
    /// The `watch` setting: rescan as files under the roots change.
    watch: bool,
    /// The rescan a watched change started, whose missing tracks ask nothing.
    watched_scan: Option<playr_core::event::JobId>,
    /// Files changed again while a scan ran; rescan once it ends.
    rescan_pending: bool,
    analyze_on_scan: bool,
    /// The columns a track list shows, from the settings or `:columns`.
    columns: Vec<Column>,
    /// Events from the session's engine and background work, drained each frame.
    events: Receiver<Event>,
    /// Called from a sending thread when something arrives, so a frontend that
    /// sleeps between frames draws it. Kept so media controls can share it.
    wake: Arc<dyn Fn() + Send + Sync>,
    /// The system's media keys and now-playing panel; nothing until a frontend
    /// calls [`Model::attach_media`], so tests stay off the bus.
    media: Media,
    sampler: Sampler,
    theme: crate::Theme,
    /// The values the `persist` setting names, for this program.
    persist: Vec<Persist>,
    program: Program,
    /// The remembered values as last stored, and a change not yet stored,
    /// with when it was first seen.
    saved: persist::Values,
    unsaved: Option<(persist::Values, Instant)>,
    /// The tape kept at the last close, to offer once no other question is open.
    resume_tape: Option<crate::tape::SavedTape>,
    transport_text_buttons: bool,
    /// The message showing, its words, and when it was shown.
    message: Option<(Message, String, Instant)>,
    /// Every message's words and when it was shown, newest last.
    log: VecDeque<(Instant, String)>,
    quit: bool,

    /// The track whose play [`Model::count_play`] has recorded, until it
    /// changes or plays from before the point that counts again.
    counted: Option<PathBuf>,
    /// Rows picked for the next add, enqueue, remove or move.
    picks: Picks,
    /// The peak shown, as a sample magnitude, and when it was reached.
    peak_hold: Option<(f32, Instant)>,
    /// The mixer's meters, as `Snapshot::meters`, as magnitudes.
    meter_holds: [Option<(f32, Instant)>; 5],
    /// The decks' meters, as `Snapshot::deck_meters`, as magnitudes.
    deck_holds: [Option<(f32, Instant)>; 2],
    snapshot: Snapshot,
    /// The playing track's tempo, and which track it was read for. Read on
    /// each track change rather than every frame.
    bpm: Option<f32>,
    /// The track `bpm` was read for, and the session's tempo corrections
    /// then, so a correction is read again.
    bpm_for: (Option<PathBuf>, u64),
    /// The tape looper, which plays on its own stream.
    tape: crate::tape::Deck,
    /// The DJ decks, which play on their own stream.
    dj: crate::dj::Decks,
    /// The faders over the player, the tape and the decks.
    mix: Mix,
}

impl Model {
    /// A model over the library `conn` and `player`, with the keys, volume,
    /// mode and speed of `config`. They apply before `tracks` start, so a
    /// shuffle covers them. `tracks`, as a command line hands them over, are
    /// selected and played, and the selection view shows them.
    pub fn new(conn: Connection, player: Player, tracks: Vec<Track>, config: Config) -> Model {
        Model::waking(conn, player, tracks, config, || {})
    }

    /// As [`Model::new`], calling `wake` from the sending thread each time an
    /// event arrives, so a frontend that sleeps between frames can draw one.
    pub fn waking(
        conn: Connection,
        player: Player,
        tracks: Vec<Track>,
        config: Config,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Model {
        let (send, events) = mpsc::channel();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let sending = wake.clone();
        let sink: EventSink = Arc::new(move |event| {
            let _ = send.send(event);
            sending();
        });
        let mut session = Session::new(conn, player, sink);
        // The settings, then what `persist` says to remember over them.
        let mut values = persist::Values {
            eq: [0.0; 3],
            mix: Mix::new(config.fader, master(&config)),
            mode: config.settings.mode,
            replaygain: config.settings.replaygain,
            theme: config.theme,
            columns: config.settings.columns.clone(),
            sort: config.settings.sort.clone(),
            history: Vec::new(),
            tape: None,
        };
        values.mix.set_interp(config.interp);
        for &p in &config.settings.persist {
            if let Some(text) = session.state(&persist::key(p, config.program)) {
                persist::decode(p, &text, &mut values);
            } else if p == Persist::Volume {
                let old = session.state("volume");
                if let Some(v) = old.and_then(|t| persist::legacy_volume(&t, config.fader)) {
                    values.mix.set_level(Strip::Master, v);
                }
            }
        }
        session.set_samples_dir(config.settings.samples);
        let moss = config.settings.convert_with_moss;
        session.set_convertwithmoss(moss.enable.then_some(moss.path));
        session.set_slice_edges(config.settings.slice_edges);
        session.set_fades(config.settings.slice_fades);
        session.set_ot_file(config.settings.slice_ot_file);
        session.keep_queue(config.settings.keep_queue);
        session.set_draft(config.settings.draft);
        let sources = session.player().sources();
        let mut model = Model {
            session,
            view: View::Library,
            views: &View::TERMINAL,
            results: None,
            cursors: Cursors::default(),
            library_anchor: (0, None),
            playing: Vec::new(),
            queue: Vec::new(),
            queue_playing: false,
            playing_source: Arc::default(),
            input: Input::None,
            saving: Saving::List,
            sql: None,
            history: History::new(values.history.clone()),
            keys: config.keys,
            onset_sensitivity: config.settings.onset_sensitivity,
            auto_prune: config.settings.auto_prune,
            watch: config.settings.watch,
            watched_scan: None,
            rescan_pending: false,
            analyze_on_scan: config.settings.analyze_on_scan,
            columns: values.columns.clone(),
            events,
            wake,
            media: Media::none(),
            sampler: Sampler::default(),
            theme: values.theme,
            persist: config.settings.persist.clone(),
            program: config.program,
            saved: values.clone(),
            unsaved: None,
            resume_tape: values.tape.clone(),
            transport_text_buttons: config.transport_text_buttons,
            message: None,
            log: VecDeque::new(),
            quit: false,
            counted: None,
            picks: Picks::default(),
            peak_hold: None,
            meter_holds: [None; 5],
            deck_holds: [None; 2],
            bpm: None,
            bpm_for: (None, 0),
            tape: crate::tape::Deck::new(
                sources.clone(),
                10f32.powf(config.settings.tape_knee / 20.0),
            ),
            dj: crate::dj::Decks::new(sources, 10f32.powf(config.settings.dj_knee / 20.0)),
            snapshot: Snapshot::default(),
            mix: values.mix.clone(),
        };
        crate::mix::send_player(&mut model);
        model.session.send(Cmd::SetMode(values.mode));
        model
            .session
            .send(Cmd::SetAfterQueue(config.settings.after_queue));
        model
            .session
            .send(Cmd::SetCents(config.settings.speed * 100));
        model.session.send(Cmd::SetFade(config.settings.fade));
        model
            .session
            .send(Cmd::SetCrossfade(config.settings.crossfade));
        for (band, db) in Band::ALL.into_iter().zip(values.eq) {
            model.session.send(Cmd::SetEq(band, db));
        }
        // `set_sort` re-orders the library the session already read.
        model.session.set_sort(values.sort);
        // Silent, as the other settings are: nothing was asked for.
        let _ = model.session.set_replaygain(values.replaygain);
        if let Some(device) = model.session.player().device().cloned() {
            model.notify(Message::Output {
                device: Some(device),
                sink: None,
                inexact: None,
            });
        }
        if !tracks.is_empty() {
            model.open_tracks(tracks);
        } else if let Some((path, at, queue)) = model.session.resumable() {
            // Only when nothing was handed over: a command line that named
            // tracks has already said what to play.
            model.input = Input::Confirm(Confirm::Resume { path, at, queue });
        }
        if model.watch {
            if let Err(error) = model.session.watch(true) {
                model.notify(Notice::Failed {
                    task: Task::Watch,
                    error,
                });
            }
        }
        model.reload();
        model
    }

    /// Samples the player for the next frame, and takes in what the engine and
    /// background work have sent since the last one.
    pub fn refresh(&mut self) {
        self.anchor_library();
        if self.session.sleep_due() {
            self.notify(Message::Slept);
        }
        // Asked once nothing else is open, so no prompt is cut short.
        if self.input == Input::None {
            if let Some(tracks) = self.session.take_draft_question() {
                self.input = Input::Draft(tracks);
            }
        }
        // After the player's, which the first frame opens with.
        if self.input == Input::None {
            if let Some(saved) = self.resume_tape.take() {
                self.input = Input::Confirm(Confirm::ResumeTape(Box::new(saved)));
            }
        }
        self.follow_player();
        self.follow_queue();
        // The draft playlist comes and goes as the selection changes.
        let n = self.session.playlists().len() + self.session.searches().len();
        self.cursors.playlists = (n > 0).then(|| self.cursors.playlists.unwrap_or(0).min(n - 1));
        self.save_values(false);
        let player = self.session.player();
        let now = Instant::now();
        let player_peak = player.take_peak();
        self.peak_hold = hold_peak(self.peak_hold, player_peak, now);
        let readings = [
            player_peak * self.mix.fader_gain(Strip::Player),
            self.tape.status().map_or(0.0, |s| s.take_peak()) * self.mix.fader_gain(Strip::Tape),
            self.dj.status().map_or(0.0, |s| s.take_peak()) * self.mix.fader_gain(Strip::Decks),
            player.take_master_peak(),
            self.dj.status().map_or(0.0, |s| s.take_cue_peak())
                * self.mix.fader_gain(Strip::Headphones),
        ];
        for (held, reading) in self.meter_holds.iter_mut().zip(readings) {
            *held = hold_peak(*held, reading, now);
        }
        for (held, side) in self
            .deck_holds
            .iter_mut()
            .zip([crate::dj::Side::A, crate::dj::Side::B])
        {
            let reading = self.dj.status().map_or(0.0, |s| s.take_deck_peak(side));
            *held = hold_peak(*held, reading, now);
        }
        self.snapshot = Snapshot {
            status: player.status(),
            position: player.position(),
            volume: self.mix.level(Strip::Master),
            loudness: player.loudness(),
            peak: self.peak_hold.map(|(p, _)| 20.0 * p.log10()),
            meters: self.meter_holds.map(|h| h.map(|(p, _)| 20.0 * p.log10())),
            deck_meters: self.deck_holds.map(|h| h.map(|(p, _)| 20.0 * p.log10())),
            marks: Vec::new(),
            labels: Vec::new(),
            loops: Default::default(),
            eq: player.eq(),
            sleep: self.session.sleep_left(),
        };
        let current = self.snapshot.status.current().cloned();
        self.snapshot.loops = self.session.loops_for(current.as_ref());
        let marks = self.session.marks_for(current.as_ref()).to_vec();
        self.snapshot.marks = marks.iter().map(Mark::time).collect();
        let labels = self.session.labels_for(current.as_ref());
        self.snapshot.labels = marks
            .iter()
            .map(|m| {
                let label = labels.iter().find(|(f, _)| *f == m.frame);
                label.map(|(_, l)| l.clone())
            })
            .collect();
        let bpm_for = (current.clone(), self.session.tempo_rev());
        if bpm_for != self.bpm_for {
            self.bpm = current.as_deref().and_then(|p| self.session.bpm(p));
            self.bpm_for = bpm_for;
        }
        self.drain_events(current.as_ref());
        self.count_play(current.as_ref());
        crate::tape::poll(self);
        crate::mix::poll(self);
        crate::dj::poll(self);
        // After the events, so what the panel asks for acts on this frame.
        for action in self
            .media
            .drain(self.snapshot.status.state == State::Playing)
        {
            self.perform(action);
        }
        self.publish_media();
        self.follow_wave(current.as_ref());
        self.anchor_library();
    }

    /// Does `action`. Keys, `:` commands and controls all arrive here.
    pub fn perform(&mut self, action: Action) {
        self.anchor_library();
        self.follow_player();
        dispatch::dispatch(action, self);
        // An action that plays changes the player's list; show its rows at once.
        self.follow_player();
        self.anchor_library();
    }

    /// After the tracks change, as a scan, prune or analysis does, moves the
    /// library cursor to the track it was on, or keeps it in range.
    /// Search results are a list of their own, which a reload leaves alone.
    fn anchor_library(&mut self) {
        let revision = self.session.revision();
        if revision != self.library_anchor.0 && self.results.is_none() {
            let tracks = self.session.tracks();
            let row = self
                .library_anchor
                .1
                .as_ref()
                .and_then(|p| tracks.iter().position(|t| t.path == *p));
            let last = tracks.len().checked_sub(1);
            self.cursors.library = row.or(self.cursors.library.zip(last).map(|(r, l)| r.min(l)));
        }
        let under = self.cursors.library.and_then(|r| self.listed().get(r));
        self.library_anchor = (revision, under.map(|t| t.path.clone()));
    }

    /// Answers the open question: the action it asked about is done on yes,
    /// and cancelled otherwise. Does nothing when no question is open.
    pub fn answer(&mut self, yes: bool) {
        let Input::Confirm(question) = std::mem::take(&mut self.input) else {
            return;
        };
        if yes {
            self.anchor_library();
            dispatch::confirmed(question, self);
            self.anchor_library();
        } else {
            self.notify(Message::Cancelled);
        }
    }

    /// Runs a `:` command line and closes the prompt. A line is recorded in the
    /// history even when it fails, so a typo can be recalled and fixed.
    pub fn run_command(&mut self, line: &str) {
        self.input = Input::None;
        if line.trim().is_empty() {
            return;
        }
        self.history.push(line);
        let extensions = self.session.convert_enabled();
        match command::parse_typed(line, self.view, extensions) {
            Ok(action) => self.perform(action),
            Err(e) => self.notify(Message::Command(e)),
        }
    }

    /// As [`Model::run_command`], performing `action`, which the caller parsed
    /// from `line` and checked, rather than parsing the line again.
    pub fn run_checked(&mut self, line: &str, action: Action) {
        self.input = Input::None;
        self.history.push(line);
        self.perform(action);
    }

    /// Shows the tracks matching `query`, as typed so far, with the search
    /// prompt still open.
    pub fn search_as_typed(&mut self, query: String) {
        dispatch::search(self, &query);
        self.input = Input::Search(query);
    }

    /// Closes the search prompt, keeping its results, or with `keep` false,
    /// showing the whole library again.
    pub fn end_search(&mut self, keep: bool) {
        self.input = Input::None;
        if !keep {
            self.results = None;
            self.picks.library.clear();
            self.session.set_shown(None);
        } else if self.listed().is_empty() {
            self.notify(Message::NoMatches);
        }
    }

    /// Closes the save prompt and saves the selection as `name`.
    pub fn save_as(&mut self, name: &str) {
        self.input = Input::None;
        match std::mem::take(&mut self.saving) {
            Saving::List => dispatch::save_as(self, name),
            Saving::Draft => {
                let notice = self
                    .session
                    .settle_draft(playr_core::session::DraftChoice::SaveAs(name.into()));
                self.notify(Message::from(notice));
            }
            Saving::Search => self.perform(Action::SaveSearch(name.into())),
        }
    }

    /// Answers [`Input::Draft`]; `None` leaves the old draft as it is, and
    /// the question comes again with the next change to the selection.
    pub fn answer_draft(&mut self, answer: Option<DraftAnswer>) {
        use playr_core::session::DraftChoice;
        self.input = Input::None;
        let choice = match answer {
            None => return self.notify(Message::Cancelled),
            Some(DraftAnswer::Save) => {
                self.input = Input::SavePlaylist(String::new());
                self.saving = Saving::Draft;
                return;
            }
            Some(DraftAnswer::Overwrite) => DraftChoice::Overwrite,
            Some(DraftAnswer::Append) => DraftChoice::Append,
        };
        let notice = self.session.settle_draft(choice);
        self.notify(Message::from(notice));
    }

    /// What the save prompt open saves, as its title words it.
    pub fn save_title(&self) -> &'static str {
        match (self.saving, self.view) {
            (Saving::Draft, _) => "Save the old draft as",
            (Saving::Search, _) => "Save the search as",
            (Saving::List, View::Queue) => "Save the queue as",
            (Saving::List, _) => "Save the selection as",
        }
    }

    /// Closes the rename prompt and renames `from` to `name`.
    pub fn rename_to(&mut self, from: &Playlist, name: &str) {
        self.input = Input::None;
        dispatch::rename(self, from, name);
    }

    /// Clears the message once it has shown for [`MESSAGE_FOR`].
    pub fn expire_message(&mut self) {
        if self
            .message
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() > MESSAGE_FOR)
        {
            self.message = None;
        }
    }

    /// Asks the interface to exit.
    pub fn quit(&mut self) {
        self.remember_position();
        self.save_values(true);
        self.quit = true;
    }

    /// The values `persist` can name, as they are now.
    fn values(&self) -> persist::Values {
        let player = self.session.player();
        persist::Values {
            eq: player.eq(),
            mix: self.mix.clone(),
            mode: player.mode(),
            replaygain: self.session.replaygain(),
            theme: self.theme,
            columns: self.columns.clone(),
            sort: self.session.sort().to_vec(),
            history: self.history.lines().to_vec(),
            // A tape not yet answered for is kept until it is.
            tape: match self.persist.contains(&Persist::Tape) {
                true => self.tape.saved().or_else(|| match &self.input {
                    Input::Confirm(Confirm::ResumeTape(t)) => Some((**t).clone()),
                    _ => self.resume_tape.clone(),
                }),
                false => None,
            },
        }
    }

    /// Stores the remembered values that changed, once they have held still
    /// for [`SAVE_AFTER`], or at once when `now`. A slider dragged across a
    /// range is then one write, not one a frame.
    fn save_values(&mut self, now: bool) {
        if self.persist.is_empty() {
            return;
        }
        let values = self.values();
        if values == self.saved {
            self.unsaved = None;
            return;
        }
        let since = match &self.unsaved {
            Some((pending, since)) if *pending == values => *since,
            _ => Instant::now(),
        };
        if !now && since.elapsed() < SAVE_AFTER {
            self.unsaved = Some((values, since));
            return;
        }
        let mut written = true;
        for &p in &self.persist {
            let text = persist::encode(p, &values);
            if text != persist::encode(p, &self.saved) {
                written &= self
                    .session
                    .set_state(&persist::key(p, self.program), &text);
            }
        }
        // A failed write is tried again after another `SAVE_AFTER`.
        match written {
            true => {
                self.saved = values;
                self.unsaved = None;
            }
            false => self.unsaved = Some((values, Instant::now())),
        }
    }

    /// Stores the playing track and position, to offer at the next start.
    ///
    /// Written when playr closes and again at each track change, rather than
    /// every frame: the position is worth a database write twice a session,
    /// not sixty times a second, and a track change leaves something useful
    /// behind if playr is killed rather than closed.
    /// Records a play of `current` once it has played to half its length or
    /// 4 minutes, whichever is sooner, as Last.fm counts a scrobble. Playing
    /// it again from before that point counts again, except round a loop,
    /// which would count each pass.
    fn count_play(&mut self, current: Option<&PathBuf>) {
        const ENOUGH: Duration = Duration::from_secs(240);
        let Some(path) = current else {
            self.counted = None;
            return;
        };
        let status = &self.snapshot.status;
        let enough = status.duration.map_or(ENOUGH, |d| (d / 2).min(ENOUGH));
        if self.snapshot.position < enough {
            if status.looping.is_none() {
                self.counted = None;
            }
        } else if self.counted.as_ref() != Some(path) && status.state == State::Playing {
            self.session.record_play(path);
            self.counted = Some(path.clone());
        }
    }

    fn remember_position(&mut self) {
        match self.snapshot.status.current() {
            Some(path) => self.session.remember(path, self.snapshot.position),
            None => self.session.forget_resume(),
        }
    }

    /// Registers playr with the system's media keys and now-playing panel.
    /// A frontend calls this once; without it playr has neither. `window` is
    /// the frontend's `HWND`, without which Windows has neither; see
    /// [`Media::new`].
    pub fn attach_media(&mut self, window: Option<*mut std::ffi::c_void>) {
        let wake = self.wake.clone();
        self.media = Media::new(window, move || wake());
    }

    /// Hands the panel the playing track and position, once a frame.
    fn publish_media(&mut self) {
        let status = &self.snapshot.status;
        let row = self.playing.get(status.index);
        // A file played from outside the list has no row, so its name stands in.
        let named = || {
            status
                .current()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
        };
        let track = match row {
            Some(t) => Some((
                t.display_title(),
                t.display_artist().to_string(),
                t.display_album().to_string(),
            )),
            None => named().map(|n| (n, String::new(), String::new())),
        };
        let playing = match status.state {
            State::Playing => Some(true),
            State::Paused => Some(false),
            State::Stopped => None,
        };
        let track = track
            .as_ref()
            .map(|(t, a, b)| (t.as_str(), a.as_str(), b.as_str(), status.duration));
        let position = self.snapshot.position;
        self.media.publish(track, playing, position);
    }

    /// Whether an action has asked the interface to exit.
    pub fn quitting(&self) -> bool {
        self.quit
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Rows for the list the player is playing from.
    pub fn playing(&self) -> &[Track] {
        &self.playing
    }

    /// The queue's rows: the queued tracks that have played, the track
    /// playing if it was queued, then the queued tracks waiting.
    pub fn queue(&self) -> &[Track] {
        &self.queue
    }

    /// The queue row playing, if the track playing was queued.
    pub fn queue_playing(&self) -> Option<usize> {
        self.queue_playing.then_some(self.session.played().len())
    }

    /// How many of the queue's first rows have played.
    pub fn queue_played(&self) -> usize {
        self.session.played().len()
    }

    /// Rebuilds the queue's rows from the played tracks and the player's
    /// list, and stores them when they change, so a kill loses no edit.
    fn follow_queue(&mut self) {
        let rows = self.session.queue_rows();
        let status = self.session.player().status();
        self.queue_playing = status.state != State::Stopped && rows.first() == Some(&status.index);
        let queue: Vec<Track> = (self.session.played().iter().cloned())
            .chain(rows.iter().filter_map(|&i| self.playing.get(i).cloned()))
            .collect();
        if !queue
            .iter()
            .map(|t| &t.path)
            .eq(self.queue.iter().map(|t| &t.path))
        {
            self.session.remember_queue();
        }
        self.queue = queue;
        let n = self.queue.len();
        self.cursors.queue = self.cursors.queue.filter(|_| n > 0).map(|i| i.min(n - 1));
    }

    /// Search results, when the library view shows them.
    pub fn results(&self) -> Option<&[Track]> {
        self.results.as_deref()
    }

    pub fn cursors(&self) -> Cursors {
        self.cursors
    }

    pub fn input(&self) -> &Input {
        &self.input
    }

    /// Replaces the input being collected, as a frontend does while text is
    /// typed into a prompt.
    pub fn set_input(&mut self, input: Input) {
        // Typing into the save prompt resets it each key; closing it ends it.
        if !matches!(input, Input::SavePlaylist(_)) {
            self.saving = Saving::List;
        }
        self.input = input;
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn keymap(&self) -> &Keymap {
        &self.keys
    }

    /// The tape looper, to draw.
    pub fn deck(&self) -> &crate::tape::Deck {
        &self.tape
    }

    /// Plays the tape through `deck` from now on, as a test does through
    /// [`crate::tape::Deck::manual`].
    pub fn set_deck(&mut self, deck: crate::tape::Deck) {
        self.tape = deck;
    }

    /// Keeps how the Tape tab shows its lanes, as the frontend changed it.
    pub fn set_tape_layout(&mut self, layout: crate::tape::Layout) {
        self.tape.set_layout(layout);
    }

    /// The DJ decks, to draw.
    pub fn decks(&self) -> &crate::dj::Decks {
        &self.dj
    }

    /// The mixer's faders, to draw.
    pub fn mixer(&self) -> &Mix {
        &self.mix
    }

    /// Plays the DJ decks through `decks` from now on, as a test does
    /// through [`crate::dj::Decks::manual`].
    pub fn set_decks(&mut self, decks: crate::dj::Decks) {
        self.dj = decks;
    }

    pub fn sampler(&self) -> &Sampler {
        &self.sampler
    }

    /// The track `:info` describes: the row under the cursor in the library
    /// and selection views, and the playing track in the others, since
    /// neither lists tracks to point at.
    fn info_for_cursor(&self) -> Option<TrackInfo> {
        let track = match self.view {
            View::Library | View::Dj => self.cursor_row(self.listed(), self.cursors.library),
            View::Selection => self.cursor_row(self.session.selection(), self.cursors.selection),
            View::Queue => self.cursor_row(&self.queue, self.cursors.queue),
            _ => None,
        };
        let track = track.or_else(|| {
            let path = self.snapshot.status.current()?;
            self.session
                .tracks()
                .iter()
                .find(|t| Path::new(&t.path) == path)
                .cloned()
                .or_else(|| {
                    Some(Track {
                        path: path.to_string_lossy().into_owned(),
                        ..Default::default()
                    })
                })
        })?;
        let path = PathBuf::from(&track.path);
        Some(TrackInfo {
            title: format!("{} - {}", track.display_title(), track.display_artist()),
            rows: message::info_rows(
                &track,
                self.session.analysis_of(&path).as_ref(),
                self.session.gains_of(&path),
            ),
        })
    }

    fn cursor_row(&self, rows: &[Track], at: Option<usize>) -> Option<Track> {
        rows.get(at?).cloned()
    }

    /// The playing track's tempo as it sounds, so varispeed moves it.
    /// `None` until `playr analyze` has measured the track.
    pub fn bpm(&self) -> Option<f32> {
        let speed = playr_core::audio::speed_at(self.snapshot.status.cents) as f32;
        self.bpm.map(|bpm| bpm * speed)
    }

    /// The colours to draw in, from the settings or `:theme`.
    pub fn theme(&self) -> crate::Theme {
        self.theme
    }

    /// The views a frontend other than the terminal draws.
    pub fn show_views(&mut self, views: &'static [View]) {
        self.views = views;
    }

    /// Whether the window's transport buttons show words rather than symbols.
    pub fn transport_text_buttons(&self) -> bool {
        self.transport_text_buttons
    }

    /// The columns a track list shows, in order.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// What `playr analyze` measured about `track`, for its columns.
    pub fn measures(&self, track: &Track) -> Measures {
        self.session.measures_of(&track.path)
    }

    /// The same, by path, for a frontend drawing many rows at once.
    pub fn measures_map(&self) -> &std::collections::HashMap<String, Measures> {
        self.session.measures()
    }

    /// Which ReplayGain applies, from the settings or `:replaygain`.
    pub fn replaygain(&self) -> playr_core::gain::ReplayGain {
        self.session.replaygain()
    }

    /// Sets how the sampler draws the waveform, as a frontend does to choose
    /// the display it starts with. `:display` sets it too, with a message.
    pub fn set_display(&mut self, display: crate::Display) {
        self.sampler.display = display;
    }

    /// Sets the sampler's zoom, as a frontend does once it has clamped it to
    /// what the track and view allow.
    pub fn set_zoom(&mut self, zoom: u32) {
        self.sampler.zoom = zoom;
    }

    /// Records the columns the sampler view drew, which nudges count in.
    pub fn set_scale(&mut self, scale: crate::sampler::Scale) {
        self.sampler.scale = Some(scale);
    }

    /// The message showing, if any.
    pub fn message(&self) -> Option<&Message> {
        self.message.as_ref().map(|(m, _, _)| m)
    }

    /// The messages shown, newest last, up to [`LOG_LEN`].
    pub fn log(&self) -> &VecDeque<(Instant, String)> {
        &self.log
    }

    /// The words of the message showing, if any.
    pub fn message_text(&self) -> Option<&str> {
        self.message.as_ref().map(|(_, text, _)| text.as_str())
    }

    /// Rebuilds the playing list if the player's list is no longer the one it
    /// shows. Playing from here updates it directly; this catches any other
    /// change, and costs a pointer comparison when there is none.
    pub fn follow_player(&mut self) {
        let current = self.session.player().queue();
        if Arc::ptr_eq(&current, &self.playing_source) {
            return;
        }
        let known: HashMap<&str, &Track> = self
            .playing
            .iter()
            .chain(self.session.selection())
            .chain(self.session.tracks())
            .map(|t| (t.path.as_str(), t))
            .collect();
        self.playing = current
            .iter()
            .map(|p| {
                let path = p.to_string_lossy();
                known
                    .get(path.as_ref())
                    .map(|t| (*t).clone())
                    .unwrap_or(Track {
                        path: path.into_owned(),
                        ..Default::default()
                    })
            })
            .collect();
        self.playing_source = current;
    }

    fn reload(&mut self) {
        self.session.reload();
        self.choose_first_rows();
    }

    /// Puts the cursor on the first row of a list that has rows and no cursor.
    fn choose_first_rows(&mut self) {
        if !self.session.tracks().is_empty() && self.cursors.library.is_none() {
            self.cursors.library = Some(0);
        }
        if !self.session.playlists().is_empty() && self.cursors.playlists.is_none() {
            self.cursors.playlists = Some(0);
        }
    }

    /// Takes in what the engine and background work have sent since the last
    /// frame. Of several playback errors, the last is shown with a count of
    /// the others, so a run of bad files is not hidden behind one name.
    fn drain_events(&mut self, current: Option<&PathBuf>) {
        let mut error: Option<(String, u64)> = None;
        while let Ok(event) = self.events.try_recv() {
            match event {
                // The frame's snapshot already shows the track and state;
                // the new track is stored so a kill still leaves it behind.
                Event::TrackChanged { .. } => {
                    self.session.drop_played();
                    self.remember_position();
                    self.read_next_ahead();
                }
                Event::StateChanged(_) => {}
                // Only the latest statement's: an earlier one was replaced.
                Event::Sql { job, result } => {
                    if let Some((_, then)) = self.sql.take_if(|(j, _)| *j == job) {
                        dispatch::sql_done(self, then, result);
                    }
                }
                Event::PlaybackError(e) => {
                    let missed = error.map_or(0, |(_, n)| n + 1);
                    error = Some((e, missed));
                }
                Event::Peaks { job, track, result } => {
                    if !matches!(self.sampler.wave, Wave::Reading { job: reading, .. } if reading == job)
                    {
                        continue;
                    }
                    self.sampler.wave = match result {
                        Ok(peaks) => Wave::Ready { path: track, peaks },
                        Err(error) => Wave::Failed { path: track, error },
                    };
                }
                Event::Detail { job, track, result } => {
                    let DetailRead::Reading {
                        job: reading,
                        start,
                        end,
                        ..
                    } = self.sampler.detail
                    else {
                        continue;
                    };
                    if reading != job {
                        continue;
                    }
                    self.sampler.detail = match result {
                        Ok(detail) => DetailRead::Ready {
                            path: track,
                            detail,
                        },
                        Err(_) => DetailRead::Failed {
                            path: track,
                            start,
                            end,
                        },
                    };
                }
                Event::Planned { job, track, result } => {
                    if self.sampler.planning != Some(job) {
                        continue;
                    }
                    self.sampler.planning = None;
                    if Some(&track) != current {
                        continue;
                    }
                    match result {
                        // Edges or a sensitivity chosen while it was planning:
                        // plan it their way.
                        Ok(plan)
                            if !self.session.plans_current(&plan.job)
                                || self
                                    .sampler
                                    .onsets_wanted
                                    .is_some_and(|s| plan.job.cut != Cut::Onsets(s)) =>
                        {
                            let mut job = plan.job;
                            if let Some(s) = self.sampler.onsets_wanted.take() {
                                // A new cut, so starts set by hand in the old one go.
                                job.cut = Cut::Onsets(s);
                                job.cuts = None;
                            }
                            let id = self.session.replan(job);
                            self.sampler.planning = Some(id);
                        }
                        Ok(plan) => {
                            self.sampler.onsets_wanted = None;
                            // Its edits set by hand would otherwise be lost for good.
                            let replaced = dispatch::before(self)
                                .filter(|b| b.plan.as_ref().is_some_and(|p| p.job.cuts.is_some()));
                            let slices = plan.spans.len();
                            // A slice selected in the plan replaced goes with it.
                            if let Some((_, Selected::Slice(start))) = self.sampler.selected {
                                if !plan.spans.iter().any(|s| s.0 == start) {
                                    self.sampler.selected = None;
                                }
                            }
                            self.sampler.pending = Some(plan);
                            if let Some(replaced) = replaced {
                                dispatch::remember(self, replaced);
                            }
                            self.notify(Outcome::Planned { slices });
                        }
                        Err(error) => {
                            if let Some((_, Selected::Slice(_))) = self.sampler.selected {
                                self.sampler.selected = None;
                            }
                            self.notify(Notice::Failed {
                                task: Task::Slice,
                                error,
                            })
                        }
                    }
                }
                Event::Snapped {
                    job,
                    track,
                    from,
                    result,
                } => {
                    // A snap pressed again supersedes this one, which moves nothing.
                    let Some((_, snapping)) = self.sampler.snapping.take_if(|(j, _)| *j == job)
                    else {
                        continue;
                    };
                    // The track may have changed while the window decoded; a
                    // mark moved in one that is no longer playing would be a
                    // surprise, so it is dropped.
                    if current != Some(&track) {
                        continue;
                    }
                    match result {
                        Ok(Some(to)) => {
                            let before = dispatch::before(self);
                            match snapping {
                                Selected::Edge(edge) => {
                                    dispatch::set_edge(self, &track, edge, to);
                                    let (start, end) = self.sampler.range_ends(Some(&track));
                                    if let Ok((_, rate)) = self.session.playing_track() {
                                        self.notify(Message::Range { start, end, rate });
                                    }
                                }
                                Selected::Slice(start) => {
                                    dispatch::move_slice(self, start, to);
                                }
                                Selected::Mark(_) => {
                                    let notice = self.session.move_mark(from, to);
                                    if matches!(notice, Notice::Done(Outcome::MarkMoved { .. })) {
                                        self.sampler.selected =
                                            Some((track.clone(), Selected::Mark(to)));
                                    }
                                    self.notify(notice);
                                }
                            }
                            dispatch::settle(self, before);
                        }
                        Ok(None) => self.notify(Notice::Refused(Refusal::NoOnsetNear)),
                        Err(error) => self.notify(Notice::Failed {
                            task: Task::MoveMark,
                            error,
                        }),
                    }
                }
                Event::ScanProgress { seen, added, .. } => {
                    self.notify(Outcome::Scanning { seen, added })
                }
                Event::AnalyzeProgress { done, total, .. } => {
                    self.notify(Outcome::Analysing { done, total })
                }
                Event::Analysed { job, result } => {
                    self.session.analysed();
                    if crate::dj::analysed(self, job) {
                        continue;
                    }
                    let wanted = self.sampler.tempo_for.take_if(|(id, ..)| *id == job);
                    if let (Some((_, path, n)), Ok(_)) = (wanted, &result) {
                        dispatch::tempo_found(self, &path, n);
                        continue;
                    }
                    match result {
                        Ok(stats) => self.notify(Outcome::Analysed {
                            analysed: stats.analysed,
                            failed: stats.failed,
                        }),
                        Err(error) => self.notify(Notice::Failed {
                            task: Task::Analyze,
                            error,
                        }),
                    }
                }
                Event::FilesChanged => self.rescan_watched(),
                Event::Scanned { job, dir, result } => {
                    self.session.scanned();
                    let watched = self.watched_scan.take_if(|j| *j == job).is_some();
                    if self.watch {
                        // A scan of a new directory adds a root to watch.
                        if let Err(error) = self.session.watch(true) {
                            self.notify(Notice::Failed {
                                task: Task::Watch,
                                error,
                            });
                        }
                    }
                    self.choose_first_rows();
                    match result {
                        Ok(report) => {
                            let (missing, unavailable) = (report.missing, report.unavailable);
                            let added = report.stats.added > 0;
                            self.notify(Outcome::Scanned {
                                dir: dir.clone(),
                                report,
                            });
                            // The scan has written the new rows, so an
                            // analysis now finds exactly them out of date.
                            if self.analyze_on_scan && added {
                                match self.session.analyze(dir.clone()) {
                                    Ok(_) => {
                                        self.notify(Outcome::AnalysisStarted { dir: dir.clone() })
                                    }
                                    Err(refusal) => self.notify(refusal),
                                }
                            }
                            // Nobody asked for a watched rescan, so it asks nothing.
                            if missing > 0 && (!watched || self.auto_prune) {
                                after_missing(self, dir, unavailable == 0);
                            }
                        }
                        Err(error) => self.notify(Notice::Failed {
                            task: Task::Scan,
                            error,
                        }),
                    }
                    if std::mem::take(&mut self.rescan_pending) {
                        self.rescan_watched();
                    }
                }
                Event::Pruned { dir, result, .. } => {
                    self.session.pruned();
                    match result {
                        Ok(removed) => self.notify(Outcome::Pruned { dir, removed }),
                        Err(error) => self.notify(Notice::Failed {
                            task: Task::Prune,
                            error,
                        }),
                    }
                }
                Event::Opened { playable, .. } => {
                    let skipped = playable.problems.len();
                    let tracks = playable.tracks.len();
                    if tracks == 0 {
                        self.notify(Notice::Failed {
                            task: Task::Open,
                            error: "nothing playable in those paths".into(),
                        });
                        continue;
                    }
                    self.open_tracks(playable.tracks);
                    self.notify(Outcome::Opened { tracks, skipped });
                }
                Event::Exported { result, .. } => match result {
                    Ok(out) => {
                        self.session.exported(out.dir.clone());
                        self.notify(Outcome::Exported {
                            slices: out.slices.len(),
                            dir: out.dir,
                        })
                    }
                    Err(error) => self.notify(Notice::Failed {
                        task: Task::Export,
                        error,
                    }),
                },
                Event::Converted { result, .. } => match result {
                    Ok(c) => self.notify(Outcome::Converted {
                        dir: c.dir,
                        parts: c.parts,
                        warnings: c.warnings,
                    }),
                    Err(error) => self.notify(Notice::Failed {
                        task: Task::Convert,
                        error,
                    }),
                },
            }
        }
        if let Some((error, missed)) = error {
            self.notify(Notice::PlaybackError { error, missed });
        }
    }

    fn notify(&mut self, message: impl Into<Message>) {
        let message = message.into();
        let text = message::text(&message);
        let now = Instant::now();
        if self.log.len() == LOG_LEN {
            self.log.pop_front();
        }
        self.log.push_back((now, text.clone()));
        self.message = Some((message, text, now));
    }

    /// Adds `tracks`, as opened or handed over at startup, to the end of the
    /// selection and plays them from the first, with the selection showing
    /// and its cursor on that track.
    fn open_tracks(&mut self, tracks: Vec<Track>) {
        let mut selection = self.session.selection().to_vec();
        self.cursors.selection = Some(selection.len());
        selection.extend(tracks.iter().cloned());
        self.session.set_selection(selection);
        self.play(tracks, 0);
        self.view = View::Selection;
    }

    /// Plays `tracks` from `index`. The selection is not touched.
    fn play(&mut self, tracks: Vec<Track>, index: usize) {
        // Files handed over play as a list, as the library does.
        self.session.play(&tracks, index);
        self.playing = tracks;
        self.playing_source = self.session.player().queue();
    }

    /// Keeps the sampler's waveform and planned slices on the playing track.
    /// An edited plan left behind is kept, with its undo, until its track
    /// plays again. The waveform is only read while the view is open, since
    /// reading decodes the whole track.
    fn follow_wave(&mut self, current: Option<&PathBuf>) {
        let left = self
            .sampler
            .pending
            .take_if(|p| Some(&p.job.path) != current);
        if let Some(plan) = left.filter(|p| p.job.cuts.is_some()) {
            let s = &mut self.sampler;
            let path = plan.job.path.clone();
            let mine =
                |stack: &[Before]| stack.iter().filter(|b| b.path == path).cloned().collect();
            let kept = Kept {
                history: mine(&s.history),
                future: mine(&s.future),
                plan,
            };
            s.kept.retain(|k| k.plan.job.path != path);
            s.kept.push(kept);
        }
        self.put_back_plan(current);
        if self
            .sampler
            .selected
            .as_ref()
            .is_some_and(|(p, _)| Some(p) != current)
        {
            self.sampler.selected = None;
        }
        self.sampler.history.retain(|b| Some(&b.path) == current);
        self.sampler.future.retain(|b| Some(&b.path) == current);
        if self
            .sampler
            .range
            .as_ref()
            .is_some_and(|r| Some(&r.path) != current)
        {
            self.sampler.range = None;
        }
        // A preview of the track that now plays is the track itself.
        if self.sampler.preview.as_ref().map(|p| &p.path) == current {
            self.sampler.preview = None;
        }
        let shown = self.sampler.shown(current).cloned();
        let shown = shown.as_ref();
        if self.sampler.detail.path().is_some_and(|p| Some(p) != shown) {
            self.sampler.detail = DetailRead::None;
        }
        if self.view == View::Sampler && self.sampler.wave.path() == shown {
            self.follow_detail(shown);
        }
        if self.view != View::Sampler || self.sampler.wave.path() == shown {
            return;
        }
        self.sampler.wave = match shown.cloned() {
            Some(path) => Wave::Reading {
                job: self.session.read_peaks(path.clone()),
                path,
            },
            None => {
                self.session.cancel_peaks();
                Wave::None
            }
        };
    }
}

impl Model {
    /// Puts back the edited plan kept for `current`, with its undo and redo,
    /// once nothing else is planned for it. A plan made with other slice
    /// edges or fades is planned again, keeping its starts.
    fn put_back_plan(&mut self, current: Option<&PathBuf>) {
        let s = &mut self.sampler;
        if s.pending.is_some() || s.planning.is_some() {
            return;
        }
        let Some(i) = s
            .kept
            .iter()
            .position(|k| Some(&k.plan.job.path) == current)
        else {
            return;
        };
        let k = s.kept.remove(i);
        s.history.retain(|b| Some(&b.path) == current);
        s.future.retain(|b| Some(&b.path) == current);
        s.history.splice(0..0, k.history);
        s.future.splice(0..0, k.future);
        match self.session.plans_current(&k.plan.job) {
            true => self.sampler.pending = Some(k.plan),
            false => self.sampler.planning = Some(self.session.replan(k.plan.job)),
        }
    }

    /// Reads the frames the drawn view shows, and [`DETAIL_MARGIN`] either
    /// side, when its columns are finer than the peaks and nothing read or
    /// reading covers them.
    fn follow_detail(&mut self, current: Option<&PathBuf>) {
        let (Some(path), Some(scale)) = (current, self.sampler.scale) else {
            return;
        };
        let Wave::Ready { peaks, .. } = &self.sampler.wave else {
            return;
        };
        if !scale.needs_detail() {
            return;
        }
        let (rate, frames) = (peaks.rate, peaks.frames);
        let (a, b) = scale.shown();
        let b = b.min(frames);
        if a >= b || self.sampler.detail.answers(path, a, b) {
            return;
        }
        let margin = crate::sampler::frame_of(DETAIL_MARGIN, rate);
        let (start, end) = (a.saturating_sub(margin), (b + margin).min(frames));
        let job = self.session.read_detail(path.clone(), rate, start, end);
        self.sampler.detail = DetailRead::Reading {
            path: path.clone(),
            job,
            start,
            end,
        };
    }
}

impl Frontend for Model {
    fn tape(&mut self) -> &mut crate::tape::Deck {
        &mut self.tape
    }

    fn dj(&mut self) -> &mut crate::dj::Decks {
        &mut self.dj
    }

    fn mix(&mut self) -> &mut Mix {
        &mut self.mix
    }

    fn picks(&self) -> &Picks {
        &self.picks
    }

    fn picks_mut(&mut self) -> &mut Picks {
        &mut self.picks
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    fn keys(&mut self) -> &mut Keymap {
        &mut self.keys
    }

    fn view(&self) -> View {
        self.view
    }

    fn views(&self) -> &'static [View] {
        self.views
    }

    fn set_view(&mut self, view: View) {
        self.view = view;
        self.read_next_ahead();
        // The queue opens on its first row: the track playing, if queued.
        if view == View::Queue && self.cursors.queue.is_none() && !self.queue.is_empty() {
            self.cursors.queue = Some(0);
        }
    }

    fn cursor(&self, view: View) -> Option<usize> {
        match view {
            // The DJ view lists the library, for loading onto a deck.
            View::Library | View::Dj => self.cursors.library,
            View::Selection => self.cursors.selection,
            View::Playlists => self.cursors.playlists,
            View::Queue => self.cursors.queue,
            View::Loops => self.cursors.loops,
            View::Sampler | View::Tape | View::Mix => None,
        }
    }

    fn set_cursor(&mut self, view: View, row: Option<usize>) {
        match view {
            View::Library | View::Dj => self.cursors.library = row,
            View::Selection => self.cursors.selection = row,
            View::Playlists => self.cursors.playlists = row,
            View::Queue => self.cursors.queue = row,
            View::Loops => self.cursors.loops = row,
            View::Sampler | View::Tape | View::Mix => {}
        }
    }

    fn listed(&self) -> &[Track] {
        self.results.as_deref().unwrap_or(self.session.tracks())
    }

    fn set_results(&mut self, results: Option<Vec<Track>>) -> Option<Vec<Track>> {
        // Picks of a list no longer shown would act unseen.
        self.picks.library.clear();
        std::mem::replace(&mut self.results, results)
    }

    fn searching(&self) -> bool {
        self.results.is_some()
    }

    fn onset_sensitivity(&self) -> f32 {
        self.onset_sensitivity
    }

    fn notify(&mut self, message: Message) {
        Model::notify(self, message);
    }

    fn confirm(&mut self, question: Confirm) {
        self.input = Input::Confirm(question);
    }

    fn prompt(&mut self, prompt: Prompt) {
        self.input = match prompt {
            Prompt::Search(text) => Input::Search(text),
            Prompt::Command(text) => {
                let mut line = CommandLine::default();
                line.text = text;
                Input::Command(line)
            }
            // An edit is saved over its playlist unless renamed here.
            Prompt::SaveSearch => {
                self.saving = Saving::Search;
                Input::SavePlaylist(String::new())
            }
            Prompt::Save => {
                self.saving = Saving::List;
                let editing = self.session.editing().filter(|_| self.view != View::Queue);
                Input::SavePlaylist(editing.map(|p| p.name.clone()).unwrap_or_default())
            }
            // Starts from the current name, which is usually a small edit away.
            Prompt::Rename(from) => {
                let name = from.name.clone();
                Input::RenamePlaylist { from, name }
            }
        };
    }

    fn present(&mut self, presentation: Presentation) {
        match presentation {
            Presentation::Quit => self.quit = true,
            Presentation::KeyList => self.input = Input::Help,
            Presentation::CommandList => self.input = Input::CommandHelp,
            Presentation::RootList => self.input = Input::Roots(self.session.roots()),
            Presentation::MessageList => self.input = Input::Messages,
            Presentation::TrackInfo => {
                self.input = match self.info_for_cursor() {
                    Some(info) => Input::Info(info),
                    None => {
                        self.notify(Notice::Refused(Refusal::NothingPlaying));
                        Input::None
                    }
                }
            }
            Presentation::Zoom(zoom) => {
                self.sampler.zoom = match zoom {
                    Zoom::In => self.sampler.zoom + 1,
                    Zoom::Out => self.sampler.zoom.saturating_sub(1),
                    Zoom::All => 0,
                    Zoom::To(n) => n,
                }
            }
            Presentation::Display(display) => {
                self.sampler.display = display.unwrap_or(self.sampler.display.next());
                Model::notify(self, Message::Display(self.sampler.display));
            }
            Presentation::Columns(columns) => {
                self.columns = columns.clone();
                Model::notify(self, Message::Columns(columns));
            }
            Presentation::Sorted(keys) => Model::notify(self, Message::Sorted(keys)),
            Presentation::Theme(theme) => {
                self.theme = theme;
                Model::notify(self, Message::Theme(theme));
            }
        }
    }

    fn sampler(&self) -> &Sampler {
        &self.sampler
    }

    fn sampler_mut(&mut self) -> &mut Sampler {
        &mut self.sampler
    }

    fn planning(&mut self, job: JobId) {
        self.sampler.planning = Some(job);
    }

    fn take_plan(&mut self) -> Option<Plan> {
        self.sampler.pending.take()
    }

    fn sql_started(&mut self, job: JobId, then: dispatch::SqlThen) {
        self.sql = Some((job, then));
    }
}

/// The master's position the settings give: `master`, or else the gain
/// `volume` held before it, by the law in use.
fn master(config: &Config) -> f32 {
    let s = &config.settings;
    s.master
        .unwrap_or_else(|| config.fader.position(s.volume.unwrap_or(1.0)))
}

/// After a scan found missing files: prune them, or ask first.
///
/// A scan finishes on a background thread, so the question is asked only when
/// nothing else is open. Asking over a `:` line or a search would take the
/// next keystroke as the answer. The count is on the bottom line either way,
/// and `:prune` asks again whenever the user is ready.
///
/// `read` is whether every directory the scan covered could be read. When one
/// could not, `auto_prune` steps aside and the question is asked instead: an
/// unmounted drive counts every track under it as missing, and nobody is
/// watching a machine that prunes on its own.
impl Model {
    /// In the sampler, reads the next track's peaks ahead, so its waveform
    /// shows at once when it plays. Only the next: the cache holds about six
    /// tracks, and a shuffle's next is not known.
    fn read_next_ahead(&mut self) {
        if self.view != View::Sampler {
            return;
        }
        let status = self.session.player().status();
        let next = match status.mode {
            Mode::Normal => status.index + 1,
            Mode::Repeat if !status.queue.is_empty() => (status.index + 1) % status.queue.len(),
            _ => return,
        };
        if let Some(track) = status.queue.get(next) {
            self.session.read_ahead(track.clone());
        }
    }

    /// Rescans for a watched change, or once the scan running ends.
    fn rescan_watched(&mut self) {
        match self.session.rescan() {
            Ok(job) => self.watched_scan = Some(job),
            Err(Refusal::ScanRunning) => self.rescan_pending = true,
            // No roots or no library: nothing being watched either.
            Err(_) => {}
        }
    }
}

fn after_missing(model: &mut Model, dir: Option<PathBuf>, read: bool) {
    if model.session.check_prune(dir.as_deref()).is_err() {
        return;
    }
    if model.auto_prune && read {
        match model.session.prune(dir.clone()) {
            Ok(_) => model.notify(Outcome::PruneStarted { dir }),
            Err(refusal) => model.notify(refusal),
        }
    } else if model.input == Input::None {
        model.confirm(Confirm::Prune(dir));
    }
}

/// The peak to show, given the one `held` and a new `reading`, both as sample
/// magnitudes. A higher reading replaces the held peak at once; a lower one
/// only once the held peak is [`PEAK_HOLD`] old.
pub fn hold_peak(
    held: Option<(f32, Instant)>,
    reading: f32,
    now: Instant,
) -> Option<(f32, Instant)> {
    match held {
        Some((level, at)) if level >= reading && now.duration_since(at) < PEAK_HOLD => held,
        _ => (reading > 0.0).then_some((reading, now)),
    }
}

impl Drop for Model {
    /// A window closed from its title bar never reaches [`Model::quit`], so a
    /// change not yet stored is stored here.
    fn drop(&mut self) {
        self.save_values(true);
    }
}

/// What is playing, for a now-playing line: the title and artist from the
/// playing list, or the file name when the list has no row for it.
pub fn now_playing(playing: &[Track], status: &Status) -> Option<String> {
    playing
        .get(status.index)
        .map(|t| format!("{} - {}", t.display_title(), t.display_artist()))
        .or_else(|| {
            status.current().map(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
        })
}
