/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::marker::PhantomData;

use super::TextWriter;
use super::ancestry_lines;
use super::split_glyph;
use crate::pipeline::types::CrossingPriority;
use crate::pipeline::types::DashStyle;
use crate::pipeline::types::GraphRowShape;
use crate::pipeline::types::LinkLine;
use crate::pipeline::types::NodeLine;
use crate::pipeline::types::PadLine;
use crate::pipeline::types::PrefixLine;
use crate::pipeline::types::PrefixLineKind;
use crate::pipeline::types::PrefixLinePart;
use crate::pipeline::types::PrefixLineRenderer;

pub mod glyph {
    //! Named indices into [`BoxDrawingGlyphSet::GLYPHS`](super::BoxDrawingGlyphSet::GLYPHS).

    /// Blank cell.
    pub const SPACE: usize = 0;
    /// Horizontal connector.
    pub const HORIZONTAL: usize = 1;
    /// Vertical line to a parent.
    pub const PARENT: usize = 2;
    /// Vertical line to an indirect ancestor in persistent dash mode.
    pub const ANCESTOR: usize = 3;
    /// Upward line turning left.
    pub const MERGE_LEFT: usize = 4;
    /// Upward line turning right.
    pub const MERGE_RIGHT: usize = 5;
    /// Upward line branching left and right.
    pub const MERGE_BOTH: usize = 6;
    /// Downward line turning left.
    pub const FORK_LEFT: usize = 7;
    /// Downward line turning right.
    pub const FORK_RIGHT: usize = 8;
    /// Downward line branching left and right.
    pub const FORK_BOTH: usize = 9;
    /// Vertical line with a branch to the left.
    pub const JOIN_LEFT: usize = 10;
    /// Vertical line with a branch to the right.
    pub const JOIN_RIGHT: usize = 11;
    /// Vertical line with branches to both sides.
    pub const JOIN_BOTH: usize = 12;
    /// End of a line whose parent or ancestor is not shown.
    pub const TERMINATION: usize = 13;
    /// Vertical line to an indirect ancestor in one-shot dash mode.
    pub const ANCESTOR_ONCE: usize = 14;
    /// Number of entries in a glyph table.
    pub const COUNT: usize = 15;
}

const SQUARE_GLYPHS: [&str; glyph::COUNT] = [
    "  ", "──", "│ ", "· ", "┘ ", "└─", "┴─", "┐ ", "┌─", "┬─", "┤ ", "├─", "┼─", "~ ", "┆ ",
];

const CURVED_GLYPHS: [&str; glyph::COUNT] = [
    "  ", "──", "│ ", "╷ ", "╯ ", "╰─", "┴─", "╮ ", "╭─", "┬─", "┤ ", "├─", "┼─", "~ ", "┆ ",
];

const DEC_GLYPHS: [&str; glyph::COUNT] = [
    "  ",
    "\x1B(0qq\x1B(B",
    "\x1B(0x \x1B(B",
    "\x1B(0~ \x1B(B",
    "\x1B(0j \x1B(B",
    "\x1B(0mq\x1B(B",
    "\x1B(0vq\x1B(B",
    "\x1B(0k \x1B(B",
    "\x1B(0lq\x1B(B",
    "\x1B(0wq\x1B(B",
    "\x1B(0u \x1B(B",
    "\x1B(0tq\x1B(B",
    "\x1B(0nq\x1B(B",
    "~ ",
    ": ",
];

