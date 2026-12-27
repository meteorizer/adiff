//! Caret, selection, text input and undo.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

use adiff::doc::{Change, Piece};
use gpui::{prelude::*, *};

use super::*;

/// One undoable replacement of whole lines.
pub(super) struct Step {
    pub side: usize,
    change: Change,
    removed: Vec<Piece>,
    inserted: Vec<Piece>,
    carets: [TextPos; 2],
    revisions: [u64; 2],
    typed_at: Option<Instant>,
}

#[derive(Clone, Copy)]
pub(super) enum Motion {
    Left,
    Right,
    WordLeft,
    WordRight,
    Up,
    Down,
    LineStart,
    LineEnd,
    PageUp,
    PageDown,
    FileStart,
    FileEnd,
}

pub(super) fn register_actions(root: Div, cx: &mut Context<DiffView>) -> Div {
    macro_rules! motions {
        ($root:expr, $($action:ident => $motion:ident, $select:expr;)*) => {
            $root$(.on_action(cx.listener(|this, _: &$action, _, cx| {
                this.move_caret(Motion::$motion, $select, cx)
            })))*
        };
    }
    let root = motions!(root,
        Left => Left, false;
        Right => Right, false;
        WordLeft => WordLeft, false;
        WordRight => WordRight, false;
        Up => Up, false;
        Down => Down, false;
        LineStart => LineStart, false;
        LineEnd => LineEnd, false;
        PageUp => PageUp, false;
        PageDown => PageDown, false;
        FileStart => FileStart, false;
        FileEnd => FileEnd, false;
        SelectLeft => Left, true;
        SelectRight => Right, true;
        SelectWordLeft => WordLeft, true;
        SelectWordRight => WordRight, true;
        SelectUp => Up, true;
        SelectDown => Down, true;
        SelectLineStart => LineStart, true;
        SelectLineEnd => LineEnd, true;
        SelectPageUp => PageUp, true;
        SelectPageDown => PageDown, true;
        SelectFileStart => FileStart, true;
        SelectFileEnd => FileEnd, true;
    );
    root.on_action(cx.listener(|this, _: &Newline, _, cx| this.insert("\n", false, cx)))
        .on_action(cx.listener(|this, _: &Tab, _, cx| this.insert("\t", true, cx)))
        .on_action(cx.listener(|this, _: &Backspace, _, cx| this.erase(Motion::Left, cx)))
        .on_action(cx.listener(|this, _: &Delete, _, cx| this.erase(Motion::Right, cx)))
        .on_action(cx.listener(|this, _: &BackspaceWord, _, cx| this.erase(Motion::WordLeft, cx)))
        .on_action(cx.listener(|this, _: &DeleteWord, _, cx| this.erase(Motion::WordRight, cx)))
        .on_action(cx.listener(|this, _: &Undo, _, cx| this.step_back(cx)))
        .on_action(cx.listener(|this, _: &Redo, _, cx| this.step_forward(cx)))
        .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
            this.anchor = TextPos::default();
            this.caret = this.end_of_file();
            cx.notify();
        }))
        .on_action(cx.listener(|this, _: &SwitchSide, _, cx| {
            let row = this.caret_row();
            this.active = 1 - this.active;
            let line = this.map.row(row).lines[this.active];
            this.caret = TextPos {
                line: line.unwrap_or_else(|| this.line_near(row)),
                byte: 0,
            };
            this.anchor = this.caret;
            this.goal_column = None;
            this.marked = None;
            this.reveal_caret();
            cx.notify();
        }))
        .on_action(cx.listener(|this, _: &Copy, _, cx| {
            this.copy_selection(cx);
        }))
        .on_action(cx.listener(|this, _: &Cut, _, cx| {
            if this.copy_selection(cx) {
                this.insert("", false, cx)
            }
        }))
        .on_action(cx.listener(|this, _: &Paste, _, cx| {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                this.insert(&text, false, cx)
            }
        }))
}

/// Selections larger than this are not put on the clipboard.
const COPY_LIMIT: usize = 256 << 20;

