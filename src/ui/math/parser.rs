//! Recursive-descent parser for the supported LaTeX subset.

use super::ast::{Class, Env, MathStyle, Node};
use super::lexer::{Lexer, Token};
use super::symbols;

pub fn parse(input: &str) -> Node {
    let mut parser = Parser {
        tokens: Lexer::new(input).tokenize(),
        pos: 0,
    };
    let node = parser.parse_row(Stop::Eof);
    if node.is_empty() {
        Node::Text(input.to_string(), Class::Text)
    } else {
        node
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Eof,
    RBrace,
    Amp,
    Right,
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn bump(&mut self) -> Token {
        let token = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        token
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Token::Space) {
            self.pos += 1;
        }
    }

    fn at_stop(&self, stop: Stop) -> bool {
        match stop {
            Stop::Eof => matches!(self.peek(), Token::Eof),
            Stop::RBrace => matches!(self.peek(), Token::RBrace),
            Stop::Amp => matches!(self.peek(), Token::Amp),
            Stop::Right => matches!(self.peek(), Token::Cmd(name) if name == "right"),
        }
    }

    fn parse_row(&mut self, stop: Stop) -> Node {
        let mut nodes = Vec::new();
        loop {
            self.skip_space();
            if self.at_stop(stop) || matches!(self.peek(), Token::Eof) || self.at_other_stop() {
                break;
            }
            let before = self.pos;
            if let Some(node) = self.parse_node() {
                nodes.push(node);
            }
            if self.pos == before {
                // Defensive: never spin on an unexpected token.
                self.pos += 1;
            }
        }
        Node::row(space_operators(nodes))
    }

    fn at_other_stop(&self) -> bool {
        matches!(
            self.peek(),
            Token::RBrace | Token::RowBreak | Token::Amp | Token::Eof
        ) || matches!(self.peek(), Token::Cmd(name) if name == "end" || name == "right")
    }

    fn parse_node(&mut self) -> Option<Node> {
        self.skip_space();
        let token = self.bump();
        let atom = match token {
            Token::Char(ch) => Node::Sym(ch, classify(ch)),
            Token::LBrace => {
                let node = self.parse_row(Stop::RBrace);
                if matches!(self.peek(), Token::RBrace) {
                    self.bump();
                }
                node
            }
            Token::RBrace | Token::Eof => return None,
            Token::Sup | Token::Sub | Token::Amp | Token::RowBreak => return None,
            Token::Space => Node::Space(1),
            Token::Cmd(name) => self.parse_command(&name)?,
        };
        Some(self.parse_scripts(atom))
    }

    fn parse_scripts(&mut self, base: Node) -> Node {
        let mut sub: Option<Box<Node>> = None;
        let mut sup: Option<Box<Node>> = None;
        loop {
            self.skip_space();
            match self.peek() {
                Token::Sup => {
                    self.bump();
                    sup = Some(Box::new(self.parse_script_arg()));
                }
                Token::Sub => {
                    self.bump();
                    sub = Some(Box::new(self.parse_script_arg()));
                }
                Token::Cmd(name) if name == "limits" || name == "nolimits" => {
                    self.bump();
                }
                _ => break,
            }
        }
        if sub.is_none() && sup.is_none() {
            return base;
        }
        if let Node::BigOp { ch, limits, .. } = base {
            Node::BigOp {
                ch,
                sub,
                sup,
                limits,
            }
        } else {
            Node::Script {
                base: Box::new(base),
                sub,
                sup,
            }
        }
    }

    fn parse_script_arg(&mut self) -> Node {
        self.skip_space();
        if matches!(self.peek(), Token::LBrace) {
            self.bump();
            let node = self.parse_row(Stop::RBrace);
            if matches!(self.peek(), Token::RBrace) {
                self.bump();
            }
            node
        } else {
            self.parse_node().unwrap_or(Node::Space(0))
        }
    }

    fn parse_group(&mut self) -> Node {
        self.skip_space();
        if matches!(self.peek(), Token::LBrace) {
            self.bump();
            let node = self.parse_row(Stop::RBrace);
            if matches!(self.peek(), Token::RBrace) {
                self.bump();
            }
            node
        } else {
            self.parse_node().unwrap_or(Node::Space(0))
        }
    }

    fn parse_raw_group(&mut self) -> String {
        self.skip_space();
        if !matches!(self.peek(), Token::LBrace) {
            return String::new();
        }
        self.bump();
        let mut depth = 1usize;
        let mut out = String::new();
        loop {
            match self.bump() {
                Token::Eof => break,
                Token::LBrace => {
                    depth += 1;
                    out.push('{');
                }
                Token::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push('}');
                }
                Token::Char(ch) => out.push(ch),
                Token::Cmd(name) => {
                    out.push('\\');
                    out.push_str(&name);
                }
                Token::Space => out.push(' '),
                Token::Sup => out.push('^'),
                Token::Sub => out.push('_'),
                Token::Amp => out.push('&'),
                Token::RowBreak => out.push_str("\\\\"),
            }
        }
        out.trim().to_string()
    }

    fn parse_command(&mut self, name: &str) -> Option<Node> {
        match name {
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let num = self.parse_group();
                let den = self.parse_group();
                Some(Node::Frac(Box::new(num), Box::new(den)))
            }
            "binom" | "dbinom" | "tbinom" => {
                let num = self.parse_group();
                let den = self.parse_group();
                Some(Node::Delim {
                    open: '(',
                    close: ')',
                    body: Box::new(Node::Frac(Box::new(num), Box::new(den))),
                })
            }
            "sqrt" => {
                self.skip_space();
                let index = if matches!(self.peek(), Token::Char('[')) {
                    self.bump();
                    let node = self.parse_row_until_char(']');
                    Some(Box::new(node))
                } else {
                    None
                };
                let body = self.parse_group();
                Some(Node::Root(index, Box::new(body)))
            }
            "text" | "textrm" | "textnormal" | "mbox" => {
                Some(Node::Text(self.parse_raw_group(), Class::Text))
            }
            "operatorname" => Some(Node::Text(self.parse_raw_group(), Class::Text)),
            "mathrm" => Some(Node::Styled {
                kind: MathStyle::Roman,
                body: Box::new(self.parse_group()),
            }),
            "mathbf" => Some(Node::Styled {
                kind: MathStyle::Bold,
                body: Box::new(self.parse_group()),
            }),
            "mathit" => Some(Node::Styled {
                kind: MathStyle::Italic,
                body: Box::new(self.parse_group()),
            }),
            "mathbb" => Some(self.parse_script_letters(true)),
            "mathcal" => Some(self.parse_script_letters(false)),
            "left" => self.parse_left(),
            "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr" => {
                let ch = self.parse_delimiter().unwrap_or('(');
                Some(Node::Sym(ch, Class::Op))
            }
            "begin" => self.parse_environment(),
            "end" => {
                let _ = self.parse_raw_group();
                None
            }
            "right" => {
                let _ = self.parse_delimiter();
                None
            }
            _ => {
                if let Some(kind) = symbols::accent_kind(name) {
                    let body = self.parse_group();
                    return Some(Node::Accent {
                        kind,
                        body: Box::new(body),
                    });
                }
                if let Some(width) = symbols::spacing(name) {
                    return Some(Node::Space(width));
                }
                if let Some(operator) = symbols::operator_name(name) {
                    return Some(Node::Text(operator.to_string(), Class::Text));
                }
                if let Some(sym) = symbols::lookup(name) {
                    if matches!(
                        name,
                        "sum"
                            | "prod"
                            | "coprod"
                            | "int"
                            | "iint"
                            | "iiint"
                            | "oint"
                            | "bigcup"
                            | "bigcap"
                            | "bigoplus"
                            | "bigotimes"
                    ) {
                        return Some(Node::BigOp {
                            ch: sym.ch,
                            sub: None,
                            sup: None,
                            limits: false,
                        });
                    }
                    return Some(Node::Sym(sym.ch, sym.class));
                }
                Some(Node::Text(format!("\\{name}"), Class::Text))
            }
        }
    }

    fn parse_script_letters(&mut self, blackboard: bool) -> Node {
        let raw = self.parse_raw_group();
        let mapped: String = raw
            .chars()
            .map(|ch| {
                let name = ch.to_string();
                if blackboard {
                    symbols::blackboard(&name).unwrap_or(ch)
                } else {
                    symbols::script_letter(&name).unwrap_or(ch)
                }
            })
            .collect();
        Node::Text(mapped, Class::Text)
    }

    fn parse_row_until_char(&mut self, end: char) -> Node {
        let mut nodes = Vec::new();
        loop {
            if matches!(self.peek(), Token::Eof) {
                break;
            }
            if matches!(self.peek(), Token::Char(ch) if *ch == end) {
                self.bump();
                break;
            }
            let before = self.pos;
            if let Some(node) = self.parse_node() {
                nodes.push(node);
            }
            if self.pos == before {
                self.pos += 1;
            }
        }
        Node::row(nodes)
    }

    fn parse_delimiter(&mut self) -> Option<char> {
        self.skip_space();
        match self.bump() {
            Token::Char(ch) => Some(ch),
            Token::Cmd(name) => symbols::delimiter_char(&name),
            _ => None,
        }
    }

    fn parse_left(&mut self) -> Option<Node> {
        let open = self.parse_delimiter().unwrap_or('(');
        let body = self.parse_row(Stop::Right);
        let close = if matches!(self.peek(), Token::Cmd(name) if name == "right") {
            self.bump();
            self.parse_delimiter().unwrap_or(')')
        } else {
            ')'
        };
        Some(Node::Delim {
            open,
            close,
            body: Box::new(body),
        })
    }

    fn parse_environment(&mut self) -> Option<Node> {
        let name = self.parse_raw_group();
        let env = match name.as_str() {
            "matrix" | "smallmatrix" => Env::Matrix,
            "pmatrix" => Env::Pmatrix,
            "bmatrix" => Env::Bmatrix,
            "vmatrix" | "Vmatrix" => Env::Vmatrix,
            "cases" | "dcases" => Env::Cases,
            "aligned" | "align" | "align*" | "split" | "gathered" => Env::Aligned,
            "array" => Env::Array,
            _ => Env::Matrix,
        };
        if env == Env::Array {
            // Optional column specification, e.g. {cc}.
            self.skip_space();
            if matches!(self.peek(), Token::LBrace) {
                let _ = self.parse_raw_group();
            }
        }
        let mut rows: Vec<Vec<Node>> = Vec::new();
        let mut cells: Vec<Node> = Vec::new();
        loop {
            self.skip_space();
            if matches!(self.peek(), Token::Eof) {
                break;
            }
            if matches!(self.peek(), Token::Cmd(name) if name == "end") {
                self.bump();
                let _ = self.parse_raw_group();
                break;
            }
            let cell = self.parse_row(Stop::Amp);
            cells.push(cell);
            self.skip_space();
            match self.peek() {
                Token::Amp => {
                    self.bump();
                }
                Token::RowBreak => {
                    self.bump();
                    self.skip_row_options();
                    rows.push(std::mem::take(&mut cells));
                }
                _ => {
                    rows.push(std::mem::take(&mut cells));
                    break;
                }
            }
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
        if rows.is_empty() {
            return None;
        }
        Some(Node::Matrix { env, rows })
    }

    fn skip_row_options(&mut self) {
        self.skip_space();
        if matches!(self.peek(), Token::Char('[')) {
            self.bump();
            while !matches!(self.peek(), Token::Eof | Token::Char(']')) {
                self.bump();
            }
            self.bump();
        }
    }
}

