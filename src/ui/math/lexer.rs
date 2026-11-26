//! Tokenizer for the supported LaTeX subset.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Cmd(String),
    Char(char),
    LBrace,
    RBrace,
    Sup,
    Sub,
    Amp,
    RowBreak,
    Space,
    Eof,
}

pub struct Lexer {
    chars: Vec<char>,
    pos: usize,
}

impl Lexer {
    pub fn new(input: &str) -> Self {
        Self {
            chars: input.chars().collect(),
            pos: 0,
        }
    }

    pub fn tokenize(mut self) -> Vec<Token> {
        let mut tokens = Vec::new();
        while let Some(token) = self.next() {
            tokens.push(token);
        }
        tokens
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn next(&mut self) -> Option<Token> {
        while let Some(ch) = self.peek() {
            match ch {
                '%' => {
                    while let Some(c) = self.bump() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                ' ' | '\t' | '\n' | '\r' => {
                    self.bump();
                    return Some(Token::Space);
                }
                _ => break,
            }
        }
        let ch = self.bump()?;
        Some(match ch {
            '\\' => {
                if self.peek() == Some('\\') {
                    self.bump();
                    return Some(Token::RowBreak);
                }
                let mut name = String::new();
                match self.peek() {
                    Some(c) if c.is_ascii_alphabetic() => {
                        while let Some(c) = self.peek() {
                            if c.is_ascii_alphabetic() {
                                name.push(c);
                                self.bump();
                            } else {
                                break;
                            }
                        }
                        Token::Cmd(name)
                    }
                    Some(c) => {
                        self.bump();
                        Token::Char(match c {
                            '{' => '{',
                            '}' => '}',
                            '%' => '%',
                            '&' => '&',
                            '_' => '_',
                            '#' => '#',
                            '$' => '$',
                            ' ' | ',' | ';' | ':' | '!' => {
                                return Some(Token::Cmd(format!("space:{c}")));
                            }
                            other => other,
                        })
                    }
                    None => Token::Char('\\'),
                }
            }
            '{' => Token::LBrace,
            '}' => Token::RBrace,
            '^' => Token::Sup,
            '_' => Token::Sub,
            '&' => Token::Amp,
            '~' => Token::Space,
            other => Token::Char(other),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_commands_groups_and_scripts() {
        let tokens = Lexer::new(r"\frac{1}{x^2} \\ &").tokenize();
        assert_eq!(tokens[0], Token::Cmd("frac".to_string()));
        assert!(tokens.contains(&Token::LBrace));
        assert!(tokens.contains(&Token::Sup));
        assert!(tokens.contains(&Token::RowBreak));
        assert!(tokens.contains(&Token::Amp));
    }

    #[test]
    fn comments_are_skipped() {
        let tokens = Lexer::new("a % hidden\nb").tokenize();
        assert!(matches!(tokens[0], Token::Char('a')));
        assert!(tokens.contains(&Token::Char('b')));
        assert!(!tokens.iter().any(|t| matches!(t, Token::Char('h'))));
    }
}
