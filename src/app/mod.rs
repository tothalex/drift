//! The app coordinator: session state (VCS, files, current file), the
//! event loop, and dispatch into the focused sub-states.
//!
//! Navigation is a light two-pane focus: `h`/`l` (or clicking) aim the
//! cursor keys at the file tree or the code view. Everything else stays
//! global — no modes, no prefixes.

pub mod code_view;
pub mod commit;
pub mod compose;
pub mod handoff;
pub mod panes;
pub mod peek;
pub mod picker;
pub mod pr;
pub mod review;
pub mod tree_nav;
pub mod view_cache;
pub mod view_loader;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::DefaultTerminal;
use ratatui::layout::Position;

use crate::app::handoff::Handoff;
use crate::config::{Config, PickerSize};
use crate::connect::{self, AgentTarget, SendContext};
use crate::events::{
    AppEvent, INPUT_POLL_MS, RefreshedComments, Scan, pop_keyboard_enhancement,
    push_keyboard_enhancement, spawn_input_thread, spawn_watcher_thread,
};
use crate::forge::model::{Anchor, ComposeTarget, PrData, PrDetail, PullRequest, Side};
use crate::forge::{self, Forge, ForgeConfig, ForgeError};
use crate::group;
use crate::keymap::{Action, Keymap};
use crate::processor::budget;
use crate::processor::view::{FileView, FlatLine, ViewLine, char_to_byte};
use crate::theme::Theme;
use crate::tree::{FileTree, Layout};
use crate::ui::code_gutter;
use crate::vcs::model::{
    ChangedFile, CommitDetail, CommitInfo, Comparison, FileDiff, LineKind, RevisionId, Scope,
    WorktreeStats,
};
use crate::vcs::{self, Vcs};

use code_view::{CodeView, TextPos};
use compose::{Compose, ComposeKind};
use panes::PaneLayout;
use peek::Peek;
use picker::pr_label;
pub use picker::{
    AgentPicker, BasePicker, BoardAction, BoardAxis, BoardLine, BoardMemory, BoardRow, Descend,
    Picker, PrPicker, RowId, ScopePicker, WorktreeBoard,
};
use pr::PrSession;
use review::{Review, Stamp};
use tree_nav::TreeNav;
use view_cache::ViewCache;
use view_loader::{Context, Fetched, Request, ViewLoader};

/// Which pane the cursor keys act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Tree,
    Code,
}

/// How many branches the board's branch axis lists. Branches are
/// ordered by their tip, so the cap drops only long-dormant ones —
/// and each row costs a rev walk to count. Every branch is still
/// reachable as a comparison base.
const BRANCH_ROWS: usize = 50;

/// How long opening a file waits for its view before the pane says
/// "loading…" instead. Ordinary files compute well inside it and
/// appear without that flash; anything slower must not hold a
/// keystroke hostage.
const VIEW_WAIT: Duration = Duration::from_millis(30);

/// How many files past the tree cursor, and before it, are kept warm.
/// Enough that stepping through a review always lands on a computed
/// view, without computing a changeset nobody will read end to end.
const PREFETCH_AHEAD: usize = 12;
const PREFETCH_BEHIND: usize = 4;

/// Background events handled per frame at most, so a flood of them can
/// never starve the screen.
const EVENTS_PER_FRAME: usize = 256;

/// How long a reload waits for its status scan before the panes say
/// "scanning changes…" instead. A repository of ordinary size answers
/// well inside it, and the new list simply appears.
const SCAN_WAIT: Duration = Duration::from_millis(50);

/// The status bar while a manual refresh scans.
const REFRESHING: &str = "refreshing…";

/// Live-reload bookkeeping: paths the watcher flagged since the last
/// applied refresh (their views are stale), whether git metadata moved
/// (the comparison itself may be stale), and the background status-scan
/// sequencing — results carry the sequence they were started with,
/// stale ones are dropped.
#[derive(Default)]
struct ScanState {
    dirty_paths: HashSet<PathBuf>,
    meta_pending: bool,
    seq: u64,
    inflight: bool,
    /// Events arrived while a scan was running: go again when it lands.
    rescan_needed: bool,
    /// The scan in flight brings a whole new file list — the launch
    /// one, or the comparison the reviewer just switched to: its result
    /// is installed from scratch rather than merged into what is shown.
    list_pending: bool,
    /// The scan in flight is a manual refresh: every view recomputes,
    /// not only the ones the watcher flagged.
    full: bool,
}

impl ScanState {
    /// A manual reload/refresh supersedes any in-flight live refresh.
    fn cancel(&mut self) {
        self.seq += 1;
        self.inflight = false;
        self.rescan_needed = false;
        self.meta_pending = false;
        self.list_pending = false;
        self.full = false;
        self.dirty_paths.clear();
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
}

/// The fetch prompt's offer: which pull request, and the forge's ref
/// for its head — shown, since that is exactly what `y` fetches.
pub struct FetchOffer {
    pub number: u64,
    pub head_ref: String,
}

/// One in-flight forge request: everything about the wait, cleared as a
/// unit when its response (matched by `seq`) lands.
struct ForgeRequest {
    seq: u64,
    /// Where in the code view the mutation acts — the spinner renders on
    /// that row, where the user is looking. `None` for list/load waits.
    spot: Option<ActionSpot>,
    /// Status-bar text for when the request lands ("comment posted", …).
    done_notice: String,
}

/// The code-view row an in-flight forge mutation targets; the renderer
/// puts the waiting spinner right there.
#[derive(Clone)]
pub enum ActionSpot {
    /// The diff line a new inline comment goes under.
    DiffLine {
        path: PathBuf,
        old: Option<u32>,
        new: Option<u32>,
    },
    /// A thread's hint row: replies land there, resolution covers it.
    ThreadHint { key: String },
    /// One comment's author row (deletion).
    CommentHead { id: String },
    /// The conversation's own hint row (general comments).
    ConversationHint,
}

pub struct App {
    vcs: Box<dyn Vcs>,
    pub cmp: Comparison,
    pub keymap: Keymap,
    pub theme: Theme,
    /// Nerd Font file icons in the tree (`icons = true` / `--icons`).
    pub icons: bool,
    /// How much of the terminal a picker panel may cover (`[picker]`).
    pub picker_size: PickerSize,
    pub files: Vec<ChangedFile>,
    pub nav: TreeNav,
    pub code: CodeView,
    pub layout: PaneLayout,
    pub cache: ViewCache,
    review: Review,
    /// Mirror review checks onto the forge's per-file viewed state.
    viewed_sync: bool,
    /// Staleness counter for viewed-state pushes, and the newest push
    /// per path — a reply only acts when it is still the newest.
    viewed_seq: u64,
    viewed_inflight: HashMap<PathBuf, u64>,
    /// The file whose diff is shown — stays put while the cursor is on a
    /// directory row.
    current: Option<usize>,
    /// The pane the cursor keys act on (`h`/`l` or a click switch it).
    focus: Pane,
    /// The `?` keybinding overlay is open; any key closes it.
    help_open: bool,
    /// The open picker overlay (base branch or review scope), if any.
    picker: Option<Picker>,
    /// The open peek (the block under the cursor as it reads now, new
    /// side only), replacing the code pane while set. Modal: it
    /// captures all keys.
    peek: Option<Peek>,
    /// Vim-style count prefix: typed digits repeat the next motion.
    count: Option<usize>,
    /// Search: one independent query per pane (highlights persist until
    /// Esc or `q`)…
    search_tree: String,
    search_code: String,
    /// …and whether `/` input mode is capturing keystrokes — it edits
    /// the focused pane's query; `n`/`N` always follow the focus.
    search_input: bool,
    /// One-shot status message ("yanked 3 lines"); cleared on next key.
    notice: Option<String>,
    /// Event channel shared by the input thread and prefetch workers.
    events_tx: Sender<AppEvent>,
    events_rx: Receiver<AppEvent>,
    /// The workers that compute views off this thread.
    loader: ViewLoader,
    /// The shown file, while its view is still being computed.
    loading: Option<PathBuf>,
    /// Live-reload bookkeeping: what the watcher flagged and where the
    /// background status scan stands.
    scan: ScanState,
    /// Forge integration: the `[forge]` config, the lazily-detected forge
    /// (shared with background fetch threads), and the staleness counter
    /// for forge results (stale sequences are dropped on arrival).
    forge_config: ForgeConfig,
    forge: Option<Arc<dyn Forge>>,
    forge_seq: u64,
    /// The forge request being waited on, if any: its staleness sequence,
    /// where in the code view it acts, and the success notice. One value,
    /// so nothing clears half of it. The spinner animates while set,
    /// driven by a ticker thread that only lives that long
    /// (`spinner_running` is the thread's own kill switch).
    forge_request: Option<ForgeRequest>,
    spinner: usize,
    spinner_running: Arc<AtomicBool>,
    /// The open pull-request session, if any; while set, files and views
    /// come from the forge data instead of the working tree.
    pr: Option<PrSession>,
    /// The commit a single-commit scope reviews, read when the file list
    /// is: its message is the tree's virtual commit entry, and its
    /// subject rides in the status bar.
    scoped_commit: Option<CommitDetail>,
    /// Editor command template ({file}/{line} placeholders).
    editor: String,
    /// The `[agent]` config: sending code to an AI agent pane.
    agent_config: connect::AgentConfig,
    /// Pane id of the last agent a prompt went to: the next `s` aims
    /// there directly, for as long as that pane exists.
    agent_last: Option<String>,
    /// While set, the input thread stops reading the terminal — an
    /// external editor owns it.
    input_paused: Arc<AtomicBool>,
    /// An editor launch requested by the last key, performed by the run
    /// loop (it needs the terminal handle).
    pending_editor: Option<(PathBuf, u32)>,
    /// The language-install prompt: a curated language that could review
    /// the shown file. `y` installs, `n`/Esc declines for the session;
    /// every other key acts normally under it.
    lang_prompt: Option<&'static str>,
    /// Languages declined this session (or whose install failed) — never
    /// re-prompted.
    lang_declined: Vec<&'static str>,
    /// A language install running on a background thread, if any.
    lang_installing: Option<&'static str>,
    /// The fetch prompt: the open pull request's head commit isn't in
    /// the local clone, so its files can't be highlighted. `y` fetches,
    /// `n`/Esc declines for the session; other keys act under it.
    fetch_offer: Option<FetchOffer>,
    /// Pull requests whose fetch was declined (or failed) this session.
    fetch_declined: Vec<u64>,
    /// The pull request being fetched on a background thread, if any.
    fetch_running: Option<u64>,
    /// The in-app comment composer overlay, if open. It captures all
    /// keystrokes while set (like search input).
    compose: Option<Compose>,
    /// Deleting a comment takes `d` twice: the id armed by the first
    /// press. Any other key disarms.
    pending_delete: Option<String>,
    /// The terminal disambiguates modified keys (kitty protocol), so
    /// shift+enter is distinguishable from enter in the composer.
    keyboard_enhanced: bool,
    /// The `[update]` config: whether launch checks for a newer release.
    update_check: bool,
    /// The live watcher's kill switch. Switching worktrees retires the
    /// old watcher and starts one on the new root.
    watcher_alive: Arc<AtomicBool>,
    /// Staleness counter for the review board's background fill.
    board_seq: u64,
    /// The board as it was last left, so `b` reopens on it.
    board_memory: BoardMemory,
    /// The picker's `/` query and whether it is still being typed —
    /// every overlay searches the same way, so the state is one
    /// place rather than one per picker.
    picker_search: String,
    picker_search_input: bool,
    /// Review checks parked per worktree, so bouncing between agents
    /// doesn't lose what you already ticked off in each.
    checks_by_target: HashMap<RowId, Review>,
    /// How the tree arranges the files: review groups (code, tests,
    /// docs…) or plain directories.
    tree_layout: Layout,
    /// Files of the list that are machine-written (lockfiles, codegen):
    /// dimmed in the tree and stepped over by file navigation.
    generated: HashSet<PathBuf>,
    quit: bool,
}

impl App {
    /// An app with its changes loaded: the status scan runs here, before
    /// this returns.
    pub fn new(vcs: Box<dyn Vcs>, base_override: Option<&str>, config: Config) -> Result<App> {
        let mut app = App::build(vcs, base_override, config)?;
        app.reload_now()?;
        Ok(app)
    }

    /// An app whose changes load in the background, for a launch that
    /// never waits on a large repository: past [`SCAN_WAIT`] the first
    /// frame goes up without the file list, and the panes say so until
    /// it arrives.
    pub fn start(vcs: Box<dyn Vcs>, base_override: Option<&str>, config: Config) -> Result<App> {
        let mut app = App::build(vcs, base_override, config)?;
        app.reload()?;
        Ok(app)
    }

    fn build(vcs: Box<dyn Vcs>, base_override: Option<&str>, config: Config) -> Result<App> {
        let cmp = vcs.comparison(base_override)?;
        let (events_tx, events_rx) = channel();
        let loader = ViewLoader::spawn(vcs.root().to_path_buf(), events_tx.clone());
        let app = App {
            vcs,
            cmp,
            keymap: config.keymap,
            theme: config.theme,
            icons: config.icons,
            picker_size: config.picker,
            files: Vec::new(),
            nav: TreeNav::new(&[]),
            code: CodeView::new(),
            layout: PaneLayout::new(),
            cache: ViewCache::new(),
            review: Review::default(),
            viewed_sync: config.viewed_sync,
            viewed_seq: 0,
            viewed_inflight: HashMap::new(),
            current: None,
            focus: Pane::Tree,
            help_open: false,
            picker: None,
            peek: None,
            count: None,
            search_tree: String::new(),
            search_code: String::new(),
            search_input: false,
            notice: None,
            events_tx,
            events_rx,
            loader,
            loading: None,
            scan: ScanState::default(),
            forge_config: config.forge,
            forge: None,
            forge_seq: 0,
            forge_request: None,
            spinner: 0,
            spinner_running: Arc::new(AtomicBool::new(false)),
            pr: None,
            scoped_commit: None,
            editor: config.editor,
            agent_config: config.agent,
            agent_last: None,
            input_paused: Arc::new(AtomicBool::new(false)),
            pending_editor: None,
            lang_prompt: None,
            lang_declined: Vec::new(),
            lang_installing: None,
            fetch_offer: None,
            fetch_declined: Vec::new(),
            fetch_running: None,
            compose: None,
            pending_delete: None,
            keyboard_enhanced: false,
            update_check: config.update.check,
            watcher_alive: Arc::new(AtomicBool::new(true)),
            board_seq: 0,
            board_memory: BoardMemory {
                axis: config.board_first,
                ..BoardMemory::default()
            },
            picker_search: String::new(),
            picker_search_input: false,
            checks_by_target: HashMap::new(),
            tree_layout: config.tree_layout,
            generated: HashSet::new(),
            quit: false,
        };
        Ok(app)
    }

    // --- accessors for the UI ---

    pub fn current_file(&self) -> Option<&ChangedFile> {
        self.current.and_then(|i| self.files.get(i))
    }

    pub fn current_view(&self) -> Option<&FileView> {
        self.current
            .and_then(|i| self.files.get(i))
            .and_then(|f| self.cache.get(&f.path))
    }

    /// The shown file's view is still being computed. Judged by path:
    /// the file that was awaited may have left the changeset since.
    pub fn view_loading(&self) -> bool {
        self.current_view().is_none()
            && self
                .current_file()
                .is_some_and(|file| self.loading.as_deref() == Some(file.path.as_path()))
    }

    /// The file list of the comparison on screen hasn't arrived yet. A
    /// pull request brings its own list, whatever scan is still out.
    pub fn scanning(&self) -> bool {
        self.scan.list_pending && self.pr.is_none()
    }

    pub fn help_open(&self) -> bool {
        self.help_open
    }

    /// The pane the cursor keys act on; its header lights up.
    pub fn focused_pane(&self) -> Pane {
        self.focus
    }

    pub fn picker(&self) -> Option<&Picker> {
        self.picker.as_ref()
    }

    /// The open peek, if any.
    pub fn peek(&self) -> Option<&Peek> {
        self.peek.as_ref()
    }

    /// The language-install prompt to draw, if one is being offered.
    pub fn lang_prompt(&self) -> Option<&'static str> {
        self.lang_prompt
    }

    /// The fetch prompt to draw, if one is being offered.
    pub fn fetch_offer(&self) -> Option<&FetchOffer> {
        self.fetch_offer.as_ref()
    }

    /// The open pull-request session, if any.
    pub fn pr_session(&self) -> Option<&PrSession> {
        self.pr.as_ref()
    }

    /// The open comment composer, if any.
    pub fn compose(&self) -> Option<&Compose> {
        self.compose.as_ref()
    }

    /// Whether shift+enter is distinguishable from enter — decides which
    /// newline key the composer's footer advertises.
    pub fn keyboard_enhanced(&self) -> bool {
        self.keyboard_enhanced
    }

