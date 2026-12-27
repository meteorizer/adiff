//! The window: state, commands and chrome. Text editing is in `edit`, drawing
//! of the two panes in `paint`.

mod edit;
mod paint;
#[cfg(test)]
mod tests;
mod theme;

use std::{
    borrow::Cow,
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};

use adiff::{
    diff::{Alignment, Hunk, Ignore, compare, examine, refine},
    doc::Document,
    folds::Folds,
    layout::LineLayout,
    load::{self, Container, Encoding, Progress, Stamp},
    text::{self, Codec, Decoded},
};
use gpui::{prelude::*, *};
use theme::{LINE_HEIGHT, Theme, UI_FONT_SIZE};

actions!(
    adiff,
    [
        Open,
        Save,
        SaveBoth,
        Refresh,
        Swap,
        NextDiff,
        PreviousDiff,
        CopyToRight,
        CopyToLeft,
        ToggleWrap,
        ToggleWhitespace,
        ToggleEol,
        ToggleDiffsOnly,
        Dismiss,
        Undo,
        Redo,
        Copy,
        Cut,
        Paste,
        SelectAll,
        Newline,
        Tab,
        SwitchSide,
        Backspace,
        Delete,
        BackspaceWord,
        DeleteWord,
        Left,
        Right,
        Up,
        Down,
        WordLeft,
        WordRight,
        LineStart,
        LineEnd,
        PageUp,
        PageDown,
        FileStart,
        FileEnd,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectWordLeft,
        SelectWordRight,
        SelectLineStart,
        SelectLineEnd,
        SelectPageUp,
        SelectPageDown,
        SelectFileStart,
        SelectFileEnd,
        Quit,
    ]
);

/// The platform's main shortcut modifier: Command on macOS, Control elsewhere.
#[cfg(target_os = "macos")]
macro_rules! main_key {
    ($key:literal) => {
        concat!("cmd-", $key)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! main_key {
    ($key:literal) => {
        concat!("ctrl-", $key)
    };
}

pub fn bind_keys(cx: &mut App) {
    fn key(keys: &'static str, action: impl Action) -> KeyBinding {
        KeyBinding::new(keys, action, Some("Diff"))
    }
    cx.bind_keys([
        key(main_key!("o"), Open),
        key(main_key!("s"), Save),
        key(main_key!("shift-s"), SaveBoth),
        key("f5", Refresh),
        key("f8", NextDiff),
        key("shift-f8", PreviousDiff),
        key("alt-down", NextDiff),
        key("alt-up", PreviousDiff),
        key("alt-right", CopyToRight),
        key("alt-left", CopyToLeft),
        key("alt-z", ToggleWrap),
        key("alt-w", ToggleWhitespace),
        key("alt-e", ToggleEol),
        key("alt-d", ToggleDiffsOnly),
        key("escape", Dismiss),
        key("f6", SwitchSide),
        key(main_key!("z"), Undo),
        key(main_key!("shift-z"), Redo),
        key(main_key!("y"), Redo),
        key(main_key!("c"), Copy),
        key(main_key!("x"), Cut),
        key(main_key!("v"), Paste),
        key(main_key!("a"), SelectAll),
        key(main_key!("q"), Quit),
        key("enter", Newline),
        key("shift-enter", Newline),
        key("tab", Tab),
        key("backspace", Backspace),
        key("shift-backspace", Backspace),
        key("delete", Delete),
        key("left", Left),
        key("right", Right),
        key("up", Up),
        key("down", Down),
        key("home", LineStart),
        key("end", LineEnd),
        key("pageup", PageUp),
        key("pagedown", PageDown),
        key("shift-left", SelectLeft),
        key("shift-right", SelectRight),
        key("shift-up", SelectUp),
        key("shift-down", SelectDown),
        key("shift-home", SelectLineStart),
        key("shift-end", SelectLineEnd),
        key("shift-pageup", SelectPageUp),
        key("shift-pagedown", SelectPageDown),
    ]);
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            key("cmd-left", LineStart),
            key("cmd-right", LineEnd),
            key("cmd-up", FileStart),
            key("cmd-down", FileEnd),
            key("cmd-shift-left", SelectLineStart),
            key("cmd-shift-right", SelectLineEnd),
            key("cmd-shift-up", SelectFileStart),
            key("cmd-shift-down", SelectFileEnd),
            key("ctrl-left", WordLeft),
            key("ctrl-right", WordRight),
            key("ctrl-shift-left", SelectWordLeft),
            key("ctrl-shift-right", SelectWordRight),
            key("alt-backspace", BackspaceWord),
            key("alt-delete", DeleteWord),
        ]);
    } else {
        cx.bind_keys([
            key("ctrl-left", WordLeft),
            key("ctrl-right", WordRight),
            key("ctrl-shift-left", SelectWordLeft),
            key("ctrl-shift-right", SelectWordRight),
            key("ctrl-home", FileStart),
            key("ctrl-end", FileEnd),
            key("ctrl-shift-home", SelectFileStart),
            key("ctrl-shift-end", SelectFileEnd),
            key("ctrl-backspace", BackspaceWord),
            key("ctrl-delete", DeleteWord),
        ]);
    }
}

/// One of the two files.
struct Side {
    path: Option<PathBuf>,
    doc: Document,
    container: Container,
    /// The encoding chosen by the user, if it was not left to be recognized.
    encoding: Option<Encoding>,
    stamp: Option<Stamp>,
    /// Identifies the current content; undo returns to earlier numbers.
    revision: u64,
    saved_revision: u64,
    saving: bool,
    /// Only the start of the file is loaded so far. Must never be saved.
    partial: bool,
}

impl Side {
    fn empty() -> Side {
        Side {
            path: None,
            doc: Document::empty(),
            container: Container::Plain,
            encoding: None,
            stamp: None,
            revision: 0,
            saved_revision: 0,
            saving: false,
            partial: false,
        }
    }

    fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
    }

    fn is_unused(&self) -> bool {
        self.path.is_none() && self.doc.line_count() == 0
    }

    /// What it takes to read the file again in the same way.
    fn request(&self) -> Request {
        Some((self.path.clone()?, self.encoding))
    }

    fn changed_on_disk(&self) -> bool {
        match (&self.path, self.stamp) {
            (Some(path), Some(stamp)) => Stamp::of(path).ok() != Some(stamp),
            _ => false,
        }
    }

    fn name(&self) -> String {
        match self.path.as_ref().and_then(|p| p.file_name()) {
            Some(name) => name.to_string_lossy().into_owned(),
            None => "Untitled".into(),
        }
    }
}

/// A file to open, and its encoding unless that is to be recognized.
type Request = Option<(PathBuf, Option<Encoding>)>;

/// A caret position: a line and a byte offset into its decoded text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct TextPos {
    line: usize,
    byte: usize,
}

struct Job {
    progress: Arc<Progress>,
    _task: Task<()>,
}

/// What to do about unsaved changes.
#[derive(Clone, Copy)]
enum Answer {
    Save(&'static [usize]),
    Discard,
    Cancel,
}

enum Drag {
    Select,
    /// Offset of the pointer from the top of the scrollbar thumb.
    Thumb(f32),
}

type Refined = Option<Rc<[Vec<Range<usize>>; 2]>>;

/// Layouts of lines near the viewport, valid for one state of the documents.
#[derive(Default)]
struct Cache {
    wrap: Option<usize>,
    lines: HashMap<(usize, usize), Rc<LineLayout>>,
    refined: HashMap<(usize, usize), Refined>,
}

/// What the command line asks for.
#[derive(Default)]
pub struct Options {
    pub paths: Vec<PathBuf>,
    pub wrap: bool,
    pub diffs_only: bool,
    pub ignore: Ignore,
    /// Print times relative to this.
    pub timing: Option<std::time::Instant>,
}

pub struct DiffView {
    focus: FocusHandle,
    theme: Theme,
    sides: [Side; 2],
    map: Alignment,
    /// Changes whenever `map` does.
    map_version: u64,
    /// Changes whenever the documents or their alignment do.
    contents: u64,
    job: Option<Job>,
    /// Compares what was too large for that during an edit.
    settling: Option<Job>,
    message: Option<SharedString>,

    wrap: bool,
    ignore: Ignore,
    diffs_only: bool,
    /// Present while only differences are shown.
    folds: Option<Folds>,
    /// The side whose list of encodings is open.
    menu: Option<usize>,

    active: usize,
    caret: TextPos,
    anchor: TextPos,
    goal_column: Option<usize>,
    /// Text being composed by an input method, in the caret's line.
    marked: Option<Range<usize>>,
    undo: Vec<edit::Step>,
    redo: Vec<edit::Step>,
    revisions: u64,

    /// First visible row, and how many text lines of it are scrolled away.
    top: usize,
    top_offset: f64,
    /// Columns scrolled to the right.
    left: f32,
    drag: Option<Drag>,
    /// Copy button under the pointer: hunk, side to copy from.
    hovered: Option<(usize, usize)>,

