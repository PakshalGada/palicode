//! Command → Unicode symbol tables and small classification helpers.

use super::ast::Class;

#[derive(Debug, Clone, Copy)]
pub struct Sym {
    pub ch: char,
    pub class: Class,
}

const fn sym(ch: char, class: Class) -> Sym {
    Sym { ch, class }
}

fn op(ch: char) -> Sym {
    sym(ch, Class::Op)
}

fn rel(ch: char) -> Sym {
    sym(ch, Class::Rel)
}

/// Resolve a command name to a single glyph, if it has one.
pub fn lookup(name: &str) -> Option<Sym> {
    Some(match name {
        // Greek, lowercase.
        "alpha" => sym('α', Class::Var),
        "beta" => sym('β', Class::Var),
        "gamma" => sym('γ', Class::Var),
        "delta" => sym('δ', Class::Var),
        "epsilon" => sym('ε', Class::Var),
        "varepsilon" => sym('ε', Class::Var),
        "zeta" => sym('ζ', Class::Var),
        "eta" => sym('η', Class::Var),
        "theta" => sym('θ', Class::Var),
        "vartheta" => sym('ϑ', Class::Var),
        "iota" => sym('ι', Class::Var),
        "kappa" => sym('κ', Class::Var),
        "lambda" => sym('λ', Class::Var),
        "mu" => sym('μ', Class::Var),
        "nu" => sym('ν', Class::Var),
        "xi" => sym('ξ', Class::Var),
        "pi" => sym('π', Class::Var),
        "varpi" => sym('ϖ', Class::Var),
        "rho" => sym('ρ', Class::Var),
        "varrho" => sym('ϱ', Class::Var),
        "sigma" => sym('σ', Class::Var),
        "varsigma" => sym('ς', Class::Var),
        "tau" => sym('τ', Class::Var),
        "upsilon" => sym('υ', Class::Var),
        "phi" => sym('φ', Class::Var),
        "varphi" => sym('ϕ', Class::Var),
        "chi" => sym('χ', Class::Var),
        "psi" => sym('ψ', Class::Var),
        "omega" => sym('ω', Class::Var),
        // Greek, uppercase.
        "Gamma" => sym('Γ', Class::Var),
        "Delta" => sym('Δ', Class::Var),
        "Theta" => sym('Θ', Class::Var),
        "Lambda" => sym('Λ', Class::Var),
        "Xi" => sym('Ξ', Class::Var),
        "Pi" => sym('Π', Class::Var),
        "Sigma" => sym('Σ', Class::Var),
        "Upsilon" => sym('Υ', Class::Var),
        "Phi" => sym('Φ', Class::Var),
        "Psi" => sym('Ψ', Class::Var),
        "Omega" => sym('Ω', Class::Var),
        // Operators.
        "pm" => op('±'),
        "mp" => op('∓'),
        "times" => op('×'),
        "div" => op('÷'),
        "cdot" => op('⋅'),
        "ast" => op('∗'),
        "star" => op('⋆'),
        "circ" => op('∘'),
        "bullet" => op('•'),
        "oplus" => op('⊕'),
        "ominus" => op('⊖'),
        "otimes" => op('⊗'),
        "oslash" => op('⊘'),
        "odot" => op('⊙'),
        "cup" => op('∪'),
        "cap" => op('∩'),
        "setminus" => op('∖'),
        "wedge" | "land" => op('∧'),
        "vee" | "lor" => op('∨'),
        "neg" | "lnot" => op('¬'),
        "dagger" => op('†'),
        "ddagger" => op('‡'),
        // Relations.
        "leq" | "le" => rel('≤'),
        "geq" | "ge" => rel('≥'),
        "neq" | "ne" => rel('≠'),
        "approx" => rel('≈'),
        "equiv" => rel('≡'),
        "sim" => rel('∼'),
        "simeq" => rel('≃'),
        "propto" => rel('∝'),
        "ll" => rel('≪'),
        "gg" => rel('≫'),
        "in" => rel('∈'),
        "notin" => rel('∉'),
        "ni" => rel('∋'),
        "subset" => rel('⊂'),
        "subseteq" => rel('⊆'),
        "supset" => rel('⊃'),
        "supseteq" => rel('⊇'),
        "perp" => rel('⊥'),
        "parallel" => rel('∥'),
        "mid" => rel('∣'),
        "vdash" => rel('⊢'),
        "models" => rel('⊨'),
        "cong" => rel('≅'),
        // Arrows.
        "to" | "rightarrow" => rel('→'),
        "leftarrow" | "gets" => rel('←'),
        "leftrightarrow" => rel('↔'),
        "Rightarrow" | "implies" => rel('⇒'),
        "Leftarrow" => rel('⇐'),
        "Leftrightarrow" | "iff" => rel('⇔'),
        "mapsto" => rel('↦'),
        "uparrow" => rel('↑'),
        "downarrow" => rel('↓'),
        "longrightarrow" => rel('⟶'),
        "Longrightarrow" => rel('⟹'),
        // Large operators.
        "sum" => op('∑'),
        "prod" => op('∏'),
        "coprod" => op('∐'),
        "int" => op('∫'),
        "iint" => op('∬'),
        "iiint" => op('∭'),
        "oint" => op('∮'),
        "bigcup" => op('⋃'),
        "bigcap" => op('⋂'),
        "bigoplus" => op('⨁'),
        "bigotimes" => op('⨂'),
        // Misc symbols.
        "partial" => op('∂'),
        "nabla" => op('∇'),
        "forall" => op('∀'),
        "exists" => op('∃'),
        "nexists" => op('∄'),
        "emptyset" | "varnothing" => op('∅'),
        "infty" => op('∞'),
        "angle" => op('∠'),
        "triangle" => op('△'),
        "square" => op('□'),
        "checkmark" => op('✓'),
        "hbar" => sym('ℏ', Class::Var),
        "ell" => sym('ℓ', Class::Var),
        "Re" => sym('ℜ', Class::Op),
        "Im" => sym('ℑ', Class::Op),
        "aleph" => sym('ℵ', Class::Op),
        "wp" => sym('℘', Class::Op),
        "surd" => op('√'),
        "degree" => op('°'),
        "prime" => op('′'),
        "therefore" => rel('∴'),
        "because" => rel('∵'),
        "ldots" | "dots" => op('…'),
        "cdots" => op('⋯'),
        "vdots" => op('⋮'),
        "ddots" => op('⋱'),
        "dotsb" => op('⋯'),
        // Delimiters as commands.
        "langle" => op('⟨'),
        "rangle" => op('⟩'),
        "lfloor" => op('⌊'),
        "rfloor" => op('⌋'),
        "lceil" => op('⌈'),
        "rceil" => op('⌉'),
        "lbrace" => op('{'),
        "rbrace" => op('}'),
        "vert" | "lvert" | "rvert" => op('|'),
        "Vert" | "lVert" | "rVert" => op('‖'),
        "backslash" => op('\\'),
        "lparen" => op('('),
        "rparen" => op(')'),
        "lbrack" => op('['),
        "rbrack" => op(']'),
        "colon" => op(':'),
        // Function names render upright.
        "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan" | "sinh"
        | "cosh" | "tanh" | "coth" | "log" | "ln" | "lg" | "exp" | "lim" | "limsup" | "liminf"
        | "max" | "min" | "sup" | "inf" | "det" | "dim" | "ker" | "deg" | "gcd" | "Pr" | "arg"
        | "mod" => Sym {
            ch: ' ',
            class: Class::Text,
        },
        _ => return None,
    })
}