impl DiffView {
    pub(super) fn selection(&self) -> Range<TextPos> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    fn last_line(&self) -> usize {
        let doc = &self.sides[self.active].doc;
        if doc.has_final_blank() {
            doc.line_count()
        } else {
            doc.line_count() - 1
        }
    }

    fn end_of_line(&mut self, line: usize) -> TextPos {
        let byte = self.line_layout(self.active, line).text().len();
        TextPos { line, byte }
    }

    fn end_of_file(&mut self) -> TextPos {
        let line = self.last_line();
        self.end_of_line(line)
    }

    /// Line of the active side at a row, or the next one if the row is padding.
    fn line_near(&self, row: usize) -> usize {
        let row = row.min(self.map.row_count().saturating_sub(1));
        self.map.line_from(self.active, row).min(self.last_line())
    }

    pub(super) fn caret_column(&mut self) -> usize {
        let layout = self.line_layout(self.active, self.caret.line);
        layout.column(self.caret.byte)
    }

    // ---- Moving ---------------------------------------------------------

    fn target(&mut self, motion: Motion) -> TextPos {
        let TextPos { line, byte } = self.caret;
        let layout = self.line_layout(self.active, line);
        let start = |line| TextPos { line, byte: 0 };
        let at = |byte| TextPos { line, byte };
        match motion {
            Motion::Left if byte > 0 => at(layout.previous(byte)),
            Motion::Left if line > 0 => self.end_of_line(line - 1),
            Motion::Right if byte < layout.text().len() => at(layout.next(byte)),
            Motion::Right if line < self.last_line() => start(line + 1),
            Motion::Left | Motion::Right => self.caret,
            Motion::WordLeft if byte == 0 => self.target(Motion::Left),
            Motion::WordRight if byte == layout.text().len() => self.target(Motion::Right),
            Motion::WordLeft => {
                let mut to = byte;
                let mut seen = 0;
                for (i, c) in layout.text()[..byte].char_indices().rev() {
                    let kind = word_kind(c);
                    if seen != 0 && kind != seen {
                        break;
                    }
                    (to, seen) = (i, kind);
                }
                at(to)
            }
            Motion::WordRight => {
                let mut spaces = false;
                let mut first = None;
                for (i, c) in layout.text()[byte..].char_indices() {
                    let kind = word_kind(c);
                    if spaces && kind != 0 || first.is_some_and(|f| kind != 0 && kind != f) {
                        return at(byte + i);
                    }
                    spaces |= kind == 0;
                    first.get_or_insert(kind);
                }
                at(layout.text().len())
            }
            Motion::LineStart => {
                let row = layout.row_range(layout.row_of(byte)).start;
                let text = layout.text();
                let indent = text.len() - text.trim_start().len();
                at(if row > 0 {
                    row
                } else if byte == indent {
                    0
                } else {
                    indent
                })
            }
            Motion::LineEnd => {
                let row = layout.row_of(byte);
                at(layout.byte_at(row, f32::MAX))
            }
            Motion::Up | Motion::Down => {
                let row = layout.row_of(byte);
                let row_start = layout.column(layout.row_range(row).start);
                let column = layout.column(byte) - row_start;
                let column = *self.goal_column.get_or_insert(column) as f32;
                let up = matches!(motion, Motion::Up);
                if up && row > 0 {
                    at(layout.byte_at(row - 1, column))
                } else if !up && row + 1 < layout.rows() {
                    at(layout.byte_at(row + 1, column))
                } else if up && line == 0 {
                    start(0)
                } else if !up && line >= self.last_line() {
                    self.end_of_line(line)
                } else {
                    let line = if up { line - 1 } else { line + 1 };
                    let layout = self.line_layout(self.active, line);
                    let row = if up { layout.rows() - 1 } else { 0 };
                    TextPos {
                        line,
                        byte: layout.byte_at(row, column),
                    }
                }
            }
            Motion::PageUp | Motion::PageDown => {
                let page = (self.geometry.visible_lines() as usize)
                    .saturating_sub(2)
                    .max(1);
                let row = self.view_of(self.caret_row());
                let row = self.map_row(match motion {
                    Motion::PageUp => row.saturating_sub(page),
                    _ => row + page,
                });
                let column = layout.column(byte);
                let column = *self.goal_column.get_or_insert(column) as f32;
                let line = self.line_near(row);
                let byte = self.line_layout(self.active, line).byte_at(0, column);
                TextPos { line, byte }
            }
            Motion::FileStart => start(0),
            Motion::FileEnd => self.end_of_file(),
        }
    }

