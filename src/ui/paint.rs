//! Scrolling and drawing of the two panes. Only visible rows are ever looked
//! at, so all of this costs the same for ten lines and for a billion.

use adiff::{
    diff::Row,
    folds::{Folds, Slot},
    layout::LineLayout,
};
use gpui::*;

use super::{
    theme::{FONT_SIZE, MONO},
    *,
};

/// The strip between the panes that holds the copy buttons.
pub(super) const CENTER: Pixels = px(48.);
const SCROLLBAR: Pixels = px(14.);
const PADDING: Pixels = px(8.);

/// Where things were drawn last.
#[derive(Default, Clone)]
pub(super) struct Geometry {
    bounds: Bounds<Pixels>,
    pub cell: Pixels,
    gutter: Pixels,
    pane: Pixels,
    columns: f32,
    /// Copy buttons: bounds, hunk, side to copy from.
    buttons: Vec<(Bounds<Pixels>, usize, usize)>,
}

impl Geometry {
    fn new(bounds: Bounds<Pixels>, cell: Pixels, digits: usize) -> Geometry {
        let pane = ((bounds.size.width - CENTER - SCROLLBAR) / 2.)
            .floor()
            .max(px(0.));
        let gutter = cell * (digits.max(3) + 2) as f32;
        Geometry {
            bounds,
            cell,
            gutter,
            pane,
            columns: ((pane - gutter - PADDING * 2.) / cell).max(1.),
            buttons: Vec::new(),
        }
    }

    pub fn visible_lines(&self) -> f64 {
        (self.bounds.size.height / LINE_HEIGHT) as f64
    }

    pub fn middle(&self) -> Pixels {
        self.bounds.left() + self.pane + CENTER / 2.
    }

    fn pane_left(&self, side: usize) -> Pixels {
        self.bounds.left() + (self.pane + CENTER) * side as f32
    }

    fn text_left(&self, side: usize) -> Pixels {
        self.pane_left(side) + self.gutter + PADDING
    }

    pub fn side_at(&self, x: Pixels) -> Option<usize> {
        (0..2).find(|s| x >= self.pane_left(*s) && x < self.pane_left(*s) + self.pane)
    }

    pub fn column_at(&self, side: usize, x: Pixels) -> f32 {
        (x - self.text_left(side)) / self.cell
    }

    fn track(&self) -> Bounds<Pixels> {
        let size = size(SCROLLBAR, self.bounds.size.height);
        Bounds::new(
            point(self.bounds.right() - SCROLLBAR, self.bounds.top()),
            size,
        )
    }
}

/// Marks of all differences along the scrollbar, one entry per pixel.
#[derive(Default)]
pub(super) struct Overview {
    key: (u64, usize),
    marks: Vec<(Range<usize>, [bool; 2])>,
}

impl Overview {
    /// One binary search per pixel, however many differences there are.
    fn update(&mut self, version: u64, height: usize, map: &Alignment, folds: Option<&Folds>) {
        if self.key == (version, height) {
            return;
        }
        self.key = (version, height);
        self.marks.clear();
        let count = folds.map_or(map.row_count(), |f| f.count());
        let rows = count.max(height);
        for y in 0..height {
            let from = y * rows / height;
            let to = (y + 1) * rows / height;
            let hunk = match folds {
                // Between two hunks are at most two folds and a pinned row.
                Some(folds) => {
                    (from..to.min(from + 4).min(count)).find_map(|at| match folds.slot(at) {
                        Slot::Row(row) => map.row(row).hunk,
                        Slot::Fold(_) => None,
                    })
                }
                None => (map.row(from).hunk.filter(|_| from < count))
                    .or_else(|| map.next_hunk(from).filter(|h| map.hunk_rows(*h).start < to)),
            };
            let Some(hunk) = hunk else {
                continue;
            };
            let kind = [0, 1].map(|s| !map.hunks()[hunk].lines(s).is_empty());
            match self.marks.last_mut() {
                Some((range, k)) if range.end == y && *k == kind => range.end += 1,
                _ => self.marks.push((y..y + 1, kind)),
            }
        }
        // A difference must not vanish between two pixels.
        for (range, _) in &mut self.marks {
            range.end = range.end.max(range.start + 2);
        }
    }
}

