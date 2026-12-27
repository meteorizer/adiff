//! Drives the real window, without a display, by keyboard and mouse.

use std::fs;

use gpui::{Modifiers, TestAppContext, VisualTestContext};

use adiff::folds::Slot;

use super::*;
// `gpui::*` has its own `test`, which expands to the standard one.
use core::prelude::v1::test;

struct App<'a> {
    view: Entity<DiffView>,
    cx: &'a mut VisualTestContext,
    dir: tempfile::TempDir,
}

fn start<'a>(left: &[u8], right: &[u8], cx: &'a mut TestAppContext) -> App<'a> {
    // Files are read on background threads.
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let paths = vec![dir.path().join("left.txt"), dir.path().join("right.txt")];
    fs::write(&paths[0], left).unwrap();
    fs::write(&paths[1], right).unwrap();
    cx.update(bind_keys);
    let options = Options {
        paths,
        ..Default::default()
    };
    let (view, cx) = cx.add_window_view(|window, cx| DiffView::new(options, window, cx));
    cx.run_until_parked();
    let app = App { view, cx, dir };
    assert!(app.view.read_with(app.cx, |v, _| v.job.is_none()));
    app
}

impl App<'_> {
    fn keys(&mut self, keys: &str) -> &mut Self {
        // Written with ctrl; the shortcuts use Command on macOS.
        let keys = if cfg!(target_os = "macos") {
            keys.replace("ctrl-home", "cmd-up")
                .replace("ctrl-end", "cmd-down")
                .replace("ctrl-", "cmd-")
        } else {
            keys.to_owned()
        };
        self.cx.simulate_keystrokes(&keys);
        self
    }

    fn text(&self, side: usize) -> String {
        self.view.read_with(self.cx, |v, _| {
            let mut out = Vec::new();
            v.sides[side].doc.write_to(&mut out).unwrap();
            String::from_utf8(out).unwrap()
        })
    }

    fn on_disk(&self, name: &str) -> Vec<u8> {
        fs::read(self.dir.path().join(name)).unwrap()
    }

    fn hunks(&self) -> usize {
        self.view.read_with(self.cx, |v, _| v.map.hunks().len())
    }

    fn caret(&self) -> (usize, usize, usize) {
        self.view
            .read_with(self.cx, |v, _| (v.active, v.caret.line, v.caret.byte))
    }

    fn dirty(&self) -> [bool; 2] {
        self.view
            .read_with(self.cx, |v, _| [0, 1].map(|s| v.sides[s].is_dirty()))
    }
}

#[gpui::test]
fn types_undoes_and_saves(cx: &mut TestAppContext) {
    let mut app = start(b"one\r\ntwo\r\nthree\r\n", b"one\r\n2\r\nthree\r\n", cx);
    assert_eq!(app.hunks(), 1);

    app.keys("alt-down");
    assert_eq!(app.caret(), (0, 1, 0));
    app.keys("shift-end");
    app.cx.simulate_input("2");
    assert_eq!(app.text(0), "one\r\n2\r\nthree\r\n");
    assert_eq!((app.hunks(), app.dirty()), (0, [true, false]));

    // New lines take over the line endings of the file.
    app.keys("enter");
    app.cx.simulate_input("한글");
    assert_eq!(app.text(0), "one\r\n2\r\n한글\r\nthree\r\n");
    app.keys("ctrl-s");
    app.cx.run_until_parked();
    assert_eq!(app.on_disk("left.txt"), app.text(0).as_bytes());
    assert_eq!(app.dirty(), [false, false]);

    app.keys("ctrl-z ctrl-z ctrl-z ctrl-z ctrl-z");
    assert_eq!(app.text(0), "one\r\ntwo\r\nthree\r\n");
    assert_eq!((app.hunks(), app.dirty()), (1, [true, false]));
    app.keys("ctrl-y ctrl-y ctrl-y ctrl-y ctrl-y");
    assert_eq!(app.text(0), "one\r\n2\r\n한글\r\nthree\r\n");
    assert_eq!(app.dirty(), [false, false]);
}

