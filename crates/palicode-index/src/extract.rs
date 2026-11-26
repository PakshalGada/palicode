//! Per-language tree-sitter extraction of symbols and imports.

use crate::Language;
use anyhow::{Context, Result};

#[derive(Debug, Default, Clone)]
pub struct Extracted {
    pub symbols: Vec<ExtractedSymbol>,
    pub imports: Vec<String>,
    pub calls: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ExtractedSymbol {
    pub name: String,
    pub kind: palicode_context::SymbolKind,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: Option<String>,
}

const MAX_SYMBOLS: usize = 400;
const MAX_IMPORTS: usize = 80;

pub fn extract(language: Language, source: &str) -> Result<Extracted> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&language.ts_language())
        .with_context(|| format!("cannot load {} grammar", language.name()))?;
    let tree = parser
        .parse(source, None)
        .context("tree-sitter parse failed")?;
    let mut result = Extracted::default();
    walk(tree.root_node(), source, language, false, &mut result);
    Ok(result)
}

fn walk(
    node: tree_sitter::Node<'_>,
    source: &str,
    language: Language,
    in_impl: bool,
    result: &mut Extracted,
) {
    if result.symbols.len() >= MAX_SYMBOLS {
        return;
    }
    let kind = node.kind();
    let mut descend_in_impl = in_impl;

    if language == Language::Rust {
        match kind {
            "impl_item" => {
                descend_in_impl = true;
            }
            "function_item" => {
                let symbol_kind = if in_impl {
                    palicode_context::SymbolKind::Method
                } else {
                    palicode_context::SymbolKind::Function
                };
                push_named(node, source, "fn", symbol_kind, result);
            }
            "struct_item" => push_named(
                node,
                source,
                "struct",
                palicode_context::SymbolKind::Struct,
                result,
            ),
            "enum_item" => push_named(
                node,
                source,
                "enum",
                palicode_context::SymbolKind::Enum,
                result,
            ),
            "trait_item" => push_named(
                node,
                source,
                "trait",
                palicode_context::SymbolKind::Trait,
                result,
            ),
            "mod_item" => push_named(
                node,
                source,
                "mod",
                palicode_context::SymbolKind::Module,
                result,
            ),
            "type_item" => push_named(
                node,
                source,
                "type",
                palicode_context::SymbolKind::Type,
                result,
            ),
            "const_item" | "static_item" => push_named(
                node,
                source,
                "const",
                palicode_context::SymbolKind::Constant,
                result,
            ),
            "macro_definition" => push_named(
                node,
                source,
                "macro",
                palicode_context::SymbolKind::Macro,
                result,
            ),
            "use_declaration" => push_import(node, source, result),
            "call_expression" => push_call(node, source, result),
            _ => {}
        }
    } else if language.is_typescript() {
        match kind {
            "function_declaration" | "generator_function_declaration" => push_named(
                node,
                source,
                "fn",
                palicode_context::SymbolKind::Function,
                result,
            ),
            "class_declaration" => push_named(
                node,
                source,
                "class",
                palicode_context::SymbolKind::Class,
                result,
            ),
            "interface_declaration" => push_named(
                node,
                source,
                "interface",
                palicode_context::SymbolKind::Interface,
                result,
            ),
            "type_alias_declaration" => push_named(
                node,
                source,
                "type",
                palicode_context::SymbolKind::Type,
                result,
            ),
            "enum_declaration" => push_named(
                node,
                source,
                "enum",
                palicode_context::SymbolKind::Enum,
                result,
            ),
            "method_definition" => push_named(
                node,
                source,
                "method",
                palicode_context::SymbolKind::Method,
                result,
            ),
            "lexical_declaration" | "variable_declaration" => {
                if let Some(name) = first_declarator_name(node, source) {
                    push(
                        node,
                        source,
                        name,
                        "var",
                        palicode_context::SymbolKind::Variable,
                        result,
                    );
                }
            }
            "import_statement" | "import_declaration" => push_import(node, source, result),
            "call_expression" => push_call(node, source, result),
            _ => {}
        }
    } else if language == Language::Python {
        match kind {
            "function_definition" => push_named(
                node,
                source,
                "fn",
                palicode_context::SymbolKind::Function,
                result,
            ),
            "class_definition" => push_named(
                node,
                source,
                "class",
                palicode_context::SymbolKind::Class,
                result,
            ),
            "import_statement" | "import_from_statement" => push_import(node, source, result),
            "call" => push_call(node, source, result),
            _ => {}
        }
    } else if language == Language::Go {
        match kind {
            "function_declaration" => push_named(
                node,
                source,
                "fn",
                palicode_context::SymbolKind::Function,
                result,
            ),
            "method_declaration" => push_named(
                node,
                source,
                "method",
                palicode_context::SymbolKind::Method,
                result,
            ),
            "type_declaration" => push_specs(
                node,
                source,
                "type_spec",
                palicode_context::SymbolKind::Type,
                result,
            ),
            "const_declaration" => push_specs(
                node,
                source,
                "const_spec",
                palicode_context::SymbolKind::Constant,
                result,
            ),
            "var_declaration" => push_specs(
                node,
                source,
                "var_spec",
                palicode_context::SymbolKind::Variable,
                result,
            ),
            "import_declaration" => push_import(node, source, result),
            "call_expression" => push_call(node, source, result),
            _ => {}
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk(child, source, language, descend_in_impl, result);
    }
}

fn push_named(
    node: tree_sitter::Node<'_>,
    source: &str,
    _label: &str,
    kind: palicode_context::SymbolKind,
    result: &mut Extracted,
) {
    let Some(name) = node
        .child_by_field_name("name")
        .and_then(|node| text(node, source))
    else {
        return;
    };
    push(node, source, name, _label, kind, result);
}

fn push(
    node: tree_sitter::Node<'_>,
    source: &str,
    name: String,
    _label: &str,
    kind: palicode_context::SymbolKind,
    result: &mut Extracted,
) {
    if name.trim().is_empty() || result.symbols.len() >= MAX_SYMBOLS {
        return;
    }
    if result.symbols.iter().any(|symbol| {
        symbol.name == name && symbol.start_line == node.start_position().row as u32 + 1
    }) {
        return;
    }
    let start_line = node.start_position().row as u32 + 1;
    let end_line = (node.end_position().row as u32 + 1).max(start_line);
    let signature = text(node, source).map(|text| {
        let first = text.lines().next().unwrap_or_default().trim();
        let mut signature = first.to_string();
        if signature.chars().count() > 140 {
            signature = signature.chars().take(140).collect();
        }
        signature
    });
    result.symbols.push(ExtractedSymbol {
        name,
        kind,
        start_line,
        end_line,
        signature,
    });
}

fn push_specs(
    node: tree_sitter::Node<'_>,
    source: &str,
    spec_kind: &str,
    kind: palicode_context::SymbolKind,
    result: &mut Extracted,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == spec_kind {
            push_named(child, source, "spec", kind, result);
        }
    }
}