/// Mouse moves count during a drag wherever the pointer is.
pub(super) fn register_drag(view: &Entity<DiffView>, window: &mut Window) {
    let this = view.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
        if phase == DispatchPhase::Bubble {
            this.update(cx, |this, cx| {
                if this.drag.is_some() && !event.dragging() {
                    this.drag = None;
                }
                if this.drag.is_some() {
                    this.drag_to(event.position, cx);
                } else {
                    this.hover_changed(event.position, cx);
                }
            });
        }
    });
    let this = view.clone();
    window.on_mouse_event(move |_: &MouseUpEvent, _, _, cx| {
        this.update(cx, |this, _| this.drag = None);
    });
}

impl DiffView {
    // ---- Scrolling ------------------------------------------------------

    // Rows here are those of the view, which has fewer than the alignment when
    // only differences are shown.

    fn row_count(&self) -> usize {
        match &self.folds {
            Some(folds) => folds.count(),
            None => self.map.row_count(),
        }
    }

    fn slot(&self, row: usize) -> Slot {
        match &self.folds {
            Some(folds) => folds.slot(row),
            None => Slot::Row(row),
        }
    }

    /// The row of the view that shows, or hides, a row of the alignment.
    pub(super) fn view_of(&self, row: usize) -> usize {
        match &self.folds {
            Some(folds) => folds.position(row),
            None => row,
        }
    }

    /// The row of the alignment at a row of the view.
    pub(super) fn map_row(&self, row: usize) -> usize {
        match self.slot(row) {
            Slot::Row(row) => row,
            Slot::Fold(rows) => rows.start,
        }
    }

    pub(super) fn toggle_diffs_only(&mut self, cx: &mut Context<Self>) {
        // Whatever the user looks at stays at the same height.
        let caret = self.view_of(self.caret_row());
        let page = self.geometry.visible_lines();
        let seen = (self.distance(caret)).filter(|y| *y >= 0. && *y < page);
        let mut anchor = match seen {
            Some(_) => self.caret_row(),
            None => self.map_row(self.top),
        };
        self.diffs_only = !self.diffs_only;
        self.fold(None);
        let row = self.caret_row();
        if let Some(folds) = self.folds.as_ref().filter(|f| f.hides(row))
            && let Some(line) = folds.nearest_line(&self.map, self.active, row, false)
        {
            self.caret = TextPos { line, byte: 0 };
            self.anchor = self.caret;
            self.goal_column = None;
            self.marked = None;
            if seen.is_some() {
                anchor = self.caret_row();
            }
        }
        self.place(self.view_of(anchor), 0, seen.unwrap_or(0.));
        cx.notify();
    }

    /// Changes the rows without moving what the user looks at.
    pub(super) fn keep_place(&mut self, change: impl FnOnce(&mut Self)) {
        let page = self.geometry.visible_lines();
        let caret = self.view_of(self.caret_row());
        let seen = (self.distance(caret)).filter(|y| *y >= 0. && *y < page);
        let (side, line, y) = match seen {
            Some(y) => (self.active, self.caret.line, y),
            None => {
                let row = self.map_row(self.top);
                let side = self.map.row(row).lines[0].is_none() as usize;
                (side, self.map.line_from(side, row), -self.top_offset)
            }
        };
        change(self);
        self.place(self.view_of(self.map.row_of(side, line)), 0, y);
    }

    /// Text lines a row takes up.
    fn row_height(&mut self, row: usize) -> usize {
        if self.cache.wrap.is_none() {
            return 1;
        }
        let Slot::Row(row) = self.slot(row) else {
            return 1;
        };
        let lines = self.map.row(row).lines;
        let mut height = 1;
        for (side, line) in lines.into_iter().enumerate() {
            if let Some(line) = line {
                height = height.max(self.line_layout(side, line).rows());
            }
        }
        height
    }

    pub(super) fn scroll_by(&mut self, lines: f64) {
        let total = self.row_count();
        if self.cache.wrap.is_none() {
            let position = (self.top as f64 + self.top_offset + lines).max(0.);
            self.top = position as usize;
            self.top_offset = position.fract();
        } else {
            self.top_offset += lines;
            while self.top_offset < 0. && self.top > 0 {
                self.top -= 1;
                self.top_offset += self.row_height(self.top) as f64;
            }
            self.top_offset = self.top_offset.max(0.);
            while self.top + 1 < total {
                let height = self.row_height(self.top) as f64;
                if self.top_offset < height {
                    break;
                }
                self.top_offset -= height;
                self.top += 1;
            }
        }
        self.clamp_scroll();
    }