/// Glyph table used by box-drawing prefix line renderers.
pub trait BoxDrawingGlyphSet {
    /// The glyph table for this box-drawing style, indexed by [`glyph`] constants.
    /// Each entry contains a column glyph followed by a space or horizontal
    /// glyph, optionally wrapped in DEC special graphics escape sequences.
    ///
    /// To override selected glyphs, copy a built-in table and replace entries
    /// by name rather than by numeric index:
    ///
    /// ```
    /// use renderdag::pipeline::row_shape_to_prefix_lines::box_drawing::BoxDrawingGlyphSet;
    /// use renderdag::pipeline::row_shape_to_prefix_lines::box_drawing::Curved;
    /// use renderdag::pipeline::row_shape_to_prefix_lines::box_drawing::glyph;
    ///
    /// struct Custom;
    /// impl BoxDrawingGlyphSet for Custom {
    ///     const GLYPHS: &'static [&'static str; glyph::COUNT] = &{
    ///         let mut glyphs = *Curved::GLYPHS;
    ///         glyphs[glyph::PARENT] = "┃ ";
    ///         glyphs
    ///     };
    /// }
    /// ```
    const GLYPHS: &'static [&'static str; glyph::COUNT];

    /// Override the glyph for a link-line cell before it is reduced to a box
    /// drawing slot. This lets callers use [Kitty's branch drawing glyphs] to
    /// distinguish shapes that ordinary box drawing renders the same way (see
    /// [jj #4904]).
    ///
    /// `column` indexes `row.link_line`; `cell` is its unmodified `LinkLine`.
    /// Return `None` to use the ordinary selection from `GLYPHS`. Otherwise,
    /// return a glyph that occupies one display column, without column padding,
    /// and the `LinkLine` segments actually drawn by that glyph. The renderer
    /// uses those segments to color the glyph and decide whether to fill the
    /// spacing to its right with a horizontal connector from `GLYPHS`.
    ///
    /// For example, when a cell contains `VERTICAL | HORIZONTAL` but the
    /// horizontal line wins, return `Some(("─", LinkLine::HORIZONTAL))`.
    /// This keeps the glyph from taking the ID of the undrawn vertical stroke.
    /// At a crossing the horizontal connector is kept even when the glyph
    /// draws only the vertical line. The hook must honor the row's crossing
    /// priority when selecting the glyph itself.
    ///
    /// [Kitty's branch drawing glyphs]: https://github.com/kovidgoyal/kitty/pull/7681
    /// [jj #4904]: https://github.com/jj-vcs/jj/issues/4904
    #[inline]
    fn link_glyph<N>(
        _row: &GraphRowShape<N>,
        _column: usize,
        _cell: LinkLine,
    ) -> Option<(&'static str, LinkLine)> {
        None
    }
}

/// Curved box-drawing glyphs.
pub enum Curved {}

/// Square box-drawing glyphs.
pub enum Square {}

/// DEC special graphics glyphs.
pub enum DecGraphics {}

impl BoxDrawingGlyphSet for Curved {
    const GLYPHS: &'static [&'static str; glyph::COUNT] = &CURVED_GLYPHS;
}

impl BoxDrawingGlyphSet for Square {
    const GLYPHS: &'static [&'static str; glyph::COUNT] = &SQUARE_GLYPHS;
}

impl BoxDrawingGlyphSet for DecGraphics {
    const GLYPHS: &'static [&'static str; glyph::COUNT] = &DEC_GLYPHS;
}

/// Converts abstract row shapes into box-drawing graph prefix lines.
pub struct BoxDrawingPrefixLineRenderer<G = Curved> {
    column_spacing: usize,
    spaced_glyphs: Option<Box<[String; glyph::COUNT]>>,
    _glyphs: PhantomData<G>,
}

impl<G> BoxDrawingPrefixLineRenderer<G>
where
    G: BoxDrawingGlyphSet,
{
    /// Create a renderer that uses the glyph set from `G`.
    pub fn new() -> Self {
        Self {
            column_spacing: 1,
            spaced_glyphs: None,
            _glyphs: PhantomData,
        }
    }

    fn set_column_spacing(&mut self, column_spacing: usize) {
        if self.column_spacing == column_spacing {
            return;
        }
        self.column_spacing = column_spacing;
        self.spaced_glyphs = (column_spacing != 1).then(|| {
            Box::new(G::GLYPHS.map(|glyph| {
                let (prefix, column, spacing, suffix) = split_glyph(glyph);
                let mut out = String::with_capacity(
                    prefix.len() + column.len() + spacing.len() * column_spacing + suffix.len(),
                );
                out.push_str(prefix);
                out.push_str(column);
                for _ in 0..column_spacing {
                    out.push_str(spacing);
                }
                out.push_str(suffix);
                out
            }))
        });
    }

    /// Use square box-drawing glyphs.
    pub fn with_square_glyphs(self) -> BoxDrawingPrefixLineRenderer<Square> {
        BoxDrawingPrefixLineRenderer::new()
    }

    /// Use DEC special graphics glyphs.
    pub fn with_dec_graphics_glyphs(self) -> BoxDrawingPrefixLineRenderer<DecGraphics> {
        BoxDrawingPrefixLineRenderer::new()
    }
}

