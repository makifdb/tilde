use async_trait::async_trait;
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tcode_core::{Tool, ToolContext, ToolError, ToolOutput, ToolTier};
use tokio_util::sync::CancellationToken;
use tree_sitter::{Language, Node, Parser};

use crate::helpers::{display_relative, parse_args, read_bytes};

#[derive(Debug, Deserialize)]
struct IndexArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    max_files: Option<usize>,
    #[serde(default)]
    max_symbols: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceLanguage {
    Rust,
    Python,
    TypeScript,
    Tsx,
    JavaScript,
    Go,
}

impl SourceLanguage {
    fn from_path(path: &Path) -> Option<Self> {
        match path.extension().and_then(|ext| ext.to_str())? {
            "rs" => Some(Self::Rust),
            "py" => Some(Self::Python),
            "ts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    fn language(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }

    fn symbol_kind(self, node_kind: &str) -> Option<&'static str> {
        match self {
            Self::Rust => match node_kind {
                "function_item" => Some("fn"),
                "struct_item" => Some("struct"),
                "enum_item" => Some("enum"),
                "trait_item" => Some("trait"),
                "mod_item" => Some("mod"),
                "const_item" => Some("const"),
                "static_item" => Some("static"),
                "type_item" => Some("type"),
                "macro_definition" => Some("macro"),
                "impl_item" => Some("impl"),
                _ => None,
            },
            Self::Python => match node_kind {
                "function_definition" => Some("fn"),
                "class_definition" => Some("class"),
                _ => None,
            },
            Self::TypeScript | Self::Tsx | Self::JavaScript => match node_kind {
                "function_declaration" => Some("fn"),
                "generator_function_declaration" => Some("fn"),
                "class_declaration" => Some("class"),
                "method_definition" => Some("method"),
                "interface_declaration" => Some("interface"),
                "type_alias_declaration" => Some("type"),
                "enum_declaration" => Some("enum"),
                _ => None,
            },
            Self::Go => match node_kind {
                "function_declaration" => Some("fn"),
                "method_declaration" => Some("method"),
                "type_spec" => Some("type"),
                _ => None,
            },
        }
    }
}

pub struct IndexTool;

#[async_trait]
impl Tool for IndexTool {
    fn name(&self) -> &str {
        "index"
    }

    fn description(&self) -> &str {
        "Build a tree-sitter symbol map (Rust, Python, TypeScript/TSX, JavaScript, Go) without reading whole files."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use index to locate relevant files and symbols when you need an overview; use grep and glob for exact searches."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File or directory to index; defaults to the workspace root. Absolute paths outside the workspace are allowed; credential stores are denied"
                },
                "max_files": {
                    "type": "integer",
                    "description": "Maximum source files to scan; default 200"
                },
                "max_symbols": {
                    "type": "integer",
                    "description": "Maximum symbols to report; default 500"
                }
            }
        })
    }

    fn lazy(&self) -> bool {
        true
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: IndexArgs = parse_args(args)?;
        let root = match &args.path {
            Some(path) => ctx.resolve_read(path)?,
            None => ctx.cwd().to_path_buf(),
        };
        let max_files = args.max_files.unwrap_or(200).clamp(1, 2000);
        let max_symbols = args.max_symbols.unwrap_or(500).clamp(1, 5000);
        let mut parser = Parser::new();
        let mut current_language = None;
        let files = collect_files(&root, max_files);
        let mut output = String::new();
        let mut symbol_count = 0;
        let mut file_count = 0;

        for (path, language) in files {
            if symbol_count >= max_symbols {
                break;
            }
            let bytes = match read_bytes(&path) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            if bytes.len() > 2 * 1024 * 1024 {
                continue;
            }
            let Ok(source) = std::str::from_utf8(&bytes) else {
                continue;
            };
            if current_language != Some(language) {
                parser.set_language(&language.language()).map_err(|error| {
                    ToolError::Message(format!("tree-sitter init failed: {error}"))
                })?;
                current_language = Some(language);
            }
            let Some(tree) = parser.parse(source, None) else {
                continue;
            };
            let mut symbols = Vec::new();
            collect_symbols(
                language,
                tree.root_node(),
                source,
                &mut symbols,
                max_symbols - symbol_count,
            );
            if symbols.is_empty() {
                continue;
            }
            file_count += 1;
            output.push_str(&format!("{}\n", display_relative(ctx, &path)));
            for symbol in &symbols {
                output.push_str(&format!(
                    "  {}:{} {} {}\n",
                    symbol.line, symbol.kind, symbol.name, symbol.detail
                ));
                symbol_count += 1;
            }
        }

        if output.is_empty() {
            output.push_str("no indexed symbols found\n");
        }
        let trailer = if symbol_count >= max_symbols {
            format!("[symbol limit reached: {max_symbols}]")
        } else {
            String::new()
        };
        Ok(ToolOutput::new(
            output,
            format!("index: {symbol_count} symbols in {file_count} files"),
        )
        .with_trailer(trailer))
    }
}

struct Symbol {
    line: usize,
    kind: &'static str,
    name: String,
    detail: String,
}

fn collect_files(root: &Path, max_files: usize) -> Vec<(PathBuf, SourceLanguage)> {
    if root.is_file() {
        return SourceLanguage::from_path(root)
            .map(|language| vec![(root.to_path_buf(), language)])
            .unwrap_or_default();
    }
    let mut files = Vec::new();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true);
    for entry in builder.build().flatten() {
        if files.len() >= max_files {
            break;
        }
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let path = entry.path();
        if let Some(language) = SourceLanguage::from_path(path) {
            files.push((path.to_path_buf(), language));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
}

fn collect_symbols(
    language: SourceLanguage,
    node: Node<'_>,
    source: &str,
    out: &mut Vec<Symbol>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    if let Some(kind) = language.symbol_kind(node.kind()) {
        let name_node = node.child_by_field_name("name");
        let name = name_node
            .and_then(|node| node.utf8_text(source.as_bytes()).ok())
            .unwrap_or("<anonymous>")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let detail = if node.kind() == "impl_item" {
            "impl".to_string()
        } else {
            node.child_by_field_name("parameters")
                .and_then(|node| node.utf8_text(source.as_bytes()).ok())
                .map(|params| truncate(params, 80))
                .unwrap_or_default()
        };
        out.push(Symbol {
            line: node.start_position().row + 1,
            kind,
            name,
            detail,
        });
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_symbols(language, child, source, out, limit);
        if out.len() >= limit {
            return;
        }
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tcode_core::Tool;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn indexes_multiple_languages() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub struct Thing;\nimpl Thing { pub fn new() -> Self { Self } }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/app.py"),
            "def greet(name):\n    return name\n\nclass Greeter:\n    pass\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/app.ts"),
            "export function add(a: number, b: number) { return a + b; }\nclass Box {}\ninterface Shape {}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/app.js"), "function jsFn() {}\n").unwrap();
        std::fs::write(
            dir.path().join("src/app.go"),
            "package main\nfunc GoFn() {}\ntype GoType struct{}\n",
        )
        .unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let out = IndexTool
            .execute(
                &ctx,
                json!({"path": "src", "max_files": 20, "max_symbols": 40}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        for needle in [
            "struct Thing",
            "fn new",
            "fn greet",
            "class Greeter",
            "fn add",
            "class Box",
            "interface Shape",
            "fn jsFn",
            "fn GoFn",
            "type GoType",
        ] {
            assert!(
                out.content.contains(needle),
                "missing {needle}\n{}",
                out.content
            );
        }
    }
}
