//! Math AST shared by the parser, layout engine, and renderer.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Var,
    Num,
    Op,
    Rel,
    Punct,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Env {
    Matrix,
    Pmatrix,
    Bmatrix,
    Vmatrix,
    Cases,
    Aligned,
    Array,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccentKind {
    Hat,
    Bar,
    Vec,
    Dot,
    Ddot,
    Tilde,
    Check,
    Breve,
    Acute,
    Grave,
    Overline,
    Underline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathStyle {
    Text,
    Roman,
    Bold,
    Italic,
    Script,
    Blackboard,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Row(Vec<Node>),
    Sym(char, Class),
    Text(String, Class),
    Frac(Box<Node>, Box<Node>),
    Root(Option<Box<Node>>, Box<Node>),
    Script {
        base: Box<Node>,
        sub: Option<Box<Node>>,
        sup: Option<Box<Node>>,
    },
    BigOp {
        ch: char,
        sub: Option<Box<Node>>,
        sup: Option<Box<Node>>,
        limits: bool,
    },
    Delim {
        open: char,
        close: char,
        body: Box<Node>,
    },
    Matrix {
        env: Env,
        rows: Vec<Vec<Node>>,
    },
    Accent {
        kind: AccentKind,
        body: Box<Node>,
    },
    Space(usize),
    Styled {
        kind: MathStyle,
        body: Box<Node>,
    },
}

impl Node {
    pub fn row(nodes: Vec<Node>) -> Node {
        if nodes.len() == 1 {
            nodes.into_iter().next().unwrap()
        } else {
            Node::Row(nodes)
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Node::Row(nodes) => nodes.iter().all(Node::is_empty),
            Node::Text(text, _) => text.is_empty(),
            _ => false,
        }
    }

    /// Compact single-line rendering used when a 2D grid does not fit.
    pub fn to_linear(&self) -> String {
        match self {
            Node::Row(nodes) => nodes.iter().map(Node::to_linear).collect(),
            Node::Sym(ch, _) => ch.to_string(),
            Node::Text(text, _) => text.clone(),
            Node::Frac(num, den) => {
                format!("{}/{}", paren(num), paren(den))
            }
            Node::Root(index, body) => match index {
                Some(index) => format!("root({})({})", index.to_linear(), body.to_linear()),
                None => format!("√({})", body.to_linear()),
            },
            Node::Script { base, sub, sup } => {
                let mut out = base.to_linear();
                if let Some(sub) = sub {
                    out.push_str(&format!("_({})", sub.to_linear()));
                }
                if let Some(sup) = sup {
                    out.push_str(&format!("^({})", sup.to_linear()));
                }
                out
            }
            Node::BigOp {
                ch,
                sub,
                sup,
                limits: _,
            } => {
                let name = match ch {
                    '∑' => "sum",
                    '∏' => "prod",
                    '∫' => "int",
                    '∬' => "iint",
                    '∭' => "iiint",
                    '∮' => "oint",
                    '⋃' => "union",
                    '⋂' => "inter",
                    other => return other.to_string(),
                };
                let mut out = name.to_string();
                if let Some(sub) = sub {
                    out.push_str(&format!("_({})", sub.to_linear()));
                }
                if let Some(sup) = sup {
                    out.push_str(&format!("^({})", sup.to_linear()));
                }
                out
            }
            Node::Delim { open, close, body } => {
                format!(
                    "{}{}{}",
                    delim_display(*open),
                    body.to_linear(),
                    delim_display(*close)
                )
            }
            Node::Matrix { env, rows } => {
                let rows: Vec<String> = rows
                    .iter()
                    .map(|cells| {
                        cells
                            .iter()
                            .map(Node::to_linear)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .collect();
                let body = rows.join("; ");
                match env {
                    Env::Pmatrix => format!("({body})"),
                    Env::Bmatrix => format!("[{body}]"),
                    Env::Vmatrix => format!("|{body}|"),
                    Env::Cases => format!("{{{body}}}"),
                    _ => format!("[{body}]"),
                }
            }
            Node::Accent { kind, body } => {
                let name = match kind {
                    AccentKind::Hat => "hat",
                    AccentKind::Bar | AccentKind::Overline => "bar",
                    AccentKind::Vec => "vec",
                    AccentKind::Dot => "dot",
                    AccentKind::Ddot => "ddot",
                    AccentKind::Tilde => "tilde",
                    AccentKind::Check => "check",
                    AccentKind::Breve => "breve",
                    AccentKind::Acute => "acute",
                    AccentKind::Grave => "grave",
                    AccentKind::Underline => "underline",
                };
                format!("{name}({})", body.to_linear())
            }
            Node::Space(n) => " ".repeat(*n),
            Node::Styled { body, .. } => body.to_linear(),
        }
    }
}

fn paren(node: &Node) -> String {
    let text = node.to_linear();
    let simple = matches!(node, Node::Sym(..) | Node::Text(..))
        || (matches!(node, Node::Row(nodes) if nodes.iter().all(|n| matches!(n, Node::Sym(..) | Node::Text(..)))));
    if simple { text } else { format!("({text})") }
}

pub fn delim_display(ch: char) -> String {
    match ch {
        ' ' | '.' => String::new(),
        '{' => "{".to_string(),
        '}' => "}".to_string(),
        '|' => "|".to_string(),
        '‖' => "‖".to_string(),
        other => other.to_string(),
    }
}