    cache: Cache,
    geometry: paint::Geometry,
    overview: paint::Overview,
    timing: Option<std::time::Instant>,
    _subscriptions: Vec<Subscription>,
}

impl DiffView {
    pub fn new(options: Options, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let subscriptions = vec![
            cx.observe_window_appearance(window, |this, window, cx| {
                this.theme = Theme::of(window.appearance());
                cx.notify();
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.look_for_changes_on_disk(cx);
                }
            }),
        ];
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.may_close(window, cx))
                .unwrap_or(true)
        });
        let sides = [Side::empty(), Side::empty()];
        let mut this = DiffView {
            focus,
            theme: Theme::of(window.appearance()),
            map: Alignment::new(Vec::new(), [&sides[0].doc, &sides[1].doc]),
            sides,
            map_version: 0,
            contents: 0,
            job: None,
            settling: None,
            message: None,
            wrap: options.wrap,
            ignore: options.ignore,
            diffs_only: options.diffs_only,
            folds: None,
            menu: None,
            active: 0,
            caret: TextPos::default(),
            anchor: TextPos::default(),
            goal_column: None,
            marked: None,
            undo: Vec::new(),
            redo: Vec::new(),
            revisions: 0,
            top: 0,
            top_offset: 0.,
            left: 0.,
            drag: None,
            hovered: None,
            cache: Cache::default(),
            geometry: Default::default(),
            overview: Default::default(),
            timing: options.timing,
            _subscriptions: subscriptions,
        };
        let mut paths = options.paths.into_iter().map(|p| (p, None));
        this.load([paths.next(), paths.next()], window, cx);
        this
    }

    fn docs(&self) -> [&Document; 2] {
        [&self.sides[0].doc, &self.sides[1].doc]
    }

    /// Whether there are two texts to compare at all.
    fn comparing(&self) -> bool {
        !self.sides[0].is_unused() && !self.sides[1].is_unused()
    }

    fn set_map(&mut self, map: Alignment) {
        self.map = map;
        self.contents_changed(None);
    }

    /// `pinned` is a row to show even if it is equal on both sides.
    fn contents_changed(&mut self, pinned: Option<usize>) {
        self.contents += 1;
        if let Some(job) = self.settling.take() {
            job.progress.cancel.store(true, Relaxed);
        }
        self.cache.lines.clear();
        self.cache.refined.clear();
        self.fold(pinned);
        self.clamp_scroll();
    }

    /// Finishes the comparison of large hunks in the background.
    fn settle(&mut self, cx: &mut Context<Self>) {
        if !self.map.has_rough() {
            return;
        }
        let progress = Arc::new(Progress::default());
        let (shared, contents, ignore) = (progress.clone(), self.contents, self.ignore);
        let task = cx.spawn(async move |this, cx| {
            // While someone types, only the last state matters.
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let Ok((rough, docs)) = this.read_with(cx, |this, _| {
                (this.map.rough(), this.docs().map(Document::clone))
            }) else {
                return;
            };
            let work = cx.background_spawn(async move {
                let docs = [&docs[0], &docs[1]];
                let found = rough
                    .into_iter()
                    .map(|(i, hunk)| anyhow::Ok((i, examine(docs, &hunk, ignore, &shared)?)));
                found.collect::<anyhow::Result<Vec<_>>>()
            });
            let Ok(found) = work.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.contents == contents {
                    this.keep_place(|this| {
                        this.map.settle(found);
                        this.contents_changed(Some(this.caret_row()));
                    });
                    cx.notify();
                }
            });
        });
        self.settling = Some(Job {
            progress,
            _task: task,
        });
    }

    fn fold(&mut self, pinned: Option<usize>) {
        self.map_version += 1;
        self.folds = (self.diffs_only && self.comparing()).then(|| Folds::new(&self.map, pinned));
    }

    fn line_layout(&mut self, side: usize, line: usize) -> Rc<LineLayout> {
        if self.cache.lines.len() > 4096 {
            self.cache.lines.clear();
        }
        let doc = &self.sides[side].doc;
        let wrap = self.cache.wrap;
        self.cache
            .lines
            .entry((side, line))
            .or_insert_with(|| Rc::new(LineLayout::new(doc.line(line), doc.codec, wrap)))
            .clone()
    }

    fn refined(&mut self, lines: [usize; 2]) -> Refined {
        if self.cache.refined.len() > 4096 {
            self.cache.refined.clear();
        }
        let key = (lines[0], lines[1]);
        if let Some(r) = self.cache.refined.get(&key) {
            return r.clone();
        }
        let [a, b] = [0, 1].map(|s| self.line_layout(s, lines[s]));
        let refined = refine(a.text(), b.text()).map(Rc::new);
        self.cache.refined.insert(key, refined.clone());
        refined
    }

    // ---- Files ----------------------------------------------------------

    fn load(&mut self, paths: [Request; 2], window: &mut Window, cx: &mut Context<Self>) {
        if paths.iter().all(|p| p.is_none()) {
            return;
        }
        let replaced = [paths[0].is_some(), paths[1].is_some()];
        self.guard_unsaved(replaced, window, cx, move |this, window, cx| {
            this.load_now(paths, window, cx)
        });
    }

    /// Shows the start of the files at once, then the whole comparison.
    fn load_now(&mut self, mut paths: [Request; 2], window: &mut Window, cx: &mut Context<Self>) {
        // A side whose loading this interrupts has to start over.
        for (path, side) in paths.iter_mut().zip(&self.sides) {
            if side.partial && path.is_none() {
                *path = side.request();
            }
        }
        let keep = [0, 1].map(|s| self.sides[s].doc.clone());
        let ignore = self.ignore;
        let progress = Arc::new(Progress::default());
        self.cancel_job();
        self.message = None;

        let shared = progress.clone();
        let opened = {
            let paths = paths.clone();
            cx.background_spawn(async move {
                let open = |file: Request| file.map(|(p, e)| load::open(&p, e)).transpose();
                let [a, b] = paths;
                let opened = [open(a)?, open(b)?];
                let size = |o: &Option<load::Opened>| o.as_ref().map_or(0, |o| o.text_len());
                shared
                    .total
                    .store(size(&opened[0]) + size(&opened[1]), Relaxed);
                let docs = [0, 1].map(|s| match &opened[s] {
                    Some(o) => o.preview(),
                    None => keep[s].clone(),
                });
                let hunks = compare(
                    [&docs[0], &docs[1]],
                    [None, None],
                    ignore,
                    &Progress::default(),
                )?;
                let map = Alignment::new(hunks, [&docs[0], &docs[1]]);
                anyhow::Ok((opened, docs, map, keep))
            })
        };
        let shared = progress.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = opened.await;
            let (opened, docs, map, keep) = match result {
                Ok(r) => r,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| this.job_failed(e, cx));
                    return;
                }
            };
            // Nothing is left to do if the preview was the whole file.
            let complete = [0, 1].map(|s| {
                opened[s]
                    .as_ref()
                    .is_none_or(|o| docs[s].byte_len() == o.text_len())
            }) == [true, true];
            let shown = this.update_in(cx, |this, window, cx| {
                let [doc_a, doc_b] = docs;
                for (s, doc) in [doc_a, doc_b].into_iter().enumerate() {
                    if let Some(o) = &opened[s] {
                        this.revisions += 1;
                        this.sides[s] = Side {
                            path: paths[s].as_ref().map(|p| p.0.clone()),
                            doc,
                            container: o.container,
                            encoding: paths[s].as_ref().and_then(|p| p.1),
                            stamp: Some(o.stamp),
                            revision: this.revisions,
                            saved_revision: this.revisions,
                            saving: false,
                            partial: !complete,
                        };
                    }
                }
                this.reset_view([0, 1].map(|s| opened[s].is_some()));
                this.set_map(map);
                this.update_title(window);
                if complete {
                    this.job = None;
                    this.finish_timing("compared");
                }
                cx.notify();
            });
            if shown.is_err() || complete {
                return;
            }
            let result = cx
                .background_spawn(async move {
                    let mut docs = keep;
                    let mut hashes = [None, None];
                    for s in 0..2 {
                        if let Some(o) = &opened[s] {
                            let (doc, h) = o.index(&shared)?;
                            docs[s] = doc;
                            hashes[s] = Some(h);
                        }
                    }
                    let hunks = compare([&docs[0], &docs[1]], hashes, ignore, &shared)?;
                    let map = Alignment::new(hunks, [&docs[0], &docs[1]]);
                    anyhow::Ok((docs, map))
                })
                .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(([a, b], map)) => {
                    this.sides[0].doc = a;
                    this.sides[1].doc = b;
                    for side in &mut this.sides {
                        side.partial = false;
                    }
                    this.job = None;
                    this.set_map(map);
                    this.finish_timing("compared");
                    cx.notify();
                }
                Err(e) => this.job_failed(e, cx),
            });
        });
        self.start_job(progress, task, cx);
    }

    /// Compares the current contents again from scratch.
    fn compare_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_job();
        let docs = [0, 1].map(|s| self.sides[s].doc.clone());
        let ignore = self.ignore;
        let progress = Arc::new(Progress::default());
        progress
            .total
            .store(docs[0].byte_len() + docs[1].byte_len(), Relaxed);
        let shared = progress.clone();
        let work = cx.background_spawn(async move {
            let docs = [&docs[0], &docs[1]];
            let hunks = compare(docs, [None, None], ignore, &shared)?;
            anyhow::Ok(Alignment::new(hunks, docs))
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(map) => {
                    this.job = None;
                    this.set_map(map);
                    this.reveal_caret();
                    cx.notify();
                }
                Err(e) => this.job_failed(e, cx),
            });
        });
        self.start_job(progress, task, cx);
    }

    /// Documents cannot be edited while a job runs, so its result always fits.
    fn start_job(&mut self, progress: Arc<Progress>, task: Task<()>, cx: &mut Context<Self>) {
        self.job = Some(Job {
            progress,
            _task: task,
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let running = this.update(cx, |this, cx| {
                    cx.notify();
                    this.job.is_some()
                });
                if !running.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn cancel_job(&mut self) {
        if let Some(job) = self.job.take() {
            job.progress.cancel.store(true, Relaxed);
        }
    }

    fn job_failed(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.job = None;
        self.message = Some(format!("{error:#}").into());
        let partial = [0, 1].map(|s| self.sides[s].partial);
        if partial != [false, false] {
            for side in &mut self.sides {
                if side.partial {
                    *side = Side::empty();
                }
            }
            self.reset_view(partial);
            let docs = self.docs();
            let lines = docs.map(|d| 0..d.line_count());
            let [a, b] = lines;
            let hunks = if a.is_empty() && b.is_empty() {
                Vec::new()
            } else {
                vec![Hunk::new(a, b)]
            };
            self.set_map(Alignment::new(hunks, docs));
        }
        cx.notify();
    }

    fn reset_view(&mut self, replaced: [bool; 2]) {
        // What was done to a file that stays can still be undone.
        self.undo.retain(|step| !replaced[step.side]);
        self.redo.retain(|step| !replaced[step.side]);
        self.caret = TextPos::default();
        self.anchor = TextPos::default();
        self.goal_column = None;
        self.marked = None;
        (self.top, self.top_offset, self.left) = (0, 0., 0.);
        if self.sides[self.active].is_unused() {
            self.active = 1 - self.active;
        }
    }

    fn update_title(&self, window: &mut Window) {
        let title = if self.comparing() {
            format!("{} ↔ {}", self.sides[0].name(), self.sides[1].name())
        } else {
            "adiff".into()
        };
        window.set_window_title(&title);
    }

    fn pick_file(&mut self, side: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.open_paths(paths, side.unwrap_or(this.active), window, cx)
            });
        })
        .detach();
    }

    /// Two files go to both sides, a single one to the given side.
    fn open_paths(
        &mut self,
        paths: Vec<PathBuf>,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut target = [None, None];
        let mut paths = paths.into_iter();
        let (first, second) = (paths.next(), paths.next());
        if second.is_some() {
            target = [first, second];
        } else {
            target[side] = first;
        }
        self.load(target.map(|p| p.map(|p| (p, None))), window, cx);
    }

    fn save(&mut self, side: usize, window: &mut Window, cx: &mut Context<Self>) {
        let this = &self.sides[side];
        if this.saving || this.partial || self.job.is_some() {
            return;
        }
        let Some(path) = this.path.clone() else {
            let folder = (self.sides[1 - side].path.as_ref())
                .and_then(|p| p.parent().map(Path::to_owned))
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default();
            let picked = cx.prompt_for_new_path(&folder, Some("untitled.txt"));
            cx.spawn_in(window, async move |this, cx| {
                if let Ok(Ok(Some(path))) = picked.await {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.sides[side].path = Some(path.clone());
                        this.update_title(window);
                        this.write(side, path, cx).detach();
                    });
                }
            })
            .detach();
            return;
        };
        if !this.changed_on_disk() {
            self.write(side, path, cx).detach();
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("{} was changed by another program.", this.name()),
            Some("Saving replaces those changes."),
            &["Overwrite", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |this, cx| this.write(side, path, cx).detach());
            }
        })
        .detach();
    }

    /// Whether both sides show the same file.
    fn same_file(&self) -> bool {
        match (&self.sides[0].path, &self.sides[1].path) {
            (Some(a), Some(b)) => load::same_file(a, b),
            _ => false,
        }
    }

    fn save_both(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dirty = [0, 1].map(|s| self.sides[s].is_dirty());
        if dirty != [true, true] || !self.same_file() {
            for side in (0..2).filter(|s| dirty[*s]) {
                self.save(side, window, cx)
            }
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!(
                "Both sides are changed versions of {}.",
                self.sides[0].name()
            ),
            Some("Only one of them can be saved. The other one stays open, unsaved."),
            &["Save Left", "Save Right", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(side @ 0..2) = answer.await {
                let _ = this.update_in(cx, |this, window, cx| this.save(side, window, cx));
            }
        })
        .detach();
    }

    /// Resolves to whether the file was written.
    fn write(&mut self, side: usize, path: PathBuf, cx: &mut Context<Self>) -> Task<bool> {
        let other = &self.sides[1 - side];
        let busy = other.saving
            && (other.path.as_ref()).is_some_and(|other| load::same_file(other, &path));
        if busy || self.sides[side].saving {
            self.still_saving(cx);
            return Task::ready(false);
        }
        let this = &mut self.sides[side];
        this.saving = true;
        let (doc, container, revision) = (this.doc.clone(), this.container, this.revision);
        self.message = None;
        cx.notify();
        let target = path.clone();
        let work = cx.background_spawn(async move { load::save(&doc, container, &target) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                cx.notify();
                let side = &mut this.sides[side];
                side.saving = false;
                match result {
                    // Another file may have been opened here in the meantime.
                    Ok(stamp) => {
                        if side.path.as_ref() == Some(&path) {
                            side.stamp = Some(stamp);
                            side.saved_revision = revision;
                        }
                        true
                    }
                    Err(e) => {
                        this.message = Some(format!("{e:#}").into());
                        false
                    }
                }
            })
            .unwrap_or(false)
        })
    }

    /// Runs `then` once unsaved changes on the given sides are dealt with.
    fn guard_unsaved(
        &mut self,
        sides: [bool; 2],
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if (0..2).any(|s| sides[s] && self.sides[s].saving) {
            return self.still_saving(cx);
        }
        let dirty: Vec<usize> = (0..2)
            .filter(|s| sides[*s] && self.sides[*s].is_dirty())
            .collect();
        if dirty.is_empty() {
            return then(self, window, cx);
        }
        let names: Vec<String> = dirty.iter().map(|s| self.sides[*s].name()).collect();
        // An unnamed text, or a file that also changed on disk, needs a decision
        // of its own; the ordinary save command asks for it.
        let simple = dirty
            .iter()
            .all(|s| self.sides[*s].path.is_some() && !self.sides[*s].changed_on_disk());
        use Answer::*;
        let (answers, detail): (&[(&str, Answer)], _) = if !simple {
            (&[("Discard", Discard), ("Cancel", Cancel)], None)
        } else if dirty.len() == 2 && self.same_file() {
            let choices = &[
                ("Save Left", Save(&[0])),
                ("Save Right", Save(&[1])),
                ("Discard Both", Discard),
                ("Cancel", Cancel),
            ];
            let detail = "Both sides are versions of the same file. \
                Only one can be saved; the other one is lost.";
            (choices, Some(detail))
        } else {
            let save = [&[0][..], &[1], &[0, 1]][if dirty.len() == 2 { 2 } else { dirty[0] }];
            let choices = match save {
                [0] => &[
                    ("Save", Save(&[0])),
                    ("Discard", Discard),
                    ("Cancel", Cancel),
                ],
                [1] => &[
                    ("Save", Save(&[1])),
                    ("Discard", Discard),
                    ("Cancel", Cancel),
                ],
                _ => &[
                    ("Save", Save(&[0, 1])),
                    ("Discard", Discard),
                    ("Cancel", Cancel),
                ],
            };
            (choices, None)
        };
        // What may be lost is what the user was asked about, nothing newer.
        let asked = [0, 1].map(|s| self.sides[s].revision);
        let labels: Vec<&str> = answers.iter().map(|a| a.0).collect();
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Unsaved changes in {}", names.join(" and ")),
            detail,
            &labels,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await.map_or(Cancel, |i| answers[i].1);
            let save: &[usize] = match answer {
                Save(sides) => sides,
                Discard => &[],
                Cancel => return,
            };
            for side in save.iter().copied() {
                let Ok(Some(task)) = this.update(cx, |this, cx| {
                    // Saving the other side may have taken long.
                    if this.sides[side].changed_on_disk() {
                        this.look_for_changes_on_disk(cx);
                        return None;
                    }
                    let path = this.sides[side].path.clone()?;
                    Some(this.write(side, path, cx))
                }) else {
                    return;
                };
                if !task.await {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                let changed = (0..2).find(|s| {
                    let side = &this.sides[*s];
                    let given_up = !save.contains(s) && side.revision == asked[*s];
                    sides[*s] && side.is_dirty() && !given_up
                });
                if let Some(side) = changed {
                    let name = this.sides[side].name();
                    this.message = Some(format!("{name} was edited in the meantime").into());
                    return cx.notify();
                }
                then(this, window, cx)
            });
        })
        .detach();
    }

    fn still_saving(&mut self, cx: &mut Context<Self>) {
        self.message = Some("Still saving…".into());
        cx.notify();
    }

    fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.sides.iter().any(|s| s.saving) {
            self.still_saving(cx);
            return false;
        }
        if !self.sides.iter().any(|s| s.is_dirty()) {
            return true;
        }
        self.guard_unsaved([true, true], window, cx, |_, window, _| {
            window.remove_window()
        });
        false
    }

    fn look_for_changes_on_disk(&mut self, cx: &mut Context<Self>) {
        let changed: Vec<String> = (self.sides.iter())
            .filter(|s| !s.saving && s.changed_on_disk())
            .map(|s| s.name())
            .collect();
        if !changed.is_empty() {
            let names = changed.join(" and ");
            self.message = Some(format!("{names} changed on disk · F5 to reload").into());
            cx.notify();
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = [0, 1].map(|s| {
            let side = &self.sides[s];
            (side.request()).filter(|_| side.partial || side.changed_on_disk())
        });
        if paths.iter().any(|p| p.is_some()) {
            self.load(paths, window, cx);
        } else {
            self.compare_again(window, cx);
        }
    }

    // ---- Differences ----------------------------------------------------

    fn caret_row(&self) -> usize {
        self.map.row_of(self.active, self.caret.line)
    }

    fn current_hunk(&self) -> Option<usize> {
        self.map.row(self.caret_row()).hunk
    }

    fn go_to_hunk(&mut self, hunk: Option<usize>, cx: &mut Context<Self>) {
        let Some(hunk) = hunk else {
            return;
        };
        let lines = |s: usize| self.map.hunks()[hunk].lines(s);
        if lines(self.active).is_empty() {
            self.active = 1 - self.active;
        }
        self.caret = TextPos {
            line: lines(self.active).start,
            byte: 0,
        };
        self.anchor = self.caret;
        self.goal_column = None;
        self.marked = None;
        self.reveal_rows(self.map.hunk_rows(hunk));
        cx.notify();
    }

    /// Replaces the lines of a hunk with those of the other side.
    fn copy_hunk(&mut self, hunk: usize, from: usize, cx: &mut Context<Self>) {
        if self.job.is_some() || !self.comparing() {
            return;
        }
        let to = 1 - from;
        let index = hunk;
        let hunk = self.map.hunks()[index];
        let mut exact = true;
        let (source, target) = (&self.sides[from].doc, &self.sides[to].doc);
        let mut pieces = source.pieces(hunk.lines(from));
        if source.codec != target.codec {
            let converted: Option<Vec<_>> = pieces
                .iter()
                .map(|p| {
                    let bytes = text::transcode(p.bytes(), source.codec, target.codec)?;
                    Some(bytes.into_owned().into())
                })
                .collect();
            let Some(converted) = converted else {
                return self.reject_encoding(to, cx);
            };
            pieces = converted;
            // Broken characters may not have survived that.
            exact = false;
        }
        // Line endings that do not count as different must not get mixed up.
        // Otherwise they are what is being copied.
        let eol = self.eol(to);
        if self.ignore.line_ends() {
            for piece in &mut pieces {
                if let Cow::Owned(bytes) = text::with_eol(piece.bytes(), eol) {
                    *piece = bytes.into();
                }
            }
        }
        // Appending after a last line that only counts as equal because
        // whitespace is ignored: it still lacks its line break.
        let at = hunk.lines(to);
        if at.start == target.line_count()
            && !target.has_final_blank()
            && !pieces.is_empty()
            && hunk.lines(from).start > 0
            && source.line(hunk.lines(from).start - 1).ends_with(b"\n")
        {
            pieces.insert(0, eol.as_bytes().to_vec().into());
        }
        let caret = TextPos {
            line: at.start,
            byte: 0,
        };
        self.active = to;
        self.caret = caret;
        self.anchor = caret;
        let copied = exact.then_some(index);
        self.replace_lines(to, at, pieces, caret, false, copied, cx);
    }

    fn reject_encoding(&mut self, side: usize, cx: &mut Context<Self>) {
        let name = self.sides[side].doc.codec.name();
        self.message = Some(format!("Not possible: {name} cannot represent this text").into());
        cx.notify();
    }

    /// Line break style of a side, judged by its first line.
    fn eol(&self, side: usize) -> &'static str {
        let own = self.sides[side].doc.line(0);
        let line = if own.ends_with(b"\n") {
            own
        } else {
            self.sides[1 - side].doc.line(0)
        };
        if line.ends_with(b"\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }

    fn toggle_wrap(&mut self, cx: &mut Context<Self>) {
        self.wrap = !self.wrap;
        self.left = 0.;
        self.top_offset = 0.;
        cx.notify();
    }

    fn toggle_ignore(
        &mut self,
        toggle: fn(&mut Ignore),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.job.is_none() {
            toggle(&mut self.ignore);
            self.compare_again(window, cx);
        }
    }

    fn swap(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() || self.sides.iter().any(|s| s.saving) {
            return;
        }
        self.sides.swap(0, 1);
        self.active = 1 - self.active;
        for step in self.undo.iter_mut().chain(&mut self.redo) {
            step.side = 1 - step.side;
        }
        let map = std::mem::take(&mut self.map);
        self.set_map(map.swapped());
        self.settle(cx);
        cx.notify();
    }

    fn finish_timing(&mut self, what: &str) {
        if let Some(start) = self.timing {
            eprintln!("{what:<12} {:>8.1} ms", start.elapsed().as_secs_f64() * 1e3);
        }
    }

    // ---- Chrome ---------------------------------------------------------

    fn button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on: bool,
        hint: impl Into<SharedString>,
    ) -> Stateful<Div> {
        let theme = self.theme;
        let hint = hint.into();
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .h_full()
            .px(px(9.))
            .text_color(if on { theme.accent } else { theme.muted })
            .hover(|s| {
                s.bg(theme.hover)
                    .text_color(if on { theme.accent } else { theme.text })
            })
            .child(label.into())
            .tooltip(move |_, cx| {
                let text = hint.clone();
                cx.new(|_| Hint { text, theme }).into()
            })
    }

    fn render_header(&self, s: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let side = &self.sides[s];
        let (folder, name) = match &side.path {
            Some(path) => {
                let name = side.name();
                let full = path.to_string_lossy();
                let folder = full.strip_suffix(name.as_str()).unwrap_or("").to_owned();
                (folder, name)
            }
            None if side.is_unused() => (String::new(), "Open a file…".into()),
            None => (String::new(), side.name()),
        };
        let active = self.active == s && !side.is_unused();
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                div()
                    .id(("path", s))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .h_full()
                    .px(px(12.))
                    .hover(|d| d.bg(theme.hover))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.pick_file(Some(s), window, cx)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.faint)
                            .child(folder),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(if active { theme.text } else { theme.muted })
                            .child(name),
                    )
                    .when(side.is_dirty(), |d| {
                        d.child(div().flex_none().ml(px(8.)).size(px(6.)).bg(theme.accent))
                    }),
            )
            .when(side.is_dirty() || side.saving, |d| {
                let label = if side.saving { "Saving…" } else { "Save" };
                d.child(
                    self.button(("save", s), label, !side.saving, "Save this file")
                        .on_click(cx.listener(move |this, _, window, cx| this.save(s, window, cx))),
                )
            })
    }

    /// In what way files without a difference are identical.
    fn identical(&self) -> String {
        let mut text = String::from("Identical");
        if self.encoding_name(0) != self.encoding_name(1) {
            text += " text in different encodings";
        }
        if self.ignore.spaces {
            text += ", ignoring spaces and line endings";
        } else if self.ignore.eol {
            text += ", ignoring line endings";
        }
        text
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let total = self.map.hunks().len();
        let summary = if let Some(job) = &self.job {
            format!("Comparing… {:.0}%", job.progress.fraction() * 100.)
        } else if !self.comparing() {
            "Drop files here, or click a path below".into()
        } else if total == 0 {
            self.identical()
        } else {
            let unit = if total == 1 {
                "difference"
            } else {
                "differences"
            };
            match self.current_hunk() {
                Some(i) => format!("{} of {} {unit}", group(i + 1), group(total)),
                None => format!("{} {unit}", group(total)),
            }
        };
        // Otherwise it is a riddle why lines that look the same are not.
        let eol_hint = (self.comparing()
            && self.job.is_none()
            && !self.ignore.line_ends()
            && self.eol(0) != self.eol(1))
        .then(|| "Line endings differ · Alt+E to ignore".into());
        let toggle = |id: &'static str, label: &'static str, on: bool, hint: &'static str| {
            self.button(id, label, on, hint)
                .border_l_1()
                .border_color(theme.border)
                .when(on, |d| d.bg(theme.hover))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(30.))
            .bg(theme.chrome)
            .border_b_1()
            .border_color(theme.border)
            .text_color(theme.muted)
            .child(
                self.button("previous", "↑", false, "Previous difference   Alt+Up")
                    .on_click(cx.listener(|this, _, _, cx| this.previous_diff(cx))),
            )
            .child(
                self.button("next", "↓", false, "Next difference   Alt+Down")
                    .on_click(cx.listener(|this, _, _, cx| this.next_diff(cx))),
            )
            .child(div().flex_none().px(px(8.)).child(summary))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(8.))
                    .truncate()
                    .text_color(theme.warning)
                    .children(self.message.clone().or(eol_hint)),
            )
            .child(
                toggle(
                    "diffs",
                    "Diffs only",
                    self.diffs_only,
                    "Hide lines that are equal   Alt+D",
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_diffs_only(cx))),
            )
            .child(
                toggle("wrap", "Wrap", self.wrap, "Wrap long lines   Alt+Z")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_wrap(cx))),
            )
            .child(
                toggle(
                    "eol",
                    "Ignore EOL",
                    self.ignore.line_ends(),
                    "Ignore CRLF and LF line endings   Alt+E",
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_ignore(|i| i.eol = !i.eol, window, cx)
                })),
            )
            .child(
                toggle(
                    "whitespace",
                    "Ignore spaces",
                    self.ignore.spaces,
                    "Ignore spaces, tabs and line endings   Alt+W",
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_ignore(|i| i.spaces = !i.spaces, window, cx)
                })),
            )
    }

    /// Encoding, line endings and size of each file, below its text.
    fn render_status(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (line, _) = self.sides[self.active].doc.line_number(self.caret.line);
        let column = self.caret_column() + 1;
        let caret = format!("{}:{}", group(line as usize), group(column));
        let theme = self.theme;
        div()
            .flex()
            .flex_none()
            .h(px(26.))
            .bg(theme.chrome)
            .border_t_1()
            .border_color(theme.border)
            .text_color(theme.muted)
            .child(self.render_file_status(0, &caret, cx))
            .child(div().flex_none().w(paint::CENTER))
            .child(self.render_file_status(1, &caret, cx))
    }

    fn encoding_name(&self, s: usize) -> &'static str {
        let side = &self.sides[s];
        load::encoding_name(side.container, side.doc.codec)
    }

    fn render_file_status(
        &self,
        s: usize,
        caret: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let side = &self.sides[s];
        let row = div().flex().flex_1().min_w_0().h_full().items_center();
        if side.is_unused() {
            return row;
        }
        // What differs between the files, but not in their text, stands out.
        let color = |differs: bool| {
            if differs && self.comparing() {
                theme.warning
            } else {
                theme.muted
            }
        };
        let encoding = self.encoding_name(s);
        let eol = |s: usize| if self.eol(s) == "\r\n" { "CRLF" } else { "LF" };
        row.child(
            div()
                .relative()
                .h_full()
                .child(
                    self.button(
                        ("encoding", s),
                        encoding,
                        self.menu == Some(s),
                        "Encoding · click to read the file in another one",
                    )
                    .when(self.menu != Some(s), |d| {
                        d.text_color(color(encoding != self.encoding_name(1 - s)))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let open = this.menu != Some(s) && this.sides[s].path.is_some();
                        this.menu = open.then_some(s);
                        cx.notify();
                    })),
                )
                .when(self.menu == Some(s), |d| {
                    d.child(deferred(self.render_encodings(s, cx)).with_priority(1))
                }),
        )
        .child(
            div()
                .flex_none()
                .px(px(8.))
                .text_color(color(eol(0) != eol(1)))
                .child(eol(s)),
        )
        .children(side.stamp.map(|stamp| {
            let exact = format!("{} bytes on disk", group(stamp.len as usize));
            div()
                .id(("size", s))
                .flex_none()
                .px(px(8.))
                .child(file_size(stamp.len))
                .tooltip(move |_, cx| {
                    let text = exact.clone().into();
                    cx.new(|_| Hint { text, theme }).into()
                })
        }))
        .child(div().flex_1())
        .when(self.active == s, |d| {
            d.child(div().flex_none().px(px(8.)).child(caret.to_owned()))
        })
    }

    fn render_encodings(&self, s: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let chosen = self.sides[s].encoding;
        let choices = std::iter::once(None).chain(Encoding::ALL.map(Some));
        div()
            .absolute()
            .bottom(px(26.))
            .left_0()
            .w(px(140.))
            .py(px(4.))
            .bg(theme.chrome)
            .border_1()
            .border_color(theme.border)
            .occlude()
            .children(choices.enumerate().map(|(i, encoding)| {
                let on = encoding == chosen;
                div()
                    .id(("choice", i))
                    .px(px(9.))
                    .py(px(4.))
                    .text_color(if on { theme.accent } else { theme.text })
                    .hover(|d| d.bg(theme.hover))
                    .child(encoding.map_or("Auto", |e| e.name()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.menu = None;
                        this.read_as(s, encoding, window, cx);
                        cx.notify();
                    }))
            }))
    }

    /// Reads a file again in another encoding; `None` recognizes it.
    fn read_as(
        &mut self,
        side: usize,
        encoding: Option<Encoding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sides[side].encoding == encoding {
            return;
        }
        if let Some(path) = self.sides[side].path.clone() {
            let mut files = [None, None];
            files[side] = Some((path, encoding));
            self.load(files, window, cx);
        }
    }

    fn next_diff(&mut self, cx: &mut Context<Self>) {
        // From inside a hunk, skip the rest of it.
        let row = self.caret_row();
        let row = match self.current_hunk() {
            Some(h) => self.map.hunk_rows(h).start,
            None => row.wrapping_sub(1),
        };
        let next = if row == usize::MAX {
            (!self.map.hunks().is_empty()).then_some(0)
        } else {
            self.map.next_hunk(row)
        };
        self.go_to_hunk(next, cx);
    }

    fn previous_diff(&mut self, cx: &mut Context<Self>) {
        let row = match self.current_hunk() {
            Some(h) => self.map.hunk_rows(h).start,
            None => self.caret_row(),
        };
        self.go_to_hunk(self.map.previous_hunk(row), cx);
    }
}