impl<G: BoxDrawingGlyphSet, N> PrefixLineRenderer<N> for BoxDrawingPrefixLineRenderer<G> {
    /// Convert the next graph row shape into prefix lines.
    fn next_prefix_lines(&mut self, line: &GraphRowShape<N>) -> Vec<PrefixLine> {
        self.set_column_spacing(line.style.column_spacing);
        let spaced_glyphs = self
            .spaced_glyphs
            .as_deref()
            .map(|glyphs| glyphs.each_ref().map(String::as_str));
        let glyphs = spaced_glyphs.as_ref().unwrap_or(G::GLYPHS);
        let ancestor = match line.style.dash_style {
            DashStyle::Persistent => glyph::ANCESTOR,
            DashStyle::Once => glyph::ANCESTOR_ONCE,
        };
        let writer = TextWriter::new(line);
        let mut lines = Vec::new();

        lines.push(render_pad_line(
            &writer,
            glyphs,
            ancestor,
            line.pre_node_line(),
            PrefixLineKind::PreNode,
        ));

        // Render the nodeline
        let mut node_line = PrefixLine::new(PrefixLineKind::Node);
        for (i, entry) in line.node_line.iter().enumerate() {
            match entry {
                NodeLine::Node => {
                    node_line
                        .parts
                        .push((PrefixLinePart::NodeGlyph, Default::default()));
                    writer.write_plain(&" ".repeat(line.style.column_spacing), &mut node_line);
                }
                NodeLine::Parent => writer.push_column(&mut node_line, i, glyphs[glyph::PARENT]),
                NodeLine::Ancestor => writer.push_column(&mut node_line, i, glyphs[ancestor]),
                NodeLine::Blank => writer.push_column(&mut node_line, i, glyphs[glyph::SPACE]),
            }
        }
        lines.push(node_line);

        lines.push(render_pad_line(
            &writer,
            glyphs,
            ancestor,
            line.post_node_line(),
            PrefixLineKind::PostNode,
        ));

        // Render the link line
        #[allow(clippy::if_same_then_else)]
        if let Some(link_row) = line.link_line.as_ref() {
            let mut link_line = PrefixLine::new(PrefixLineKind::Link);
            for (i, cur) in link_row.iter().enumerate() {
                if let Some((glyph, segments)) = G::link_glyph(line, i, *cur) {
                    writer.write_junction(i, segments, glyph, &mut link_line);
                    let connector_segments = if cur.is_crossing() {
                        LinkLine::HORIZONTAL
                    } else {
                        segments & RIGHT_CONNECTOR
                    };
                    if connector_segments.is_empty() {
                        let (_, _, spacing, _) = split_glyph(glyphs[glyph::SPACE]);
                        writer.write_plain(spacing, &mut link_line);
                    } else {
                        write_horizontal_connector(
                            &writer,
                            i,
                            connector_segments,
                            glyphs[glyph::HORIZONTAL],
                            &mut link_line,
                        );
                    }
                    continue;
                }
                let prefer_vertical =
                    line.style.crossing_priority == CrossingPriority::Vertical && cur.is_crossing();
                let selected = if cur.intersects(LinkLine::HORIZONTAL) && !prefer_vertical {
                    if cur.intersects(LinkLine::CHILD) {
                        glyph::JOIN_BOTH
                    } else if cur.intersects(LinkLine::ANY_FORK)
                        && cur.intersects(LinkLine::ANY_MERGE)
                    {
                        glyph::JOIN_BOTH
                    } else if cur.intersects(LinkLine::ANY_FORK)
                        && cur.intersects(LinkLine::VERT_PARENT)
                        && !line.merge
                    {
                        glyph::JOIN_BOTH
                    } else if cur.intersects(LinkLine::ANY_FORK) {
                        glyph::FORK_BOTH
                    } else if cur.intersects(LinkLine::ANY_MERGE) {
                        glyph::MERGE_BOTH
                    } else {
                        glyph::HORIZONTAL
                    }
                } else if cur.intersects(LinkLine::VERT_PARENT) && !line.merge {
                    let left = cur.intersects(LinkLine::LEFT_MERGE | LinkLine::LEFT_FORK);
                    let right = cur.intersects(LinkLine::RIGHT_MERGE | LinkLine::RIGHT_FORK);
                    match (left, right) {
                        (true, true) => glyph::JOIN_BOTH,
                        (true, false) => glyph::JOIN_LEFT,
                        (false, true) => glyph::JOIN_RIGHT,
                        (false, false) => glyph::PARENT,
                    }
                } else if cur.intersects(LinkLine::VERT_PARENT | LinkLine::VERT_ANCESTOR)
                    && !cur.intersects(LinkLine::LEFT_FORK | LinkLine::RIGHT_FORK)
                {
                    let left = cur.intersects(LinkLine::LEFT_MERGE);
                    let right = cur.intersects(LinkLine::RIGHT_MERGE);
                    match (left, right) {
                        (true, true) => glyph::JOIN_BOTH,
                        (true, false) => glyph::JOIN_LEFT,
                        (false, true) => glyph::JOIN_RIGHT,
                        (false, false) => {
                            if cur.intersects(LinkLine::VERT_ANCESTOR) {
                                ancestor
                            } else {
                                glyph::PARENT
                            }
                        }
                    }
                } else if cur.intersects(LinkLine::LEFT_FORK)
                    && cur.intersects(LinkLine::LEFT_MERGE | LinkLine::CHILD)
                {
                    glyph::JOIN_LEFT
                } else if cur.intersects(LinkLine::RIGHT_FORK)
                    && cur.intersects(LinkLine::RIGHT_MERGE | LinkLine::CHILD)
                {
                    glyph::JOIN_RIGHT
                } else if cur.intersects(LinkLine::LEFT_MERGE)
                    && cur.intersects(LinkLine::RIGHT_MERGE)
                {
                    glyph::MERGE_BOTH
                } else if cur.intersects(LinkLine::LEFT_FORK)
                    && cur.intersects(LinkLine::RIGHT_FORK)
                {
                    glyph::FORK_BOTH
                } else if cur.intersects(LinkLine::LEFT_FORK) {
                    glyph::FORK_LEFT
                } else if cur.intersects(LinkLine::LEFT_MERGE) {
                    glyph::MERGE_LEFT
                } else if cur.intersects(LinkLine::RIGHT_FORK) {
                    glyph::FORK_RIGHT
                } else if cur.intersects(LinkLine::RIGHT_MERGE) {
                    glyph::MERGE_RIGHT
                } else {
                    glyph::SPACE
                };
                write_link_glyph(
                    &writer,
                    i,
                    selected,
                    glyphs,
                    prefer_vertical,
                    &mut link_line,
                );
            }
            lines.push(link_line);
        }

        // Render the term line
        if let Some(term_row) = line.term_line.as_ref() {
            let term_strs = [glyphs[glyph::PARENT], glyphs[glyph::TERMINATION]];
            for term_str in term_strs.iter() {
                let mut term_line = PrefixLine::new(PrefixLineKind::Term);
                for (i, term) in term_row.iter().enumerate() {
                    let text = if *term {
                        term_str
                    } else {
                        glyphs[pad_line_to_glyph(line.ancestry_line[i], ancestor)]
                    };
                    writer.write_column(i, PrefixLineKind::Term, text, &mut term_line);
                }
                lines.push(term_line);
            }
        }

        for (kind, columns) in ancestry_lines(line) {
            lines.push(render_pad_line(&writer, glyphs, ancestor, columns, kind));
        }

        lines
    }
}

