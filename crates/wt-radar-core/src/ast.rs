//! Tier 3 AST semantic symbol extractor powered by embedded Tree-sitter grammars.
//!
//! Supports all 6 required language families:
//! - Rust (`.rs`)
//! - TypeScript / TSX & JavaScript / JSX (`.ts`, `.mts`, `.cts`, `.tsx`, `.js`, `.mjs`, `.cjs`, `.jsx`)
//! - Python (`.py`, `.pyi`)
//! - Go (`.go`)
//! - Java (`.java`)
//! - C / C++ (`.c`, `.h`, `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx`)
//!
//! Extracts both **definitions** (functions, methods, structs, classes, interfaces,
//! traits, enums, type aliases, constants, exports) and **references / calls / imports**
//! into privacy-preserving [`HashedSymbol`] entries using [`SaltedHasher::hash_symbol`].

use std::collections::HashSet;
use std::path::Path;

use tree_sitter::{Language, Node, Parser};
use wt_radar_proto::{AstPolicy, HashedSymbol, LineRange, SaltedHasher, SymbolKind};

/// Sentinel scope path used for cross-file definition <-> reference/call/import matching.
///
/// Both definitions (emitted with their definition [`SymbolKind`]) and cross-file
/// references/calls/imports (emitted with [`SymbolKind::Import`]) hash the target
/// symbol's simple name under this sentinel so `FourTierDetector` can match them
/// across files even when all plaintext `local_name`/`local_path` fields are stripped
/// over zero-code hub sync.
pub const CROSS_FILE_SYMBOL_SCOPE: &str = "@symbol";

/// Supported AST language grammars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AstLanguage {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Go,
    Java,
    Cpp,
}

impl AstLanguage {
    /// Detect language from a file path's extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "mjs" | "cjs" | "jsx" => Some(Self::JavaScript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            "java" => Some(Self::Java),
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "h" | "c" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// Check whether this language is enabled under [`AstPolicy`].
    pub fn is_enabled_in(self, policy: &AstPolicy) -> bool {
        if !policy.enabled {
            return false;
        }
        match self {
            Self::Rust => policy.languages.rust,
            Self::TypeScript | Self::Tsx => policy.languages.typescript,
            Self::JavaScript => policy.languages.javascript,
            Self::Python => policy.languages.python,
            Self::Go => policy.languages.go,
            Self::Java => policy.languages.java,
            // C++ has no separate toggle in the frozen `AstLanguages` struct; enabled whenever AST is enabled.
            Self::Cpp => true,
        }
    }

    /// Obtain the embedded Tree-sitter [`Language`] grammar.
    pub fn tree_sitter_language(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::Java => tree_sitter_java::LANGUAGE.into(),
            Self::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        }
    }
}

/// Raw AST symbol extracted before hashing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtractedSymbol {
    name: String,
    qualified_name: String,
    kind: SymbolKind,
    range: LineRange,
    signature: String,
    is_reference: bool,
    is_import: bool,
}

/// Stateless Tree-sitter AST analyzer for Tier 3 semantic collision detection.
#[derive(Debug, Default, Clone)]
pub struct AstAnalyzer;

impl AstAnalyzer {
    pub fn new() -> Self {
        Self
    }

    /// Compute the canonical cross-file symbol hash for a symbol name.
    pub fn cross_file_symbol_hash(hasher: &SaltedHasher, symbol_name: &str) -> String {
        hasher.hash_symbol(CROSS_FILE_SYMBOL_SCOPE, SymbolKind::Other, symbol_name)
    }