    /// The spinner frame to show while a forge request is in flight.
    pub fn spinner_frame(&self) -> Option<&'static str> {
        const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        self.forge_request
            .is_some()
            .then(|| FRAMES[self.spinner % FRAMES.len()])
    }

    /// The code-view row the in-flight mutation targets, with the current
    /// spinner frame — the diff renderer marks that row.
    pub fn action_spot(&self) -> Option<(&ActionSpot, &'static str)> {
        Some((
            self.forge_request.as_ref()?.spot.as_ref()?,
            self.spinner_frame()?,
        ))
    }

    /// A forge request just started: make sure a ticker thread is
    /// animating the spinner (one at a time; it exits by itself once
    /// nothing is in flight).
    fn start_spinner(&mut self) {
        if self.spinner_running.swap(true, Ordering::Relaxed) {
            return; // already ticking
        }
        let running = Arc::clone(&self.spinner_running);
        let tx = self.events_tx.clone();
        std::thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                if tx.send(AppEvent::Tick).is_err() {
                    return; // app is gone
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }

    /// What a virtual entry stands for — the PR session's conversation,
    /// a scoped commit's message — so file actions can refuse it by
    /// name; `None` for real files.
    pub fn virtual_name(&self, file: &ChangedFile) -> Option<&'static str> {
        match &self.pr {
            Some(_) => pr::is_conversation(file).then_some("conversation"),
            None => {
                (self.scoped_commit.is_some() && commit::is_entry(file)).then_some("commit message")
            }
        }
    }

    /// Is this file index a virtual entry rather than a file?
    pub fn is_virtual(&self, index: usize) -> bool {
        self.files
            .get(index)
            .is_some_and(|file| self.virtual_name(file).is_some())
    }

    /// Tree label for a virtual entry: its name, plus the conversation's
    /// comment count.
    pub fn virtual_label(&self, index: usize) -> String {
        let name = self
            .files
            .get(index)
            .and_then(|file| self.virtual_name(file))
            .unwrap_or_default();
        let count = self.pr.as_ref().map_or(0, |session| {
            session.data.conversation.len()
                + session
                    .data
                    .threads
                    .iter()
                    .filter(|thread| thread.anchor.is_none())
                    .count()
        });
        match count {
            0 => name.to_string(),
            count => format!("{name} ({count})"),
        }
    }

    /// Files under review, leaving out the commit entry: a message is
    /// read, not ticked off, so it never counts toward progress.
    pub fn file_count(&self) -> usize {
        let commit_entry = self.pr.is_none() && self.is_virtual(0);
        self.files.len() - usize::from(commit_entry)
    }

    /// The status bar's comparison segment, e.g. " main ← feature " — or
    /// the open pull request. Also the click target that opens the base
    /// picker (or, in a session, the PR picker).
    pub fn comparison_label(&self) -> String {
        if let Some(session) = &self.pr {
            let detail = &session.data.detail;
            let mut title: String = detail.title.chars().take(40).collect();
            if title.len() < detail.title.len() {
                title.push('…');
            }
            return format!(" #{} {} ", detail.number, title);
        }
        let scope = match &self.cmp.scope {
            Scope::All => String::new(),
            Scope::Committed => " · committed".to_string(),
            Scope::Uncommitted => " · uncommitted".to_string(),
            Scope::Commit(rev) => match &self.scoped_commit {
                Some(commit) => format!(
                    " · {} {}",
                    commit.short_id,
                    picker::fit_summary(commit.summary(), 32)
                ),
                None => format!(" · {}", &rev.0[..rev.0.len().min(7)]),
            },
        };
        format!(
            " {} ← {}{} ",
            self.cmp.base_label, self.cmp.work_label, scope
        )
    }

    pub fn pending_count(&self) -> Option<usize> {
        self.count
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// The focused pane's search query (what `/` edits and `n` follows).
    pub fn search_query(&self) -> &str {
        match self.focus {
            Pane::Tree => &self.search_tree,
            Pane::Code => &self.search_code,
        }
    }

    fn search_query_mut(&mut self) -> &mut String {
        match self.focus {
            Pane::Tree => &mut self.search_tree,
            Pane::Code => &mut self.search_code,
        }
    }

    /// The tree's own query — highlighted in the file list.
    pub fn tree_search(&self) -> &str {
        &self.search_tree
    }

    /// The code view's own query — highlighted in the diff.
    pub fn code_search(&self) -> &str {
        &self.search_code
    }

    pub fn search_input(&self) -> bool {
        self.search_input
    }

    pub fn is_checked(&self, file_index: usize) -> bool {
        self.files
            .get(file_index)
            .is_some_and(|f| self.review.contains(&f.path))
    }

    /// A machine-written file (lockfile, codegen output).
    pub fn is_generated(&self, file_index: usize) -> bool {
        self.files
            .get(file_index)
            .is_some_and(|f| self.generated.contains(&f.path))
    }

    /// The file was checked off, then changed underneath the check.
    pub fn is_changed_since_check(&self, file_index: usize) -> bool {
        self.files
            .get(file_index)
            .is_some_and(|f| self.review.is_changed(&f.path))
    }

    /// Checked files among the reviewable ones (see [`Self::reviewable_count`]).
    pub fn checked_count(&self) -> usize {
        let reviewable = self
            .files
            .iter()
            .filter(|f| !self.generated.contains(&f.path));
        self.review.count_in(reviewable)
    }

    /// The files progress counts toward: generated ones never need a
    /// review, so they are neither part of the total nor of the count.
    pub fn reviewable_count(&self) -> usize {
        self.file_count() - self.generated.len()
    }

    /// Rows of the current view's flattening — the code cursor's range.
    fn view_len(&self) -> usize {
        self.current_view().map_or(0, FileView::flat_len)
    }

    /// Visible rows of the tree / code panes, for cursor clamping.
    fn tree_viewport(&self) -> usize {
        self.layout.tree_area.height as usize
    }

    fn code_viewport(&self) -> usize {
        self.layout.code_area.height as usize
    }

    /// The flattened view row under the code cursor.
    fn line_at_cursor(&self) -> Option<FlatLine<'_>> {
        self.current_view()?.flat_lines().nth(self.code.cursor)
    }

    /// UI copy: "pull request" or "merge request", once a forge is known.
    pub(crate) fn noun(&self) -> &'static str {
        self.forge
            .as_ref()
            .map_or("pull request", |forge| forge.pr_noun())
    }

    /// Where the reviewer is, for restoring after the file list moves:
    /// the shown file's path and the new-side line under the cursor.
    fn current_anchor(&self) -> (Option<PathBuf>, Option<u32>) {
        let path = self.current_file().map(|f| f.path.clone());
        let lineno = match self.current_view() {
            Some(view) => view.lineno_at(self.code.cursor),
            // Still computing: where the cursor was headed.
            None => self.code.pending_anchor,
        };
        (path, lineno)
    }

    /// Called by the renderer once geometry is known.
    pub fn apply_pending_center(&mut self) {
        // No rows to center on while the view is still computing.
        if self.current_view().is_none() {
            return;
        }
        let viewport = self.code_viewport();
        let len = self.view_len();
        self.code.apply_pending_center(viewport, len);
    }

    /// `--pr`: queue a pull-request load before the event loop starts;
    /// the result is picked up on the first turns of [`Self::run`].
    pub fn open_pr_at_start(&mut self, number: u64) {
        self.open_pr(number);
    }

    // --- event loop ---

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        self.keyboard_enhanced = push_keyboard_enhancement();
        spawn_input_thread(self.events_tx.clone(), Arc::clone(&self.input_paused));
        spawn_watcher_thread(
            self.events_tx.clone(),
            self.vcs.root().to_path_buf(),
            Arc::clone(&self.watcher_alive),
        );
        if self.update_check {
            crate::update::spawn_launch_check(self.events_tx.clone());
        }
        // One frame per input event, so every key and click is handled
        // against the frame the user saw; background results that piled
        // up meanwhile share a frame, and one that changes nothing on
        // screen — a view for a file that isn't shown — costs none.
        let mut redraw = true;
        let mut held: Option<AppEvent> = None;
        while !self.quit {
            if std::mem::take(&mut redraw) {
                self.update_lang_prompt();
                terminal.draw(|frame| crate::ui::draw(frame, self))?;
            }
            let mut event = Some(match held.take() {
                Some(event) => event,
                None => self.events_rx.recv()?,
            });
            let mut handled = 0;
            while let Some(now) = event.take() {
                redraw |= self.dispatch(now);
                handled += 1;
                if handled == EVENTS_PER_FRAME {
                    break;
                }
                match self.events_rx.try_recv() {
                    Ok(input @ AppEvent::Input(_)) => held = Some(input),
                    Ok(next) => event = Some(next),
                    Err(_) => {}
                }
            }
            // Editor launches run here, not in the key handler: the
            // terminal must be handed over and re-initialized around them.
            if let Some((path, line)) = self.pending_editor.take() {
                self.open_editor(terminal, &path, line);
                redraw = true;
            }
        }
        if self.keyboard_enhanced {
            pop_keyboard_enhancement();
        }
        Ok(())
    }

    /// Handle one event; whether the screen may have changed.
    fn dispatch(&mut self, event: AppEvent) -> bool {
        let result = match event {
            AppEvent::Input(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                self.handle_key(key)
            }
            AppEvent::Input(Event::Mouse(mouse)) => self.handle_mouse(mouse),
            AppEvent::Input(_) => Ok(()), // resize etc. — redraw on next loop
            AppEvent::ViewReady {
                stamp,
                path,
                result,
            } => return self.on_view_ready(stamp, path, result),
            AppEvent::FsChanged { paths, meta } => {
                self.on_fs_changed(paths, meta);
                Ok(())
            }
            AppEvent::BoardAgentsReady { seq, agents } => {
                self.on_board_agents(seq, agents);
                Ok(())
            }
            AppEvent::BoardStatsReady { seq, row, stats } => {
                self.on_board_stats(seq, row, stats);
                Ok(())
            }
            AppEvent::StatusReady { seq, result } => self.on_status_ready(seq, result),
            AppEvent::PrListReady { seq, result } => {
                self.on_pr_list_ready(seq, result);
                Ok(())
            }
            AppEvent::PrReady { seq, result } => self.on_pr_ready(seq, result),
            AppEvent::PrPosted { seq, result } => self.on_pr_posted(seq, result),
            AppEvent::ViewedSynced {
                seq,
                path,
                viewed,
                result,
            } => {
                self.on_viewed_synced(seq, path, viewed, result);
                Ok(())
            }
            AppEvent::LangProgress(line) => {
                self.notice = Some(line);
                Ok(())
            }
            AppEvent::LangInstalled { name, result } => self.on_lang_installed(name, result),
            AppEvent::PrFetched { number, result } => self.on_pr_fetched(number, result),
            AppEvent::UpdateAvailable { version } => {
                // Never clobber a notice in use — loading states,
                // errors and prompts all matter more.
                if self.notice.is_none() {
                    self.notice = Some(format!("drift {version} is out — run: drift update"));
                }
                Ok(())
            }
            AppEvent::Tick => {
                if self.forge_request.is_some() {
                    self.spinner = self.spinner.wrapping_add(1);
                } else {
                    // The wait ended: let the ticker thread die.
                    self.spinner_running.store(false, Ordering::Relaxed);
                }
                Ok(())
            }
        };
        // After startup, failures (e.g. git during a rebase) surface in
        // the status bar instead of exiting the app.
        if let Err(err) = result {
            self.notice = Some(format!("error: {err:#}"));
        }
        true
    }

    /// A view computed in the background landed. Only the shown file's
    /// is worth a frame; the rest just wait in the cache.
    fn on_view_ready(
        &mut self,
        stamp: u64,
        path: PathBuf,
        result: Result<FileView, String>,
    ) -> bool {
        if !self.cache.accepts(stamp, &path) {
            return false; // computed from a state that is gone
        }
        let shown = self.current_file().map(|file| file.path.clone());
        let is_shown = shown.as_deref() == Some(path.as_path());
        match result {
            Ok(view) => self.cache.insert(path, view, shown.as_deref()),
            // A failure is news only for the file being waited on; any
            // other computes again, and says why, when it is opened.
            Err(err) if is_shown && self.cache.get(&path).is_none() => {
                self.notice = Some(format!("error: {err}"));
            }
            Err(_) => {}
        }
        if is_shown {
            self.loading = None;
            let anchor = self.code.pending_anchor.take();
            self.reanchor_cursor(anchor);
        }
        is_shown
    }

    /// Suspend the TUI, run the editor on the file, and restore. The
    /// input thread is paused for the duration so the editor gets every
    /// keystroke; any resulting file change comes back via live reload.
    fn open_editor(&mut self, terminal: &mut DefaultTerminal, path: &Path, line: u32) {
        let Some(mut command) = editor_command(&self.editor, path, line) else {
            self.notice = Some(format!("invalid editor command '{}'", self.editor));
            return;
        };
        self.input_paused.store(true, Ordering::Relaxed);
        // The input thread notices the pause within one poll interval;
        // wait that out so it can't race the editor for the terminal.
        std::thread::sleep(Duration::from_millis(INPUT_POLL_MS + 20));
        if self.keyboard_enhanced {
            pop_keyboard_enhancement();
        }
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
        ratatui::restore();
        let status = command.status();
        *terminal = ratatui::init();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
        if self.keyboard_enhanced {
            self.keyboard_enhanced = push_keyboard_enhancement();
        }
        self.input_paused.store(false, Ordering::Relaxed);
        if let Err(err) = status {
            let program = command.get_program().to_string_lossy().into_owned();
            self.notice = Some(format!("cannot run '{program}': {err}"));
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if self.help_open {
            self.help_open = false;
            self.count = None;
            return Ok(());
        }
        if self.picker.is_some() {
            return self.handle_picker_key(key.code);
        }
        if self.compose.is_some() {
            self.handle_compose_key(key);
            return Ok(());
        }
        if self.peek.is_some() {
            self.handle_peek_key(key);
            return Ok(());
        }
        // `/` input mode captures keystrokes; the cursor follows matches
        // live, yazi-style. Enter keeps the matches, Esc cancels.
        if self.search_input {
            match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.quit = true;
                }
                KeyCode::Esc => {
                    self.search_input = false;
                    self.search_query_mut().clear();
                }
                KeyCode::Enter => self.search_input = false,
                KeyCode::Backspace => {
                    self.search_query_mut().pop();
                    self.jump_to_first_match()?;
                }
                KeyCode::Char(c) => {
                    self.search_query_mut().push(c);
                    self.jump_to_first_match()?;
                }
                _ => {}
            }
            return Ok(());
        }
        // The prompts claim only their advertised keys; everything else
        // keeps working under them (they're offers, not modals).
        if let Some(number) = self.fetch_offer.as_ref().map(|offer| offer.number) {
            match key.code {
                KeyCode::Char('y') => {
                    self.start_pr_fetch(number);
                    return Ok(());
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.fetch_declined.push(number);
                    self.fetch_offer = None;
                    return Ok(());
                }
                _ => {}
            }
        }
        if let Some(name) = self.lang_prompt {
            match key.code {
                KeyCode::Char('y') => {
                    self.start_lang_install(name);
                    return Ok(());
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.lang_declined.push(name);
                    self.lang_prompt = None;
                    return Ok(());
                }
                _ => {}
            }
        }
        // Vim-style count prefix: digits accumulate and repeat the next
        // motion (`10j`). A bare `0` only counts once a prefix started.
        if let KeyCode::Char(digit @ '0'..='9') = key.code
            && !(digit == '0' && self.count.is_none())
        {
            let digit = digit as usize - '0' as usize;
            self.count = Some((self.count.unwrap_or(0) * 10 + digit).min(9999));
            return Ok(());
        }
        self.notice = None;
        // Any non-digit key consumes the count; motions repeat by it.
        let explicit_count = self.count.is_some();
        let count = self.count.take().unwrap_or(1).max(1) as isize;
        // Esc only cancels things (visual mode, search highlights); it
        // never quits.
        if key.code == KeyCode::Esc {
            self.code.select_anchor = None;
            self.search_tree.clear();
            self.search_code.clear();
            return Ok(());
        }
        // Comment rows carry a fixed micro-map (like the picker): the
        // keys their hint rows advertise act on the comment or thread
        // under the cursor, shadowing the global bindings there. A
        // pending delete survives exactly one keypress.
        let pending_delete = self.pending_delete.take();
        if self.pr.is_some()
            && self.focus == Pane::Code
            && self.handle_comment_key(key.code, pending_delete)
        {
            return Ok(());
        }
        let Some(action) = self.keymap.action_for(key.code, key.modifiers) else {
            return Ok(());
        };
        match action {
            // In visual mode `q` leaves the mode, like Esc — it must not
            // quit the app mid-selection.
            Action::Quit if self.code.select_anchor.is_some() => {
                self.code.select_anchor = None;
            }
            // Likewise with search highlights active: `q` steps back to
            // normal instead of quitting.
            Action::Quit if !self.search_tree.is_empty() || !self.search_code.is_empty() => {
                self.search_tree.clear();
                self.search_code.clear();
            }
            Action::Quit => self.quit = true,
            Action::Help => self.help_open = true,
            // Focusing the tree reveals it when hidden.
            Action::FocusTree => {
                self.layout.tree_visible = true;
                self.focus = Pane::Tree;
            }
            Action::FocusCode => self.focus = Pane::Code,
            Action::NextFile => self.move_file(count)?,
            Action::PrevFile => self.move_file(-count)?,
            Action::ToggleDir => {
                if !self.load_withheld()? {
                    self.nav.toggle_dir();
                }
            }
            Action::GroupFiles => self.toggle_grouping()?,
            Action::CursorDown => self.move_focused(count)?,
            Action::CursorUp => self.move_focused(-count)?,
            Action::JumpDown => self.move_focused(15 * count)?,
            Action::JumpUp => self.move_focused(-15 * count)?,
            Action::JumpTop => {
                let target = if explicit_count {
                    count as usize - 1
                } else {
                    0
                };
                self.jump_focused(target)?;
            }
            Action::JumpBottom => {
                let target = if explicit_count {
                    count as usize - 1
                } else {
                    usize::MAX
                };
                self.jump_focused(target)?;
            }
            Action::ScopeWiden => self.adjust_scope(count)?,
            Action::ScopeNarrow => self.adjust_scope(-count)?,
            Action::Peek => self.open_peek(),
            Action::Search => {
                self.search_query_mut().clear();
                self.search_input = true;
            }
            Action::NextMatch => self.jump_match(1)?,
            Action::PrevMatch => self.jump_match(-1)?,
            Action::ToggleCollapse => {
                self.cache.expand_unchanged = !self.cache.expand_unchanged;
                self.reload_current_view()?;
            }
            Action::ToggleCommentFold => {
                self.cache.comment_fold = !self.cache.comment_fold;
                self.reload_current_view()?;
            }
            Action::ToggleThread => self.toggle_thread()?,
            Action::ToggleTree => {
                self.layout.tree_visible = !self.layout.tree_visible;
                // A hidden pane can't hold the focus.
                if !self.layout.tree_visible {
                    self.focus = Pane::Code;
                }
            }
            Action::CheckFile => self.toggle_check()?,
            Action::UncheckLast => self.uncheck_last()?,
            Action::Visual => self.code.toggle_visual(),
            Action::Yank => self.yank(),
            Action::AgentSend => self.request_agent_send(),
            Action::CopyPath => self.copy_path(),
            Action::GrowTree => self.layout.resize(2 * count),
            Action::ShrinkTree => self.layout.resize(-2 * count),
            Action::PickBoard | Action::PickScope if self.pr.is_some() => {
                self.notice = Some("in a pull request — p picks another or exits".to_string());
            }
            Action::PickBoard => self.open_board(),
            Action::PickScope => self.open_scope_picker(),
            Action::PickPr => self.open_pr_picker(),
            Action::Comment => self.request_comment(false),
            Action::CommentGeneral => self.request_comment(true),
            Action::Refresh => match self.pr.as_ref().map(|s| s.data.detail.number) {
                Some(number) => self.open_pr(number),
                None => self.refresh()?,
            },
            Action::OpenEditor => self.request_editor(),
        }
        Ok(())
    }

    /// Is the position on the status bar's comparison segment? The status
    /// bar is the single row below the main area.
    fn on_comparison_label(&self, position: Position) -> bool {
        let status_row = self.layout.main_area.y + self.layout.main_area.height;
        position.y == status_row && (position.x as usize) < self.comparison_label().chars().count()
    }

    /// Queue the shown file for the editor, at the cursor's line.
    fn request_editor(&mut self) {
        let Some(file) = self.current_file() else {
            self.notice = Some("no file to open".to_string());
            return;
        };
        if let Some(name) = self.virtual_name(file) {
            self.notice = Some(format!("the {name} is not a file"));
            return;
        }
        let path = self.vcs.root().join(&file.path);
        let line = self
            .current_view()
            .and_then(|view| view.lineno_at(self.code.cursor))
            .unwrap_or(1);
        self.pending_editor = Some((path, line));
    }

    /// Peek keys go through the keymap so rebinds carry over: the
    /// motions move the overlay's cursor (with vim-style counts, like
    /// the main view), the scope keys walk the chain of enclosing
    /// blocks, and quit/peek (plus Esc) close the overlay.
    fn handle_peek_key(&mut self, key: KeyEvent) {
        let action = self.keymap.action_for(key.code, key.modifiers);
        if key.code == KeyCode::Esc || matches!(action, Some(Action::Quit) | Some(Action::Peek)) {
            self.peek = None;
            self.count = None;
            return;
        }
        if let KeyCode::Char(digit @ '0'..='9') = key.code
            && !(digit == '0' && self.count.is_none())
        {
            let digit = digit as usize - '0' as usize;
            self.count = Some((self.count.unwrap_or(0) * 10 + digit).min(9999));
            return;
        }
        let explicit_count = self.count.is_some();
        let count = self.count.take().unwrap_or(1).max(1) as isize;
        let Some(peek) = &mut self.peek else { return };
        match action {
            Some(Action::CursorDown) => peek.move_by(count),
            Some(Action::CursorUp) => peek.move_by(-count),
            Some(Action::JumpDown) => peek.move_by(15 * count),
            Some(Action::JumpUp) => peek.move_by(-15 * count),
            // `10G`/`10g` jump to file line 10, clamped into the block.
            Some(Action::JumpTop) | Some(Action::JumpBottom) if explicit_count => {
                peek.to_line(count as u32);
            }
            Some(Action::JumpTop) => peek.to_top(),
            Some(Action::JumpBottom) => peek.to_bottom(),
            Some(Action::ScopeWiden) => (0..count).for_each(|_| peek.widen()),
            Some(Action::ScopeNarrow) => (0..count).for_each(|_| peek.narrow()),
            _ => {}
        }
    }

    /// Open the peek overlay on the block enclosing the cursor's line —
    /// computed on demand from the new-side source, nothing cached.
    fn open_peek(&mut self) {
        let Some(file) = self.current_file().cloned() else {
            self.notice = Some("no file to peek at".to_string());
            return;
        };
        if let Some(name) = self.virtual_name(&file) {
            self.notice = Some(format!("the {name} is not a file"));
            return;
        }
        let Some(line) = self
            .current_view()
            .and_then(|view| view.lineno_at(self.code.cursor))
        else {
            self.notice = Some("no line to peek at".to_string());
            return;
        };
        // The peek parses on this thread, and a source past the parse
        // budget wouldn't be parsed for its own view either.
        let too_large = |bytes: u64| bytes > budget::MAX_PARSE_BYTES as u64;
        if self.pr.is_none()
            && self
                .vcs
                .content_size(&self.cmp, &file)
                .is_some_and(too_large)
        {
            self.notice = Some("file too large to peek into".to_string());
            return;
        }
        let Some((diff, source)) = self.peek_sources(&file) else {
            self.notice = Some("no new-side content to peek at".to_string());
            return;
        };
        if too_large(source.len() as u64) {
            self.notice = Some("file too large to peek into".to_string());
            return;
        }
        match crate::processor::peek::peek(&file.path, &source, &diff, line) {
            Some(view) => self.peek = Some(Peek::new(view, line)),
            None => self.notice = Some("no enclosing block here".to_string()),
        }
    }

    /// The diff and new-side source the peek resolves against — the
    /// working tree, or the PR head while a session is open (mirroring
    /// how the views themselves are computed).
    fn peek_sources(&self, file: &ChangedFile) -> Option<(FileDiff, String)> {
        let (mut diff, source) = match &self.pr {
            Some(session) => {
                let pr_file = session
                    .data
                    .files
                    .iter()
                    .find(|f| f.changed.path == file.path)?;
                let head = RevisionId(session.data.detail.head_sha.clone());
                (
                    pr_file.diff.clone(),
                    self.vcs.file_at_revision(&head, &file.path)?,
                )
            }
            None => (
                self.vcs.file_diff(&self.cmp, file).ok()?,
                view_cache::new_side_source(file, self.vcs.as_ref(), &self.cmp)?,
            ),
        };
        crate::processor::tabs::expand_diff(&mut diff);
        Some((diff, crate::processor::tabs::expand_tabs_owned(source)))
    }

    /// Picker keys are a fixed modal micro-map: j/k/arrows move, Enter
    /// selects, Esc/q cancel — plus h/l on the board, which nests.
    /// Choosing a base returns to the board, whose counts are stated
    /// against it; choosing a scope applies it.
    fn handle_picker_key(&mut self, code: KeyCode) -> Result<()> {
        // `/` input claims every key while it is up, the way it does in
        // the panes: the cursor follows matches live, Enter keeps the
        // query for n/N, Esc drops it.
        if self.picker_search_input {
            match code {
                KeyCode::Esc => {
                    self.picker_search.clear();
                    self.picker_search_input = false;
                }
                KeyCode::Enter => self.picker_search_input = false,
                KeyCode::Backspace => {
                    self.picker_search.pop();
                    self.jump_picker_match(0, 1);
                }
                KeyCode::Char(c) => {
                    self.picker_search.push(c);
                    self.jump_picker_match(0, 1);
                }
                _ => {}
            }
            return Ok(());
        }
        // Vim-style count prefix, as in the panes: digits accumulate
        // and repeat the next motion (`10j`, `12G`). A bare `0` only
        // counts once a prefix started.
        if let KeyCode::Char(digit @ '0'..='9') = code
            && !(digit == '0' && self.count.is_none())
        {
            let digit = digit as usize - '0' as usize;
            self.count = Some((self.count.unwrap_or(0) * 10 + digit).min(9999));
            return Ok(());
        }
        let line = self.count.take();
        let count = line.unwrap_or(1).max(1) as isize;
        match code {
            KeyCode::Esc | KeyCode::Char('q') => {
                // Remembered on dismissal too: `b` is a glance, and
                // glancing twice should land in the same place.
                if let Some(Picker::Board(board)) = self.picker.take() {
                    self.remember_board(&board);
                }
                self.picker = None;
                self.clear_picker_search();
            }
            // `b` opened the board; pressing it again flips the axis,
            // worktrees ↔ branches, each keeping its own place.
            KeyCode::Char('b') if self.board_open() => self.switch_board_axis(),
            // Only the board nests, so only the board answers h/l. `l`
            // carries the whole descent: it folds a worktree row either
            // way, and on a scope — where there is nothing left to open
            // — it selects, so walking in never needs a second key.
            // `h` always folds, from a scope line as well as the row.
            KeyCode::Char('l') | KeyCode::Right if self.board_open() => {
                let descend = match &self.picker {
                    Some(Picker::Board(board)) => board.descend(),
                    _ => None,
                };
                match descend {
                    Some(Descend::Fold(expand)) => self.toggle_board_row(expand),
                    Some(Descend::Choose) => {
                        if let Some(Picker::Board(board)) = self.picker.take() {
                            self.remember_board(&board);
                            self.clear_picker_search();
                            self.choose_board_line(board)?;
                        }
                    }
                    None => {}
                }
            }
            KeyCode::Char('h') | KeyCode::Left if self.board_open() => self.toggle_board_row(false),
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(picker) = &mut self.picker {
                    picker.move_cursor(-count);
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(picker) = &mut self.picker {
                    picker.move_cursor(count);
                }
            }
            // `g`/`G` are the first and last line, or the line a count
            // names — `12G` as in vim, and `12g` likewise, since the
            // picker has no second `g` to wait for.
            KeyCode::Char('g') | KeyCode::Home => {
                if let Some(picker) = &mut self.picker {
                    picker.set_cursor(line.map_or(0, |line| line.saturating_sub(1)));
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                if let Some(picker) = &mut self.picker {
                    let last = picker.len().saturating_sub(1);
                    picker.set_cursor(line.map_or(last, |line| line.saturating_sub(1)));
                }
            }
            KeyCode::Char('/') => {
                self.picker_search.clear();
                self.picker_search_input = true;
            }
            KeyCode::Char('n') => self.jump_picker_match(count, 1),
            KeyCode::Char('N') => self.jump_picker_match(count, -1),
            KeyCode::Enter => {
                // On the board Enter is `l`: a row folds either way,
                // open or closed, because the key that opened a row is
                // the one you reach for to close it — and what the row
                // itself would have picked is the first line inside it.
                // Everything that nests nothing still takes the line.
                if let Some(Picker::Board(board)) = &self.picker
                    && let Some(Descend::Fold(expand)) = board.descend()
                {
                    self.toggle_board_row(expand);
                    return Ok(());
                }
                self.clear_picker_search();
                match self.picker.take() {
                    Some(Picker::Board(board)) => {
                        self.remember_board(&board);
                        self.choose_board_line(board)?;
                    }
                    Some(Picker::Base(picker)) => {
                        let base = picker.branches[picker.cursor].clone();
                        if self.set_base(&base)? {
                            self.open_board();
                        }
                    }
                    Some(Picker::Scope(picker)) => {
                        let scope = picker.entries[picker.cursor].0.clone();
                        self.set_scope(scope)?;
                    }
                    Some(Picker::Pr(picker)) => {
                        if picker.back && picker.cursor == 0 {
                            self.leave_pr_session()?;
                        } else if let Some(item) =
                            picker.items.get(picker.cursor - usize::from(picker.back))
                        {
                            self.open_pr(item.number);
                        }
                    }
                    Some(Picker::Agent(picker)) if picker.cursor < picker.targets.len() => {
                        self.open_agent_compose(picker.targets, picker.cursor, picker.ctx);
                    }
                    Some(Picker::Agent(_)) => {}
                    None => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Open the review board: every worktree of this repo, or every
    /// branch of it, most recently committed first. Rows go up
    /// immediately with what refs alone can say; agents and counts fill
    /// in from a background thread, because a status scan per worktree
    /// is far too slow to hold a panel open on.
    fn open_board(&mut self) {
        let worktrees = match self.vcs.worktrees() {
            Ok(worktrees) => worktrees,
            Err(err) => {
                self.notice = Some(format!("cannot list worktrees: {err}"));
                Vec::new()
            }
        };
        // Branch rows are built even when the worktree axis is up: `b`
        // must flip instantly, and a ref walk is cheap next to the
        // counting that follows.
        let branches = self.vcs.branch_tips().unwrap_or_default();
        self.board_seq += 1;
        let seq = self.board_seq;
        let root = self.canonical_root();
        let worktrees: Vec<BoardRow> = worktrees
            .into_iter()
            .map(|info| BoardRow::from_worktree(info, &root))
            .collect();
        let branches: Vec<BoardRow> = branches
            .into_iter()
            .take(BRANCH_ROWS)
            .map(|info| BoardRow::from_branch(info, &self.cmp.work_label))
            .collect();
        let ids: Vec<RowId> = worktrees
            .iter()
            .chain(branches.iter())
            .map(|row| row.id.clone())
            .collect();
        let mut board = WorktreeBoard::new(worktrees, branches, self.board_memory.axis, seq);
        self.restore_axis(&mut board);
        self.picker = Some(Picker::Board(board));

        let tx = self.events_tx.clone();
        let agent_config = self.agent_config.clone();
        let base = self.cmp.base_label.clone();
        let scan_root = self.vcs.root().to_path_buf();
        std::thread::spawn(move || {
            // Agents first: one CLI round-trip, and the column readers
            // care about most. Counts then stream in per row.
            if let Some(bridge) = connect::detect(&agent_config)
                && let Ok(agents) = bridge.board_agents()
            {
                let _ = tx.send(AppEvent::BoardAgentsReady { seq, agents });
            }
            for id in ids {
                let stats = match &id {
                    RowId::Worktree(path) => vcs::worktree_stats(path, &base),
                    RowId::Branch(name) => vcs::branch_stats(&scan_root, &base, name),
                };
                if let Some(stats) = stats
                    && tx
                        .send(AppEvent::BoardStatsReady {
                            seq,
                            row: id,
                            stats,
                        })
                        .is_err()
                {
                    return;
                }
            }
        });
    }

    fn on_board_agents(&mut self, seq: u64, agents: Vec<AgentTarget>) {
        if let Some(Picker::Board(board)) = &mut self.picker
            && board.seq == seq
        {
            board.set_agents(&agents);
        }
    }

    fn on_board_stats(&mut self, seq: u64, row: RowId, stats: WorktreeStats) {
        if let Some(Picker::Board(board)) = &mut self.picker
            && board.seq == seq
        {
            board.set_stats(&row, stats);
        }
    }

    /// Move the cursor to a `/` match: `count` matches on from where
    /// the cursor is (`step` +1 forwards, -1 back), or — while the
    /// query is still being typed, `count` 0 — to the first match from
    /// the top, so the list settles as the query narrows.
    fn jump_picker_match(&mut self, count: isize, step: isize) {
        let query = self.picker_search.clone();
        let Some(picker) = &mut self.picker else {
            return;
        };
        if query.is_empty() {
            return;
        }
        if count == 0 {
            if let Some(index) = picker.find(&query, 0, 1) {
                picker.set_cursor(index);
            }
            return;
        }
        let len = picker.len().max(1) as isize;
        for _ in 0..count {
            let from = (picker.cursor() as isize + step).rem_euclid(len) as usize;
            let Some(index) = picker.find(&query, from, step) else {
                break;
            };
            picker.set_cursor(index);
        }
    }

    /// The picker's `/` query, for the panel caption. Empty when there
    /// is none to show.
    pub fn picker_search(&self) -> &str {
        &self.picker_search
    }

    /// Whether the picker's `/` query is still being typed — the
    /// caption shows a cursor while it is.
    pub fn picker_search_input(&self) -> bool {
        self.picker_search_input
    }

    /// A picker is going away: its `/` query goes with it, since the
    /// next list is a different set of lines.
    fn clear_picker_search(&mut self) {
        self.picker_search.clear();
        self.picker_search_input = false;
    }

    /// Remember the board for the next `b`: the axis that was up and
    /// that axis's own place.
    fn remember_board(&mut self, board: &WorktreeBoard) {
        self.board_memory.axis = board.axis;
        self.board_memory.set(board.axis, board.remember());
    }

    /// Flip the board to its other axis, worktrees ↔ branches, keeping
    /// each list's place: the axis you leave is remembered exactly as
    /// the board itself is remembered across opens.
    fn switch_board_axis(&mut self) {
        let Some(Picker::Board(mut board)) = self.picker.take() else {
            return;
        };
        self.board_memory.set(board.axis, board.remember());
        board.axis = board.axis.other();
        self.board_memory.axis = board.axis;
        board.open_on_current();
        self.restore_axis(&mut board);
        self.picker = Some(Picker::Board(board));
    }

    /// Reopen an axis where it was left: the rows that were expanded
    /// open again, and the cursor returns to the line it was on. Their
    /// commits are re-read rather than remembered — a stale list is
    /// exactly what you came back to check.
    fn restore_axis(&self, board: &mut WorktreeBoard) {
        for id in self.board_memory.axis(board.axis).expanded.clone() {
            let commits = self.row_commits(&id);
            board.expand(&id, Some(commits));
        }
        board.reflow();
        if let Some(mark) = &self.board_memory.axis(board.axis).cursor {
            board.place_cursor(mark);
        }
    }

    /// One row's commits against the current base, for a row being
    /// opened: one rev walk, cheap enough to do inline.
    fn row_commits(&self, id: &RowId) -> Vec<CommitInfo> {
        let base = self.cmp.base_label.clone();
        match id {
            // A worktree is read through its own provider handle: the
            // base may resolve differently there.
            RowId::Worktree(path) => vcs::detect(path)
                .ok()
                .and_then(|vcs| {
                    let cmp = vcs.comparison(Some(&base)).ok()?;
                    vcs.commits(&cmp).ok()
                })
                .unwrap_or_default(),
            RowId::Branch(name) => self
                .vcs
                .comparison_at(Some(&base), name)
                .ok()
                .and_then(|cmp| self.vcs.commits(&cmp).ok())
                .unwrap_or_default(),
        }
    }

    /// Expand or collapse the board row under the cursor. Commits are
    /// read on first expand, and only for the row being opened.
    fn toggle_board_row(&mut self, expand: bool) {
        let Some(Picker::Board(board)) = &self.picker else {
            return;
        };
        let Some(index) = board.row_at_cursor() else {
            return;
        };
        let id = board.rows()[index].id.clone();
        let commits = match expand && board.rows()[index].commits.is_empty() {
            true => Some(self.row_commits(&id)),
            false => None,
        };
        let Some(Picker::Board(board)) = &mut self.picker else {
            return;
        };
        match expand {
            true => board.expand(&id, commits),
            false => board.collapse(&id),
        }
        board.reflow();
    }

    /// Review whatever a board row is about, optionally narrowed to one
    /// scope: a worktree's working copy, or a branch at its tip.
    fn review_row(&mut self, id: &RowId, scope: Option<Scope>) -> Result<()> {
        match id {
            RowId::Worktree(path) => self.switch_worktree(&path.clone(), scope),
            RowId::Branch(name) => self.review_branch(&name.clone(), scope),
        }
    }

    /// Review a branch at its tip. No checkout and no worktree switch:
    /// every worktree of a repo shares its objects, so the branch is
    /// read where drift already sits — which is why only committed work
    /// is in scope, the working copy beside drift being someone else's.
    fn review_branch(&mut self, branch: &str, scope: Option<Scope>) -> Result<()> {
        let cmp = match self.vcs.comparison_at(Some(&self.cmp.base_label), branch) {
            Ok(cmp) => cmp,
            Err(err) => {
                self.notice = Some(format!("cannot review {branch}: {err}"));
                return Ok(());
            }
        };
        self.take_checks(RowId::Branch(branch.to_string()));
        self.cmp = cmp;
        if let Some(scope) = scope {
            self.cmp.scope = scope;
        }
        self.cache.bump();
        self.reload()
    }

    /// What the review checks on screen belong to. Ticks are parked per
    /// target, so bouncing between agents — or between a branch and the
    /// worktree that has it checked out — doesn't lose what you already
    /// ticked off in each.
    fn review_target(&self) -> RowId {
        match self.cmp.work.is_some() {
            true => RowId::Branch(self.cmp.work_label.clone()),
            false => RowId::Worktree(self.canonical_root()),
        }
    }

    /// Park the checks of the review on screen and take `next`'s.
    fn take_checks(&mut self, next: RowId) {
        let current = self.review_target();
        if current == next {
            return;
        }
        self.checks_by_target
            .insert(current, std::mem::take(&mut self.review));
        self.review = self.checks_by_target.remove(&next).unwrap_or_default();
    }

    /// Review a worktree's working copy: swap the provider, restart the
    /// file watcher on the new root, and park the review checks under
    /// the old target so coming back restores them. The worktree drift
    /// already has open needs a fresh comparison too while a branch
    /// review is on screen — that one reads the branch's tip, not HEAD.
    fn switch_worktree(&mut self, path: &Path, scope: Option<Scope>) -> Result<()> {
        let target = RowId::Worktree(path.to_path_buf());
        if self.review_target() != target {
            let vcs = match *path != self.canonical_root() {
                true => match vcs::detect(path) {
                    Ok(vcs) => Some(vcs),
                    Err(err) => {
                        self.notice = Some(format!("cannot open {}: {err}", path.display()));
                        return Ok(());
                    }
                },
                false => None,
            };
            let reader = vcs.as_deref().unwrap_or(&*self.vcs);
            // The base may not exist in the new worktree (a different
            // remote, a pruned branch); fall back to its own default
            // rather than refusing to switch.
            let cmp = match reader.comparison(Some(&self.cmp.base_label)) {
                Ok(cmp) => cmp,
                Err(_) => reader.comparison(None)?,
            };
            self.take_checks(target);

            if let Some(vcs) = vcs {
                self.watcher_alive.store(false, Ordering::Relaxed);
                self.watcher_alive = Arc::new(AtomicBool::new(true));
                spawn_watcher_thread(
                    self.events_tx.clone(),
                    path.to_path_buf(),
                    Arc::clone(&self.watcher_alive),
                );
                // The workers read the old worktree: a fresh pool on
                // the new root, the old one winding down as it drops.
                self.loader = ViewLoader::spawn(path.to_path_buf(), self.events_tx.clone());
                self.vcs = vcs;
            }
            self.cmp = cmp;
            self.cache.bump();
        }
        if let Some(scope) = scope {
            self.cmp.scope = scope;
        }
        self.reload()
    }

    /// The repo root as the board spells it — worktree paths are
    /// canonical, the root is however drift was invoked.
    fn canonical_root(&self) -> PathBuf {
        let root = self.vcs.root();
        root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
    }

    pub(crate) fn board_open(&self) -> bool {
        matches!(self.picker, Some(Picker::Board(_)))
    }

    /// Act on the board line under the cursor: a worktree switches to
    /// it keeping the current scope, a scope line switches and narrows
    /// in one step, and a footer action chains into the picker it names.
    fn choose_board_line(&mut self, board: WorktreeBoard) -> Result<()> {
        match board.lines.get(board.cursor) {
            Some(BoardLine::Row(index)) => self.review_row(&board.rows()[*index].id, None),
            Some(BoardLine::Scope { row, scope, .. }) => {
                self.review_row(&board.rows()[*row].id, Some(scope.clone()))
            }
            Some(BoardLine::Action(BoardAction::Base)) => self.open_base_picker(),
            Some(BoardLine::Action(BoardAction::Pr)) => {
                self.open_pr_picker();
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn open_base_picker(&mut self) -> Result<()> {
        let branches = self.vcs.branches()?;
        if branches.is_empty() {
            self.notice = Some("no branches to compare against".to_string());
            return Ok(());
        }
        let cursor = branches
            .iter()
            .position(|b| *b == self.cmp.base_label)
            .unwrap_or(0);
        self.picker = Some(Picker::Base(BasePicker { branches, cursor }));
        Ok(())
    }

    fn open_scope_picker(&mut self) {
        let commits = match self.vcs.commits(&self.cmp) {
            Ok(commits) => commits,
            Err(err) => {
                self.notice = Some(format!("cannot list commits: {err}"));
                Vec::new()
            }
        };
        // A branch reviewed off the board has no working copy: every
        // slice but a single commit is the same committed changeset.
        let mut entries = match self.cmp.work.is_some() {
            true => vec![(Scope::Committed, "all commits".to_string())],
            false => vec![
                (Scope::All, "all changes".to_string()),
                (Scope::Committed, "committed changes".to_string()),
                (Scope::Uncommitted, "uncommitted changes".to_string()),
            ],
        };
        entries.extend(commits.into_iter().map(|commit| {
            let label = format!("{} {}", commit.short_id, commit.summary);
            (Scope::Commit(commit.id), label)
        }));
        let cursor = entries
            .iter()
            .position(|(scope, _)| *scope == self.cmp.scope)
            .unwrap_or(0);
        self.picker = Some(Picker::Scope(ScopePicker { entries, cursor }));
    }

    // --- pull-request integration ---

    /// The forge for this repo, detected once and shared with background
    /// threads. Detection is local (remote URL + config) — only the
    /// listing/loading calls that follow talk to the network.
    fn forge(&mut self) -> Result<Arc<dyn Forge>, String> {
        if let Some(forge) = &self.forge {
            return Ok(Arc::clone(forge));
        }
        let forge: Arc<dyn Forge> = forge::detect(self.vcs.root(), &self.forge_config)
            .map_err(|err| err.to_string())?
            .into();
        self.forge = Some(Arc::clone(&forge));
        Ok(forge)
    }

    /// Start a forge request: bump the staleness sequence, record the
    /// wait as one value, and animate the spinner. Returns what the
    /// background thread needs — or `None` with the error already in the
    /// status bar when no forge is available.
    fn begin_forge_request(
        &mut self,
        spot: Option<ActionSpot>,
        done_notice: &str,
    ) -> Option<(Arc<dyn Forge>, u64, Sender<AppEvent>)> {
        let forge = match self.forge() {
            Ok(forge) => forge,
            Err(err) => {
                self.notice = Some(err);
                return None;
            }
        };
        self.forge_seq += 1;
        self.forge_request = Some(ForgeRequest {
            seq: self.forge_seq,
            spot,
            done_notice: done_notice.to_string(),
        });
        self.start_spinner();
        Some((forge, self.forge_seq, self.events_tx.clone()))
    }

    /// List open pull requests off the main thread and open the picker
    /// when they arrive; errors (CLI missing, unauthenticated, unknown
    /// forge) land in the status bar.
    fn open_pr_picker(&mut self) {
        let Some((forge, seq, tx)) = self.begin_forge_request(None, "") else {
            return;
        };
        self.notice = Some(format!("loading {}s…", forge.pr_noun()));
        std::thread::spawn(move || {
            let result = forge.list_open().map_err(|err| err.to_string());
            let _ = tx.send(AppEvent::PrListReady { seq, result });
        });
    }

    fn on_pr_list_ready(&mut self, seq: u64, result: Result<Vec<PullRequest>, String>) {
        if self.forge_request.as_ref().is_none_or(|r| r.seq != seq) {
            return; // superseded by a newer forge request
        }
        self.forge_request = None;
        let noun = self.noun();
        match result {
            Ok(items) if items.is_empty() && self.pr.is_none() => {
                self.notice = Some(format!("no open {noun}s"));
            }
            Ok(items) => {
                self.notice = None;
                // In a session the picker doubles as the way out.
                let back = self.pr.is_some();
                let active = self.pr.as_ref().map(|s| s.data.detail.number);
                let mut rows: Vec<(String, bool)> = Vec::new();
                if back {
                    rows.push(("← back to local changes".to_string(), false));
                }
                rows.extend(
                    items
                        .iter()
                        .map(|item| (pr_label(item), Some(item.number) == active)),
                );
                let cursor = rows.iter().position(|(_, current)| *current).unwrap_or(0);
                self.picker = Some(Picker::Pr(PrPicker {
                    title: format!("open {noun}s"),
                    rows,
                    items,
                    back,
                    cursor,
                }));
            }
            Err(err) => self.notice = Some(err),
        }
    }

    /// Load one pull request — detail, diffs, comments — off the main
    /// thread; [`AppEvent::PrReady`] lands in [`Self::on_pr_ready`].
    fn open_pr(&mut self, number: u64) {
        let Some((forge, seq, tx)) = self.begin_forge_request(None, "") else {
            return;
        };
        self.notice = Some(format!("loading {} #{number}…", forge.pr_noun()));
        std::thread::spawn(move || {
            let result = forge
                .load(number)
                .map(Box::new)
                .map_err(|err| err.to_string());
            let _ = tx.send(AppEvent::PrReady { seq, result });
        });
    }

    fn on_pr_ready(&mut self, seq: u64, result: Result<Box<PrData>, String>) -> Result<()> {
        if self.forge_request.as_ref().is_none_or(|r| r.seq != seq) {
            return Ok(()); // superseded by a newer forge request
        }
        self.forge_request = None;
        match result {
            Ok(data) => {
                self.notice = None;
                self.enter_pr_session(Arc::new(*data))?;
            }
            Err(err) => self.notice = Some(err),
        }
        Ok(())
    }

    /// Swap the app onto the pull request: its files (with the virtual
    /// conversation entry first) replace the local change list until
    /// [`Self::leave_pr_session`]. Review checks are keyed by path and
    /// deliberately survive re-entering the same PR.
    fn enter_pr_session(&mut self, data: Arc<PrData>) -> Result<()> {
        // Reloading the PR already open (`r`) keeps fold state and the
        // reviewer's place; a different PR starts fresh.
        let same = self
            .pr
            .as_ref()
            .is_some_and(|s| s.data.detail.number == data.detail.number);
        let collapsed = match self.pr.take() {
            Some(session) if same => session.collapsed,
            _ => HashSet::new(),
        };
        self.offer_fetch(&data.detail);
        // Anchors, taken before anything moves.
        let (current_path, lineno) = self.current_anchor();
        self.pr = Some(PrSession { data, collapsed });
        let session = self.pr.as_ref().expect("just set");
        let mut files = vec![pr::conversation_entry()];
        files.extend(session.data.files.iter().map(|f| f.changed.clone()));
        self.files = files;
        if let Some(viewed) = session.data.viewed.clone() {
            self.review.adopt(&self.files, &viewed);
        }
        self.classify_generated();
        self.cache.reset();
        if !same {
            self.rebuild_tree();
            self.current = None;
            self.code.reset_for_new_view();
            self.sync_current()?;
            self.start_prefetch();
            return Ok(());
        }
        // Same refresh contract as a local refresh: the tree keeps its
        // cursor and collapsed dirs, the shown file stays shown, and its
        // code cursor re-anchors by line number.
        self.nav
            .rebuild_preserving(self.build_tree(), self.tree_viewport());
        self.restore_place(current_path, lineno)?;
        self.start_prefetch();
        Ok(())
    }

    /// Back to reviewing local changes. A full reload also applies any
    /// working-tree changes the watcher noted during the session.
    fn leave_pr_session(&mut self) -> Result<()> {
        if self.pr.take().is_none() {
            return Ok(());
        }
        self.fetch_offer = None;
        self.notice = None;
        self.reload()
    }

    /// The review thread under the code cursor, if it sits on one of a
    /// thread's rows (heads and bodies carry their forge-side key).
    fn thread_key_at_cursor(&self) -> Option<String> {
        match self.line_at_cursor()? {
            FlatLine::Line(
                ViewLine::CommentHead { key, .. }
                | ViewLine::CommentBody { key, .. }
                | ViewLine::CommentHint { key, .. },
            ) if !key.is_empty() => Some(key.clone()),
            _ => None,
        }
    }

    /// Fold or unfold the review thread under the cursor and recompute
    /// just this file's view — the data is local, nothing refetches.
    fn toggle_thread(&mut self) -> Result<()> {
        if self.pr.is_none() {
            return Ok(());
        }
        let Some(key) = self.thread_key_at_cursor() else {
            self.notice = Some("no review thread under the cursor".to_string());
            return Ok(());
        };
        let path = self.current_file().map(|file| file.path.clone());
        if let Some(session) = &mut self.pr
            && !session.collapsed.remove(&key)
        {
            session.collapsed.insert(key);
        }
        if let Some(path) = path {
            self.cache.remove(&path);
        }
        if let Some(index) = self.current {
            self.ensure_view(index)?;
        }
        // Still computing: the cursor is clamped when the view lands.
        if self.current_view().is_some() {
            let last = self.view_len().saturating_sub(1);
            self.code.cursor = self.code.cursor.min(last);
        }
        Ok(())
    }

    /// The single comment under the cursor, as (comment id, is an inline
    /// review comment). Conversation comments have no thread key. Only a
    /// comment's own rows qualify — deletion is destructive, so the
    /// target must be exactly what the cursor is on (the hint row is
    /// thread-scoped and refuses, pointing at the comment instead).
    fn comment_at_cursor(&self) -> Option<(String, bool)> {
        match self.line_at_cursor()? {
            FlatLine::Line(
                ViewLine::CommentHead { id, key, .. } | ViewLine::CommentBody { id, key, .. },
            ) if !id.is_empty() => Some((id.clone(), !key.is_empty())),
            _ => None,
        }
    }

    /// Author of the comment with this forge-side id, for confirmations.
    fn comment_author(&self, id: &str) -> Option<String> {
        let session = self.pr.as_ref()?;
        session
            .data
            .threads
            .iter()
            .flat_map(|thread| &thread.comments)
            .chain(&session.data.conversation)
            .find(|comment| comment.id == id)
            .map(|comment| comment.author.clone())
    }

    /// Is the cursor on any comment-related row (head, body, or hint)?
    /// On these the comment micro-map consumes its keys even when they
    /// can't act, so `d`/`r` never fall back to jump/refresh mid-thread.
    fn on_comment_row(&self) -> bool {
        matches!(
            self.line_at_cursor(),
            Some(FlatLine::Line(
                ViewLine::CommentHead { .. }
                    | ViewLine::CommentBody { .. }
                    | ViewLine::CommentHint { .. }
            ))
        )
    }

    /// The comment-row micro-map: `d` deletes the comment under the
    /// cursor (pressed twice), `r` toggles the thread's resolution.
    /// Returns whether the key was consumed; away from comment rows both
    /// keys keep their global meaning (jump down / refresh).
    fn handle_comment_key(&mut self, code: KeyCode, pending_delete: Option<String>) -> bool {
        match code {
            KeyCode::Char('d') => {
                let Some((id, inline)) = self.comment_at_cursor() else {
                    // A hint row or an undeletable row (the description,
                    // section labels): a delete can't pick a comment from
                    // here — say so rather than jumping 15 lines.
                    if self.on_comment_row() {
                        self.notice =
                            Some("press d on the comment's author or text line".to_string());
                        return true;
                    }
                    return false;
                };
                if pending_delete.as_deref() == Some(id.as_str()) {
                    let spot = ActionSpot::CommentHead { id: id.clone() };
                    self.run_forge_mutation(
                        "deleting comment…",
                        "comment deleted",
                        Some(spot),
                        move |forge, detail| forge.delete_comment(detail.number, &id, inline),
                    );
                } else {
                    // Name whose comment is armed — from the hint row the
                    // target (the comment above) is otherwise implicit.
                    let whose = self
                        .comment_author(&id)
                        .map_or("this".to_string(), |author| format!("{author}'s"));
                    self.pending_delete = Some(id);
                    self.notice = Some(format!("press d again to delete {whose} comment"));
                }
                true
            }
            KeyCode::Char('r') => {
                let Some(key) = self.thread_key_at_cursor() else {
                    // Conversation comments aren't resolvable threads.
                    if self.on_comment_row() {
                        self.notice = Some("only review threads can be resolved".to_string());
                        return true;
                    }
                    return false;
                };
                let resolved = self
                    .pr
                    .as_ref()
                    .and_then(|s| s.data.threads.iter().find(|t| t.key == key))
                    .and_then(|t| t.resolved);
                let want = !matches!(resolved, Some(true));
                let spot = ActionSpot::ThreadHint { key: key.clone() };
                self.run_forge_mutation(
                    if want {
                        "resolving thread…"
                    } else {
                        "unresolving thread…"
                    },
                    if want {
                        "thread resolved"
                    } else {
                        "thread unresolved"
                    },
                    Some(spot),
                    move |forge, detail| forge.resolve(detail.number, &key, want),
                );
                true
            }
            _ => false,
        }
    }

    // --- composing & posting comments ---

    /// `a` / `A`: work out what the comment targets and queue the compose
    /// editor. `general` forces a PR-level comment from anywhere.
    fn request_comment(&mut self, general: bool) {
        if self.pr.is_none() {
            self.notice = Some("comments need an open pull request (p)".to_string());
            return;
        }
        let target = if general {
            Some(ComposeTarget::General)
        } else {
            self.compose_target_at_cursor()
        };
        let Some(target) = target else {
            // On a thread but not on its reply row: point at it instead
            // of failing silently.
            self.notice = Some(match self.thread_key_at_cursor() {
                Some(_) => "to reply, press a on the thread's [a] reply line".to_string(),
                None => "nothing to comment on here".to_string(),
            });
            return;
        };
        let title = self.compose_hint(&target);
        self.compose = Some(Compose::new(ComposeKind::Comment(target), title));
    }

    /// All keys go to the composer while it's open: printable characters
    /// edit, enter posts, shift+enter (alt+enter in terminals that can't
    /// tell them apart) breaks the line, Esc discards.
    fn handle_compose_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.code == KeyCode::Char('c') {
                self.quit = true;
            }
            return;
        }
        let newline_modifier = key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
        if key.code == KeyCode::Enter && !newline_modifier {
            let (kind, body) = self.compose.take().expect("composing").into_body();
            if body.is_empty() {
                self.notice = Some(format!("{} discarded (empty)", kind.noun()));
                return;
            }
            match kind {
                ComposeKind::Comment(target) => self.post_comment(target, body),
                ComposeKind::Agent {
                    targets,
                    current,
                    ctx,
                } => {
                    if let Some(target) = targets.into_iter().nth(current) {
                        self.send_agent_prompt(target, ctx, body);
                    }
                }
            }
            return;
        }
        let Some(compose) = &mut self.compose else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                let noun = compose.kind.noun();
                self.compose = None;
                self.notice = Some(format!("{noun} discarded"));
            }
            KeyCode::Enter => compose.insert('\n'),
            KeyCode::Backspace => compose.backspace(),
            KeyCode::Delete => compose.delete(),
            KeyCode::Left => compose.left(),
            KeyCode::Right => compose.right(),
            // Composing an agent prompt, ↑/↓ pick the session it goes
            // to; the text cursor still has ←/→/home/end.
            KeyCode::Up => match compose.kind {
                ComposeKind::Agent { .. } => compose.cycle_target(-1),
                ComposeKind::Comment(_) => compose.vertical(-1),
            },
            KeyCode::Down => match compose.kind {
                ComposeKind::Agent { .. } => compose.cycle_target(1),
                ComposeKind::Comment(_) => compose.vertical(1),
            },
            KeyCode::Home => compose.home(),
            KeyCode::End => compose.end(),
            // Tabs render zero-width in the terminal; use spaces.
            KeyCode::Tab => "    ".chars().for_each(|ch| compose.insert(ch)),
            KeyCode::Char(ch) => compose.insert(ch),
            _ => {}
        }
    }

    /// The comment target under the cursor: the "[a] reply" hint row of a
    /// thread means a reply (only there — `a` elsewhere on a thread must
    /// not fire one by surprise), a diff line a new inline comment, the
    /// conversation view a general comment.
    fn compose_target_at_cursor(&self) -> Option<ComposeTarget> {
        if let Some(FlatLine::Line(ViewLine::CommentHint { key, .. })) = self.line_at_cursor()
            && !key.is_empty()
        {
            return Some(ComposeTarget::Reply {
                thread_key: key.clone(),
            });
        }
        if self.thread_key_at_cursor().is_some() {
            return None; // on a thread, but not on its reply row
        }
        let file = self.current_file()?;
        if pr::is_conversation(file) {
            return Some(ComposeTarget::General);
        }
        match self.line_at_cursor()? {
            FlatLine::Line(ViewLine::Diff { line, .. }) => Some(ComposeTarget::Inline {
                anchor: Anchor {
                    path: file.path.clone(),
                    old_path: file.old_path.clone(),
                    old_line: line.old_lineno,
                    new_line: line.new_lineno,
                    side: if line.new_lineno.is_some() {
                        Side::New
                    } else {
                        Side::Old
                    },
                },
            }),
            _ => None,
        }
    }

    /// One line describing the compose target — the composer's title.
    fn compose_hint(&self, target: &ComposeTarget) -> String {
        let session = self.pr.as_ref();
        match target {
            ComposeTarget::General => {
                let noun = self.noun();
                let number = session.map_or(0, |s| s.data.detail.number);
                format!("comment on {noun} #{number}")
            }
            ComposeTarget::Reply { thread_key } => {
                let author = session
                    .and_then(|s| s.data.threads.iter().find(|t| t.key == *thread_key))
                    .and_then(|t| t.comments.first())
                    .map_or("the thread", |c| c.author.as_str());
                format!("reply to {author}")
            }
            ComposeTarget::Inline { anchor } => {
                let line = anchor.new_line.or(anchor.old_line).unwrap_or(0);
                format!("comment on {}:{line}", anchor.path.display())
            }
        }
    }

    /// Run one comment mutation on a background thread; on success the
    /// thread refetches the comment side so the view can update in place
    /// via [`Self::on_pr_posted`]. `spot` is the code-view row the
    /// mutation acts on — the spinner renders there while waiting.
    fn run_forge_mutation<F>(&mut self, working: &str, done: &str, spot: Option<ActionSpot>, op: F)
    where
        F: FnOnce(&dyn Forge, &PrDetail) -> Result<(), ForgeError> + Send + 'static,
    {
        let Some(session) = &self.pr else {
            return;
        };
        let data = Arc::clone(&session.data);
        let Some((forge, seq, tx)) = self.begin_forge_request(spot, done) else {
            return;
        };
        self.notice = Some(working.to_string());
        std::thread::spawn(move || {
            let result = (|| -> Result<_, ForgeError> {
                let detail = &data.detail;
                op(forge.as_ref(), detail)?;
                Ok(Box::new(forge.threads(detail.number, detail)?))
            })()
            .map_err(|err| err.to_string());
            let _ = tx.send(AppEvent::PrPosted { seq, result });
        });
    }

    fn post_comment(&mut self, target: ComposeTarget, body: String) {
        let spot = match &target {
            ComposeTarget::General => ActionSpot::ConversationHint,
            ComposeTarget::Reply { thread_key } => ActionSpot::ThreadHint {
                key: thread_key.clone(),
            },
            ComposeTarget::Inline { anchor } => ActionSpot::DiffLine {
                path: anchor.path.clone(),
                old: anchor.old_line,
                new: anchor.new_line,
            },
        };
        self.run_forge_mutation(
            "posting comment…",
            "comment posted",
            Some(spot),
            move |forge, detail| match &target {
                ComposeTarget::General => forge.post_general(detail.number, &body),
                ComposeTarget::Reply { thread_key } => {
                    forge.reply(detail.number, thread_key, &body)
                }
                ComposeTarget::Inline { anchor } => forge.comment_inline(detail, anchor, &body),
            },
        );
    }

    /// A comment landed (or failed): swap in the refetched threads and
    /// recompute views without losing the reviewer's place.
    fn on_pr_posted(&mut self, seq: u64, result: Result<RefreshedComments, String>) -> Result<()> {
        if self.forge_request.as_ref().is_none_or(|r| r.seq != seq) {
            return Ok(()); // superseded by a newer forge request
        }
        let done_notice = self
            .forge_request
            .take()
            .map(|request| request.done_notice)
            .unwrap_or_default();
        let refreshed = match result {
            Ok(refreshed) => refreshed,
            Err(err) => {
                self.notice = Some(format!("failed: {err}"));
                return Ok(());
            }
        };
        let Some(session) = &mut self.pr else {
            return Ok(()); // session ended while posting
        };
        let (threads, conversation) = *refreshed;
        let mut data = (*session.data).clone();
        data.threads = threads;
        data.conversation = conversation;
        session.data = Arc::new(data);
        self.notice = Some(done_notice);
        // Threads may touch any file: recompute, keeping the cursor's line.
        let (current_path, lineno) = self.current_anchor();
        self.cache.reset();
        self.restore_place(current_path, lineno)?;
        self.start_prefetch();
        Ok(())
    }

    /// Switch the comparison base; on failure (e.g. no common ancestor)
    /// the old comparison stays and the error lands in the status bar.
    /// Returns whether `base` is the active base afterwards.
    fn set_base(&mut self, base: &str) -> Result<bool> {
        if base == self.cmp.base_label {
            return Ok(true);
        }
        // A branch review keeps its branch: only what it is measured
        // against changes.
        let resolved = match self.cmp.work.is_some() {
            true => self
                .vcs
                .comparison_at(Some(base), &self.cmp.work_label.clone()),
            false => self.vcs.comparison(Some(base)),
        };
        match resolved {
            Ok(cmp) => {
                self.cmp = cmp;
                self.reload()?;
                Ok(true)
            }
            Err(err) => {
                self.notice = Some(format!("cannot compare against '{base}': {err}"));
                Ok(false)
            }
        }
    }

    /// Narrow (or restore) which slice of the comparison is reviewed.
    fn set_scope(&mut self, scope: Scope) -> Result<()> {
        if scope == self.cmp.scope {
            return Ok(());
        }
        self.cmp.scope = scope;
        self.reload()
    }

    /// The mouse wheel scrolls whatever it hovers without moving cursors;
    /// clicks select/fold in the tree and place the cursor in the code
    /// view; dragging resizes on the divider or selects text.
    fn handle_mouse(&mut self, mouse: MouseEvent) -> Result<()> {
        if self.help_open || self.picker.is_some() || self.compose.is_some() {
            return Ok(());
        }
        if let Some(peek) = &mut self.peek {
            match mouse.kind {
                MouseEventKind::ScrollDown => peek.move_by(3),
                MouseEventKind::ScrollUp => peek.move_by(-3),
                _ => {}
            }
            return Ok(());
        }
        let position = Position::new(mouse.column, mouse.row);
        let in_tree = self.layout.tree_area.contains(position);
        let in_code = self.layout.code_area.contains(position);
        let tree_viewport = self.tree_viewport();
        match mouse.kind {
            // The comparison segment at the status bar's left edge says
            // what is under review, so clicking it opens the board that
            // changes it (or, in a PR session, the PR picker).
            MouseEventKind::Down(MouseButton::Left) if self.on_comparison_label(position) => {
                if self.pr.is_some() {
                    self.open_pr_picker();
                } else {
                    self.open_board();
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.layout.on_divider(position) => {
                self.layout.resizing = true;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.layout.resizing => {
                self.layout.drag(mouse.column);
            }
            MouseEventKind::Up(MouseButton::Left) if self.layout.resizing => {
                self.layout.resizing = false;
            }
            MouseEventKind::ScrollDown if in_tree => self.nav.scroll(3, tree_viewport),
            MouseEventKind::ScrollUp if in_tree => self.nav.scroll(-3, tree_viewport),
            MouseEventKind::ScrollDown if in_code => self.code.scroll_view(3),
            MouseEventKind::ScrollUp if in_code => self.code.scroll_view(-3),
            MouseEventKind::Down(MouseButton::Left) if in_tree => {
                self.focus = Pane::Tree;
                let row = (mouse.row - self.layout.tree_area.y) as usize + self.nav.offset();
                if row < self.nav.tree.visible_len() && !self.nav.tree.is_gap(row) {
                    self.nav.set_cursor(row, tree_viewport);
                    if self.nav.selected_file().is_some() {
                        self.sync_current()?;
                    } else {
                        self.nav.toggle_dir();
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) if in_code => {
                self.focus = Pane::Code;
                let at = self.position_to_text(position);
                self.code.mouse_sel = Some((at, at));
            }
            MouseEventKind::Drag(MouseButton::Left) if self.code.mouse_sel.is_some() => {
                let at = self.position_to_text(position);
                if let Some((_, end)) = &mut self.code.mouse_sel {
                    *end = at;
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.code.mouse_sel.is_some() => {
                self.finish_mouse_selection();
            }
            _ => {}
        }
        Ok(())
    }

    // --- file navigation & review flow ---

    /// `j`/`k` (and `d`/`u`): move the cursor of whichever pane has
    /// focus. In the tree the shown diff follows the cursor, as always.
    fn move_focused(&mut self, delta: isize) -> Result<()> {
        match self.focus {
            Pane::Tree => {
                let viewport = self.tree_viewport();
                self.nav.move_cursor(delta, viewport);
                self.sync_current()?;
            }
            Pane::Code => {
                let len = self.view_len();
                self.code.move_cursor(delta, len);
            }
        }
        Ok(())
    }

    /// `g`/`G` (with an optional count): jump within the focused pane.
    fn jump_focused(&mut self, target: usize) -> Result<()> {
        match self.focus {
            Pane::Tree => {
                let viewport = self.tree_viewport();
                let last = self.nav.tree.visible_len().saturating_sub(1);
                self.nav.set_cursor(target.min(last), viewport);
                self.sync_current()?;
            }
            Pane::Code => {
                let len = self.view_len();
                self.code.jump(target, len);
            }
        }
        Ok(())
    }

    fn move_file(&mut self, delta: isize) -> Result<()> {
        let viewport = self.tree_viewport();
        let files = &self.files;
        let review = &self.review;
        let generated = &self.generated;
        let skip = |file_index: usize| {
            files
                .get(file_index)
                .is_some_and(|f| review.contains(&f.path) || generated.contains(&f.path))
        };
        self.nav.move_file(delta, viewport, skip);
        self.sync_current()
    }

    /// Visible tree rows whose label contains the tree's query.
    fn match_rows(&self) -> Vec<usize> {
        if self.search_tree.is_empty() {
            return Vec::new();
        }
        let query = self.search_tree.to_lowercase();
        self.nav
            .tree
            .rows()
            .enumerate()
            .filter(|(_, node)| node.label.to_lowercase().contains(&query))
            .map(|(row, _)| row)
            .collect()
    }

    /// Rows where a change run (contiguous added/removed lines) starts —
    /// what `n`/`N` hop between when no code search is active.
    fn change_rows(&self) -> Vec<usize> {
        let Some(view) = self.current_view() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        let mut in_change = false;
        for (row, flat) in view.flat_lines().enumerate() {
            let changed = matches!(
                flat,
                FlatLine::Line(ViewLine::Diff { line, .. }) if line.kind != LineKind::Context
            );
            if changed && !in_change {
                rows.push(row);
            }
            in_change = changed;
        }
        rows
    }

    /// Rows of the shown view whose content contains the code query.
    fn code_match_rows(&self) -> Vec<usize> {
        if self.search_code.is_empty() {
            return Vec::new();
        }
        let Some(view) = self.current_view() else {
            return Vec::new();
        };
        let query = self.search_code.to_lowercase();
        view.flat_lines()
            .enumerate()
            .filter(|(_, flat)| {
                flat.content()
                    .is_some_and(|content| content.to_lowercase().contains(&query))
            })
            .map(|(row, _)| row)
            .collect()
    }

    fn jump_to_first_match(&mut self) -> Result<()> {
        match self.focus {
            Pane::Tree => {
                if let Some(&row) = self.match_rows().first() {
                    self.nav.set_cursor(row, self.tree_viewport());
                    self.sync_current()?;
                }
            }
            Pane::Code => {
                if let Some(&row) = self.code_match_rows().first() {
                    let len = self.view_len();
                    self.code.jump(row, len);
                }
            }
        }
        Ok(())
    }

    /// `n`/`N`: cycle through the focused pane's search matches (each
    /// pane keeps its own query), wrapping around. In the code pane
    /// without a search they hop between the changes themselves.
    fn jump_match(&mut self, direction: isize) -> Result<()> {
        let rows = match self.focus {
            Pane::Tree => self.match_rows(),
            Pane::Code if self.search_code.is_empty() => self.change_rows(),
            Pane::Code => self.code_match_rows(),
        };
        if rows.is_empty() {
            self.notice = Some(match self.focus {
                Pane::Tree if self.search_tree.is_empty() => {
                    "no search here — press / first".to_string()
                }
                Pane::Code if self.search_code.is_empty() => {
                    "no changes to jump between".to_string()
                }
                _ => format!("no matches for '{}'", self.search_query()),
            });
            return Ok(());
        }
        let cursor = match self.focus {
            Pane::Tree => self.nav.cursor,
            Pane::Code => self.code.cursor,
        };
        let target = if direction > 0 {
            rows.iter().find(|&&row| row > cursor).or(rows.first())
        } else {
            rows.iter().rev().find(|&&row| row < cursor).or(rows.last())
        };
        if let Some(&row) = target {
            match self.focus {
                Pane::Tree => {
                    self.nav.set_cursor(row, self.tree_viewport());
                    self.sync_current()?;
                }
                Pane::Code => {
                    let len = self.view_len();
                    self.code.jump(row, len);
                }
            }
        }
        Ok(())
    }

    /// Check off the file under the cursor and advance to the next
    /// unreviewed one; pressing again unchecks (and stays).
    fn toggle_check(&mut self) -> Result<()> {
        let Some(index) = self.nav.selected_file() else {
            return Ok(());
        };
        if self.pr.is_none() && self.is_virtual(index) {
            return self.move_file(1); // the commit message: on to its files
        }
        let path = self.files[index].path.clone();
        let stamp = match self.pr.is_none() && !self.review.contains(&path) {
            true => Stamp::read(self.vcs.as_ref(), &self.cmp, &self.files[index]),
            false => None,
        };
        let checked = self.review.toggle(&path, stamp);
        if !pr::is_conversation(&self.files[index]) {
            self.sync_viewed(path, checked);
        }
        if checked {
            self.move_file(1)?;
        }
        Ok(())
    }

    /// Push one check to the forge's per-file viewed state, if the forge
    /// has one and the reviewer hasn't opted out. The local tick already
    /// happened: `x` stays instant, and a refusal is undone in
    /// [`Self::on_viewed_synced`] rather than waited for here.
    ///
    /// Deliberately outside the single-slot forge request used by
    /// comments — ticking files off in a burst is the normal rhythm of a
    /// review, and those must not cancel each other.
    fn sync_viewed(&mut self, path: PathBuf, viewed: bool) {
        let Some(session) = &self.pr else {
            return; // local changes: checks are ours alone
        };
        if !self.viewed_sync {
            return;
        }
        let data = Arc::clone(&session.data);
        let forge = match self.forge() {
            Ok(forge) if forge.tracks_viewed() => forge,
            _ => return,
        };
        let tx = self.events_tx.clone();
        self.viewed_seq += 1;
        let seq = self.viewed_seq;
        self.viewed_inflight.insert(path.clone(), seq);
        std::thread::spawn(move || {
            let result = forge
                .set_viewed(&data.detail, &path, viewed)
                .map_err(|err| err.to_string());
            let _ = tx.send(AppEvent::ViewedSynced {
                seq,
                path,
                viewed,
                result,
            });
        });
    }

    /// A viewed-state push came back. Only the newest push for a path
    /// may act on it — a reviewer who ticks, unticks and re-ticks faster
    /// than the network must not have the first reply undo the last
    /// tick. A refusal restores what the check was before that push,
    /// rather than flipping whatever it is now.
    fn on_viewed_synced(
        &mut self,
        seq: u64,
        path: PathBuf,
        viewed: bool,
        result: Result<(), String>,
    ) {
        if self.viewed_inflight.get(&path) != Some(&seq) {
            return;
        }
        self.viewed_inflight.remove(&path);
        if let Err(err) = result {
            self.review.set(&path, !viewed);
            self.notice = Some(format!("{}: {err}", path.display()));
        }
    }

    /// `X`: pop the newest check and put the cursor back on that file.
    fn uncheck_last(&mut self) -> Result<()> {
        let Some(path) = self.review.pop_last() else {
            return Ok(());
        };
        self.sync_viewed(path.clone(), false);
        let row = self
            .files
            .iter()
            .position(|f| f.path == path)
            .and_then(|index| self.nav.row_of_file(index));
        if let Some(row) = row {
            self.nav.set_cursor(row, self.tree_viewport());
            self.sync_current()?;
        }
        Ok(())
    }

    // --- language installs ---

    /// Offer to install a curated language when the shown file would be
    /// reviewable with it. Runs cheaply before every draw, so the offer
    /// follows navigation (and PR sessions) by itself.
    fn update_lang_prompt(&mut self) {
        if self.lang_installing.is_some() || self.fetch_offer.is_some() {
            self.lang_prompt = None;
            return;
        }
        self.lang_prompt = self
            .current_file()
            .and_then(|file| crate::lang::installable_for(&file.path))
            .filter(|name| !self.lang_declined.contains(name));
    }

    /// `y` on the prompt: fetch and compile on a background thread —
    /// reviewing continues meanwhile — reporting into the status bar.
    fn start_lang_install(&mut self, name: &'static str) {
        self.lang_prompt = None;
        self.lang_installing = Some(name);
        self.notice = Some(format!("installing {name}…"));
        let tx = self.events_tx.clone();
        std::thread::spawn(move || {
            let progress = tx.clone();
            let result = crate::lang::cli::install_curated(name, &move |line: &str| {
                // Multi-line notes collapse: the status bar is one row.
                let line = line.lines().next().unwrap_or_default();
                let _ = progress.send(AppEvent::LangProgress(format!("{name}: {line}")));
            });
            let _ = tx.send(AppEvent::LangInstalled {
                name,
                result: result.map_err(|err| format!("{err:#}")),
            });
        });
    }

    /// The background install finished: load the grammar into the live
    /// registry and recompute views, so highlighting and block scoping
    /// appear without restarting or losing the reviewer's place.
    fn on_lang_installed(&mut self, name: &'static str, result: Result<(), String>) -> Result<()> {
        self.lang_installing = None;
        let registered = result
            .and_then(|()| crate::lang::register_installed(name).map_err(|e| format!("{e:#}")));
        match registered {
            Ok(()) => {
                self.notice = Some(format!("{name} installed"));
                match self.pr.as_ref().map(|s| s.data.detail.number) {
                    Some(number) => self.open_pr(number),
                    None => self.refresh()?,
                }
            }
            Err(err) => {
                // A failing language would loop the prompt forever;
                // decline it for the session and leave the error up.
                self.lang_declined.push(name);
                self.notice = Some(format!("installing {name} failed: {err}"));
            }
        }
        Ok(())
    }

    // --- pull-request fetches ---

    /// Offer to fetch a pull request whose head commit isn't local —
    /// without it nothing in it can be highlighted or block-scoped.
    fn offer_fetch(&mut self, detail: &PrDetail) {
        let number = detail.number;
        let missing = !self.vcs.has_commit(&RevisionId(detail.head_sha.clone()));
        let asked = self.fetch_declined.contains(&number) || self.fetch_running == Some(number);
        self.fetch_offer = match (missing && !asked, self.forge()) {
            (true, Ok(forge)) => Some(FetchOffer {
                number,
                head_ref: forge.head_ref(number),
            }),
            _ => None,
        };
    }

    /// `y` on the fetch prompt: `git fetch` on a background thread —
    /// reviewing continues meanwhile — the base commit too, when missing.
    fn start_pr_fetch(&mut self, number: u64) {
        let Some(offer) = self.fetch_offer.take() else {
            return;
        };
        let base = self
            .pr
            .as_ref()
            .map(|session| RevisionId(session.data.detail.base_sha.clone()))
            .filter(|base| !self.vcs.has_commit(base))
            .map(|base| base.0);
        let root = self.vcs.root().to_path_buf();
        self.fetch_running = Some(number);
        self.notice = Some(format!("fetching #{number}…"));
        let tx = self.events_tx.clone();
        std::thread::spawn(move || {
            let result = forge::fetch::fetch_pr(&root, &offer.head_ref, base.as_deref());
            let _ = tx.send(AppEvent::PrFetched { number, result });
        });
    }

    /// The fetch finished: with the sources local now, recompute the
    /// views of the pull request still open — no forge round trip, and
    /// the reviewer's place kept.
    fn on_pr_fetched(&mut self, number: u64, result: Result<(), String>) -> Result<()> {
        self.fetch_running = None;
        if let Err(err) = result {
            // Never re-offered: a failing fetch would loop the prompt.
            self.fetch_declined.push(number);
            self.notice = Some(format!("fetching #{number} failed: {err}"));
            return Ok(());
        }
        self.notice = Some(format!("fetched #{number}"));
        if self
            .pr
            .as_ref()
            .is_some_and(|s| s.data.detail.number == number)
        {
            let (_, anchor) = self.current_anchor();
            self.cache.reset();
            if let Some(index) = self.current {
                self.ensure_view(index)?;
                self.reanchor_cursor(anchor);
            }
            self.start_prefetch();
        }
        Ok(())
    }

    // --- view management ---

    /// Full reload: comparison stays, files and views recompute. Review
    /// checks survive (they're keyed by path) unless their file changed.
    ///
    /// The scan runs off this thread and is waited on for [`SCAN_WAIT`].
    /// Past that the list on screen comes down — it belongs to a
    /// comparison that isn't the one being shown any more — and the new
    /// one lands as an event, the keys alive meanwhile.
    fn reload(&mut self) -> Result<()> {
        self.reload_within(SCAN_WAIT)
    }

    fn reload_within(&mut self, wait: Duration) -> Result<()> {
        // No thread but this one can read the repository.
        if !self.loader.available() {
            return self.reload_now();
        }
        // A reload supersedes any in-flight live refresh.
        self.scan.cancel();
        self.scan.list_pending = true;
        let waiting = Handoff::watched();
        let seq = self.start_status_scan(Some(Arc::clone(&waiting)));
        match waiting.wait(wait) {
            Some(result) => self.on_status_ready(seq, result),
            None => {
                self.clear_files();
                Ok(())
            }
        }
    }

    /// [`Self::reload`] with the scan run here, before this returns.
    fn reload_now(&mut self) -> Result<()> {
        self.scan.cancel();
        let files = self.vcs.changed_files(&self.cmp)?;
        self.install_files(files)?;
        self.verify_checks();
        Ok(())
    }

    /// Nothing to show: the list being scanned for replaces all of it.
    fn clear_files(&mut self) {
        self.files.clear();
        self.generated.clear();
        self.scoped_commit = None;
        self.rebuild_tree();
        self.current = None;
        self.loading = None;
        self.code.reset_for_new_view();
        self.cache.reset();
        self.loader.prefetch(Vec::new());
    }

    /// Start over on a freshly scanned file list: a new tree, the cursor
    /// on its first file, no view carried over.
    fn install_files(&mut self, files: Vec<ChangedFile>) -> Result<()> {
        self.set_local_files(files);
        self.rebuild_tree();
        self.current = None;
        self.code.reset_for_new_view();
        self.cache.reset();
        self.sync_current()?;
        self.start_prefetch();
        Ok(())
    }

    /// Install the working tree's change list under `self.cmp`, the
    /// commit entry first when the scope is a single commit whose
    /// message can be read.
    fn set_local_files(&mut self, mut files: Vec<ChangedFile>) {
        self.scoped_commit = match &self.cmp.scope {
            Scope::Commit(rev) => self.vcs.commit_detail(rev),
            _ => None,
        };
        if self.scoped_commit.is_some() {
            files.insert(0, commit::entry());
        }
        self.files = files;
        self.classify_generated();
    }

    /// Start a fresh tree over the file list, on its first file that
    /// isn't generated — nobody opens a review to read a lockfile.
    fn rebuild_tree(&mut self) {
        let tree = self.build_tree();
        let (files, generated) = (&self.files, &self.generated);
        self.nav
            .rebuild(tree, |index| generated.contains(&files[index].path));
    }

    /// The file list as a tree, in the layout the reviewer picked.
    fn build_tree(&self) -> FileTree {
        match self.tree_layout {
            Layout::Groups => FileTree::build_grouped(
                &self.files,
                &group::by_kind(&self.files, |index| {
                    self.generated.contains(&self.files[index].path)
                }),
            ),
            Layout::Directories => FileTree::build(&self.files),
        }
    }

    /// `f`: flip the tree between review groups and directories, the
    /// cursor staying on its file. Said out loud: with a single group
    /// the two look the same.
    fn toggle_grouping(&mut self) -> Result<()> {
        self.tree_layout = self.tree_layout.other();
        self.notice = Some(format!("tree: {}", self.tree_layout.name()));
        self.nav
            .rebuild_preserving(self.build_tree(), self.tree_viewport());
        self.sync_current()
    }

    /// Mark the list's generated files: the repository's attributes
    /// first, built-in lockfile and codegen names for the rest.
    fn classify_generated(&mut self) {
        let attrs = self.vcs.generated_attrs(&self.files);
        self.generated = self
            .files
            .iter()
            .zip(attrs)
            .filter(|(file, attr)| vcs::generated::is_generated(&file.path, *attr))
            .map(|(file, _)| file.path.clone())
            .collect();
    }

    /// Re-read every stamped check's file and drop the ones that changed
    /// since — the synchronous twin of the verdict a live scan brings.
    fn verify_checks(&mut self) {
        let stale = review::stale(
            self.vcs.as_ref(),
            &self.cmp,
            &self.files,
            self.review.snapshot(),
        );
        self.drop_stale_checks(stale);
    }

    /// Uncheck files that changed after they were checked, and say so:
    /// the tree marks them, but they may be scrolled out of sight.
    fn drop_stale_checks(&mut self, stale: Vec<(PathBuf, Stamp)>) {
        let dropped = self.review.drop_stale(stale);
        self.notice = match dropped.as_slice() {
            [] => return,
            [path] => Some(format!("{} changed since you checked it", path.display())),
            many => Some(format!(
                "{} checked files changed since you checked them",
                many.len()
            )),
        };
    }

    /// Manual refresh (`r`): recompute all files and views, but keep the
    /// reviewer's place — unlike [`Self::reload`], which starts over
    /// (new comparison, new PR, leaving a session).
    /// The scan runs off this thread, like a live one; what sets it
    /// apart is that nothing cached survives it. Until it lands the
    /// review on screen stays usable as it is.
    fn refresh(&mut self) -> Result<()> {
        // A scan for a whole new list, or an earlier refresh still
        // running, already loads everything; starting over would only
        // throw its work away.
        if self.scan.inflight && (self.scan.list_pending || self.scan.full) {
            return Ok(());
        }
        self.scan.cancel();
        self.scan.full = true;
        self.notice = Some(REFRESHING.to_string());
        self.start_status_scan(None);
        Ok(())
    }

    /// Re-anchor after the file list was swapped out underneath the
    /// reviewer: the shown file is re-found by path, its cursor by line
    /// number; when the file is gone, fall back to the tree cursor.
    fn restore_place(&mut self, path: Option<PathBuf>, lineno: Option<u32>) -> Result<()> {
        self.current = path
            .as_ref()
            .and_then(|p| self.files.iter().position(|f| f.path == *p));
        if let Some(index) = self.current {
            self.ensure_view(index)?;
            self.reanchor_cursor(lineno);
        } else {
            self.code.reset_for_new_view();
            self.sync_current()?;
        }
        Ok(())
    }

    /// Put the code cursor back on `lineno` (or the nearest row after it)
    /// in the freshly computed view. Selections spanned content that may
    /// be gone; they never survive a re-anchor.
    fn reanchor_cursor(&mut self, lineno: Option<u32>) {
        let Some(view) = self.current_view() else {
            // Still computing: anchor when the view lands.
            self.code.pending_anchor = lineno;
            return;
        };
        let last = view.flat_len().saturating_sub(1);
        self.code.cursor = lineno
            .and_then(|lineno| view.row_of_lineno(lineno))
            .unwrap_or(self.code.cursor)
            .min(last);
        self.code.select_anchor = None;
        self.code.mouse_sel = None;
    }

    // --- live reload ---

    /// A debounced watcher batch arrived: remember what went stale and
    /// kick off (or queue) a background status scan.
    fn on_fs_changed(&mut self, paths: Vec<PathBuf>, meta: bool) {
        self.scan.dirty_paths.extend(paths);
        self.scan.meta_pending |= meta;
        // In a PR session the working tree isn't shown; what changed is
        // picked up by the full reload on leaving.
        if self.pr.is_some() {
            return;
        }
        if self.scan.inflight {
            self.scan.rescan_needed = true;
        } else {
            self.start_status_scan(None);
        }
    }

    /// Scan the working tree off the main thread. The result goes to
    /// `waiting` while somebody still is, and otherwise comes back as
    /// [`AppEvent::StatusReady`], carrying the sequence number returned
    /// here. When git metadata moved the comparison is re-resolved too
    /// (commits, branch switches, rebases).
    fn start_status_scan(&mut self, waiting: Option<Arc<Handoff<Result<Scan, String>>>>) -> u64 {
        self.scan.inflight = true;
        let seq = self.scan.next_seq();
        let refresh_cmp = std::mem::take(&mut self.scan.meta_pending);
        let root = self.vcs.root().to_path_buf();
        let cmp = self.cmp.clone();
        let checks = self.review.snapshot();
        let tx = self.events_tx.clone();
        std::thread::spawn(move || {
            let result = scan_status(&root, cmp, refresh_cmp, checks);
            let unclaimed = match waiting {
                Some(waiting) => waiting.settle(result),
                None => Some(result),
            };
            if let Some(result) = unclaimed {
                let _ = tx.send(AppEvent::StatusReady { seq, result });
            }
        });
        seq
    }

    fn on_status_ready(&mut self, seq: u64, result: Result<Scan, String>) -> Result<()> {
        if seq != self.scan.seq {
            return Ok(()); // superseded by a reload or base switch
        }
        if self.pr.is_some() {
            // A PR session started while the scan ran and owns the file
            // list now; the reload on leaving covers what changed.
            self.scan.inflight = false;
            self.scan.rescan_needed = false;
            self.scan.list_pending = false;
            self.scan.full = false;
            return Ok(());
        }
        self.scan.inflight = false;
        let list_pending = std::mem::take(&mut self.scan.list_pending);
        let full = std::mem::take(&mut self.scan.full);
        match result {
            Ok(scan) if list_pending => {
                self.cmp = scan.cmp;
                self.scan.dirty_paths.clear();
                self.install_files(scan.files)?;
                self.drop_stale_checks(scan.stale);
            }
            Ok(scan) => {
                self.cmp = scan.cmp;
                if full && self.notice.as_deref() == Some(REFRESHING) {
                    self.notice = None;
                }
                self.drop_stale_checks(scan.stale);
                self.apply_refresh(scan.files, full)?;
            }
            Err(err) if list_pending => {
                // What is on screen is another comparison's list.
                self.clear_files();
                self.notice = Some(format!("cannot read changes: {err}"));
            }
            Err(err) => self.notice = Some(format!("refresh failed: {err}")),
        }
        if std::mem::take(&mut self.scan.rescan_needed) {
            self.start_status_scan(None);
        }
        Ok(())
    }

    /// Apply a background scan without losing the user's place: the tree
    /// keeps its cursor and collapsed dirs (matched by path), the shown
    /// file stays shown, and its cursor re-anchors by line number.
    fn apply_refresh(&mut self, files: Vec<ChangedFile>, full: bool) -> Result<()> {
        // Anchor before anything moves.
        let (current_path, anchor) = self.current_anchor();
        self.set_local_files(files);
        self.nav
            .rebuild_preserving(self.build_tree(), self.tree_viewport());
        let dirty = std::mem::take(&mut self.scan.dirty_paths);
        if full {
            self.cache.reset();
        }
        for path in &dirty {
            self.cache.remove(path);
        }
        let live: HashSet<&Path> = self.files.iter().map(|f| f.path.as_path()).collect();
        self.cache.retain(|path| live.contains(path));
        self.current = current_path
            .as_ref()
            .and_then(|p| self.files.iter().position(|f| f.path == *p));
        match (self.current, &current_path) {
            // The shown file changed on disk (or everything recomputes):
            // ask for it again and put the cursor back on the same line.
            (Some(index), Some(path)) if full || dirty.contains(path) => {
                self.ensure_view(index)?;
                self.reanchor_cursor(anchor);
            }
            // Untouched: the cached view is still valid, or still on its
            // way. Only a view that is neither gets asked for again.
            (Some(index), _) => {
                if self.current_view().is_none() && !self.view_loading() {
                    self.ensure_view(index)?;
                    self.reanchor_cursor(anchor);
                }
            }
            (None, _) => {
                // The shown file left the changeset; fall back to the
                // file under the tree cursor.
                self.code.reset_for_new_view();
                self.sync_current()?;
            }
        }
        self.start_prefetch();
        Ok(())
    }

    /// Keep the views around the tree cursor warm, so stepping through
    /// the review lands on computed ones: the files just past the cursor
    /// first, then the few before it. Whatever was queued for an earlier
    /// position is dropped — the queue is the whole plan.
    fn start_prefetch(&mut self) {
        let context = self.view_context();
        let requests = self
            .prefetch_window()
            .into_iter()
            .filter(|&index| self.cache.get(&self.files[index].path).is_none())
            .map(|index| self.view_request(index, &context))
            .collect();
        self.loader.prefetch(requests);
    }

    /// File indices near the tree cursor, in the order they should
    /// warm. Collapsed folders hide their files from navigation, and so
    /// from here.
    fn prefetch_window(&self) -> Vec<usize> {
        let tree = &self.nav.tree;
        let cursor = self.nav.cursor;
        let files = |rows: &mut dyn Iterator<Item = usize>, take: usize| -> Vec<usize> {
            rows.filter_map(|row| tree.file_at(row))
                .filter(|&index| Some(index) != self.current && index < self.files.len())
                .take(take)
                .collect()
        };
        let mut window = files(&mut (cursor..tree.visible_len()), PREFETCH_AHEAD);
        window.extend(files(&mut (0..cursor).rev(), PREFETCH_BEHIND));
        window
    }

    fn view_context(&self) -> Arc<Context> {
        Arc::new(Context {
            cmp: self.cmp.clone(),
            session: self
                .pr
                .as_ref()
                .map(|session| (Arc::clone(&session.data), session.collapsed.clone())),
        })
    }

    fn view_request(&self, index: usize, context: &Arc<Context>) -> Request {
        let file = self.files[index].clone();
        Request {
            stamp: self.cache.stamp(),
            options: self.cache.options_for(&file.path),
            file,
            context: Arc::clone(context),
        }
    }

    /// Load the view when the cursor lands on a different file; directory
    /// rows leave the current view untouched.
    fn sync_current(&mut self) -> Result<()> {
        let Some(index) = self.nav.selected_file() else {
            return Ok(());
        };
        if self.current == Some(index) {
            return Ok(());
        }
        self.current = Some(index);
        self.code.reset_for_new_view();
        let shown = self.ensure_view(index);
        self.start_prefetch();
        shown
    }

    /// Have the file's view in the cache, or on its way there: a worker
    /// computes it, this thread waits [`VIEW_WAIT`] for the result, and
    /// past that the pane shows "loading…" until it lands as an event.
    fn ensure_view(&mut self, index: usize) -> Result<()> {
        let Some(file) = self.files.get(index) else {
            return Ok(());
        };
        let path = file.path.clone();
        self.loading = None;
        self.cache.touch(&path);
        if self.cache.get(&path).is_some() {
            return Ok(());
        }
        let request = self.view_request(index, &self.view_context());
        let view = match self.loader.fetch(request, VIEW_WAIT) {
            Fetched::Ready(result) => result.map_err(anyhow::Error::msg)?,
            Fetched::Pending => {
                self.loading = Some(path);
                return Ok(());
            }
            Fetched::Unavailable => self.compute_view(index)?,
        };
        self.cache.insert(path.clone(), view, Some(&path));
        Ok(())
    }

    /// Compute the file's view on this thread — what remains when no
    /// worker could open the repository.
    fn compute_view(&self, index: usize) -> Result<FileView> {
        let file = &self.files[index];
        let options = self.cache.options_for(&file.path);
        match &self.pr {
            Some(session) => Ok(pr::compute(
                &session.data,
                &session.collapsed,
                file,
                self.vcs.as_ref(),
                options,
            )),
            None => view_cache::compute(file, self.vcs.as_ref(), &self.cmp, options),
        }
    }

    /// `o` on a withheld file: load it in full, size budgets or not.
    /// Whether there was one to load — the key toggles folders otherwise.
    fn load_withheld(&mut self) -> Result<bool> {
        let Some(index) = self.current else {
            return Ok(false);
        };
        if !matches!(self.current_view(), Some(FileView::Deferred(_)))
            || self.nav.selected_file() != Some(index)
        {
            return Ok(false);
        }
        let path = self.files[index].path.clone();
        self.cache.load_in_full(&path);
        self.code.reset_for_new_view();
        self.ensure_view(index)?;
        Ok(true)
    }

    /// Options changed: recompute the visible view, keep the cursor on
    /// the same line, and re-warm the rest in the background.
    fn reload_current_view(&mut self) -> Result<()> {
        let (_, lineno) = self.current_anchor();
        self.cache.clear_views();
        self.code.select_anchor = None;
        if let Some(index) = self.current {
            self.ensure_view(index)?;
        }
        self.reanchor_cursor(lineno);
        self.start_prefetch();
        Ok(())
    }

    /// Widen/narrow the global block scope, clamped to what the current
    /// file's view reports as available.
    fn adjust_scope(&mut self, delta: isize) -> Result<()> {
        if self.current.is_none() {
            return Ok(());
        }
        let scope_max = match self.current_view() {
            Some(FileView::Sections { scope_max, .. }) => *scope_max,
            _ => 0,
        };
        let current = self.cache.scope;
        let next = current.saturating_add_signed(delta).min(scope_max);
        if next != current {
            self.cache.scope = next;
            // Global option changed: every cached view is stale.
            self.reload_current_view()?;
        }
        Ok(())
    }

    // --- copying ---

    /// Copy the shown file's absolute path to the clipboard.
    fn copy_path(&mut self) {
        let Some(file) = self.current_file() else {
            return;
        };
        if let Some(name) = self.virtual_name(file) {
            self.notice = Some(format!("the {name} has no path"));
            return;
        }
        let path = self.vcs.root().join(&file.path).display().to_string();
        self.notice = Some(match copy_to_clipboard(&path) {
            Ok(()) => format!("copied {path}"),
            Err(err) => format!("copy failed: {err}"),
        });
    }

    /// Copy the current line — or the visual selection, which this ends —
    /// to the system clipboard.
    fn yank(&mut self) {
        let (from, to) = match self.code.select_anchor.take() {
            Some(anchor) => (anchor.min(self.code.cursor), anchor.max(self.code.cursor)),
            None => (self.code.cursor, self.code.cursor),
        };
        let text = self.view_text(from, to);
        if text.is_empty() {
            return;
        }
        let lines = to - from + 1;
        self.notice = Some(match copy_to_clipboard(&text) {
            Ok(()) => format!("yanked {lines} line{}", if lines == 1 { "" } else { "s" }),
            Err(err) => format!("copy failed: {err}"),
        });
    }

    /// Content of the flattened view lines `from..=to` (fold markers are
    /// skipped, section separators are blank lines).
    fn view_text(&self, from: usize, to: usize) -> String {
        let Some(view) = self.current_view() else {
            return String::new();
        };
        view.flat_lines()
            .enumerate()
            .filter(|(index, _)| (from..=to).contains(index))
            .filter_map(|(_, flat)| flat.content())
            .collect::<Vec<_>>()
            .join("\n")
    }

    // --- sending to an AI agent pane ---

    /// `s`: capture the current line or the visual selection (which this
    /// ends, like yank) and queue the prompt composer — via the target
    /// picker when several agent panes are open.
    fn request_agent_send(&mut self) {
        if self.agent_config.backend == connect::Backend::Off {
            self.notice = Some("agent sending is off ([agent] in the config)".to_string());
            return;
        }
        let Some(file) = self.current_file() else {
            self.notice = Some("no file to send from".to_string());
            return;
        };
        if let Some(name) = self.virtual_name(file) {
            self.notice = Some(format!("the {name} is not code"));
            return;
        }
        let rel = file.path.display().to_string();
        // The VCS root may be relative ("."): the agent pane can have any
        // cwd, so the prompt needs a genuinely absolute location.
        let joined = self.vcs.root().join(&file.path);
        let abs = std::path::absolute(&joined)
            .unwrap_or(joined)
            .display()
            .to_string();
        let (from, to) = match self.code.select_anchor.take() {
            Some(anchor) => (anchor.min(self.code.cursor), anchor.max(self.code.cursor)),
            None => (self.code.cursor, self.code.cursor),
        };
        let code = self.view_text_for_prompt(from, to);
        if code.trim().is_empty() {
            self.notice = Some("nothing to send here".to_string());
            return;
        }
        let (start, end) = match self.current_view() {
            Some(view) => {
                let start = view.lineno_at(from).unwrap_or(1);
                (start, view.lineno_at(to).unwrap_or(start))
            }
            None => (1, 1),
        };
        let ctx = SendContext {
            file: abs,
            rel,
            start,
            end,
            code,
        };
        let Some(bridge) = connect::detect(&self.agent_config) else {
            self.notice = Some(
                "no agent connector — run drift inside herdr, tmux, cmux or rex (or set [agent] backend)"
                    .to_string(),
            );
            return;
        };
        let targets = match bridge.targets() {
            Ok(targets) => targets,
            Err(err) => {
                self.notice = Some(format!("{err:#}"));
                return;
            }
        };
        // A pinned target skips the picker entirely.
        if let Some(pin) = self.agent_config.target.clone() {
            match targets.iter().position(|t| t.id == pin || t.name == pin) {
                Some(pos) => self.open_agent_compose(targets, pos, ctx),
                None => self.notice = Some(format!("agent target '{pin}' has no pane")),
            }
            return;
        }
        match targets.len() {
            0 => {
                self.notice =
                    Some("no agent pane — start claude/codex/… in another pane".to_string());
            }
            1 => self.open_agent_compose(targets, 0, ctx),
            _ => {
                // A session already sent to keeps the aim — switching
                // targets is a choice, not something every `s` should
                // redo. Only its pane going away resets it.
                if let Some(pos) = self
                    .agent_last
                    .as_deref()
                    .and_then(|last| targets.iter().position(|target| target.id == last))
                {
                    self.open_agent_compose(targets, pos, ctx);
                    return;
                }
                // An agent split in drift's own tab is the unambiguous
                // intent — the drift-beside-claude workflow needs no
                // picker even when other agents run elsewhere. (↑/↓ in
                // the composer still reach the rest.)
                let only_here = {
                    let mut here = targets
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.place == connect::Place::SameTab);
                    match (here.next(), here.next()) {
                        (Some((pos, _)), None) => Some(pos),
                        _ => None,
                    }
                };
                if let Some(pos) = only_here {
                    self.open_agent_compose(targets, pos, ctx);
                    return;
                }
                let last = self.agent_last.as_deref();
                let rows = targets
                    .iter()
                    .map(|t| (t.label(), Some(t.id.as_str()) == last))
                    .collect();
                let cursor = targets
                    .iter()
                    .position(|t| Some(t.id.as_str()) == last)
                    .unwrap_or(0);
                self.picker = Some(Picker::Agent(AgentPicker {
                    rows,
                    targets,
                    ctx,
                    cursor,
                }));
            }
        }
    }

    /// Like [`Self::view_text`], but when the rows cover a change each
    /// row carries its unified-diff sigil (`-`/`+`, space for context)
    /// so the agent can tell the old line from the new. A selection of
    /// unchanged code stays plain.
    fn view_text_for_prompt(&self, from: usize, to: usize) -> String {
        let Some(view) = self.current_view() else {
            return String::new();
        };
        let rows: Vec<(Option<LineKind>, &str)> = view
            .flat_lines()
            .enumerate()
            .filter(|(index, _)| (from..=to).contains(index))
            .filter_map(|(_, flat)| match flat {
                FlatLine::Separator => Some((None, "")),
                FlatLine::Line(ViewLine::Diff { line, .. }) => {
                    Some((Some(line.kind), line.content.as_str()))
                }
                _ => None,
            })
            .collect();
        mark_changed_rows(&rows)
    }

    /// Open the prompt composer aimed at `targets[current]`; the whole
    /// list rides along so ↑/↓ can re-aim it while composing.
    fn open_agent_compose(&mut self, targets: Vec<AgentTarget>, current: usize, ctx: SendContext) {
        // The full label ("claude · this tab · idle") says where the
        // prompt is going before it's typed.
        let title = format!("prompt → {}", targets[current].label());
        self.compose = Some(Compose::new(
            ComposeKind::Agent {
                targets,
                current,
                ctx,
            },
            title,
        ));
    }

    /// Fill the template and type the prompt into the agent's pane.
    fn send_agent_prompt(&mut self, target: AgentTarget, ctx: SendContext, input: String) {
        let Some(bridge) = connect::detect(&self.agent_config) else {
            return; // it existed when the composer opened
        };
        let text = connect::format_prompt(&self.agent_config.template, &input, &ctx);
        self.notice = Some(
            match bridge.send(&target.id, &text, self.agent_config.submit) {
                Ok(()) => {
                    self.agent_last = Some(target.id.clone());
                    format!("sent to {} ({})", target.name, target.where_label)
                }
                Err(err) => format!("send failed: {err:#}"),
            },
        );
    }

    /// Screen position → (view line, char column) through the renderer's
    /// row map — long lines wrap, so a screen row is not a view line. The
    /// gutter columns map to char 0; on continuation rows, to the first
    /// char the row shows.
    fn position_to_text(&self, position: Position) -> TextPos {
        let area = self.layout.code_area;
        let row = position.y.saturating_sub(area.y) as usize;
        let map = &self.code.row_map;
        let (line, start) = map.get(row).or(map.last()).copied().unwrap_or((0, 0));
        let gutter = code_gutter(self.current_view().map_or(0, FileView::max_lineno));
        let ch = start.saturating_sub(gutter as usize)
            + position.x.saturating_sub(area.x + gutter) as usize;
        (line.min(self.view_len().saturating_sub(1)), ch)
    }

    fn finish_mouse_selection(&mut self) {
        let Some((start, end)) = self.code.mouse_selection() else {
            return;
        };
        self.code.mouse_sel = None;
        if start == end {
            // A plain click, not a drag: move the cursor to the clicked
            // line without scrolling the view.
            self.code.click_cursor(start.0, self.view_len());
            return;
        }
        let text = self.selected_text(start, end);
        if text.is_empty() {
            return;
        }
        self.notice = Some(match copy_to_clipboard(&text) {
            Ok(()) => format!("copied {} chars", text.chars().count()),
            Err(err) => format!("copy failed: {err}"),
        });
    }

    /// Text between two (line, char) positions, inclusive of the end char.
    fn selected_text(&self, (l0, c0): TextPos, (l1, c1): TextPos) -> String {
        let Some(view) = self.current_view() else {
            return String::new();
        };
        let mut out: Vec<String> = Vec::new();
        for (index, flat) in view.flat_lines().enumerate() {
            if index < l0 || index > l1 {
                continue;
            }
            let Some(content) = flat.content() else {
                continue;
            };
            let start = if index == l0 {
                char_to_byte(content, c0)
            } else {
                0
            };
            let end = if index == l1 {
                char_to_byte(content, c1 + 1)
            } else {
                content.len()
            };
            if start <= end {
                out.push(content[start..end].to_string());
            }
        }
        out.join("\n")
    }
}

/// One background status scan, run off the main thread with its own
/// repository handle (gix handles aren't shared across threads). The
/// recovery policy is deliberately forgiving: mid-operation states
/// (rebase, unborn HEAD) can fail to re-resolve the comparison — keep
/// reviewing against the old ancestor; a scoped commit can vanish
/// (rebase, amend) — widen back to everything rather than failing.
fn scan_status(
    root: &Path,
    cmp: Comparison,
    refresh_cmp: bool,
    checks: Vec<(PathBuf, Stamp)>,
) -> Result<Scan, String> {
    let vcs = vcs::detect(root).map_err(|e| e.to_string())?;
    let mut cmp = if refresh_cmp {
        // A branch review re-resolves at its own branch, which also
        // means a commit landing on it shows up live.
        let fresh = match cmp.work.is_some() {
            true => vcs.comparison_at(Some(&cmp.base_label), &cmp.work_label),
            false => vcs.comparison(Some(&cmp.base_label)),
        };
        match fresh {
            Ok(mut fresh) => {
                fresh.scope = cmp.scope.clone();
                fresh
            }
            Err(_) => cmp,
        }
    } else {
        cmp
    };
    let files = match vcs.changed_files(&cmp) {
        Ok(files) => files,
        Err(_) if cmp.scope != Scope::All => {
            cmp.scope = Scope::All;
            vcs.changed_files(&cmp).map_err(|e| e.to_string())?
        }
        Err(err) => return Err(err.to_string()),
    };
    let stale = review::stale(vcs.as_ref(), &cmp, &files, checks);
    Ok(Scan { cmp, files, stale })
}

/// Rows of an agent prompt: when any row is an actual change, every row
/// gets its unified-diff sigil; an all-context selection stays plain
/// (asking about unchanged code shouldn't read like a patch).
fn mark_changed_rows(rows: &[(Option<LineKind>, &str)]) -> String {
    let changed = rows
        .iter()
        .any(|(kind, _)| matches!(kind, Some(LineKind::Added | LineKind::Removed)));
    rows.iter()
        .map(|(kind, content)| match kind {
            _ if !changed => (*content).to_string(),
            Some(LineKind::Added) => format!("+{content}"),
            Some(LineKind::Removed) => format!("-{content}"),
            Some(LineKind::Context) => format!(" {content}"),
            // Section separators stay blank either way.
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn copy_to_clipboard(text: &str) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_text(text)?;
    Ok(())
}

/// Build the editor invocation from the config template: whitespace-split,
/// `{file}`/`{line}` substituted per argument, and the file path appended
/// when the template never mentions `{file}`.
fn editor_command(template: &str, path: &Path, line: u32) -> Option<std::process::Command> {
    let mut parts = template.split_whitespace();
    let mut command = std::process::Command::new(parts.next()?);
    let mut has_file = false;
    for part in parts {
        has_file |= part.contains("{file}");
        command.arg(
            part.replace("{file}", &path.display().to_string())
                .replace("{line}", &line.to_string()),
        );
    }
    if !has_file {
        command.arg(path);
    }
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processor::view::Deferred;
    use crate::vcs::model::{DiffLine, FileStatus, Hunk};

    /// What the stress cases may take, unoptimized, on a loaded machine.
    /// They finish in a fraction of it; the quadratic paths they guard
    /// against overshoot it by orders of magnitude.
    const STRESS_BUDGET_SECS: u64 = 20;

    /// A worktree on `main` whose repo also has a `feature` branch: the
    /// live comparison reads HEAD, a branch comparison that branch's tip.
    struct TwoBranchVcs;
    impl Vcs for TwoBranchVcs {
        fn root(&self) -> &Path {
            Path::new("/repo")
        }
        fn comparison(&self, base: Option<&str>) -> Result<Comparison, vcs::VcsError> {
            Ok(Comparison {
                base_label: base.unwrap_or("origin/main").to_string(),
                ancestor: RevisionId("ancestor".to_string()),
                work_label: "main".to_string(),
                scope: Scope::default(),
                work: None,
            })
        }
        fn comparison_at(
            &self,
            base: Option<&str>,
            work: &str,
        ) -> Result<Comparison, vcs::VcsError> {
            Ok(Comparison {
                work_label: work.to_string(),
                work: Some(RevisionId(format!("{work}-tip"))),
                ..self.comparison(base)?
            })
        }
        fn changed_files(&self, _cmp: &Comparison) -> Result<Vec<ChangedFile>, vcs::VcsError> {
            Ok(Vec::new())
        }
        fn file_diff(
            &self,
            _cmp: &Comparison,
            _file: &ChangedFile,
        ) -> Result<FileDiff, vcs::VcsError> {
            unimplemented!()
        }
        fn file_at_ancestor(&self, _cmp: &Comparison, _file: &ChangedFile) -> Option<String> {
            None
        }
        fn commits(&self, _cmp: &Comparison) -> Result<Vec<CommitInfo>, vcs::VcsError> {
            Ok(Vec::new())
        }
        fn unignored(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
            paths
        }
    }

    fn two_branch_app() -> App {
        let config = crate::config::load_at(Path::new("/nonexistent/config.toml")).unwrap();
        App::new(Box::new(TwoBranchVcs), None, config).unwrap()
    }

    #[test]
    fn picking_the_open_worktree_leaves_a_branch_review() {
        let mut app = two_branch_app();
        app.review_branch("feature", None).unwrap();
        assert_eq!(app.cmp.work_label, "feature");

        let root = app.canonical_root();
        app.switch_worktree(&root, Some(Scope::Committed)).unwrap();
        assert_eq!(app.cmp.work, None);
        assert_eq!(app.cmp.work_label, "main");
        assert_eq!(app.cmp.scope, Scope::Committed);
    }

    #[test]
    fn picking_the_open_worktree_keeps_its_review_checks_apart() {
        let mut app = two_branch_app();
        app.review.toggle(Path::new("src/live.rs"), None);
        app.review_branch("feature", None).unwrap();
        assert!(!app.review.contains(Path::new("src/live.rs")));

        let root = app.canonical_root();
        app.switch_worktree(&root, None).unwrap();
        assert!(app.review.contains(Path::new("src/live.rs")));
    }

    /// A review of `files` files that each show the same added `lines`.
    /// No repository is at its root, so views compute on the calling
    /// thread and the tests see every one of them deterministically.
    struct StressVcs {
        files: usize,
        lines: Vec<String>,
    }
    impl Vcs for StressVcs {
        fn root(&self) -> &Path {
            Path::new("/nonexistent/stress")
        }
        fn comparison(&self, base: Option<&str>) -> Result<Comparison, vcs::VcsError> {
            TwoBranchVcs.comparison(base)
        }
        fn changed_files(&self, _cmp: &Comparison) -> Result<Vec<ChangedFile>, vcs::VcsError> {
            Ok((0..self.files)
                .map(|n| ChangedFile {
                    status: FileStatus::Added,
                    path: PathBuf::from(format!("data/part{:03}/file{n:05}.txt", n / 50)),
                    old_path: None,
                })
                .collect())
        }
        fn file_diff(
            &self,
            _cmp: &Comparison,
            _file: &ChangedFile,
        ) -> Result<FileDiff, vcs::VcsError> {
            let lines = self
                .lines
                .iter()
                .zip(1..)
                .map(|(content, lineno)| DiffLine {
                    kind: LineKind::Added,
                    old_lineno: None,
                    new_lineno: Some(lineno),
                    content: content.clone(),
                })
                .collect();
            Ok(FileDiff::Text {
                hunks: vec![Hunk {
                    old_range: (0, 0),
                    new_range: (1, self.lines.len() as u32),
                    header: String::new(),
                    lines,
                }],
            })
        }
        fn file_at_ancestor(&self, _cmp: &Comparison, _file: &ChangedFile) -> Option<String> {
            None
        }
        fn commits(&self, _cmp: &Comparison) -> Result<Vec<CommitInfo>, vcs::VcsError> {
            Ok(Vec::new())
        }
        fn unignored(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
            paths
        }
    }

    fn stress_app(files: usize, lines: Vec<String>) -> App {
        let config = crate::config::load_at(Path::new("/nonexistent/config.toml")).unwrap();
        App::new(Box::new(StressVcs { files, lines }), None, config).unwrap()
    }

    fn press(app: &mut App, key: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))
            .unwrap();
    }

    /// Draw one frame and return the text on it.
    fn frame(app: &mut App) -> String {
        let backend = ratatui::backend::TestBackend::new(160, 48);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        buffer.content().iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn the_help_overlay_shows_every_description_whole() {
        let mut app = stress_app(1, vec!["one line".to_string()]);
        press(&mut app, '?');
        let shown = frame(&mut app);
        for (_, description) in app.keymap.help_rows() {
            assert!(shown.contains(description), "clipped: {description}");
        }
    }

    #[test]
    fn line_numbers_past_four_digits_keep_the_code_in_one_column() {
        let lines = (0..10_050).map(|n| format!("row {n}")).collect();
        let mut app = stress_app(1, lines);
        // A first frame, as there always is before a key: it is what
        // places the cursor in a newly shown view.
        frame(&mut app);
        press(&mut app, 'l');
        press(&mut app, 'G');
        let shown = frame(&mut app);
        // One gutter for the whole view: the last row's five digits and
        // an earlier row's alike, the text starting in the same column.
        assert!(shown.contains("▎10050 row 10049"));
        assert!(shown.contains("▎10020 row 10019"));
        press(&mut app, 'g');
        assert!(frame(&mut app).contains("▎    1 row 0"));
    }

    #[test]
    fn a_large_review_warms_only_the_files_near_the_cursor() {
        let mut app = stress_app(5_000, vec!["one line".to_string()]);
        let window = app.prefetch_window();
        assert_eq!(window.len(), PREFETCH_AHEAD);
        assert!(!window.contains(&app.current.unwrap()));

        // Further in, the files just left stay warm too — and that is
        // all, however long the list.
        for _ in 0..20 {
            press(&mut app, 'j');
        }
        let current = app.current.unwrap();
        let window = app.prefetch_window();
        assert_eq!(window.len(), PREFETCH_AHEAD + PREFETCH_BEHIND);
        assert!(!window.contains(&current));
        let (ahead, behind) = window.split_at(PREFETCH_AHEAD);
        assert!(ahead.iter().all(|&index| index > current));
        assert!(behind.iter().all(|&index| index < current));
    }

    #[test]
    fn stepping_through_ten_thousand_files_stays_within_its_time_budget() {
        let started = std::time::Instant::now();
        let mut app = stress_app(10_000, vec!["one line".to_string()]);
        frame(&mut app);
        for _ in 0..200 {
            press(&mut app, 'j');
            frame(&mut app);
        }
        press(&mut app, 'G');
        assert!(frame(&mut app).contains("file09999.txt"));
        assert!(started.elapsed() < Duration::from_secs(STRESS_BUDGET_SECS));
    }

    #[test]
    fn a_minified_file_waits_for_the_key_then_draws_within_its_time_budget() {
        let minified = "var a=1;".repeat(250_000);
        let mut app = stress_app(1, vec![minified]);
        assert!(matches!(
            app.current_view(),
            Some(FileView::Deferred(Deferred::LongLine(2_000_000)))
        ));
        assert!(frame(&mut app).contains("looks minified"));

        let started = std::time::Instant::now();
        press(&mut app, 'o');
        assert!(matches!(
            app.current_view(),
            Some(FileView::Sections { .. })
        ));
        for _ in 0..20 {
            assert!(frame(&mut app).contains("var a=1;var a=1;"));
        }
        assert!(started.elapsed() < Duration::from_secs(STRESS_BUDGET_SECS));
    }

    #[test]
    fn a_view_that_lands_late_shows_only_if_it_is_still_awaited() {
        let lines = (1..=60).map(|n| format!("line {n}")).collect();
        let mut app = stress_app(3, lines);
        let index = app.current.unwrap();
        let shown = app.files[index].path.clone();
        let other = (index + 1) % app.files.len();

        // As if the worker outlasted the wait: nothing to show yet, and
        // the line the cursor was headed for remembered.
        let view = app.compute_view(index).unwrap();
        let elsewhere = app.compute_view(other).unwrap();
        app.cache.clear_views();
        app.loading = Some(shown.clone());
        app.reanchor_cursor(Some(40));
        assert!(app.view_loading());
        assert!(frame(&mut app).contains("loading…"));

        let stamp = app.cache.stamp();
        // A view for a file that isn't on screen costs no frame…
        let path = app.files[other].path.clone();
        assert!(!app.on_view_ready(stamp, path.clone(), Ok(elsewhere)));
        assert!(app.cache.get(&path).is_some());
        // …one computed before the options changed is dropped…
        assert!(!app.on_view_ready(stamp - 1, shown.clone(), Ok(FileView::Binary)));
        assert!(app.view_loading());
        // …and the awaited one lands with the cursor where it was going.
        assert!(app.on_view_ready(stamp, shown, Ok(view)));
        assert!(!app.view_loading());
        assert_eq!(app.current_anchor().1, Some(40));
    }

    /// As if a reload's scan outlasted the wait: the list on screen is
    /// down, and the new one is expected under the returned sequence.
    fn reload_still_scanning(app: &mut App) -> u64 {
        app.scan.cancel();
        app.scan.list_pending = true;
        app.scan.inflight = true;
        let seq = app.scan.next_seq();
        app.clear_files();
        seq
    }

    #[test]
    fn a_list_that_lands_late_fills_panes_the_reload_had_emptied() {
        let mut app = stress_app(3, vec!["one line".to_string()]);
        let files = app.files.clone();
        let scan = |app: &App, files: &[ChangedFile]| Scan {
            cmp: app.cmp.clone(),
            files: files.to_vec(),
            stale: Vec::new(),
        };

        let seq = reload_still_scanning(&mut app);
        assert!(app.scanning());
        let shown = frame(&mut app);
        assert!(shown.contains("scanning changes…"));
        assert!(!shown.contains("file00000.txt"));
        // Keys land on an empty review meanwhile, a refresh included:
        // the scan under way already brings everything.
        for key in ['j', 'k', 'l', 'r'] {
            press(&mut app, key);
        }
        assert_eq!(app.scan.seq, seq);

        // A scan the reload superseded is not the list being awaited.
        let superseded = scan(&app, &files[..1]);
        app.on_status_ready(seq - 1, Ok(superseded)).unwrap();
        assert!(app.scanning());

        let awaited = scan(&app, &files);
        app.on_status_ready(seq, Ok(awaited)).unwrap();
        assert!(!app.scanning());
        assert_eq!(app.files.len(), 3);
        assert!(frame(&mut app).contains("one line"));
    }

    #[test]
    fn a_list_that_cannot_be_read_takes_the_old_one_off_the_screen() {
        let mut app = stress_app(3, vec!["one line".to_string()]);
        app.scan.cancel();
        app.scan.list_pending = true;
        let seq = app.scan.next_seq();

        app.on_status_ready(seq, Err("no such repository".to_string()))
            .unwrap();
        assert!(!app.scanning());
        assert_eq!(
            app.notice(),
            Some("cannot read changes: no such repository")
        );
        let shown = frame(&mut app);
        assert!(shown.contains("no changes"));
        assert!(!shown.contains("file00000.txt"));
    }

    /// Far more than a scan of the fixture takes; only one that never
    /// lands reaches it.
    const PATIENCE: Duration = Duration::from_secs(60);

    fn git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("failed to run git");
        assert!(output.status.success(), "git {args:?} failed");
    }

    /// A repository on disk — the scan thread opens its own handle, so
    /// only a real one takes a reload off this thread. On `feature`,
    /// one commit past `master`, with an uncommitted edit and an
    /// untracked file.
    fn repo_on_disk() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let write = |file: &str, content: &str| std::fs::write(dir.join(file), content).unwrap();
        git(dir, &["init", "-q", "-b", "master"]);
        git(dir, &["config", "user.email", "t@t.co"]);
        git(dir, &["config", "user.name", "T"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
        write("committed.txt", "one\n");
        write("edited.txt", "one\n");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "initial"]);
        git(dir, &["checkout", "-qb", "feature"]);
        write("committed.txt", "one\ntwo\n");
        git(dir, &["commit", "-qam", "committed work"]);
        write("edited.txt", "one\nuncommitted\n");
        write("untracked.txt", "new\n");
        tmp
    }

    /// An app on the repository whose list hasn't been asked for yet.
    fn app_on_disk(dir: &Path) -> App {
        let config = crate::config::load_at(Path::new("/nonexistent/config.toml")).unwrap();
        App::build(vcs::detect(dir).unwrap(), Some("master"), config).unwrap()
    }

    /// The list on screen once the one being scanned for is in.
    fn settled_list(app: &mut App) -> Vec<String> {
        while app.scanning() {
            let event = app.events_rx.recv_timeout(PATIENCE).unwrap();
            app.dispatch(event);
        }
        app.files
            .iter()
            .map(|file| file.path.display().to_string())
            .collect()
    }

    #[test]
    fn a_reload_brings_the_same_list_however_long_its_scan_takes() {
        let tmp = repo_on_disk();
        // Waited out, the list comes straight back; not waited for at
        // all, it arrives as an event.
        for wait in [PATIENCE, Duration::ZERO] {
            let mut app = app_on_disk(tmp.path());
            app.reload_within(wait).unwrap();
            assert_eq!(
                settled_list(&mut app),
                ["committed.txt", "edited.txt", "untracked.txt"]
            );

            app.cmp.scope = Scope::Uncommitted;
            app.reload_within(wait).unwrap();
            assert_eq!(settled_list(&mut app), ["edited.txt", "untracked.txt"]);
            assert_eq!(app.current_file().unwrap().path, Path::new("edited.txt"));
        }
    }

    #[test]
    fn every_switch_of_what_is_reviewed_lands_on_its_own_list() {
        let tmp = repo_on_disk();
        let mut app = app_on_disk(tmp.path());
        app.reload().unwrap();
        settled_list(&mut app);

        app.set_scope(Scope::Committed).unwrap();
        assert_eq!(settled_list(&mut app), ["committed.txt"]);
        app.set_scope(Scope::All).unwrap();

        // Against its own branch only the working copy differs.
        assert!(app.set_base("feature").unwrap());
        assert_eq!(settled_list(&mut app), ["edited.txt", "untracked.txt"]);
        assert!(app.set_base("master").unwrap());

        app.review_branch("master", None).unwrap();
        assert_eq!(settled_list(&mut app), [] as [&str; 0]);
        let root = app.canonical_root();
        app.switch_worktree(&root, None).unwrap();
        assert_eq!(
            settled_list(&mut app),
            ["committed.txt", "edited.txt", "untracked.txt"]
        );

        // A pull request brings its own files; leaving it brings the
        // working copy's back.
        let detail = PrDetail {
            number: 7,
            title: "a pull request".to_string(),
            body: String::new(),
            author: "reviewer".to_string(),
            source_branch: "feature".to_string(),
            target_branch: "master".to_string(),
            head_sha: String::new(),
            base_sha: String::new(),
            start_sha: None,
            node_id: String::new(),
            url: String::new(),
        };
        let data = PrData {
            detail,
            files: Vec::new(),
            threads: Vec::new(),
            conversation: Vec::new(),
            viewed: None,
        };
        app.enter_pr_session(Arc::new(data)).unwrap();
        assert_eq!(app.files.len(), 1);
        app.leave_pr_session().unwrap();
        assert_eq!(
            settled_list(&mut app),
            ["committed.txt", "edited.txt", "untracked.txt"]
        );
    }

    fn parts(command: &std::process::Command) -> (String, Vec<String>) {
        (
            command.get_program().to_string_lossy().into_owned(),
            command
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        )
    }

    #[test]
    fn editor_command_substitutes_and_appends() {
        let path = Path::new("/repo/src/main.rs");
        // Default shape: no {file} → the path is appended.
        let cmd = editor_command("nvim +{line}", path, 42).unwrap();
        assert_eq!(
            parts(&cmd),
            (
                "nvim".to_string(),
                vec!["+42".to_string(), "/repo/src/main.rs".to_string()]
            )
        );
        // Explicit {file}: substituted in place, nothing appended.
        let cmd = editor_command("code -g {file}:{line}", path, 7).unwrap();
        assert_eq!(
            parts(&cmd),
            (
                "code".to_string(),
                vec!["-g".to_string(), "/repo/src/main.rs:7".to_string()]
            )
        );
        // A bare program name still gets the file.
        let cmd = editor_command("vi", path, 1).unwrap();
        assert_eq!(
            parts(&cmd),
            ("vi".to_string(), vec!["/repo/src/main.rs".to_string()])
        );
        // An empty template is rejected.
        assert!(editor_command("  ", path, 1).is_none());
    }

    #[test]
    fn prompt_rows_carry_diff_sigils_only_around_changes() {
        // A selection containing a change reads as a unified diff…
        let rows = [
            (Some(LineKind::Context), "const subtotal = total();"),
            (Some(LineKind::Removed), "lines.push(`Subtotal: ${x}`);"),
            (
                Some(LineKind::Added),
                "lines.push(`Subtotal (${n}): ${x}`);",
            ),
            (None, ""),
        ];
        assert_eq!(
            mark_changed_rows(&rows),
            " const subtotal = total();\n\
             -lines.push(`Subtotal: ${x}`);\n\
             +lines.push(`Subtotal (${n}): ${x}`);\n"
        );
        // …while unchanged code stays plain.
        let plain = [
            (Some(LineKind::Context), "fn demo() {"),
            (Some(LineKind::Context), "}"),
        ];
        assert_eq!(mark_changed_rows(&plain), "fn demo() {\n}");
    }
}