    pub(super) fn scroll_sideways(&mut self, columns: f32) {
        if !self.wrap {
            self.left = (self.left + columns).max(0.);
        }
    }

    /// Keeps the last row at the bottom of the view, not above it.
    pub(super) fn clamp_scroll(&mut self) {
        let mut room = self.geometry.visible_lines();
        let mut row = self.row_count();
        // Leave a little space so that the end is visible as such.
        room -= 1.;
        while row > 0 && room > 0. {
            row -= 1;
            room -= self.row_height(row) as f64;
        }
        let (top, offset) = (row, (-room).max(0.));
        let offset = if room > 0. { 0. } else { offset };
        if (self.top, self.top_offset) > (top, offset) {
            (self.top, self.top_offset) = (top, offset);
        }
    }

    /// Text lines from the top of the view down to a row, unless it is more than
    /// a page away.
    fn distance(&mut self, row: usize) -> Option<f64> {
        let page = self.geometry.visible_lines();
        if row < self.top || row > self.top + page as usize + 1 {
            return None;
        }
        let mut y = -self.top_offset;
        for r in self.top..row {
            y += self.row_height(r) as f64;
            if y > page {
                return None;
            }
        }
        Some(y)
    }

    /// Scrolls so that a line of a row is `lines` below the top.
    fn place(&mut self, row: usize, sub: usize, lines: f64) {
        (self.top, self.top_offset) = (row, 0.);
        self.scroll_by(sub as f64 - lines);
    }

    pub(super) fn reveal_caret(&mut self) {
        let layout = self.line_layout(self.active, self.caret.line);
        let sub = layout.row_of(self.caret.byte);
        let row = self.view_of(self.caret_row());
        let page = self.geometry.visible_lines();
        match self.distance(row).map(|y| y + sub as f64) {
            Some(y) if y < 0. => self.scroll_by(y),
            Some(y) if y + 1. <= page => {}
            Some(y) if y < page + 2. => self.scroll_by(y + 1. - page),
            None if row < self.top && self.top - row <= 2 => self.place(row, sub, 0.),
            _ => self.place(row, sub, (page / 3.).floor()),
        }
        if !self.wrap && self.geometry.columns > 1. {
            let column = layout.column(self.caret.byte) as f32;
            let margin = (self.geometry.columns / 4.).min(6.);
            if column < self.left + margin {
                self.left = (column - margin).max(0.);
            } else if column > self.left + self.geometry.columns - margin {
                self.left = column - self.geometry.columns + margin;
            }
        }
    }

    pub(super) fn reveal_rows(&mut self, rows: Range<usize>) {
        let page = self.geometry.visible_lines();
        // The rows of a hunk are never folded.
        let first = self.view_of(rows.start);
        let rows = first..first + rows.len();
        let start = self.distance(rows.start);
        let end = self.distance(rows.end);
        if start.is_some_and(|y| y >= 1.) && end.is_some_and(|y| y <= page - 1.) {
            return;
        }
        self.left = 0.;
        self.place(rows.start, 0, (page / 4.).floor());
    }

    /// The row at a height, and which of its text lines.
    pub(super) fn row_at(&mut self, y: Pixels) -> (usize, usize) {
        let total = self.row_count();
        let y = ((y - self.geometry.bounds.top()) / LINE_HEIGHT) as f64 + self.top_offset;
        if y < 0. {
            // Above the view, while selecting.
            return (self.top.saturating_sub((-y).ceil() as usize), 0);
        }
        let mut row = self.top;
        let mut left = y as usize;
        while row + 1 < total {
            let height = self.row_height(row);
            if left < height {
                return (row, left);
            }
            left -= height;
            row += 1;
        }
        (row, left)
    }