#[gpui::test]
fn copies_differences_both_ways(cx: &mut TestAppContext) {
    let mut app = start(b"a\nb\nc\nd\ne\n", b"a\nB\nc\nd\nnew\ne\n", cx);
    assert_eq!(app.hunks(), 2);
    app.keys("alt-down alt-right");
    assert_eq!(app.text(1), "a\nb\nc\nd\nnew\ne\n");
    app.keys("alt-down");
    // The left side has nothing here, so the caret goes to the right one.
    assert_eq!(app.caret(), (1, 4, 0));
    app.keys("alt-left");
    assert_eq!(app.text(0), "a\nb\nc\nd\nnew\ne\n");
    assert_eq!((app.hunks(), app.dirty()), (0, [true, true]));
    app.keys("ctrl-shift-s");
    app.cx.run_until_parked();
    assert_eq!(app.on_disk("left.txt"), app.on_disk("right.txt"));
    // Undo spans both sides.
    app.keys("ctrl-z ctrl-z");
    assert_eq!(app.text(0), "a\nb\nc\nd\ne\n");
    assert_eq!(app.text(1), "a\nB\nc\nd\nnew\ne\n");
}

#[gpui::test]
fn mouse_copies_places_the_caret_and_selects(cx: &mut TestAppContext) {
    let mut app = start(b"alpha\nbeta\ngamma\n", b"alpha\ngamma\n", cx);
    let (button, start, end) = app.view.read_with(app.cx, |v, _| {
        let at = |line, byte| {
            let g = &v.geometry;
            let x = g.cell * (byte as f32 + 5. + 1.) + px(8.) - g.cell;
            v.geometry_origin() + point(x, LINE_HEIGHT * (line as f32 + 0.5))
        };
        let button = v.geometry_button(0).unwrap();
        (button, at(0, 2), at(2, 3))
    });
    app.cx
        .simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    app.cx
        .simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
    app.cx
        .simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    assert_eq!(app.caret(), (0, 2, 3));
    app.keys("ctrl-c");
    let copied = app.cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some("pha\nbeta\ngam"));

    app.cx.simulate_click(button, Modifiers::none());
    assert_eq!(app.text(1), "alpha\nbeta\ngamma\n");
}

#[gpui::test]
fn edits_across_lines(cx: &mut TestAppContext) {
    let mut app = start(b"one\ntwo\n", b"one\ntwo\n", cx);
    app.keys("down backspace");
    assert_eq!((app.text(0), app.caret()), ("onetwo\n".into(), (0, 0, 3)));
    app.keys("ctrl-a backspace");
    assert_eq!((app.text(0), app.caret()), ("".into(), (0, 0, 0)));
    app.cx
        .write_to_clipboard(ClipboardItem::new_string("x\r\ny".into()));
    app.keys("ctrl-v enter");
    app.cx.simulate_input("z");
    assert_eq!((app.text(0), app.caret()), ("x\ny\nz".into(), (0, 2, 1)));
    app.keys("home delete up end enter enter");
    assert_eq!((app.text(0), app.caret()), ("x\ny\n\n\n".into(), (0, 3, 0)));
}

#[gpui::test]
fn composes_korean(cx: &mut TestAppContext) {
    let mut app = start("값: \n".as_bytes(), b"x\n", cx);
    app.keys("end");
    let view = app.view.clone();
    app.cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            for text in ["ㅎ", "하", "한"] {
                v.replace_and_mark_text_in_range(None, text, Some(1..1), window, cx);
                assert_eq!(v.marked_text_range(window, cx), Some(3..4));
            }
            v.replace_text_in_range(None, "한", window, cx);
            assert_eq!(v.marked_text_range(window, cx), None);
            v.replace_and_mark_text_in_range(None, "ㄱ", Some(1..1), window, cx);
            v.replace_text_in_range(None, "글", window, cx);
        })
    });
    assert_eq!(app.text(0), "값: 한글\n");
    app.keys("ctrl-z");
    assert_eq!(app.text(0), "값: \n");
}

