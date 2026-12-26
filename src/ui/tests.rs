//! Drives the real window, without a display, by keyboard and mouse.

use std::fs;

use gpui::{Modifiers, TestAppContext, VisualTestContext};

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
            keys.replace("ctrl-", "cmd-")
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