    /// Where a position is drawn, if it is in the view.
    pub(super) fn point_of(&mut self, position: TextPos) -> Option<Point<Pixels>> {
        let row = self.map.row_of(self.active, position.line);
        if self.folds.as_ref().is_some_and(|f| f.hides(row)) {
            return None;
        }
        let y = self.distance(self.view_of(row))?;
        let layout = self.line_layout(self.active, position.line);
        let sub = layout.row_of(position.byte);
        let column = layout.column(position.byte) - layout.column(layout.row_range(sub).start);
        Some(point(
            self.geometry.text_left(self.active) + self.geometry.cell * (column as f32 - self.left),
            self.geometry.bounds.top() + LINE_HEIGHT * (y as f32 + sub as f32),
        ))
    }

    fn thumb(&self) -> Bounds<Pixels> {
        let track = self.geometry.track();
        let total = self.row_count() as f64;
        let page = self.geometry.visible_lines();
        let height = track.size.height * (page / total.max(page)) as f32;
        let height = height.max(px(24.)).min(track.size.height);
        let range = (total - page + 1.).max(1.);
        let fraction = ((self.top as f64 + self.top_offset.min(1.)) / range).min(1.) as f32;
        Bounds::new(
            point(
                track.left(),
                track.top() + (track.size.height - height) * fraction,
            ),
            size(SCROLLBAR, height),
        )
    }

    /// If the scrollbar was hit: where on the thumb it is to be held.
    pub(super) fn grab_scrollbar(&self, position: Point<Pixels>) -> Option<f32> {
        if !self.geometry.track().contains(&position) {
            return None;
        }
        let thumb = self.thumb();
        Some(if thumb.contains(&position) {
            (position.y - thumb.top()).into()
        } else {
            f32::from(thumb.size.height) / 2.
        })
    }

    pub(super) fn drag_scrollbar(&mut self, position: Point<Pixels>, offset: f32) {
        let track = self.geometry.track();
        let free = track.size.height - self.thumb().size.height;
        if free <= px(0.) {
            return;
        }
        let fraction = ((position.y - px(offset) - track.top()) / free).clamp(0., 1.) as f64;
        let range = self.row_count() as f64 - self.geometry.visible_lines() + 1.;
        let row = fraction * range.max(0.);
        self.top = row as usize;
        self.top_offset = if self.cache.wrap.is_none() {
            row.fract()
        } else {
            0.
        };
        self.clamp_scroll();
    }

    pub(super) fn copy_button_at(&self, position: Point<Pixels>) -> Option<(usize, usize)> {
        (self.geometry.buttons.iter())
            .find(|b| b.0.contains(&position))
            .map(|b| (b.1, b.2))
    }

    pub(super) fn hover_changed(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let hovered = self.copy_button_at(position);
        if hovered != self.hovered {
            self.hovered = hovered;
            cx.notify();
        }
    }

    // ---- Drawing --------------------------------------------------------