#[gpui::test]
fn cp949_is_kept_and_protected(cx: &mut TestAppContext) {
    let left = Codec::EucKr.encode("첫째 줄\n둘째 줄\n").unwrap();
    let mut app = start(&left, "첫째 줄\n둘째 열\n셋째 🙂\n".as_bytes(), cx);
    assert_eq!(app.hunks(), 1);
    // An emoji has no CP949 form: refuse instead of damaging the text.
    app.keys("alt-down alt-left");
    assert_eq!(app.dirty(), [false, false]);
    assert!(app.view.read_with(app.cx, |v, _| v.message.is_some()));
    app.keys("end");
    app.cx.simulate_input("!가");
    app.keys("ctrl-s");
    app.cx.run_until_parked();
    let expected = Codec::EucKr.encode("첫째 줄\n둘째 줄!가\n").unwrap();
    assert_eq!(app.on_disk("left.txt"), expected);
}

#[gpui::test]
fn wraps_scrolls_and_keeps_the_caret_visible(cx: &mut TestAppContext) {
    let text: String = (0..3000)
        .map(|i| format!("{i} {}\n", "word ".repeat(i % 70)))
        .collect();
    let mut app = start(text.as_bytes(), text.replace("77 ", "78 ").as_bytes(), cx);
    app.keys("alt-z");
    for keys in [
        "ctrl-end",
        "pageup pageup up up",
        "ctrl-home",
        "pagedown down end down",
        "alt-down",
    ] {
        app.keys(keys);
        let visible = app.view.update(app.cx, |v, _| {
            let point = v.point_of(v.caret)?;
            Some(v.geometry_origin().y <= point.y && point.y < v.geometry_bottom())
        });
        assert_eq!(visible, Some(true), "after {keys}");
    }
    let end = app.view.update(app.cx, |v, _| {
        v.scroll_by(1e9);
        let end = (v.top, v.top_offset);
        v.scroll_by(-1e9);
        assert_eq!((v.top, v.top_offset), (0, 0.));
        end
    });
    assert!(end.0 > 2900 && end.0 < 3000);
}

#[gpui::test]
fn asks_before_dropping_changes(cx: &mut TestAppContext) {
    let mut app = start(b"a\n", b"b\n", cx);
    app.cx.simulate_input("x");
    let path = app.dir.path().join("right.txt");
    let view = app.view.clone();
    app.cx
        .update(|window, cx| view.update(cx, |v, cx| v.open_paths(vec![path], 0, window, cx)));
    assert!(app.cx.has_pending_prompt());
    app.cx.simulate_prompt_answer("Cancel");
    app.cx.run_until_parked();
    assert_eq!(app.text(0), "xa\n");

    // Someone else writes the file: saving asks as well.
    fs::write(app.dir.path().join("left.txt"), "external change\n").unwrap();
    app.keys("ctrl-s");
    assert!(app.cx.has_pending_prompt());
    app.cx.simulate_prompt_answer("Cancel");
    app.cx.run_until_parked();
    assert_eq!(app.on_disk("left.txt"), b"external change\n");
}

#[gpui::test]
fn large_files_replace_their_preview(cx: &mut TestAppContext) {
    let text: String = (0..400_000)
        .map(|i| format!("this is line {i}\n"))
        .collect();
    let changed = text.replace("line 399999\n", "line X\n");
    let mut app = start(text.as_bytes(), changed.as_bytes(), cx);
    assert_eq!(app.hunks(), 1);
    app.keys("alt-down");
    assert_eq!(app.caret(), (0, 399_999, 0));
    app.keys("alt-left ctrl-s");
    app.cx.run_until_parked();
    assert_eq!(app.on_disk("left.txt"), changed.as_bytes());
    app.keys("alt-w");
    app.cx.run_until_parked();
    assert_eq!(app.hunks(), 0);
}