impl<G> Default for BoxDrawingPrefixLineRenderer<G>
where
    G: BoxDrawingGlyphSet,
{
    fn default() -> Self {
        Self::new()
    }
}

const RIGHT_CONNECTOR: LinkLine = LinkLine::HORIZONTAL
    .union(LinkLine::RIGHT_FORK)
    .union(LinkLine::RIGHT_MERGE);

fn write_link_glyph(
    writer: &TextWriter<'_>,
    index: usize,
    selected: usize,
    glyphs: &[&str; glyph::COUNT],
    horizontal_connector: bool,
    out: &mut PrefixLine,
) {
    let text = glyphs[selected];
    if writer.is_plain() && !horizontal_connector {
        writer.write_plain(text, out);
        return;
    }
    let (prefix, column, connector, suffix) = split_glyph(text);
    let segments = match selected {
        glyph::HORIZONTAL => LinkLine::HORIZONTAL,
        glyph::PARENT | glyph::ANCESTOR | glyph::ANCESTOR_ONCE => LinkLine::VERTICAL,
        glyph::MERGE_LEFT => LinkLine::LEFT_MERGE,
        glyph::MERGE_RIGHT => LinkLine::RIGHT_MERGE,
        glyph::MERGE_BOTH => LinkLine::LEFT_MERGE | LinkLine::RIGHT_MERGE,
        glyph::FORK_LEFT => LinkLine::LEFT_FORK,
        glyph::FORK_RIGHT => LinkLine::RIGHT_FORK,
        glyph::FORK_BOTH => LinkLine::LEFT_FORK | LinkLine::RIGHT_FORK | LinkLine::HORIZONTAL,
        glyph::JOIN_LEFT => LinkLine::VERTICAL | LinkLine::LEFT_MERGE | LinkLine::LEFT_FORK,
        glyph::JOIN_RIGHT => LinkLine::VERTICAL | LinkLine::RIGHT_MERGE | LinkLine::RIGHT_FORK,
        glyph::JOIN_BOTH => LinkLine::VERTICAL | LinkLine::HORIZONTAL | LinkLine::ANY_FORK_OR_MERGE,
        _ => LinkLine::empty(),
    };
    writer.write_plain(prefix, out);
    writer.write_junction(index, segments, column, out);
    if horizontal_connector {
        writer.write_plain(suffix, out);
        write_horizontal_connector(
            writer,
            index,
            LinkLine::HORIZONTAL,
            glyphs[glyph::HORIZONTAL],
            out,
        );
        return;
    }
    if connector.trim_matches(' ').is_empty() {
        writer.write_plain(connector, out);
    } else {
        // The connector has its own line IDs, independent of the intersection glyph.
        writer.write_link(index, RIGHT_CONNECTOR, connector, out);
    }
    writer.write_plain(suffix, out);
}