    pub(super) fn paint(
        &mut self,
        bounds: Bounds<Pixels>,
        hitbox: &Hitbox,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let started = std::time::Instant::now();
        let mut font = font(MONO);
        font.features = FontFeatures::disable_ligatures();
        let font_id = window.text_system().resolve_font(&font);
        let cell = window
            .text_system()
            .advance(font_id, FONT_SIZE, '0')
            .map_or(FONT_SIZE * 0.6, |a| a.width);
        let most = self.docs().map(|d| d.line_count()).into_iter().max();
        let digits = most.unwrap_or(1).max(1).ilog10() as usize + 1;
        let resized = self.geometry.bounds.size != bounds.size;
        self.geometry = Geometry::new(bounds, cell, digits);
        let wrap = self.wrap.then_some(self.geometry.columns as usize);
        if self.cache.wrap != wrap {
            self.cache.wrap = wrap;
            self.cache.lines.clear();
            self.clamp_scroll();
        } else if resized {
            self.clamp_scroll();
        }
        let painter = Painter { font, cell };

        // Dragging a selection beyond the edge keeps scrolling.
        if let Some(Drag::Select) = self.drag {
            let y = window.mouse_position().y;
            let beyond = if y < bounds.top() {
                y - bounds.top()
            } else {
                (y - bounds.bottom()).max(px(0.))
            };
            if beyond != px(0.) {
                self.scroll_by((beyond / LINE_HEIGHT).clamp(-20., 20.) as f64 * 0.5);
                cx.on_next_frame(window, |this, window, cx| {
                    this.drag_to(window.mouse_position(), cx)
                });
            }
        }

        window.handle_input(
            &self.focus.clone(),
            ElementInputHandler::new(bounds, cx.entity()),
            cx,
        );
        let mouse = window.mouse_position();
        window.set_cursor_style(
            if self.geometry.side_at(mouse.x).is_some() && self.drag.is_none() {
                CursorStyle::IBeam
            } else if self.copy_button_at(mouse).is_some() {
                CursorStyle::PointingHand
            } else {
                CursorStyle::Arrow
            },
            hitbox,
        );

        // Collect the visible rows first.
        let mut rows = Vec::new();
        let mut folded = Vec::new();
        let mut y = bounds.top() - LINE_HEIGHT * self.top_offset as f32;
        let mut row = self.top;
        while y < bounds.bottom() && row < self.row_count() {
            let height = LINE_HEIGHT * self.row_height(row) as f32;
            match self.slot(row) {
                Slot::Row(row) => rows.push((row, self.map.row(row), y, height)),
                Slot::Fold(range) => folded.push((range, y)),
            }
            y += height;
            row += 1;
        }
        // Scrolling right ends where the longest visible line does.
        let mut widest = 0;
        for (_, at, ..) in &rows {
            for side in 0..2 {
                if let Some(line) = at.lines[side] {
                    widest = widest.max(self.line_layout(side, line).width());
                }
            }
        }
        let most = (widest as f32 + 4. - self.geometry.columns).max(0.);
        if self.drag.is_none() {
            self.left = self.left.min(most);
        }

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for side in 0..2 {
                self.paint_side(side, &rows, &painter, window, cx);
                for (range, y) in &folded {
                    self.paint_fold(side, range.clone(), *y, &painter, window, cx);
                }
            }
            self.paint_center(&rows, &painter, window, cx);
            self.paint_scrollbar(window);
        });

        if self.timing.is_some() {
            let ms = started.elapsed().as_secs_f64() * 1e3;
            self.finish_timing("frame at");
            eprintln!("{:<12} {ms:>8.2} ms", "painted in");
            if self.job.is_none() && self.comparing() {
                self.timing = None;
            }
        }
    }

    fn paint_side(
        &mut self,
        side: usize,
        rows: &[(usize, Row, Pixels, Pixels)],
        painter: &Painter,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = self.theme;
        let g = self.geometry.clone();
        let (pane, text_left) = (g.pane_left(side), g.text_left(side));
        let comparing = self.comparing();
        let active = side == self.active;
        let focused = self.focus.is_focused(window) && active;
        let selection = self.selection();
        let current = self.current_hunk();
        let caret_row = active.then(|| self.caret_row());
        // Text is clipped at the gutter when scrolled sideways.
        let text_area = Bounds::from_corners(
            point(text_left - PADDING / 2., g.bounds.top()),
            point(pane + g.pane, g.bounds.bottom()),
        );
        let columns = self.left as usize..(self.left + g.columns).ceil() as usize + 3;

        for (index, at, y, height) in rows {
            let (y, height) = (*y, *height);
            let area = Bounds::new(point(pane, y), size(g.pane, height));
            let hunk = at.hunk.filter(|_| comparing);
            let Some(line) = at.lines[side] else {
                if hunk.is_some() {
                    window.paint_quad(fill(area, pattern_slash(theme.hatch, 1., 7.)));
                }
                continue;
            };
            if hunk.is_some() {
                window.paint_quad(fill(area, theme.row[side]));
            } else if caret_row == Some(*index) && selection.is_empty() {
                window.paint_quad(fill(area, theme.active_line));
            }
            if hunk.is_some() && hunk == current {
                let bar = Bounds::new(area.origin, size(px(2.), height));
                window.paint_quad(fill(bar, theme.mark[side]));
            }

            let (number, starts) = self.sides[side].doc.line_number(line);
            let number = if starts {
                number.to_string()
            } else {
                "·".into()
            };
            let x = pane + g.gutter - g.cell * (number.chars().count() + 1) as f32;
            let color = if caret_row == Some(*index) {
                theme.text
            } else if hunk.is_some() {
                theme.muted
            } else {
                theme.faint
            };
            painter.text(number, point(x, y), Some(1), color, window, cx);

            let layout = self.line_layout(side, line);
            let words = match at.lines {
                [Some(a), Some(b)] if hunk.is_some() => self.refined([a, b]),
                _ => None,
            };
            let left = self.left;
            let marked = self
                .marked
                .clone()
                .filter(|_| active && line == self.caret.line);
            window.with_content_mask(Some(ContentMask { bounds: text_area }), |window| {
                for sub in 0..layout.rows() {
                    let y = y + LINE_HEIGHT * sub as f32;
                    if y + LINE_HEIGHT < g.bounds.top() || y > g.bounds.bottom() {
                        continue;
                    }
                    let span = Segment {
                        layout: &layout,
                        sub,
                        origin: point(text_left - g.cell * left, y),
                        cell: g.cell,
                    };
                    for word in words.iter().flat_map(|w| &w[side]) {
                        span.highlight(word.clone(), theme.word[side], false, window);
                    }
                    if active && selection.start.line <= line && line <= selection.end.line {
                        let from = (line == selection.start.line).then_some(selection.start.byte);
                        let to = (line == selection.end.line).then_some(selection.end.byte);
                        let range = from.unwrap_or(0)..to.unwrap_or(layout.text().len());
                        span.highlight(range, theme.selection, to.is_none(), window);
                    }
                    for s in layout.spans(sub, columns.clone()) {
                        let at = span.origin + point(g.cell * s.column as f32, px(0.));
                        painter.text(s.text, at, s.advance, theme.text, window, cx);
                    }
                    if let Some(marked) = &marked {
                        span.underline(marked.clone(), theme.text, window);
                    }
                }
            });
        }

        if focused && let Some(at) = self.point_of(self.caret) {
            let caret = Bounds::new(at - point(px(1.), px(0.)), size(px(2.), LINE_HEIGHT));
            window.with_content_mask(Some(ContentMask { bounds: text_area }), |window| {
                window.paint_quad(fill(caret, theme.accent))
            });
        }
    }

    /// The strip that stands for equal lines that are not shown.
    fn paint_fold(
        &self,
        side: usize,
        rows: Range<usize>,
        y: Pixels,
        painter: &Painter,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = self.theme;
        let g = &self.geometry;
        let area = Bounds::new(point(g.pane_left(side), y), size(g.pane, LINE_HEIGHT));
        window.paint_quad(fill(area, theme.chrome));
        // Copying or deleting a selection includes what is hidden in it.
        let selection = self.selection();
        let line = self.map.row(rows.start).lines[side];
        if side == self.active
            && line.is_some_and(|l| selection.start.line <= l && l < selection.end.line)
        {
            window.paint_quad(fill(area, theme.selection));
        }
        let unit = if rows.len() == 1 { "line" } else { "lines" };
        let label = format!("{} equal {unit}", group(rows.len()));
        let at = point(g.text_left(side), y);
        painter.text(label, at, None, theme.muted, window, cx);
    }

    fn paint_center(
        &mut self,
        rows: &[(usize, Row, Pixels, Pixels)],
        painter: &Painter,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = self.theme;
        let g = self.geometry.clone();
        let left = g.bounds.left() + g.pane;
        let strip = Bounds::new(
            point(left, g.bounds.top()),
            size(CENTER, g.bounds.size.height),
        );
        window.paint_quad(fill(strip, theme.chrome));
        for x in [strip.left(), strip.right() - px(1.)] {
            let line = Bounds::new(point(x, strip.top()), size(px(1.), strip.size.height));
            window.paint_quad(fill(line, theme.border));
        }
        if !self.comparing() || self.job.is_some() {
            return;
        }
        let current = self.current_hunk();
        let mut last = None;
        for (_, at, y, _) in rows {
            let Some(hunk) = at.hunk.filter(|h| Some(*h) != last) else {
                continue;
            };
            last = Some(hunk);
            // The buttons of a tall hunk stay at the top of the view.
            let y = (*y).max(g.bounds.top());
            for (from, label, x) in [
                (1, "←", strip.left() + px(3.)),
                (0, "→", strip.left() + CENTER / 2.),
            ] {
                let area = Bounds::new(point(x, y), size(CENTER / 2. - px(3.), LINE_HEIGHT));
                let hovered = self.hovered == Some((hunk, from));
                if hovered {
                    window.paint_quad(fill(area, theme.hover));
                }
                let color = if hovered {
                    theme.accent
                } else if current == Some(hunk) {
                    theme.text
                } else {
                    theme.muted
                };
                let at = point(area.center().x - g.cell / 2., y);
                painter.text(label.into(), at, None, color, window, cx);
                self.geometry.buttons.push((area, hunk, from));
            }
        }
    }

    fn paint_scrollbar(&mut self, window: &mut Window) {
        let theme = self.theme;
        let track = self.geometry.track();
        window.paint_quad(fill(track, theme.chrome));
        let border = Bounds::new(track.origin, size(px(1.), track.size.height));
        window.paint_quad(fill(border, theme.border));
        if self.comparing() {
            let height = f32::from(track.size.height) as usize;
            self.overview
                .update(self.map_version, height, &self.map, self.folds.as_ref());
            for (range, [a, b]) in &self.overview.marks {
                let color = match (a, b) {
                    (true, true) => theme.changed,
                    (true, false) => theme.mark[0],
                    _ => theme.mark[1],
                };
                let mark = Bounds::new(
                    track.origin + point(px(5.), px(range.start as f32)),
                    size(px(5.), px(range.len() as f32)),
                );
                window.paint_quad(fill(mark, color));
            }
        }
        if self.row_count() as f64 > self.geometry.visible_lines() {
            window.paint_quad(fill(self.thumb(), theme.thumb));
        }
    }
}