    /// Extract hashed AST symbols from `source` for `rel_path`, filtered to symbols
    /// relevant to `changed_hunks` (or all symbols when `changed_hunks` is empty).
    ///
    /// When `base_source` is provided, definitions whose signatures changed between
    /// `base_source` and `source` are also included even if their range shifted.
    pub fn extract_symbols(
        &self,
        rel_path: &str,
        source: &str,
        base_source: Option<&str>,
        changed_hunks: &[LineRange],
        policy: &AstPolicy,
        hasher: &SaltedHasher,
    ) -> Vec<HashedSymbol> {
        let Some(lang) = AstLanguage::from_path(Path::new(rel_path)) else {
            return Vec::new();
        };
        if !lang.is_enabled_in(policy) {
            return Vec::new();
        }

        let current_raw = parse_symbols(lang, source);
        let base_sigs: HashSet<(String, String)> = base_source
            .map(|base| {
                parse_symbols(lang, base)
                    .into_iter()
                    .filter(|s| !s.is_reference)
                    .map(|s| (s.qualified_name, normalize_sig(&s.signature)))
                    .collect()
            })
            .unwrap_or_default();

        let filter_by_hunks = !changed_hunks.is_empty();
        let mut results = Vec::new();
        let mut seen_hashes = HashSet::new();

        for sym in current_raw {
            let touches_hunk =
                !filter_by_hunks || changed_hunks.iter().any(|h| h.overlaps(&sym.range));

            if sym.is_reference {
                // Include calls/references inside modified hunks AND file-level imports
                // in modified files (so modifying a file that imports an altered symbol collides).
                if !(touches_hunk || sym.is_import) {
                    continue;
                }
                if is_noise_identifier(&sym.name) {
                    continue;
                }

                let cross_hash = Self::cross_file_symbol_hash(hasher, &sym.name);
                if seen_hashes.insert((cross_hash.clone(), SymbolKind::Import)) {
                    results.push(HashedSymbol {
                        symbol_hash: cross_hash,
                        kind: SymbolKind::Import,
                        range: sym.range,
                        signature_hash: hasher.hash_signature("ref"),
                        local_name: Some(format!("ref:{}", sym.name)),
                    });
                }
            } else {
                // Definition: include if touched by a hunk OR its signature changed from base.
                let sig_changed = base_source.is_some()
                    && !base_sigs
                        .contains(&(sym.qualified_name.clone(), normalize_sig(&sym.signature)));

                if !(touches_hunk || sig_changed) {
                    continue;
                }

                let sig_hash = hasher.hash_signature(&sym.signature);
                let file_hash = hasher.hash_symbol(rel_path, sym.kind, &sym.qualified_name);

                if seen_hashes.insert((file_hash.clone(), sym.kind)) {
                    results.push(HashedSymbol {
                        symbol_hash: file_hash,
                        kind: sym.kind,
                        range: sym.range,
                        signature_hash: sig_hash.clone(),
                        local_name: Some(sym.qualified_name.clone()),
                    });
                }

                // Also emit a cross-file definition token so other files calling or
                // importing this modified symbol match even over zero-code hub sync.
                if !is_noise_identifier(&sym.name) {
                    let cross_hash = Self::cross_file_symbol_hash(hasher, &sym.name);
                    if seen_hashes.insert((cross_hash.clone(), sym.kind)) {
                        results.push(HashedSymbol {
                            symbol_hash: cross_hash,
                            kind: sym.kind,
                            range: sym.range,
                            signature_hash: sig_hash,
                            local_name: Some(format!("def:{}", sym.name)),
                        });
                    }
                }
            }
        }

        // Also detect deleted definitions (present in base_source, removed in source).
        if let Some(base) = base_source {
            let current_defs: HashSet<String> = parse_symbols(lang, source)
                .into_iter()
                .filter(|s| !s.is_reference)
                .map(|s| s.qualified_name)
                .collect();

            for base_sym in parse_symbols(lang, base) {
                if base_sym.is_reference || current_defs.contains(&base_sym.qualified_name) {
                    continue;
                }
                let sig_hash = hasher.hash_signature("deleted");
                let file_hash =
                    hasher.hash_symbol(rel_path, base_sym.kind, &base_sym.qualified_name);
                if seen_hashes.insert((file_hash.clone(), base_sym.kind)) {
                    results.push(HashedSymbol {
                        symbol_hash: file_hash,
                        kind: base_sym.kind,
                        range: base_sym.range,
                        signature_hash: sig_hash.clone(),
                        local_name: Some(base_sym.qualified_name.clone()),
                    });
                }
                if !is_noise_identifier(&base_sym.name) {
                    let cross_hash = Self::cross_file_symbol_hash(hasher, &base_sym.name);
                    if seen_hashes.insert((cross_hash.clone(), base_sym.kind)) {
                        results.push(HashedSymbol {
                            symbol_hash: cross_hash,
                            kind: base_sym.kind,
                            range: base_sym.range,
                            signature_hash: sig_hash,
                            local_name: Some(format!("def:{}", base_sym.name)),
                        });
                    }
                }
            }
        }

        results
    }
}