#[gpui::test]
fn an_interrupted_load_never_leaves_half_a_file(cx: &mut TestAppContext) {
    let big: String = (0..100_000)
        .map(|i| format!("this is line {i}\n"))
        .collect();
    let mut app = start(b"a\n", b"b\n", cx);
    let dir = app.dir.path().to_owned();
    fs::write(dir.join("big.txt"), &big).unwrap();
    let view = app.view.clone();
    let open = |app: &mut App, name: &str, side: usize| {
        let path = dir.join(name);
        app.cx.update(|window, cx| {
            view.update(cx, |v, cx| v.open_paths(vec![path], side, window, cx))
        });
    };
    open(&mut app, "big.txt", 0);
    // Go on until the preview is there but the rest is not.
    while !app.view.read_with(app.cx, |v, _| v.sides[0].partial) {
        assert!(app.cx.executor().tick());
    }
    open(&mut app, "left.txt", 1);
    app.cx.run_until_parked();
    assert_eq!(app.text(0), big);
    assert_eq!(app.text(1), "a\n");

    // A failure half-way takes the preview away again.
    app.view.update(app.cx, |v, cx| {
        v.sides[0].partial = true;
        v.job_failed(anyhow::anyhow!("disk error"), cx);
        assert!(v.sides[0].is_unused());
    });
    app.cx.run_until_parked();
    assert_eq!(app.text(1), "a\n");
}

fn slots(app: &App) -> Vec<Slot> {
    app.view.read_with(app.cx, |v, _| {
        let folds = v.folds.as_ref().unwrap();
        (0..folds.count()).map(|at| folds.slot(at)).collect()
    })
}

#[gpui::test]
fn shows_only_differences(cx: &mut TestAppContext) {
    let left: String = (0..1000).map(|i| format!("line {i}\n")).collect();
    let right = left
        .replace("line 100\n", "one\n")
        .replace("line 500\n", "")
        .replace("line 900\n", "nine\n");
    let mut app = start(left.as_bytes(), right.as_bytes(), cx);
    app.keys("alt-d");
    assert_eq!(app.caret(), (0, 100, 0));
    let expected = [
        Slot::Fold(0..100),
        Slot::Row(100),
        Slot::Fold(101..500),
        Slot::Row(500),
        Slot::Fold(501..900),
        Slot::Row(900),
        Slot::Fold(901..1000),
    ];
    assert_eq!(slots(&app), expected);

    // The caret skips what is hidden, also at both ends.
    for (keys, line) in [
        ("down", 500),
        ("down", 900),
        ("down", 900),
        ("ctrl-home", 100),
        ("left", 100),
        ("ctrl-end", 900),
        ("pageup", 100),
        ("pagedown", 900),
        ("up", 500),
    ] {
        app.keys(keys);
        assert_eq!(app.caret().1, line, "after {keys}");
        let shown = app.view.update(app.cx, |v, _| v.point_of(v.caret));
        assert!(shown.is_some(), "after {keys}");
    }
    // The right side has no line there.
    app.keys("f6 down up");
    assert_eq!(app.caret(), (1, 100, 0));

    // A line that becomes equal by typing stays while it is worked on.
    app.keys("shift-end");
    app.cx.simulate_input("line 100");
    assert_eq!((app.hunks(), app.caret()), (2, (1, 100, 8)));
    assert_eq!(slots(&app), expected);
    app.cx.simulate_input("!");
    app.keys("ctrl-z alt-down alt-right");
    assert_eq!(app.hunks(), 2);
    assert_eq!(slots(&app).len(), 7);

    app.keys("alt-d");
    assert!(app.view.read_with(app.cx, |v, _| v.folds.is_none()));
    let shown = app.view.update(app.cx, |v, _| v.point_of(v.caret));
    assert!(shown.is_some());
    // Wrapped lines go together with it.
    app.keys("alt-z alt-d ctrl-end");
    assert!(
        app.view
            .update(app.cx, |v, _| v.point_of(v.caret))
            .is_some()
    );
}