    fn move_caret(&mut self, motion: Motion, select: bool, cx: &mut Context<Self>) {
        let vertical = matches!(
            motion,
            Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown
        );
        if !vertical {
            self.goal_column = None;
        }
        if let Motion::PageUp | Motion::PageDown = motion {
            let page = (self.geometry.visible_lines() - 2.).max(1.);
            let up = matches!(motion, Motion::PageUp);
            self.scroll_by(if up { -page } else { page });
        }
        let selection = self.selection();
        self.caret = match motion {
            Motion::Left if !select && !selection.is_empty() => selection.start,
            Motion::Right if !select && !selection.is_empty() => selection.end,
            _ => {
                let target = self.target(motion);
                self.skip_hidden(target, motion)
            }
        };
        self.after_move(select, cx);
    }

    /// Moves on to the next line shown when a motion ends in a hidden one.
    fn skip_hidden(&mut self, to: TextPos, motion: Motion) -> TextPos {
        let row = self.map.row_of(self.active, to.line);
        let Some(folds) = self.folds.as_ref().filter(|f| f.hides(row)) else {
            return to;
        };
        let back = to < self.caret || matches!(motion, Motion::FileEnd);
        let Some(line) = folds.nearest_line(&self.map, self.active, row, back) else {
            return self.caret;
        };
        let layout = self.line_layout(self.active, line);
        let column = self.goal_column.unwrap_or(0) as f32;
        let byte = match motion {
            Motion::Up => layout.byte_at(layout.rows() - 1, column),
            Motion::Down | Motion::PageUp | Motion::PageDown => layout.byte_at(0, column),
            Motion::FileStart => 0,
            Motion::FileEnd => layout.text().len(),
            _ if line == self.caret.line => return self.caret,
            Motion::Left | Motion::WordLeft => layout.text().len(),
            _ => 0,
        };
        TextPos { line, byte }
    }

    fn after_move(&mut self, select: bool, cx: &mut Context<Self>) {
        if !select {
            self.anchor = self.caret;
        }
        self.marked = None;
        self.reveal_caret();
        cx.notify();
    }

    // ---- Mouse ----------------------------------------------------------