fn parse_symbols(lang: AstLanguage, source: &str) -> Vec<ExtractedSymbol> {
    let mut parser = Parser::new();
    if parser.set_language(&lang.tree_sitter_language()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };

    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut scope_stack: Vec<String> = Vec::new();
    walk_node(lang, tree.root_node(), bytes, &mut scope_stack, &mut out);
    out
}

fn walk_node(
    lang: AstLanguage,
    node: Node<'_>,
    src: &[u8],
    scope: &mut Vec<String>,
    out: &mut Vec<ExtractedSymbol>,
) {
    let pushed_scope = match lang {
        AstLanguage::Rust => visit_rust(node, src, scope, out),
        AstLanguage::TypeScript | AstLanguage::Tsx | AstLanguage::JavaScript => {
            visit_ts_js(node, src, scope, out)
        }
        AstLanguage::Python => visit_python(node, src, scope, out),
        AstLanguage::Go => visit_go(node, src, scope, out),
        AstLanguage::Java => visit_java(node, src, scope, out),
        AstLanguage::Cpp => visit_cpp(node, src, scope, out),
    };

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_node(lang, child, src, scope, out);
    }

    if pushed_scope {
        scope.pop();
    }
}

fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn node_range(node: Node<'_>) -> LineRange {
    let start = node.start_position().row as u32 + 1;
    let end = (node.end_position().row as u32 + 1).max(start);
    LineRange::new(start, end)
}

fn signature_header(node: Node<'_>, src: &[u8]) -> String {
    let text = node_text(node, src);
    // Extract declaration header before body `{` or `:` (Python) to capture parameter/return changes cleanly.
    let head = if let Some(idx) = text.find('{') {
        &text[..idx]
    } else if let Some(first_line) = text.lines().next() {
        first_line
    } else {
        text
    };
    normalize_sig(head)
}

fn normalize_sig(sig: &str) -> String {
    sig.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn qualify(scope: &[String], name: &str) -> String {
    if scope.is_empty() {
        name.to_string()
    } else {
        format!("{}::{name}", scope.join("::"))
    }
}

fn push_def(
    out: &mut Vec<ExtractedSymbol>,
    scope: &[String],
    name: &str,
    kind: SymbolKind,
    node: Node<'_>,
    src: &[u8],
) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    out.push(ExtractedSymbol {
        name: trimmed.to_string(),
        qualified_name: qualify(scope, trimmed),
        kind,
        range: node_range(node),
        signature: signature_header(node, src),
        is_reference: false,
        is_import: false,
    });
}

fn push_ref(out: &mut Vec<ExtractedSymbol>, name: &str, node: Node<'_>, is_import: bool) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    out.push(ExtractedSymbol {
        name: trimmed.to_string(),
        qualified_name: trimmed.to_string(),
        kind: SymbolKind::Import,
        range: node_range(node),
        signature: String::new(),
        is_reference: true,
        is_import,
    });
}

fn last_segment(text: &str) -> &str {
    text.rsplit([':', '.', '/', '\\'])
        .next()
        .unwrap_or(text)
        .trim()
}