#[gpui::test]
fn compares_across_encodings(cx: &mut TestAppContext) {
    let text = "첫째 줄\n둘째 줄\n";
    let cp949 = Codec::EucKr.encode(text).unwrap();
    let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let marked = format!("\u{FEFF}{text}");
    let mut app = start(&cp949, marked.as_bytes(), cx);
    let names = |app: &App| {
        app.view
            .read_with(app.cx, |v, _| [0, 1].map(|s| v.encoding_name(s)))
    };
    assert_eq!((app.hunks(), names(&app)), (0, ["CP949", "UTF-8 BOM"]));

    // Without a mark nothing tells that this is UTF-16.
    fs::write(app.dir.path().join("left.txt"), &utf16).unwrap();
    app.keys("f5");
    app.cx.run_until_parked();
    assert_ne!(app.hunks(), 0);
    let view = app.view.clone();
    let read_as = |app: &mut App, encoding| {
        app.cx
            .update(|window, cx| view.update(cx, |v, cx| v.read_as(0, Some(encoding), window, cx)));
        app.cx.run_until_parked();
    };
    read_as(&mut app, Encoding::Utf16Le);
    assert_eq!((app.hunks(), names(&app)), (0, ["UTF-16 LE", "UTF-8 BOM"]));

    // The choice lasts when the file is read again, and saving keeps it.
    app.cx.simulate_input("가");
    app.keys("ctrl-s");
    app.cx.run_until_parked();
    let edited = format!("가{text}");
    let raw: Vec<u8> = edited.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(app.on_disk("left.txt"), raw);
    fs::write(app.dir.path().join("left.txt"), &utf16).unwrap();
    app.keys("f5");
    app.cx.run_until_parked();
    assert_eq!((app.hunks(), names(&app)[0]), (0, "UTF-16 LE"));

    // A choice that cannot be right leaves the file as it is.
    fs::write(app.dir.path().join("left.txt"), b"odd").unwrap();
    read_as(&mut app, Encoding::Utf16Be);
    assert!(app.view.read_with(app.cx, |v, _| v.message.is_some()));
    assert_eq!((app.text(0), names(&app)[0]), (text.into(), "UTF-16 LE"));
}

#[gpui::test]
fn chooses_an_encoding_by_mouse(cx: &mut TestAppContext) {
    let mut app = start("é\n".as_bytes(), "é\n".as_bytes(), cx);
    let size = app.cx.update(|window, _| window.viewport_size());
    let status = point(px(20.), size.height - px(13.));
    app.cx.simulate_click(status, Modifiers::none());
    assert_eq!(app.view.read_with(app.cx, |v, _| v.menu), Some(0));
    app.keys("escape");
    assert_eq!(app.view.read_with(app.cx, |v, _| v.menu), None);
    app.cx.simulate_click(status, Modifiers::none());
    // Clicking the button again closes the list.
    app.cx.simulate_click(status, Modifiers::none());
    assert_eq!(app.view.read_with(app.cx, |v, _| v.menu), None);
    app.cx.simulate_click(status, Modifiers::none());
    // The lowest entry.
    let last = point(px(20.), size.height - px(26. + 14.));
    app.cx.simulate_click(last, Modifiers::none());
    app.cx.run_until_parked();
    let state = app
        .view
        .read_with(app.cx, |v, _| (v.menu, v.message.is_some()));
    assert_eq!(state, (None, true), "3 bytes are no UTF-16");
}

#[test]
fn sizes_are_short() {
    let sizes = [0, 1023, 1024, 1536, (1 << 20) - 1, 1 << 20, 5 << 30];
    let expected = [
        "0 B", "1023 B", "1.0 KB", "1.5 KB", "1.0 MB", "1.0 MB", "5.0 GB",
    ];
    assert_eq!(sizes.map(file_size), expected);
}