    pub(super) fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        if let Some(offset) = self.grab_scrollbar(event.position) {
            self.drag = Some(Drag::Thumb(offset));
            self.drag_to(event.position, cx);
            return;
        }
        if let Some((hunk, from)) = self.copy_button_at(event.position) {
            return self.copy_hunk(hunk, from, cx);
        }
        let Some(side) = self.geometry.side_at(event.position.x) else {
            return;
        };
        let extend = event.modifiers.shift && side == self.active;
        self.active = side;
        self.goal_column = None;
        self.caret = self.position_at(event.position);
        self.drag = Some(Drag::Select);
        match event.click_count {
            2 => {
                let layout = self.line_layout(side, self.caret.line);
                let (text, at) = (layout.text(), self.caret.byte);
                let kind = text[at..].chars().next().map(word_kind);
                let same = |c: char| Some(word_kind(c)) == kind;
                let end = text[at..].find(|c| !same(c)).map_or(text.len(), |i| at + i);
                let start = text[..at]
                    .char_indices()
                    .rev()
                    .take_while(|(_, c)| same(*c))
                    .last()
                    .map_or(at, |(i, _)| i);
                self.anchor.line = self.caret.line;
                (self.anchor.byte, self.caret.byte) = (start, end);
                self.drag = None;
            }
            3 => {
                self.anchor = TextPos {
                    line: self.caret.line,
                    byte: 0,
                };
                self.caret = if self.caret.line < self.last_line() {
                    TextPos {
                        line: self.caret.line + 1,
                        byte: 0,
                    }
                } else {
                    self.end_of_line(self.caret.line)
                };
                self.drag = None;
            }
            _ if !extend => self.anchor = self.caret,
            _ => {}
        }
        self.marked = None;
        window.invalidate_character_coordinates();
        cx.notify();
    }

    /// Continues whatever the mouse button was pressed on.
    pub(super) fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        match self.drag {
            Some(Drag::Thumb(offset)) => self.drag_scrollbar(position, offset),
            Some(Drag::Select) => self.caret = self.position_at(position),
            None => return,
        }
        cx.notify();
    }

    /// The nearest caret position on the active side.
    fn position_at(&mut self, position: Point<Pixels>) -> TextPos {
        let (row, sub) = self.row_at(position.y);
        let row = self.map_row(row);
        let line = self.line_near(row);
        if self.map.row(row).lines[self.active] != Some(line) {
            return TextPos { line, byte: 0 };
        }
        let layout = self.line_layout(self.active, line);
        let column = self.geometry.column_at(self.active, position.x) + self.left;
        TextPos {
            line,
            byte: layout.byte_at(sub.min(layout.rows() - 1), column),
        }
    }

    // ---- Editing --------------------------------------------------------

    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Range { start, end } = self.selection();
        if start == end {
            return false;
        }
        let codec = self.sides[self.active].doc.codec;
        let mut text = String::new();
        let mut too_large = false;
        let doc = &self.sides[self.active].doc;
        for line in (start.line..=end.line).step_by(4096) {
            doc.for_lines(line..(line + 4096).min(end.line + 1), |n, raw| {
                let decoded = Decoded::new(raw, codec).text;
                let from = if n == start.line { start.byte } else { 0 };
                let to = if n == end.line {
                    end.byte
                } else {
                    decoded.len()
                };
                text.push_str(&decoded[from.min(to)..to]);
            });
            if text.len() > COPY_LIMIT {
                too_large = true;
                break;
            }
        }
        if too_large {
            self.message = Some("The selection is too large for the clipboard".into());
            cx.notify();
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    /// Replaces the selection.
    fn insert(&mut self, text: &str, typed: bool, cx: &mut Context<Self>) {
        let range = self.selection();
        self.replace(range, text, typed, cx);
    }

    /// Deletes the selection, or up to where `motion` leads.
    fn erase(&mut self, motion: Motion, cx: &mut Context<Self>) {
        let mut range = self.selection();
        if range.is_empty() {
            let to = self.target(motion);
            range = to.min(self.caret)..to.max(self.caret);
            // Between the two halves of a long line there is no line break to
            // delete, so take the character next to it.
            if range.start.line < range.end.line && self.is_soft_end(range.start) {
                if to > self.caret {
                    let layout = self.line_layout(self.active, range.end.line);
                    range.end.byte = layout.next(range.end.byte);
                } else {
                    let layout = self.line_layout(self.active, range.start.line);
                    range.start.byte = layout.previous(range.start.byte);
                }
            }
        }
        if !range.is_empty() {
            self.replace(range, "", true, cx);
        }
    }

    fn is_soft_end(&self, position: TextPos) -> bool {
        !(self.sides[self.active].doc.line(position.line)).ends_with(b"\n")
    }

    /// Replaces text on the active side and puts the caret behind it. Returns
    /// whether that was possible.
    fn replace(
        &mut self,
        range: Range<TextPos>,
        text: &str,
        typed: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.job.is_some() {
            self.message = Some("Editing is possible once the comparison is done".into());
            cx.notify();
            return false;
        }
        let side = self.active;
        let codec = self.sides[side].doc.codec;
        let Some(new) = encode_input(text, codec, self.eol(side)) else {
            self.reject_encoding(side, cx);
            return false;
        };
        let raw = [range.start, range.end].map(|p| {
            let layout = self.line_layout(side, p.line);
            layout.decoded.raw_offset(p.byte)
        });
        let doc = &self.sides[side].doc;
        let (head, tail) = (doc.line(range.start.line), doc.line(range.end.line));
        let mut bytes = head[..raw[0].min(head.len())].to_vec();
        bytes.extend_from_slice(&new);
        let end = bytes.len();
        bytes.extend_from_slice(&tail[raw[1].min(tail.len())..]);

        // Where the caret ends up, found by splitting the new text the way the
        // document will.
        let mut caret = range.start;
        let mut at = 0;
        loop {
            let next = text::line_end(&bytes, at, codec);
            let breaks = bytes[at..next].ends_with(b"\n");
            if end < next || (end == next && !breaks) || next == at {
                caret.byte = Decoded::new(&bytes[at..end], codec).text.len();
                break;
            }
            caret.line += 1;
            at = next;
            if at == bytes.len() {
                caret.byte = 0;
                break;
            }
        }
        let lines = range.start.line..range.end.line + 1;
        self.replace_lines(side, lines, vec![bytes.into()], caret, typed, None, cx);
        true
    }

    /// The one way documents are changed by the user. `copied` is the hunk whose
    /// lines are replaced by exact copies of the other side's, if so.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn replace_lines(
        &mut self,
        side: usize,
        lines: Range<usize>,
        pieces: Vec<Piece>,
        caret: TextPos,
        typed: bool,
        copied: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let before = self.caret;
        let done = self.sides[side].doc.replace_lines(lines, pieces);
        let docs = [&self.sides[0].doc, &self.sides[1].doc];
        if !copied.is_some_and(|hunk| self.map.resolve(hunk, side, done.change, docs)) {
            self.map.apply(side, done.change, docs, self.ignore);
        }
        self.revisions += 1;
        let this = &mut self.sides[side];
        let previous = std::mem::replace(&mut this.revision, self.revisions);
        let now = Instant::now();

        // Typing in one line is undone together, but never across a save.
        let merge = typed
            && previous != this.saved_revision
            && self.undo.last().is_some_and(|last| {
                last.side == side
                    && last.revisions[1] == previous
                    && last.carets[1] == before
                    && last.change.start == done.change.start
                    && last.change.new == done.change.old
                    && (last.typed_at)
                        .is_some_and(|t| now.duration_since(t) < Duration::from_millis(1000))
            });
        if merge {
            let last = self.undo.last_mut().unwrap();
            last.change.new = done.change.new;
            last.inserted = done.inserted;
            last.carets[1] = caret;
            last.revisions[1] = self.revisions;
            last.typed_at = Some(now);
        } else {
            self.undo.push(Step {
                side,
                change: done.change,
                removed: done.removed,
                inserted: done.inserted,
                carets: [before, caret],
                revisions: [previous, self.revisions],
                typed_at: typed.then_some(now),
            });
        }
        self.redo.clear();
        self.message = None;
        self.after_edit(side, caret, cx);
    }

    fn after_edit(&mut self, side: usize, caret: TextPos, cx: &mut Context<Self>) {
        self.active = side;
        self.caret = caret;
        self.caret.line = self.caret.line.min(self.last_line());
        self.anchor = self.caret;
        self.goal_column = None;
        self.marked = None;
        self.contents_changed(Some(self.caret_row()));
        self.settle(cx);
        self.reveal_caret();
        cx.notify();
    }

    fn step_back(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        if let Some(step) = self.undo.pop() {
            self.run_step(&step, 0, cx);
            self.redo.push(step);
        }
    }

    fn step_forward(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        if let Some(mut step) = self.redo.pop() {
            self.run_step(&step, 1, cx);
            step.typed_at = None;
            self.undo.push(step);
        }
    }

    /// Brings a step's lines into the state before (0) or after (1) it.
    fn run_step(&mut self, step: &Step, to: usize, cx: &mut Context<Self>) {
        let Change { start, old, new } = step.change;
        let (count, pieces) = match to {
            0 => (new, &step.removed),
            _ => (old, &step.inserted),
        };
        let done = (self.sides[step.side].doc).replace_lines(start..start + count, pieces.clone());
        self.map.apply(
            step.side,
            done.change,
            [&self.sides[0].doc, &self.sides[1].doc],
            self.ignore,
        );
        self.sides[step.side].revision = step.revisions[to];
        self.after_edit(step.side, step.carets[to], cx);
    }

    // ---- Input methods --------------------------------------------------
    //
    // The input method sees the caret's line as the whole text.

    fn byte_of_utf16(&mut self, offset: usize) -> usize {
        let layout = self.line_layout(self.active, self.caret.line);
        let mut left = offset;
        for (i, c) in layout.text().char_indices() {
            if left == 0 {
                return i;
            }
            left = left.saturating_sub(c.len_utf16());
        }
        layout.text().len()
    }

    fn utf16_range(&mut self, range: Range<usize>) -> Range<usize> {
        let layout = self.line_layout(self.active, self.caret.line);
        let count = |to: usize| layout.text()[..to].encode_utf16().count();
        count(range.start)..count(range.end)
    }

    fn input_range(&mut self, range: Option<Range<usize>>) -> Range<TextPos> {
        let line = self.caret.line;
        let in_line = match range {
            Some(r) => Some(self.byte_of_utf16(r.start)..self.byte_of_utf16(r.end)),
            None => self.marked.clone(),
        };
        match in_line {
            Some(r) => {
                TextPos {
                    line,
                    byte: r.start,
                }..TextPos { line, byte: r.end }
            }
            None => self.selection(),
        }
    }
}