fn space_operators(nodes: Vec<Node>) -> Vec<Node> {
    let mut out: Vec<Node> = Vec::new();
    for node in nodes {
        let class = leaf_class(&node);
        let binary = match class {
            Some(Class::Rel) => true,
            Some(Class::Op) => has_left_value(&out),
            _ => false,
        };
        if binary && !out.is_empty() && !matches!(out.last(), Some(Node::Space(_))) {
            out.push(Node::Space(1));
        }
        out.push(node);
        if binary {
            out.push(Node::Space(1));
        }
    }
    out
}

fn leaf_class(node: &Node) -> Option<Class> {
    match node {
        Node::Sym(_, class) | Node::Text(_, class) => Some(*class),
        Node::Row(nodes) => nodes.iter().find_map(leaf_class),
        Node::Styled { body, .. } => leaf_class(body),
        Node::Delim { body, .. } => leaf_class(body),
        _ => None,
    }
}

fn has_left_value(nodes: &[Node]) -> bool {
    for node in nodes.iter().rev() {
        if matches!(node, Node::Space(_)) {
            continue;
        }
        return !matches!(
            leaf_class(node),
            Some(Class::Op | Class::Rel | Class::Punct)
        );
    }
    false
}

fn classify(ch: char) -> Class {
    if ch.is_ascii_digit() || ch == '.' {
        return Class::Num;
    }
    if ch.is_alphabetic() {
        return Class::Var;
    }
    match ch {
        '+' | '-' | '−' | '±' | '∓' | '×' | '÷' | '⋅' | '*' | '/' | '·' | '⊕' | '⊗' => {
            Class::Op
        }
        '=' | '<' | '>' | '≤' | '≥' | '≠' | '≈' | '≡' | '→' | '←' | '⇒' | '⇔' => {
            Class::Rel
        }
        ',' | ';' | ':' | '!' => Class::Punct,
        _ => Class::Text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fraction_and_scripts() {
        let node = parse(r"\frac{1+x}{y^2}");
        assert!(matches!(node, Node::Frac(..)));
        let linear = node.to_linear();
        assert!(linear.contains('/'));
    }

    #[test]
    fn parses_matrix_rows_and_cells() {
        let node = parse(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}");
        match node {
            Node::Matrix { env, rows } => {
                assert_eq!(env, Env::Pmatrix);
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].len(), 2);
            }
            other => panic!("expected matrix, got {other:?}"),
        }
    }

    #[test]
    fn unknown_commands_degrade() {
        let node = parse(r"\notacommand{x}");
        assert!(node.to_linear().contains("\\notacommand"));
    }

    #[test]
    fn parses_left_right_and_text() {
        let node = parse(r"\left( \frac{a}{b} \right)");
        assert!(matches!(
            node,
            Node::Delim {
                open: '(',
                close: ')',
                ..
            }
        ));
        let node = parse(r"\text{hello world}");
        assert_eq!(node.to_linear(), "hello world");
    }
}