fn child_by_field_text<'a>(node: Node<'_>, field: &str, src: &'a [u8]) -> Option<&'a str> {
    node.child_by_field_name(field)
        .map(|n| node_text(n, src).trim())
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Language Visitors
// ---------------------------------------------------------------------------

fn visit_rust(
    node: Node<'_>,
    src: &[u8],
    scope: &mut Vec<String>,
    out: &mut Vec<ExtractedSymbol>,
) -> bool {
    match node.kind() {
        "function_item" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                let kind = if scope.is_empty() {
                    SymbolKind::Function
                } else {
                    SymbolKind::Method
                };
                push_def(out, scope, name, kind, node, src);
            }
            false
        }
        "struct_item" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Struct, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "enum_item" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Enum, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "trait_item" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Trait, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "impl_item" => {
            if let Some(ty) = child_by_field_text(node, "type", src) {
                let simple = ty.split('<').next().unwrap_or(ty).trim();
                scope.push(last_segment(simple).to_string());
                return true;
            }
            false
        }
        "type_item" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::TypeAlias, node, src);
            }
            false
        }
        "const_item" | "static_item" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Constant, node, src);
            }
            false
        }
        "mod_item" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Module, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                let raw = node_text(func, src);
                let name = last_segment(raw.split('<').next().unwrap_or(raw));
                push_ref(out, name, func, false);
            }
            false
        }
        "use_declaration" => {
            collect_identifiers(node, src, &["identifier"], true, out);
            false
        }
        "type_identifier" => {
            let name = node_text(node, src);
            // Skip the name of the type definition itself.
            let is_def_name = node
                .parent()
                .and_then(|p| p.child_by_field_name("name"))
                .is_some_and(|n| n.id() == node.id());
            if !is_def_name {
                push_ref(out, name, node, false);
            }
            false
        }
        _ => false,
    }
}

fn visit_ts_js(
    node: Node<'_>,
    src: &[u8],
    scope: &mut Vec<String>,
    out: &mut Vec<ExtractedSymbol>,
) -> bool {
    match node.kind() {
        "function_declaration" | "generator_function_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Function, node, src);
            }
            false
        }
        "method_definition" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Method, node, src);
            }
            false
        }
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Class, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "interface_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Interface, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "type_alias_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::TypeAlias, node, src);
            }
            false
        }
        "enum_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Enum, node, src);
            }
            false
        }
        "variable_declarator" => {
            // Capture top-level `export const foo = (...) => ...` or `const Foo = ...`.
            let is_top_or_export = node
                .parent()
                .and_then(|p| p.parent())
                .is_some_and(|gp| matches!(gp.kind(), "program" | "export_statement"));
            if is_top_or_export {
                if let Some(name) = child_by_field_text(node, "name", src) {
                    let val_kind = node.child_by_field_name("value").map(|v| v.kind());
                    let sym_kind = match val_kind {
                        Some("arrow_function" | "function_expression" | "function") => {
                            SymbolKind::Function
                        }
                        _ => SymbolKind::Constant,
                    };
                    push_def(out, scope, name, sym_kind, node, src);
                }
            }
            false
        }
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                let name = last_segment(node_text(func, src));
                push_ref(out, name, func, false);
            }
            false
        }
        "new_expression" => {
            if let Some(ctor) = node.child_by_field_name("constructor") {
                let name = last_segment(node_text(ctor, src));
                push_ref(out, name, ctor, false);
            }
            false
        }
        "import_statement" => {
            collect_identifiers(node, src, &["identifier"], true, out);
            false
        }
        "type_identifier" => {
            let is_def_name = node
                .parent()
                .and_then(|p| p.child_by_field_name("name"))
                .is_some_and(|n| n.id() == node.id());
            if !is_def_name {
                push_ref(out, node_text(node, src), node, false);
            }
            false
        }
        _ => false,
    }
}

fn visit_python(
    node: Node<'_>,
    src: &[u8],
    scope: &mut Vec<String>,
    out: &mut Vec<ExtractedSymbol>,
) -> bool {
    match node.kind() {
        "function_definition" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                let kind = if scope.is_empty() {
                    SymbolKind::Function
                } else {
                    SymbolKind::Method
                };
                push_def(out, scope, name, kind, node, src);
            }
            false
        }
        "class_definition" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Class, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "call" => {
            if let Some(func) = node.child_by_field_name("function") {
                let name = last_segment(node_text(func, src));
                push_ref(out, name, func, false);
            }
            false
        }
        "import_from_statement" | "import_statement" => {
            collect_identifiers(node, src, &["identifier"], true, out);
            false
        }
        _ => false,
    }
}