/// 1234567 -> "1,234,567"
fn group(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

/// 1536 -> "1.5 KB"
fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.;
    let mut units = ["KB", "MB", "GB", "TB"].into_iter();
    let mut unit = units.next().unwrap();
    // 1023.95 would be shown as 1024.0.
    while size >= 1023.95
        && let Some(next) = units.next()
    {
        (size, unit) = (size / 1024., next);
    }
    format!("{size:.1} {unit}")
}

struct Hint {
    text: SharedString,
    theme: Theme,
}

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let text = if cfg!(target_os = "macos") {
            self.text.replace("Alt+", "⌥")
        } else {
            self.text.to_string()
        };
        div()
            .px(px(8.))
            .py(px(4.))
            .bg(self.theme.chrome)
            .border_1()
            .border_color(self.theme.border)
            .text_size(UI_FONT_SIZE)
            .text_color(self.theme.text)
            .child(text)
    }
}

impl Focusable for DiffView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let view = cx.entity();
        let progress = self.job.as_ref().map(|j| j.progress.fraction());

        let mut root = div()
            .key_context("Diff")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.text)
            .text_size(UI_FONT_SIZE)
            .font_family(".SystemUIFont")
            .on_action(cx.listener(|this, _: &Open, window, cx| this.pick_file(None, window, cx)))
            .on_action(cx.listener(|this, _: &Save, window, cx| {
                if this.sides[this.active].is_dirty() || this.sides[this.active].path.is_none() {
                    this.save(this.active, window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &SaveBoth, window, cx| this.save_both(window, cx)))
            .on_action(cx.listener(|this, _: &Refresh, window, cx| this.refresh(window, cx)))
            .on_action(cx.listener(|this, _: &Swap, _, cx| this.swap(cx)))
            .on_action(cx.listener(|this, _: &NextDiff, _, cx| this.next_diff(cx)))
            .on_action(cx.listener(|this, _: &PreviousDiff, _, cx| this.previous_diff(cx)))
            .on_action(cx.listener(|this, _: &CopyToRight, _, cx| {
                if let Some(h) = this.current_hunk() {
                    this.copy_hunk(h, 0, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &CopyToLeft, _, cx| {
                if let Some(h) = this.current_hunk() {
                    this.copy_hunk(h, 1, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleWrap, _, cx| this.toggle_wrap(cx)))
            .on_action(cx.listener(|this, _: &ToggleWhitespace, window, cx| {
                this.toggle_ignore(|i| i.spaces = !i.spaces, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleEol, window, cx| {
                this.toggle_ignore(|i| i.eol = !i.eol, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleDiffsOnly, _, cx| this.toggle_diffs_only(cx)))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                this.menu = None;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Quit, window, cx| {
                if this.may_close(window, cx) {
                    window.remove_window()
                }
            }))
            .on_drop(cx.listener(|this, files: &ExternalPaths, window, cx| {
                let side = (window.mouse_position().x > this.geometry.middle()) as usize;
                this.open_paths(files.paths().to_vec(), side, window, cx)
            }));
        root = edit::register_actions(root, cx);

        root.child(self.render_toolbar(cx))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .h(px(34.))
                    .bg(theme.chrome)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(self.render_header(0, cx))
                    .child(
                        self.button("swap", "⇄", false, "Swap sides")
                            .w(paint::CENTER)
                            .justify_center()
                            .on_click(cx.listener(|this, _, _, cx| this.swap(cx))),
                    )
                    .child(self.render_header(1, cx)),
            )
            .child(
                div()
                    .id("panes")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        let mut delta = event.delta.pixel_delta(LINE_HEIGHT * 3.);
                        if matches!(event.delta, ScrollDelta::Pixels(_)) {
                            delta = event.delta.pixel_delta(LINE_HEIGHT);
                        }
                        if event.modifiers.shift && delta.x == px(0.) {
                            delta = point(delta.y, px(0.));
                        }
                        this.scroll_by(-(delta.y / LINE_HEIGHT) as f64);
                        this.scroll_sideways(-(delta.x / px(8.)));
                        cx.notify();
                    }))
                    .child(
                        canvas(
                            |bounds, window, _| {
                                window.insert_hitbox(bounds, HitboxBehavior::Normal)
                            },
                            move |bounds, hitbox, window, cx| {
                                paint::register_drag(&view, window);
                                view.update(cx, |view, cx| view.paint(bounds, &hitbox, window, cx))
                            },
                        )
                        .size_full(),
                    )
                    .children(progress.map(|fraction| {
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .h(px(2.))
                            .w(relative(fraction.max(0.02)))
                            .bg(theme.accent)
                    })),
            )
            .child(self.render_status(cx))
            .when(self.menu.is_some(), |d| {
                // Takes the click that closes the list, wherever it is.
                d.child(deferred(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.menu = None;
                                cx.notify();
                            }),
                        ),
                ))
            })
    }
}

/// Encodes typed or pasted text with the line breaks of the target file.
fn encode_input(text: &str, codec: Codec, eol: &str) -> Option<Vec<u8>> {
    let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
    if eol != "\n" {
        text = text.replace('\n', eol);
    }
    codec.encode(&text)
}