/// 0 for spaces, 1 for words, 2 for everything else.
fn word_kind(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

impl EntityInputHandler for DiffView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.byte_of_utf16(range.start)..self.byte_of_utf16(range.end);
        *adjusted = Some(self.utf16_range(range.clone()));
        let layout = self.line_layout(self.active, self.caret.line);
        layout.text().get(range).map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let caret = self.caret.byte;
        let anchor = if self.anchor.line == self.caret.line {
            self.anchor.byte
        } else {
            caret
        };
        Some(UTF16Selection {
            range: self.utf16_range(caret.min(anchor)..caret.max(anchor)),
            reversed: caret < anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let marked = self.marked.clone()?;
        let doc = &self.sides[self.active].doc;
        let text = Decoded::new(doc.line(self.caret.line), doc.codec).text;
        let count = |to: usize| text.get(..to).map(|t| t.encode_utf16().count());
        Some(count(marked.start)?..count(marked.end)?)
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.input_range(range);
        if !range.is_empty() || !text.is_empty() {
            self.replace(range, text, true, cx);
        }
        self.marked = None;
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.input_range(range);
        if range.is_empty() && text.is_empty() {
            self.marked = None;
            return;
        }
        let start = range.start.byte;
        if !self.replace(range, text, true, cx) || text.is_empty() {
            return;
        }
        // Composed text never holds a line break, but a very long line may have
        // been split right here; then the composition simply goes on unmarked.
        if self.caret.byte == start + text.len() {
            self.marked = Some(start..self.caret.byte);
            if let Some(selected) = selected {
                let base = self.utf16_range(start..start).start;
                self.caret.byte = self.byte_of_utf16(base + selected.end);
                self.anchor.byte = self.byte_of_utf16(base + selected.start);
                // Lets the next update of the composition join this undo step.
                if let Some(step) = self.undo.last_mut() {
                    step.carets[1] = self.caret;
                }
            }
        }
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let byte = self.byte_of_utf16(range.start);
        let line = self.caret.line;
        let origin = self.point_of(TextPos { line, byte })?;
        Some(Bounds::new(origin, size(self.geometry.cell, LINE_HEIGHT)))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let position = self.position_at(point);
        (position.line == self.caret.line).then(|| self.utf16_range(0..position.byte).end)
    }
}