fn visit_go(node: Node<'_>, src: &[u8], scope: &[String], out: &mut Vec<ExtractedSymbol>) -> bool {
    match node.kind() {
        "function_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Function, node, src);
            }
            false
        }
        "method_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Method, node, src);
            }
            false
        }
        "type_spec" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                let kind = match node.child_by_field_name("type").map(|t| t.kind()) {
                    Some("struct_type") => SymbolKind::Struct,
                    Some("interface_type") => SymbolKind::Interface,
                    _ => SymbolKind::TypeAlias,
                };
                push_def(out, scope, name, kind, node, src);
            }
            false
        }
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                let name = last_segment(node_text(func, src));
                push_ref(out, name, func, false);
            }
            false
        }
        "import_spec" => {
            if let Some(path_node) = node.child_by_field_name("path") {
                let raw = node_text(path_node, src).trim_matches('"');
                push_ref(out, last_segment(raw), path_node, true);
            }
            false
        }
        "type_identifier" => {
            let is_def_name = node
                .parent()
                .and_then(|p| p.child_by_field_name("name"))
                .is_some_and(|n| n.id() == node.id());
            if !is_def_name {
                push_ref(out, node_text(node, src), node, false);
            }
            false
        }
        _ => false,
    }
}

fn visit_java(
    node: Node<'_>,
    src: &[u8],
    scope: &mut Vec<String>,
    out: &mut Vec<ExtractedSymbol>,
) -> bool {
    match node.kind() {
        "class_declaration" | "record_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Class, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "interface_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Interface, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "enum_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Enum, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "method_declaration" | "constructor_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Method, node, src);
            }
            false
        }
        "method_invocation" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_ref(out, name, node, false);
            }
            false
        }
        "object_creation_expression" => {
            if let Some(ty) = child_by_field_text(node, "type", src) {
                let simple = last_segment(ty.split('<').next().unwrap_or(ty));
                push_ref(out, simple, node, false);
            }
            false
        }
        "import_declaration" => {
            let text = node_text(node, src)
                .trim_start_matches("import")
                .trim()
                .trim_start_matches("static")
                .trim()
                .trim_end_matches(';');
            let sym = last_segment(text);
            if sym != "*" {
                push_ref(out, sym, node, true);
            }
            false
        }
        "type_identifier" => {
            let is_def_name = node
                .parent()
                .and_then(|p| p.child_by_field_name("name"))
                .is_some_and(|n| n.id() == node.id());
            if !is_def_name {
                push_ref(out, node_text(node, src), node, false);
            }
            false
        }
        _ => false,
    }
}

fn visit_cpp(
    node: Node<'_>,
    src: &[u8],
    scope: &mut Vec<String>,
    out: &mut Vec<ExtractedSymbol>,
) -> bool {
    match node.kind() {
        "class_specifier" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Class, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "struct_specifier" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Struct, node, src);
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "enum_specifier" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::Enum, node, src);
            }
            false
        }
        "namespace_definition" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                scope.push(name.to_string());
                return true;
            }
            false
        }
        "function_definition" => {
            if let Some(decl) = node.child_by_field_name("declarator") {
                if let Some(name) = extract_cpp_declarator_name(decl, src) {
                    let kind = if scope.is_empty() {
                        SymbolKind::Function
                    } else {
                        SymbolKind::Method
                    };
                    push_def(out, scope, name, kind, node, src);
                }
            }
            false
        }
        "alias_declaration" => {
            if let Some(name) = child_by_field_text(node, "name", src) {
                push_def(out, scope, name, SymbolKind::TypeAlias, node, src);
            }
            false
        }
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                let raw = node_text(func, src);
                let name = last_segment(raw.split("->").last().unwrap_or(raw));
                push_ref(out, name, func, false);
            }
            false
        }
        "type_identifier" => {
            let is_def_name = node
                .parent()
                .and_then(|p| p.child_by_field_name("name"))
                .is_some_and(|n| n.id() == node.id());
            if !is_def_name {
                push_ref(out, node_text(node, src), node, false);
            }
            false
        }
        _ => false,
    }
}

fn extract_cpp_declarator_name<'a>(node: Node<'_>, src: &'a [u8]) -> Option<&'a str> {
    match node.kind() {
        "identifier" | "field_identifier" | "destructor_name" => Some(node_text(node, src).trim()),
        "qualified_identifier" => node
            .child_by_field_name("name")
            .and_then(|n| extract_cpp_declarator_name(n, src)),
        "function_declarator" | "pointer_declarator" | "reference_declarator" => node
            .child_by_field_name("declarator")
            .and_then(|n| extract_cpp_declarator_name(n, src)),
        _ => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if let Some(name) = extract_cpp_declarator_name(child, src) {
                    return Some(name);
                }
            }
            None
        }
    }
}

