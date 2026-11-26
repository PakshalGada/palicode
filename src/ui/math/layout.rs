//! Baseline-aware 2D layout for math expressions.

use super::ast::{AccentKind, Class, Env, MathStyle, Node};
use super::symbols;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub text: String,
    pub class: Class,
}

impl Cell {
    fn new(text: impl Into<String>, class: Class) -> Self {
        Self {
            text: text.into(),
            class,
        }
    }

    fn blank() -> Self {
        Self::new(" ", Class::Text)
    }

    fn width(&self) -> usize {
        UnicodeWidthStr::width(self.text.as_str()).max(1)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Grid {
    pub rows: Vec<Vec<Cell>>,
    /// Number of rows above the baseline.
    pub baseline: usize,
}

impl Grid {
    pub fn empty() -> Self {
        Self {
            rows: vec![Vec::new()],
            baseline: 0,
        }
    }

    pub fn width(&self) -> usize {
        self.rows
            .iter()
            .map(|row| row.iter().map(Cell::width).sum::<usize>())
            .max()
            .unwrap_or(0)
    }

    pub fn height(&self) -> usize {
        self.rows.len().max(1)
    }

    fn normalize(&mut self) {
        let width = self.width();
        for row in &mut self.rows {
            let mut used: usize = row.iter().map(Cell::width).sum();
            while used < width {
                row.push(Cell::blank());
                used += 1;
            }
        }
        if self.rows.is_empty() {
            self.rows.push(Vec::new());
            self.baseline = 0;
        }
        self.baseline = self.baseline.min(self.rows.len().saturating_sub(1));
    }

    fn pad_top(&mut self, rows: usize) {
        if rows == 0 {
            return;
        }
        let width = self.width();
        let blank = vec![Cell::blank(); width];
        for _ in 0..rows {
            self.rows.insert(0, blank.clone());
        }
        self.baseline += rows;
    }

    fn pad_bottom(&mut self, rows: usize) {
        let width = self.width();
        let blank = vec![Cell::blank(); width];
        for _ in 0..rows {
            self.rows.push(blank.clone());
        }
    }

    fn centered(mut self, width: usize) -> Self {
        let current = self.width();
        if current >= width {
            return self;
        }
        let left = (width - current) / 2;
        let right = width - current - left;
        for row in &mut self.rows {
            let mut prefix = vec![Cell::blank(); left];
            prefix.append(row);
            prefix.extend(std::iter::repeat_n(Cell::blank(), right));
            *row = prefix;
        }
        self
    }

    fn with_text(text: impl Into<String>, class: Class) -> Self {
        let text = text.into();
        if text.is_empty() {
            return Self::empty();
        }
        Self {
            rows: vec![
                text.chars()
                    .map(|ch| Cell::new(ch.to_string(), class))
                    .collect(),
            ],
            baseline: 0,
        }
    }

    fn spaces(n: usize) -> Self {
        Self {
            rows: vec![vec![Cell::blank(); n]],
            baseline: 0,
        }
    }
}

pub fn layout(node: &Node, display: bool) -> Grid {
    match node {
        Node::Row(nodes) => {
            let mut result = Grid::empty();
            for node in nodes {
                let next = layout(node, display);
                result = hcat(result, next);
            }
            result
        }
        Node::Sym(ch, class) => Grid::with_text(ch.to_string(), *class),
        Node::Text(text, class) => {
            if text.is_empty() {
                Grid::empty()
            } else {
                Grid::with_text(text.clone(), *class)
            }
        }
        Node::Space(n) => Grid::spaces(*n),
        Node::Frac(num, den) => fraction(layout(num, display), layout(den, display)),
        Node::Root(index, body) => root(index.as_deref(), layout(body, display), display),
        Node::Script { base, sub, sup } => script(
            layout(base, display),
            sub.as_deref(),
            sup.as_deref(),
            display,
        ),
        Node::BigOp {
            ch,
            sub,
            sup,
            limits,
        } => {
            let base = Grid::with_text(ch.to_string(), Class::Op);
            if display || *limits {
                big_operator(base, sub.as_deref(), sup.as_deref(), display)
            } else {
                script(base, sub.as_deref(), sup.as_deref(), display)
            }
        }
        Node::Delim { open, close, body } => {
            let body = layout(body, display);
            delimited(*open, *close, body)
        }
        Node::Matrix { env, rows } => matrix(*env, rows, display),
        Node::Accent { kind, body } => accent(*kind, layout(body, display)),
        Node::Styled { kind, body } => {
            let mut grid = layout(body, display);
            if matches!(kind, MathStyle::Roman | MathStyle::Text) {
                for row in &mut grid.rows {
                    for cell in row {
                        if cell.class == Class::Var {
                            cell.class = Class::Text;
                        }
                    }
                }
            }
            grid
        }
    }
}

fn hcat(left: Grid, right: Grid) -> Grid {
    if left.rows.is_empty() || left.width() == 0 {
        return right;
    }
    if right.rows.is_empty() || right.width() == 0 {
        return left;
    }
    let baseline = left.baseline.max(right.baseline);
    let mut left = left;
    let mut right = right;
    left.pad_top(baseline - left.baseline);
    right.pad_top(baseline - right.baseline);
    let below = (left.height().saturating_sub(left.baseline))
        .max(right.height().saturating_sub(right.baseline));
    left.pad_bottom(below.saturating_sub(left.height().saturating_sub(left.baseline)));
    right.pad_bottom(below.saturating_sub(right.height().saturating_sub(right.baseline)));
    left.normalize();
    right.normalize();
    let rows = left
        .rows
        .into_iter()
        .zip(right.rows)
        .map(|(mut a, b)| {
            a.extend(b);
            a
        })
        .collect();
    Grid { rows, baseline }
}

fn fraction(num: Grid, den: Grid) -> Grid {
    let rule_width = num.width().max(den.width()) + 2;
    let num = num.centered(rule_width);
    let den = den.centered(rule_width);
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let num_height = num.rows.len();
    rows.extend(num.rows);
    rows.push(vec![Cell::new("─", Class::Op); rule_width]);
    rows.extend(den.rows);
    Grid {
        rows,
        baseline: num_height,
    }
}

fn root(index: Option<&Node>, body: Grid, _display: bool) -> Grid {
    if body.height() > 1 {
        // Tall radicands are not worth a broken radical: use the linear form.
        return Grid::with_text(format!("√({})", body_to_linear(&body)), Class::Text);
    }
    let mut line = vec![Cell::new("√", Class::Op)];
    if let Some(index) = index {
        line.push(Cell::new(index.to_linear(), Class::Text));
    }
    line.extend(body.rows.into_iter().next().unwrap_or_default());
    Grid {
        rows: vec![line],
        baseline: 0,
    }
}

fn script(base: Grid, sub: Option<&Node>, sup: Option<&Node>, _display: bool) -> Grid {
    // Prefer compact Unicode scripts for single-row bases.
    if base.height() == 1 && base.width() == 1 {
        let base_text = base.rows[0][0].text.clone();
        let base_class = base.rows[0][0].class;
        if let (Some(sub), Some(sup)) = (sub, sup) {
            if let (Some(sub), Some(sup)) = (simple_script(sub, false), simple_script(sup, true)) {
                return Grid::with_text(format!("{base_text}{sub}{sup}"), base_class);
            }
        } else if let Some(sub) = sub {
            if let Some(sub) = simple_script(sub, false) {
                return Grid::with_text(format!("{base_text}{sub}"), base_class);
            }
        } else if let Some(sup) = sup
            && let Some(sup) = simple_script(sup, true)
        {
            return Grid::with_text(format!("{base_text}{sup}"), base_class);
        }
    }

    let mut right_width = 0usize;
    let sup_grid = sup.map(|node| layout(node, false));
    let sub_grid = sub.map(|node| layout(node, false));
    if let Some(grid) = &sup_grid {
        right_width = right_width.max(grid.width());
    }
    if let Some(grid) = &sub_grid {
        right_width = right_width.max(grid.width());
    }
    let base_width = base.width();
    let sup_height = sup_grid.as_ref().map(Grid::height).unwrap_or(0);
    let sub_height = sub_grid.as_ref().map(Grid::height).unwrap_or(0);
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    if let Some(grid) = sup_grid {
        let grid = grid.centered(right_width);
        for row in grid.rows {
            let mut line = vec![Cell::blank(); base_width];
            line.extend(row);
            rows.push(line);
        }
    }
    let base_height = base.height();
    for row in base.rows {
        let mut line = row;
        line.extend(std::iter::repeat_n(Cell::blank(), right_width));
        rows.push(line);
    }
    if let Some(grid) = sub_grid {
        let grid = grid.centered(right_width);
        for row in grid.rows {
            let mut line = vec![Cell::blank(); base_width];
            line.extend(row);
            rows.push(line);
        }
    }
    let _ = (sup_height, sub_height, base_height);
    Grid {
        rows,
        baseline: sup_height + base.baseline,
    }
}

fn simple_script(node: &Node, sup: bool) -> Option<String> {
    let text = match node {
        Node::Sym(ch, _) => ch.to_string(),
        Node::Text(text, _) => text.clone(),
        Node::Row(nodes) => {
            let mut out = String::new();
            for node in nodes {
                match node {
                    Node::Sym(ch, _) => out.push(*ch),
                    Node::Text(text, _) => out.push_str(text),
                    Node::Space(_) => {}
                    _ => return None,
                }
            }
            out
        }
        _ => return None,
    };
    if sup {
        symbols::superscript_str(&text)
    } else {
        symbols::subscript_str(&text)
    }
}

fn big_operator(base: Grid, sub: Option<&Node>, sup: Option<&Node>, display: bool) -> Grid {
    if !display {
        return script(base, sub, sup, display);
    }
    let base_width = base.width();
    let base_baseline = base.baseline;
    let sup_grid = sup.map(|node| layout(node, false));
    let sub_grid = sub.map(|node| layout(node, false));
    let width = base_width
        .max(sup_grid.as_ref().map(Grid::width).unwrap_or(0))
        .max(sub_grid.as_ref().map(Grid::width).unwrap_or(0));
    let sup_height = sup_grid.as_ref().map(Grid::height).unwrap_or(0);
    let mut rows = Vec::new();
    if let Some(grid) = sup_grid {
        rows.extend(grid.centered(width).rows);
    }
    rows.extend(base.centered(width).rows);
    if let Some(grid) = sub_grid {
        rows.extend(grid.centered(width).rows);
    }
    Grid {
        rows,
        baseline: sup_height + base_baseline,
    }
}

fn delimited(open: char, close: char, body: Grid) -> Grid {
    let height = body.height();
    let open = delimiter_column(open, height, true);
    let close = delimiter_column(close, height, false);
    let mut rows = Vec::new();
    for (index, row) in body.rows.into_iter().enumerate() {
        let mut line = vec![
            open.get(index)
                .cloned()
                .unwrap_or_else(|| Cell::new(" ", Class::Op)),
        ];
        line.extend(row);
        line.push(
            close
                .get(index)
                .cloned()
                .unwrap_or_else(|| Cell::new(" ", Class::Op)),
        );
        rows.push(line);
    }
    Grid {
        rows,
        baseline: body.baseline,
    }
}

fn delimiter_column(ch: char, height: usize, open: bool) -> Vec<Cell> {
    if height <= 1 || ch == ' ' {
        return vec![Cell::new(ch.to_string(), Class::Op)];
    }
    let (top, mid, bottom) = match ch {
        '(' => ('⎛', '⎜', '⎝'),
        ')' => ('⎞', '⎟', '⎠'),
        '[' => ('⎡', '⎢', '⎣'),
        ']' => ('⎤', '⎥', '⎦'),
        '{' => ('⎧', '⎪', '⎩'),
        '}' => ('⎫', '⎪', '⎭'),
        '|' => ('│', '│', '│'),
        '‖' => ('║', '║', '║'),
        '⟨' => ('⎛', '⎜', '⎝'),
        '⟩' => ('⎞', '⎟', '⎠'),
        _ => {
            let repeated = ch.to_string();
            return vec![Cell::new(repeated, Class::Op); height];
        }
    };
    let _ = open;
    let mut column = Vec::with_capacity(height);
    column.push(Cell::new(top.to_string(), Class::Op));
    for _ in 0..height.saturating_sub(2) {
        column.push(Cell::new(mid.to_string(), Class::Op));
    }
    column.push(Cell::new(bottom.to_string(), Class::Op));
    column
}

fn matrix(env: Env, rows: &[Vec<Node>], _display: bool) -> Grid {
    let mut grids: Vec<Vec<Grid>> = rows
        .iter()
        .map(|cells| cells.iter().map(|node| layout(node, false)).collect())
        .collect();
    if grids.is_empty() {
        return Grid::empty();
    }
    if env == Env::Cases {
        // Cases force one column per row.
        for (index, row) in grids.iter_mut().enumerate() {
            if row.is_empty() {
                row.push(Grid::with_text(
                    rows[index].first().map(Node::to_linear).unwrap_or_default(),
                    Class::Text,
                ));
            }
        }
    }
    let columns = if env == Env::Aligned {
        grids.iter().map(Vec::len).max().unwrap_or(1).min(2)
    } else {
        grids.iter().map(Vec::len).max().unwrap_or(1)
    };
    let mut widths = vec![0usize; columns];
    for row in &grids {
        for (index, cell) in row.iter().enumerate().take(columns) {
            widths[index] = widths[index].max(cell.width());
        }
    }
    let gap = 2usize;
    let mut body_rows: Vec<Vec<Cell>> = Vec::new();
    for row in &mut grids {
        row.resize_with(columns, Grid::empty);
        let row_height = row.iter().map(Grid::height).max().unwrap_or(1);
        let row_baseline = row.iter().map(|cell| cell.baseline).max().unwrap_or(0);
        for line_index in 0..row_height {
            let mut line: Vec<Cell> = Vec::new();
            for (column, cell) in row.iter().enumerate() {
                if column > 0 {
                    line.extend(std::iter::repeat_n(Cell::blank(), gap));
                }
                let cell_width = widths[column];
                let pad_top = row_baseline.saturating_sub(cell.baseline);
                let cell_row = line_index
                    .checked_sub(pad_top)
                    .and_then(|index| cell.rows.get(index));
                let mut used = 0usize;
                let right_align = env == Env::Aligned && column == 0;
                let cell_width_actual = cell.width();
                let left_pad = if right_align {
                    cell_width.saturating_sub(cell_width_actual)
                } else {
                    cell_width.saturating_sub(cell_width_actual) / 2
                };
                line.extend(std::iter::repeat_n(Cell::blank(), left_pad));
                used += left_pad;
                if let Some(cell_row) = cell_row {
                    for cell in cell_row {
                        used += cell.width();
                        line.push(cell.clone());
                    }
                }
                while used < cell_width {
                    line.push(Cell::blank());
                    used += 1;
                }
            }
            body_rows.push(line);
        }
    }
    let baseline = body_rows.len() / 2;
    let body = Grid {
        rows: body_rows,
        baseline,
    };
    match env {
        Env::Pmatrix => delimited('(', ')', body),
        Env::Bmatrix => delimited('[', ']', body),
        Env::Vmatrix => delimited('|', '|', body),
        Env::Cases => delimited('{', ' ', body),
        _ => body,
    }
}

fn accent(kind: AccentKind, body: Grid) -> Grid {
    if body.height() == 0 {
        return body;
    }
    let width = body.width();
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    match kind {
        AccentKind::Underline => {
            let mut grid = body;
            grid.rows
                .push(vec![Cell::new("─", Class::Op); width.max(1)]);
            return grid;
        }
        AccentKind::Overline => {
            rows.push(vec![Cell::new("─", Class::Op); width.max(1)]);
        }
        _ => {
            let glyph = symbols::accent_glyph(kind);
            let mut row = vec![Cell::blank(); width.max(1)];
            if width > 0 {
                row[width / 2] = Cell::new(glyph.to_string(), Class::Op);
            }
            rows.push(row);
        }
    }
    let baseline = body.baseline + rows.len();
    rows.extend(body.rows);
    Grid { rows, baseline }
}

fn body_to_linear(grid: &Grid) -> String {
    grid.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::math::parser;

    fn render(tex: &str, display: bool) -> Vec<String> {
        let node = parser::parse(tex);
        let grid = layout(&node, display);
        grid.rows
            .into_iter()
            .map(|row| row.into_iter().map(|cell| cell.text).collect::<String>())
            .collect()
    }

    #[test]
    fn fraction_is_stacked_on_an_axis() {
        let rows = render(r"\frac{1+x}{y^2}", true);
        assert_eq!(rows.len(), 3);
        assert!(rows[1].contains('─'));
        assert!(rows[2].contains('y'));
    }

    #[test]
    fn matrices_have_expected_shape() {
        let rows = render(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}", true);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with('⎛') || rows[0].starts_with('('));
        assert!(rows[0].ends_with('⎞') || rows[0].ends_with(')'));
    }

    #[test]
    fn inline_scripts_precompose_when_possible() {
        let rows = render("x^2", false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], "x²");
    }

    #[test]
    fn wide_grids_do_not_panic() {
        let _ = render(r"\frac{\frac{a}{b}}{\sqrt{c+d}}", true);
    }
}