#[gpui::test]
fn ignores_and_adapts_line_endings(cx: &mut TestAppContext) {
    let left = b"a\r\n  b\r\nc\r\n";
    let mut app = start(left, b"a\nb\nc\nnew\nd\n", cx);
    assert_eq!(app.hunks(), 1);
    app.keys("alt-e");
    app.cx.run_until_parked();
    // Unlike with spaces ignored, the indentation counts.
    assert_eq!(app.hunks(), 2);
    app.keys("alt-down alt-left alt-down alt-left");
    assert_eq!(app.text(0), "a\r\nb\r\nc\r\nnew\r\nd\r\n");
    assert_eq!(app.hunks(), 0);
    app.keys("ctrl-z ctrl-z ctrl-home alt-down alt-right alt-down alt-right");
    assert_eq!(app.text(1), "a\n  b\nc\n");

    // When they count, they are copied like everything else.
    app.keys("ctrl-z ctrl-z alt-e");
    app.cx.run_until_parked();
    app.keys("alt-down alt-right");
    assert_eq!(app.text(1).as_bytes(), left);
    assert_eq!(app.hunks(), 0);
}

impl App<'_> {
    fn open(&mut self, name: &str, side: usize) {
        let path = self.dir.path().join(name);
        let view = self.view.clone();
        self.cx.update(|window, cx| {
            view.update(cx, |v, cx| v.open_paths(vec![path], side, window, cx))
        });
        self.cx.run_until_parked();
    }

    fn answer(&mut self, answer: &str) {
        self.cx.simulate_prompt_answer(answer);
        self.cx.run_until_parked();
    }

    /// Puts the caret somewhere without a click.
    fn place(&mut self, side: usize, line: usize, byte: usize) {
        self.view.update(self.cx, |v, _| {
            v.active = side;
            v.caret = TextPos { line, byte };
            v.anchor = v.caret;
        });
    }

    /// Asks to give up both sides, as closing the window does, and returns
    /// whether that went ahead.
    fn give_up(&mut self, answer: impl FnOnce(&mut Self)) -> bool {
        let done = Rc::new(std::cell::Cell::new(false));
        let (view, flag) = (self.view.clone(), done.clone());
        self.cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.guard_unsaved([true, true], window, cx, move |_, _, _| flag.set(true))
            })
        });
        answer(self);
        self.cx.run_until_parked();
        done.get()
    }

    /// Runs until a side is being saved, but no further.
    fn wait_for_saving(&mut self, side: usize) {
        while !self.view.read_with(self.cx, |v, _| v.sides[side].saving) {
            assert!(self.cx.executor().tick());
        }
    }

    fn message(&self) -> String {
        self.view
            .read_with(self.cx, |v, _| v.message.clone().unwrap_or_default().into())
    }
}

/// The same file on both sides, changed differently.
fn start_twice<'a>(cx: &'a mut TestAppContext) -> App<'a> {
    let mut app = start(b"base\n", b"other\n", cx);
    // Another way to write the same path.
    fs::create_dir(app.dir.path().join("sub")).unwrap();
    app.open("sub/../left.txt", 1);
    app.place(0, 0, 0);
    app.cx.simulate_input("L");
    app.place(1, 0, 0);
    app.cx.simulate_input("R");
    assert_eq!([app.text(0), app.text(1)], ["Lbase\n", "Rbase\n"]);
    app
}

#[gpui::test]
fn saving_one_file_twice_asks_which(cx: &mut TestAppContext) {
    let mut app = start_twice(cx);
    app.keys("ctrl-shift-s");
    app.cx.run_until_parked();
    assert_eq!(app.on_disk("left.txt"), b"base\n");
    app.answer("Cancel");
    assert_eq!(app.on_disk("left.txt"), b"base\n");
    assert_eq!(app.dirty(), [true, true]);

    app.keys("ctrl-shift-s");
    app.answer("Save Left");
    assert_eq!(app.on_disk("left.txt"), b"Lbase\n");
    assert_eq!(app.dirty(), [false, true]);
    assert_eq!(app.text(1), "Rbase\n");
    // The other version does not replace this one without a question.
    app.place(1, 0, 0);
    app.keys("ctrl-s");
    assert!(app.cx.has_pending_prompt());
    app.answer("Cancel");
    assert_eq!(app.on_disk("left.txt"), b"Lbase\n");
}