fn first_declarator_name(node: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "variable_declarator"
            && let Some(name) = child
                .child_by_field_name("name")
                .and_then(|node| text(node, source))
        {
            return Some(name);
        }
    }
    None
}

fn push_call(node: tree_sitter::Node<'_>, source: &str, result: &mut Extracted) {
    if result.calls.len() >= 200 {
        return;
    }
    let Some(function) = node.child_by_field_name("function") else {
        return;
    };
    let Some(text) = text(function, source) else {
        return;
    };
    let name = text
        .trim()
        .rsplit(['.', ':', '>'])
        .next()
        .unwrap_or(&text)
        .trim()
        .to_string();
    if name.is_empty() || result.calls.contains(&name) {
        return;
    }
    result.calls.push(name);
}

fn push_import(node: tree_sitter::Node<'_>, source: &str, result: &mut Extracted) {
    if result.imports.len() >= MAX_IMPORTS {
        return;
    }
    if let Some(text) = text(node, source) {
        let line = text.lines().next().unwrap_or_default().trim();
        if !line.is_empty() {
            let mut line = line.to_string();
            if line.chars().count() > 160 {
                line = line.chars().take(160).collect();
            }
            result.imports.push(line);
        }
    }
}

fn text(node: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    node.utf8_text(source.as_bytes())
        .ok()
        .map(|text| text.to_string())
}