/// True when the command is a named operator that should keep its Latin name.
pub fn operator_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "cot" => "cot",
        "sec" => "sec",
        "csc" => "csc",
        "arcsin" => "arcsin",
        "arccos" => "arccos",
        "arctan" => "arctan",
        "sinh" => "sinh",
        "cosh" => "cosh",
        "tanh" => "tanh",
        "coth" => "coth",
        "log" => "log",
        "ln" => "ln",
        "lg" => "lg",
        "exp" => "exp",
        "lim" => "lim",
        "limsup" => "limsup",
        "liminf" => "liminf",
        "max" => "max",
        "min" => "min",
        "sup" => "sup",
        "inf" => "inf",
        "det" => "det",
        "dim" => "dim",
        "ker" => "ker",
        "deg" => "deg",
        "gcd" => "gcd",
        "Pr" => "Pr",
        "arg" => "arg",
        "mod" => "mod",
        _ => return None,
    })
}

pub fn blackboard(name: &str) -> Option<char> {
    Some(match name {
        "R" => 'ℝ',
        "N" => 'ℕ',
        "Z" => 'ℤ',
        "Q" => 'ℚ',
        "C" => 'ℂ',
        "P" => 'ℙ',
        "H" => 'ℍ',
        "A" => '𝔸',
        _ => return None,
    })
}