fn collect_identifiers(
    node: Node<'_>,
    src: &[u8],
    kinds: &[&str],
    is_import: bool,
    out: &mut Vec<ExtractedSymbol>,
) {
    if kinds.contains(&node.kind()) {
        push_ref(out, node_text(node, src), node, is_import);
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_identifiers(child, src, kinds, is_import, out);
    }
}

/// Filter ultra-common primitive types, single-char names, and built-ins so cross-file
/// reference matching stays high-signal with minimal false positives.
fn is_noise_identifier(name: &str) -> bool {
    if name.len() <= 2 {
        return true;
    }
    matches!(
        name,
        "self"
            | "Self"
            | "super"
            | "crate"
            | "std"
            | "core"
            | "alloc"
            | "String"
            | "Vec"
            | "Option"
            | "Result"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
            | "Box"
            | "Arc"
            | "Rc"
            | "HashMap"
            | "HashSet"
            | "Path"
            | "PathBuf"
            | "bool"
            | "str"
            | "usize"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
            | "int"
            | "float"
            | "void"
            | "char"
            | "auto"
            | "const"
            | "string"
            | "number"
            | "boolean"
            | "any"
            | "unknown"
            | "never"
            | "Promise"
            | "Array"
            | "Record"
            | "Map"
            | "Set"
            | "Error"
            | "Object"
            | "console"
            | "log"
            | "len"
            | "print"
            | "println"
            | "format"
            | "clone"
            | "from"
            | "into"
            | "unwrap"
            | "expect"
            | "push"
            | "pop"
            | "get"
            | "set"
            | "new"
            | "default"
            | "to_string"
            | "toString"
            | "equals"
            | "hashCode"
            | "fmt"
            | "error"
            | "make"
            | "append"
            | "delete"
            | "close"
            | "main"
            | "init"
            | "test"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyze_all(path: &str, code: &str) -> Vec<HashedSymbol> {
        let analyzer = AstAnalyzer::new();
        let policy = AstPolicy::default();
        let hasher = SaltedHasher::from_salt("ast-test-salt");
        analyzer.extract_symbols(path, code, None, &[], &policy, &hasher)
    }

    #[test]
    fn extracts_definitions_and_calls_across_all_six_language_families() {
        // 1. Rust
        let rust = analyze_all(
            "src/billing.rs",
            r#"
use crate::tax::compute_vat;
pub struct Invoice { pub total: u64 }
pub fn calculate_invoice(inv: &Invoice) -> u64 {
    compute_vat(inv.total)
}
"#,
        );
        assert!(rust
            .iter()
            .any(|s| s.kind == SymbolKind::Struct && s.local_name.as_deref() == Some("Invoice")));
        assert!(rust.iter().any(|s| s.kind == SymbolKind::Function
            && s.local_name.as_deref() == Some("calculate_invoice")));
        assert!(rust
            .iter()
            .any(|s| s.kind == SymbolKind::Import
                && s.local_name.as_deref() == Some("ref:compute_vat")));

        // 2. TypeScript & JavaScript
        let ts = analyze_all(
            "web/checkout.ts",
            r#"
import { chargeCard } from "./payments";
export interface PaymentRequest { amount: number; }
export function submitCheckout(req: PaymentRequest): boolean {
    return chargeCard(req.amount);
}
"#,
        );
        assert!(ts.iter().any(|s| s.kind == SymbolKind::Interface
            && s.local_name.as_deref() == Some("PaymentRequest")));
        assert!(ts
            .iter()
            .any(|s| s.kind == SymbolKind::Function
                && s.local_name.as_deref() == Some("submitCheckout")));
        assert!(ts
            .iter()
            .any(|s| s.kind == SymbolKind::Import
                && s.local_name.as_deref() == Some("ref:chargeCard")));

        let js = analyze_all(
            "web/legacy.js",
            r#"
function formatReceipt(order) {
    return renderTemplate(order);
}
"#,
        );
        assert!(js
            .iter()
            .any(|s| s.kind == SymbolKind::Function
                && s.local_name.as_deref() == Some("formatReceipt")));
        assert!(js.iter().any(|s| s.kind == SymbolKind::Import
            && s.local_name.as_deref() == Some("ref:renderTemplate")));

        // 3. Python
        let py = analyze_all(
            "ml/pipeline.py",
            r#"
from ml.features import normalize_batch
class FeatureEncoder:
    def encode_rows(self, rows):
        return normalize_batch(rows)
"#,
        );
        assert!(py
            .iter()
            .any(|s| s.kind == SymbolKind::Class
                && s.local_name.as_deref() == Some("FeatureEncoder")));
        assert!(py.iter().any(|s| s.kind == SymbolKind::Method
            && s.local_name.as_deref() == Some("FeatureEncoder::encode_rows")));
        assert!(py.iter().any(|s| s.kind == SymbolKind::Import
            && s.local_name.as_deref() == Some("ref:normalize_batch")));

        // 4. Go
        let go = analyze_all(
            "pkg/router/handler.go",
            r#"
package router
type OrderPayload struct { ID string }
func HandleOrder(p OrderPayload) error {
    return DispatchOrder(p)
}
"#,
        );
        assert!(go.iter().any(
            |s| s.kind == SymbolKind::Struct && s.local_name.as_deref() == Some("OrderPayload")
        ));
        assert!(go
            .iter()
            .any(|s| s.kind == SymbolKind::Function
                && s.local_name.as_deref() == Some("HandleOrder")));
        assert!(go.iter().any(|s| s.kind == SymbolKind::Import
            && s.local_name.as_deref() == Some("ref:DispatchOrder")));

        // 5. Java
        let java = analyze_all(
            "src/OrderService.java",
            r#"
import com.acme.LedgerClient;
public class OrderService {
    public void settleOrder(String id) {
        LedgerClient.postEntry(id);
    }
}
"#,
        );
        assert!(java.iter().any(
            |s| s.kind == SymbolKind::Class && s.local_name.as_deref() == Some("OrderService")
        ));
        assert!(java.iter().any(|s| s.kind == SymbolKind::Method
            && s.local_name.as_deref() == Some("OrderService::settleOrder")));
        assert!(java
            .iter()
            .any(|s| s.kind == SymbolKind::Import
                && s.local_name.as_deref() == Some("ref:postEntry")));

        // 6. C++
        let cpp = analyze_all(
            "engine/scheduler.cpp",
            r#"
class TaskScheduler {
public:
    void scheduleJob(int priority) {
        dispatchWorker(priority);
    }
};
"#,
        );
        assert!(cpp.iter().any(
            |s| s.kind == SymbolKind::Class && s.local_name.as_deref() == Some("TaskScheduler")
        ));
        assert!(cpp.iter().any(|s| s.kind == SymbolKind::Method
            && s.local_name.as_deref() == Some("TaskScheduler::scheduleJob")));
        assert!(cpp.iter().any(|s| s.kind == SymbolKind::Import
            && s.local_name.as_deref() == Some("ref:dispatchWorker")));
    }

    #[test]
    fn signature_hash_changes_when_function_parameters_change() {
        let analyzer = AstAnalyzer::new();
        let policy = AstPolicy::default();
        let hasher = SaltedHasher::from_salt("sig-test");

        let v1 = "pub fn compute_price(amount: u64) -> u64 { amount }";
        let v2 = "pub fn compute_price(amount: u64, discount_bps: u16) -> u64 { amount }";

        let s1 = analyzer.extract_symbols("src/pricing.rs", v1, None, &[], &policy, &hasher);
        let s2 = analyzer.extract_symbols("src/pricing.rs", v2, Some(v1), &[], &policy, &hasher);

        let f1 = s1
            .iter()
            .find(|s| s.local_name.as_deref() == Some("compute_price"))
            .unwrap();
        let f2 = s2
            .iter()
            .find(|s| s.local_name.as_deref() == Some("compute_price"))
            .unwrap();
        assert_eq!(f1.symbol_hash, f2.symbol_hash);
        assert_ne!(f1.signature_hash, f2.signature_hash);
    }
}