#[inline]
fn write_horizontal_connector(
    writer: &TextWriter<'_>,
    index: usize,
    segments: LinkLine,
    horizontal_glyph: &str,
    out: &mut PrefixLine,
) {
    // The column and connector can use different character sets.
    let (prefix, _, connector, suffix) = split_glyph(horizontal_glyph);
    if !connector.is_empty() {
        writer.write_plain(prefix, out);
        writer.write_link(index, segments, connector, out);
        writer.write_plain(suffix, out);
    }
}

fn render_pad_line(
    writer: &TextWriter<'_>,
    glyphs: &[&str; glyph::COUNT],
    ancestor: usize,
    line: impl IntoIterator<Item = PadLine>,
    kind: PrefixLineKind,
) -> PrefixLine {
    let mut out = PrefixLine::new(kind);
    for (i, entry) in line.into_iter().enumerate() {
        writer.write_column(
            i,
            kind,
            glyphs[pad_line_to_glyph(entry, ancestor)],
            &mut out,
        );
    }
    out
}

fn pad_line_to_glyph(line: PadLine, ancestor: usize) -> usize {
    match line {
        PadLine::Parent => glyph::PARENT,
        PadLine::Ancestor => ancestor,
        PadLine::Blank => glyph::SPACE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Custom;

    impl BoxDrawingGlyphSet for Custom {
        const GLYPHS: &'static [&'static str; glyph::COUNT] = Curved::GLYPHS;

        fn link_glyph<N>(
            row: &GraphRowShape<N>,
            column: usize,
            cell: LinkLine,
        ) -> Option<(&'static str, LinkLine)> {
            if cell.intersects(LinkLine::RIGHT_MERGE) {
                Some(("m", cell))
            } else if cell.intersects(LinkLine::RIGHT_FORK) {
                Some(("f", cell))
            } else if row.style.crossing_priority == CrossingPriority::Vertical
                && cell.is_crossing()
            {
                assert_eq!(row.node_line[column], NodeLine::Parent);
                Some(("v", LinkLine::VERTICAL))
            } else {
                None
            }
        }
    }

    fn row() -> GraphRowShape<()> {
        GraphRowShape {
            node_line: vec![NodeLine::Parent; 5],
            link_line: Some(vec![
                LinkLine::VERT_PARENT | LinkLine::RIGHT_MERGE_PARENT,
                LinkLine::VERT_PARENT | LinkLine::RIGHT_FORK_PARENT,
                LinkLine::VERT_PARENT,
                LinkLine::VERT_PARENT | LinkLine::HORIZ_PARENT,
                LinkLine::HORIZ_PARENT,
            ]),
            ancestry_line: vec![PadLine::Parent; 5],
            ..Default::default()
        }
    }

    fn link<G: BoxDrawingGlyphSet>(row: &GraphRowShape<()>) -> PrefixLine {
        BoxDrawingPrefixLineRenderer::<G>::new()
            .next_prefix_lines(row)
            .into_iter()
            .find(|line| line.kind == PrefixLineKind::Link)
            .unwrap()
    }

    fn link_text<G: BoxDrawingGlyphSet>(row: &GraphRowShape<()>) -> String {
        let line = link::<G>(row);
        line.parts
            .iter()
            .map(|(part, _)| match part {
                PrefixLinePart::Text(text) => text.as_str(),
                PrefixLinePart::NodeGlyph => panic!("node glyph in link line"),
            })
            .collect()
    }

    #[test]
    fn custom_link_glyphs_distinguish_fork_and_merge_and_fall_back() {
        let mut row = row();
        assert_eq!(link_text::<Curved>(&row), "├─├─│ ────");
        assert_eq!(link_text::<Custom>(&row), "m─f─│ ────");

        row.style.crossing_priority = CrossingPriority::Vertical;
        row.style.column_spacing = 2;
        assert_eq!(link_text::<Custom>(&row), "m──f──│  v─────");
        row.style.column_spacing = 0;
        assert_eq!(link_text::<Custom>(&row), "mf│v─");
    }

    #[cfg(feature = "coloring")]
    #[test]
    fn custom_link_glyphs_preserve_junction_and_connector_ids() {
        use crate::pipeline::coloring::GraphRowLineIds;
        use crate::pipeline::coloring::LineIds;
        use crate::pipeline::coloring::LinkLineIds;

        let mut row = row();
        row.style.crossing_priority = CrossingPriority::Vertical;
        let mut cells = vec![LinkLineIds::default(); 5];
        cells[0].vertical.insert(1);
        cells[0].right_merge.insert(2);
        cells[1].vertical.insert(1);
        cells[1].right_fork.insert(3);
        cells[3].vertical.insert(4);
        cells[3].horizontal.insert(5);
        row.line_ids = Some(Box::new(GraphRowLineIds {
            before_link: vec![LineIds::empty(); 5],
            link_line: Some(cells),
            after_link: vec![LineIds::empty(); 5],
        }));

        let parts: Vec<_> = link::<Custom>(&row)
            .parts
            .into_iter()
            .filter_map(|(part, id)| match part {
                PrefixLinePart::Text(text) => id.map(|id| (text, id)),
                PrefixLinePart::NodeGlyph => panic!("node glyph in link line"),
            })
            .collect();
        assert_eq!(
            parts,
            [
                ("m".to_owned(), 1),
                ("─".to_owned(), 2),
                ("f".to_owned(), 1),
                ("─".to_owned(), 3),
                ("v".to_owned(), 4),
                ("─".to_owned(), 5),
            ]
        );
    }
}