pub fn script_letter(name: &str) -> Option<char> {
    Some(match name {
        "A" => '𝒜',
        "B" => 'ℬ',
        "C" => '𝒞',
        "D" => '𝒟',
        "E" => 'ℰ',
        "F" => 'ℱ',
        "G" => '𝒢',
        "H" => 'ℋ',
        "I" => 'ℐ',
        "L" => 'ℒ',
        "M" => 'ℳ',
        "R" => 'ℛ',
        "S" => '𝒮',
        "T" => '𝒯',
        "U" => '𝒰',
        "V" => '𝒱',
        "W" => '𝒲',
        "X" => '𝒳',
        "Y" => '𝒴',
        "Z" => '𝒵',
        _ => return None,
    })
}

pub fn superscript(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' | '−' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'n' => 'ⁿ',
        'i' => 'ⁱ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'k' => 'ᵏ',
        'm' => 'ᵐ',
        'p' => 'ᵖ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'T' => 'ᵀ',
        _ => return None,
    })
}

pub fn subscript(ch: char) -> Option<char> {
    Some(match ch {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' | '−' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        _ => return None,
    })
}

/// Superscript the whole string if every character has a mapping.
pub fn superscript_str(input: &str) -> Option<String> {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_whitespace() {
            continue;
        }
        out.push(superscript(ch)?);
    }
    Some(out)
}

pub fn subscript_str(input: &str) -> Option<String> {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_whitespace() {
            continue;
        }
        out.push(subscript(ch)?);
    }
    Some(out)
}

pub fn delimiter_char(name: &str) -> Option<char> {
    Some(match name {
        "." => ' ',
        "{" | "lbrace" => '{',
        "}" | "rbrace" => '}',
        "langle" => '⟨',
        "rangle" => '⟩',
        "lfloor" => '⌊',
        "rfloor" => '⌋',
        "lceil" => '⌈',
        "rceil" => '⌉',
        "vert" | "lvert" | "rvert" | "|" => '|',
        "Vert" | "lVert" | "rVert" => '‖',
        "backslash" => '\\',
        _ => return None,
    })
}

pub fn accent_kind(name: &str) -> Option<super::ast::AccentKind> {
    use super::ast::AccentKind::*;
    Some(match name {
        "hat" | "widehat" => Hat,
        "bar" => Bar,
        "vec" | "overrightarrow" => Vec,
        "dot" => Dot,
        "ddot" => Ddot,
        "tilde" | "widetilde" => Tilde,
        "check" => Check,
        "breve" => Breve,
        "acute" => Acute,
        "grave" => Grave,
        "overline" => Overline,
        "underline" => Underline,
        _ => return None,
    })
}

pub fn accent_glyph(kind: super::ast::AccentKind) -> char {
    use super::ast::AccentKind::*;
    match kind {
        Hat => '^',
        Bar => '¯',
        Vec => '→',
        Dot => '˙',
        Ddot => '¨',
        Tilde => '~',
        Check => 'ˇ',
        Breve => '˘',
        Acute => '´',
        Grave => '`',
        Overline => '─',
        Underline => '─',
    }
}

pub fn spacing(name: &str) -> Option<usize> {
    Some(match name {
        "space:," => 1,
        "space:;" | "space::" => 2,
        "space:!" => 0,
        "quad" => 2,
        "qquad" => 4,
        "enspace" => 1,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greek_and_operators_resolve() {
        assert_eq!(lookup("alpha").unwrap().ch, 'α');
        assert_eq!(lookup("sum").unwrap().ch, '∑');
        assert_eq!(lookup("leq").unwrap().ch, '≤');
        assert!(lookup("not_a_command").is_none());
    }

    #[test]
    fn scripts_map_common_characters() {
        assert_eq!(superscript_str("2n").as_deref(), Some("²ⁿ"));
        assert_eq!(subscript_str("i0").as_deref(), Some("ᵢ₀"));
        assert!(superscript_str("Q").is_none());
    }
}