#[gpui::test]
fn closing_with_one_file_twice_asks_which(cx: &mut TestAppContext) {
    let mut app = start_twice(cx);
    assert!(!app.give_up(|app| app.answer("Cancel")));
    assert_eq!(app.dirty(), [true, true]);
    assert_eq!(app.on_disk("left.txt"), b"base\n");
    assert!(app.give_up(|app| app.answer("Save Right")));
    assert_eq!(app.on_disk("left.txt"), b"Rbase\n");
}

#[gpui::test]
fn one_file_is_never_saved_twice_at_once(cx: &mut TestAppContext) {
    let mut app = start_twice(cx);
    app.place(0, 0, 0);
    app.view.update_in(app.cx, |v, window, cx| {
        v.save(0, window, cx);
        v.save(1, window, cx);
    });
    app.cx.run_until_parked();
    assert_eq!(app.on_disk("left.txt"), b"Lbase\n");
    assert_eq!(app.dirty(), [false, true]);
}

#[gpui::test]
fn a_failed_save_stays_unsaved(cx: &mut TestAppContext) {
    let mut app = start(b"a\n", b"b\n", cx);
    let right = app.dir.path().join("right.txt");
    let writable = fs::metadata(&right).unwrap().permissions();
    let mut readonly = writable.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&right, readonly).unwrap();
    app.place(0, 0, 0);
    app.cx.simulate_input("1");
    app.place(1, 0, 0);
    app.cx.simulate_input("2");
    app.keys("ctrl-shift-s");
    app.cx.run_until_parked();
    assert_eq!(app.dirty(), [false, true]);
    assert!(app.message().contains("read-only"));
    assert!(!app.give_up(|app| app.answer("Save")));
    // No temporary file is left over.
    assert_eq!(fs::read_dir(app.dir.path()).unwrap().count(), 2);
    fs::set_permissions(&right, writable).unwrap();
}

#[gpui::test]
fn edits_during_a_save_are_not_lost(cx: &mut TestAppContext) {
    let mut app = start(b"a\n", b"b\n", cx);
    app.cx.simulate_input("1");
    let type_while_saving = |app: &mut App, text: &str| {
        app.cx.simulate_prompt_answer("Save");
        app.wait_for_saving(0);
        let view = app.view.clone();
        app.cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                assert!(v.sides[0].saving);
                v.replace_text_in_range(None, text, window, cx)
            })
        });
    };
    assert!(!app.give_up(|app| type_while_saving(app, "2")));
    assert_eq!(app.on_disk("left.txt"), b"1a\n");
    assert_eq!((app.text(0), app.dirty()), ("12a\n".into(), [true, false]));
    assert!(app.message().contains("edited in the meantime"));

    // The same with the file being replaced, and with another side to save.
    app.place(1, 0, 0);
    app.cx.simulate_input("x");
    app.place(0, 0, 2);
    assert!(!app.give_up(|app| type_while_saving(app, "3")));
    assert_eq!(app.on_disk("right.txt"), b"xb\n");
    assert_eq!(app.text(0), "123a\n");
    let path = app.dir.path().join("right.txt");
    let view = app.view.clone();
    app.cx
        .update(|window, cx| view.update(cx, |v, cx| v.open_paths(vec![path], 0, window, cx)));
    type_while_saving(&mut app, "4");
    app.cx.run_until_parked();
    assert_eq!((app.text(0), app.dirty()[0]), ("1234a\n".into(), true));

    // Without further edits it goes ahead, and so does giving them up.
    assert!(app.give_up(|app| app.answer("Save")));
    app.cx.simulate_input("5");
    assert!(app.give_up(|app| app.answer("Discard")));
    assert_eq!(app.on_disk("left.txt"), b"1234a\n");
}