struct Painter {
    font: Font,
    cell: Pixels,
}

impl Painter {
    fn text(
        &self,
        text: String,
        origin: Point<Pixels>,
        advance: Option<usize>,
        color: Hsla,
        window: &mut Window,
        cx: &mut App,
    ) {
        if text.is_empty() {
            return;
        }
        let run = TextRun {
            len: text.len(),
            font: self.font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let width = advance.map(|cells| self.cell * cells as f32);
        let line = window
            .text_system()
            .shape_line(text.into(), FONT_SIZE, &[run], width);
        // A glyph that cannot be drawn leaves a gap; nothing else depends on it.
        let _ = line.paint(origin, LINE_HEIGHT, TextAlign::Left, None, window, cx);
    }
}

/// One wrapped row of a line on the screen.
struct Segment<'a> {
    layout: &'a LineLayout,
    sub: usize,
    origin: Point<Pixels>,
    cell: Pixels,
}

impl Segment<'_> {
    /// Horizontal extent of a byte range within this row.
    fn extent(&self, range: Range<usize>, open_end: bool) -> Option<(Pixels, Pixels)> {
        let row = self.layout.row_range(self.sub);
        let last = self.sub + 1 == self.layout.rows();
        let (from, to) = (range.start.max(row.start), range.end.min(row.end));
        let tail = open_end && last;
        if from > to || (from == to && !tail) {
            return None;
        }
        let x =
            |byte| self.cell * (self.layout.column(byte) - self.layout.column(row.start)) as f32;
        // Show that the line break is selected too.
        let extra = if tail { self.cell * 0.6 } else { px(0.) };
        Some((self.origin.x + x(from), self.origin.x + x(to) + extra))
    }

    fn highlight(&self, range: Range<usize>, color: Hsla, open_end: bool, window: &mut Window) {
        if let Some((from, to)) = self.extent(range, open_end) {
            let area = Bounds::from_corners(
                point(from, self.origin.y),
                point(to, self.origin.y + LINE_HEIGHT),
            );
            window.paint_quad(fill(area, color));
        }
    }

    fn underline(&self, range: Range<usize>, color: Hsla, window: &mut Window) {
        if let Some((from, to)) = self.extent(range, false) {
            let y = self.origin.y + LINE_HEIGHT - px(3.);
            let area = Bounds::from_corners(point(from, y), point(to, y + px(1.)));
            window.paint_quad(fill(area, color));
        }
    }
}

#[cfg(test)]
impl DiffView {
    pub(super) fn geometry_origin(&self) -> Point<Pixels> {
        self.geometry.bounds.origin
    }

    pub(super) fn geometry_bottom(&self) -> Pixels {
        self.geometry.bounds.bottom()
    }

    /// Centre of the button that copies a hunk to the other side.
    pub(super) fn geometry_button(&self, from: usize) -> Option<Point<Pixels>> {
        let button = self.geometry.buttons.iter().find(|b| b.2 == from)?;
        Some(button.0.center())
    }
}