#[gpui::test]
fn a_file_that_stays_can_still_be_undone(cx: &mut TestAppContext) {
    let mut app = start(b"a\n", b"b\n", cx);
    fs::write(app.dir.path().join("c.txt"), "c\n").unwrap();
    for (side, text) in [(0, "1"), (1, "2"), (0, "3")] {
        app.place(side, 0, 0);
        app.cx.simulate_input(text);
    }
    app.view.update(app.cx, |v, cx| v.swap(cx));
    assert_eq!([app.text(0), app.text(1)], ["2b\n", "31a\n"]);
    app.open("c.txt", 0);
    app.answer("Discard");
    assert_eq!([app.text(0), app.text(1)], ["c\n", "31a\n"]);
    app.keys("ctrl-z ctrl-z ctrl-z");
    assert_eq!([app.text(0), app.text(1)], ["c\n", "a\n"]);
    assert_eq!(app.dirty(), [false, false]);
    app.keys("ctrl-y ctrl-y ctrl-y");
    assert_eq!([app.text(0), app.text(1)], ["c\n", "31a\n"]);
}

#[gpui::test]
fn deletes_across_the_parts_of_a_long_line(cx: &mut TestAppContext) {
    let numbers: String = (0..9000).map(|i| format!("{i},")).collect();
    let hangul: String = ('가'..='힣').collect();
    let mut app = start(numbers.as_bytes(), hangul.as_bytes(), cx);
    for (side, text) in [numbers, hangul].into_iter().enumerate() {
        let cut = app
            .view
            .read_with(app.cx, |v, _| v.sides[side].doc.line(0).len());
        assert!(cut < text.len());
        let (head, tail) = text.split_at(cut);
        let shorter = |s: &str, first: bool| {
            let mut chars = s.chars();
            _ = if first {
                chars.next()
            } else {
                chars.next_back()
            };
            chars.as_str().to_owned()
        };
        app.place(side, 0, cut);
        app.keys("delete");
        assert!(app.text(side) == format!("{head}{}", shorter(tail, true)));
        app.keys("ctrl-z");
        assert!(app.text(side) == text);
        app.place(side, 1, 0);
        app.keys("backspace");
        assert!(app.text(side) == format!("{}{tail}", shorter(head, false)));
        app.keys("ctrl-z");
        assert!(app.text(side) == text);
    }
}

#[gpui::test]
fn large_merges_leave_no_difference(cx: &mut TestAppContext) {
    let [a, b] = ["a\n", "b\n"].map(|l| format!("{}x\n{l}", l.repeat(20_001)));
    let mut app = start(a.as_bytes(), b.as_bytes(), cx);
    let settle = |app: &mut App| {
        app.cx.executor().advance_clock(Duration::from_millis(200));
        app.cx.run_until_parked();
    };
    for keys in ["alt-right", "alt-left"] {
        app.keys("ctrl-home alt-w alt-w");
        app.cx.run_until_parked();
        assert_eq!(app.hunks(), 2);
        app.place(0, 5, 0);
        app.keys(keys);
        // At once, without a second comparison.
        assert_eq!(app.hunks(), 1);
        app.keys("ctrl-z");
        settle(&mut app);
        assert_eq!(app.hunks(), 2);
        app.keys("ctrl-y");
        settle(&mut app);
        assert_eq!(app.hunks(), 1);
        app.keys("ctrl-z");
        settle(&mut app);
    }
}

#[gpui::test]
fn says_what_identical_means(cx: &mut TestAppContext) {
    let cp949 = Codec::EucKr.encode("한글\r\n").unwrap();
    let mut app = start(&cp949, "한글\n".as_bytes(), cx);
    let text = |app: &App| app.view.read_with(app.cx, |v, _| v.identical());
    app.keys("alt-e");
    app.cx.run_until_parked();
    assert_eq!(app.hunks(), 0);
    let expected = "Identical text in different encodings, ignoring line endings";
    assert_eq!(text(&app), expected);
    app.open("right.txt", 0);
    assert_eq!(text(&app), "Identical, ignoring line endings");
    app.keys("alt-e");
    app.cx.run_until_parked();
    assert_eq!(text(&app), "Identical");
}
