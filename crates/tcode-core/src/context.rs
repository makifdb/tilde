//! AGENTS.md / CLAUDE.md discovery, imports, nested loading and refresh.
//!
//! Loading is automatic: the user-level file is read first, then one project
//! file per directory from the project boundary down to the current directory.
//! Deeper files are added when a tool touches a file below the workspace, and
//! changed files (including imported files) are reloaded at turn boundaries.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

pub const CONTEXT_FILE_NAMES: [&str; 3] = ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"];
pub const MAX_CONTEXT_FILE_BYTES: usize = 16_000;
pub const MAX_CONTEXT_TOTAL_BYTES: usize = 48_000;
pub const MAX_IMPORT_DEPTH: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextChange {
    pub path: PathBuf,
    pub removed: bool,
}

#[derive(Debug, Clone)]
struct DepStamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct ContextEntry {
    content: String,
    len: u64,
    modified: Option<SystemTime>,
    deps: Vec<DepStamp>,
    warnings: Vec<String>,
    imports: usize,
    global: bool,
}

#[derive(Debug, Clone)]
pub struct ProjectContext {
    cwd: PathBuf,
    boundary: PathBuf,
    home: Option<PathBuf>,
    global_base: Option<PathBuf>,
    dirs: BTreeSet<PathBuf>,
    selected: BTreeMap<PathBuf, PathBuf>,
    global_path: Option<PathBuf>,
    entries: BTreeMap<PathBuf, ContextEntry>,
    rendered: String,
}

impl ProjectContext {
    pub fn discover(cwd: &Path) -> Self {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from));
        Self::new(cwd, home, true)
    }

    pub fn new(cwd: &Path, home: Option<PathBuf>, include_global: bool) -> Self {
        let global_base = if include_global {
            home.as_ref().map(|home| {
                let base = config_base(home);
                let current = base.join("tcode");
                let legacy = base.join("t-agent");
                if !current.exists() && legacy.exists() {
                    legacy
                } else {
                    current
                }
            })
        } else {
            None
        };
        Self::with_global_base(cwd, home, global_base)
    }

    fn with_global_base(cwd: &Path, home: Option<PathBuf>, global_base: Option<PathBuf>) -> Self {
        let cwd = absolute(cwd);
        let home = home.map(|home| absolute(&home));
        let global_base = global_base.map(|base| absolute(&base));
        let boundary = context_boundary(&cwd, home.as_deref());
        let mut context = Self {
            dirs: initial_dirs(&cwd, &boundary),
            cwd,
            boundary,
            home,
            global_base,
            selected: BTreeMap::new(),
            global_path: None,
            entries: BTreeMap::new(),
            rendered: String::new(),
        };
        context.refresh();
        context
    }

    /// Re-reads selected files and imported dependencies. Returns only actual
    /// adds, removals or content changes.
    pub fn refresh(&mut self) -> Vec<ContextChange> {
        let wanted = self.sync_selections();
        let mut changes = Vec::new();
        let existing: Vec<PathBuf> = self.entries.keys().cloned().collect();
        for path in existing {
            if !wanted.contains(&path) {
                self.entries.remove(&path);
                changes.push(ContextChange {
                    path,
                    removed: true,
                });
            }
        }
        for path in wanted {
            let global = self.global_path.as_deref() == Some(path.as_path());
            let stale = self
                .entries
                .get(&path)
                .is_none_or(|entry| entry_stale(entry, &path));
            let unresolved = self
                .entries
                .get(&path)
                .is_some_and(|entry| entry.content.contains('@'));
            if !stale && !unresolved {
                continue;
            }
            if let Some(entry) = self.load_entry(&path, global) {
                let unchanged = self.entries.get(&path).is_some_and(|old| {
                    old.content == entry.content && old.warnings == entry.warnings
                });
                self.entries.insert(path.clone(), entry);
                if !unchanged {
                    changes.push(ContextChange {
                        path,
                        removed: false,
                    });
                }
            }
        }
        if !changes.is_empty() {
            self.rebuild();
        }
        changes
    }

    /// Adds context files between `target`'s directory and the workspace root.
    /// Returns the files that were newly loaded or reloaded.
    pub fn nested_for(&mut self, target: &Path) -> Vec<PathBuf> {
        let target = absolute(target);
        if !target.starts_with(&self.cwd) {
            return Vec::new();
        }
        let start = if target.is_dir() {
            target
        } else {
            let Some(parent) = target.parent() else {
                return Vec::new();
            };
            parent.to_path_buf()
        };
        let mut dirs = Vec::new();
        for ancestor in start.ancestors() {
            if ancestor == self.cwd {
                break;
            }
            if !ancestor.starts_with(&self.cwd) {
                break;
            }
            dirs.push(ancestor.to_path_buf());
        }
        dirs.reverse();

        let mut loaded = Vec::new();
        let mut changed = false;
        for dir in dirs {
            if !self.dirs.insert(dir.clone()) {
                continue;
            }
            let Some(path) = select_in_dir(&dir, &self.boundary) else {
                continue;
            };
            self.selected.insert(dir, path.clone());
            let stale = self
                .entries
                .get(&path)
                .is_none_or(|entry| entry_stale(entry, &path));
            if stale {
                if let Some(entry) = self.load_entry(&path, false) {
                    self.entries.insert(path.clone(), entry);
                    loaded.push(path);
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild();
        }
        loaded
    }

    pub fn render(&self) -> Option<&str> {
        (!self.rendered.is_empty()).then_some(self.rendered.as_str())
    }

    pub fn report(&self) -> String {
        if self.dirs.is_empty() && self.entries.is_empty() {
            return "project context: no directories discovered".to_string();
        }
        if self.entries.is_empty() {
            return format!(
                "project context: no files loaded\nwalk: {} → {}",
                self.cwd.display(),
                self.boundary.display()
            );
        }
        let mut paths: Vec<&PathBuf> = self.entries.keys().collect();
        paths.sort_by(|left, right| sort_key(self, left).cmp(&sort_key(self, right)));
        let mut out = format!("project context: {} file(s)\n", paths.len());
        for path in paths {
            let Some(entry) = self.entries.get(path) else {
                continue;
            };
            let scope = if entry.global { "global" } else { "project" };
            let imports = if entry.imports > 0 {
                format!(", {} import(s)", entry.imports)
            } else {
                String::new()
            };
            let size = if entry.content.is_empty() {
                "empty".to_string()
            } else {
                format!("{} B", entry.content.len())
            };
            out.push_str(&format!(
                "- [{}] {} ({}{})\n",
                scope,
                path.display(),
                size,
                imports
            ));
            if !entry.deps.is_empty() {
                out.push_str(&format!("  deps: {}\n", entry.deps.len()));
            }
            for warning in &entry.warnings {
                out.push_str(&format!("  warning: {warning}\n"));
            }
        }
        out.push_str(&format!(
            "walk: {} → {}",
            self.cwd.display(),
            self.boundary.display()
        ));
        out
    }

    fn sync_selections(&mut self) -> BTreeSet<PathBuf> {
        self.global_path = self.select_global();
        self.selected.clear();
        for dir in &self.dirs {
            if let Some(path) = select_in_dir(dir, &self.boundary) {
                self.selected.insert(dir.clone(), path);
            }
        }
        let mut wanted = BTreeSet::new();
        if let Some(path) = &self.global_path {
            wanted.insert(path.clone());
        }
        wanted.extend(self.selected.values().cloned());
        wanted
    }

    fn select_global(&self) -> Option<PathBuf> {
        let base = self.global_base.as_ref()?;
        let native = base.join("AGENTS.md");
        if native.is_file() {
            return Some(native);
        }
        let home = self.home.as_ref()?;
        let claude = home.join(".claude/CLAUDE.md");
        claude.is_file().then_some(claude)
    }

    fn load_entry(&self, path: &Path, global: bool) -> Option<ContextEntry> {
        let (text, truncated, metadata) = read_text_limited(path, MAX_CONTEXT_FILE_BYTES).ok()?;
        let allowed = if global {
            self.home.as_deref().unwrap_or(&self.boundary)
        } else {
            &self.boundary
        };
        let allowed = canonical_or(allowed);
        let mut seen = BTreeSet::new();
        if let Ok(canonical) = path.canonicalize() {
            seen.insert(canonical);
        }
        let mut warnings = Vec::new();
        if truncated {
            push_warning(
                &mut warnings,
                format!("truncated to {MAX_CONTEXT_FILE_BYTES} bytes"),
            );
        }
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let (mut content, deps, imports) = expand_imports(
            &text,
            base_dir,
            &allowed,
            self.home.as_deref(),
            0,
            &mut seen,
            &mut warnings,
        );
        if content.len() > MAX_CONTEXT_FILE_BYTES {
            content = truncate_str(&content, MAX_CONTEXT_FILE_BYTES);
            push_warning(
                &mut warnings,
                format!("expanded context truncated to {MAX_CONTEXT_FILE_BYTES} bytes"),
            );
        }
        Some(ContextEntry {
            content,
            len: metadata.len(),
            modified: metadata.modified().ok(),
            deps,
            warnings,
            imports,
            global,
        })
    }

    fn rebuild(&mut self) {
        let mut paths: Vec<PathBuf> = self.entries.keys().cloned().collect();
        paths.sort_by(|left, right| sort_key(self, left).cmp(&sort_key(self, right)));
        let mut out = String::from("# Project context\n");
        let mut remaining = MAX_CONTEXT_TOTAL_BYTES.saturating_sub(out.len());
        for path in paths {
            let Some(entry) = self.entries.get(&path) else {
                continue;
            };
            let content = entry.content.trim();
            if content.is_empty() {
                continue;
            }
            let escaped = crate::prompt::escape_xml(&path.display().to_string());
            let block = format!(
                "\n<project_instructions path=\"{escaped}\">\n{content}\n</project_instructions>\n"
            );
            if block.len() > remaining {
                let mut end = remaining;
                while end > 0 && !block.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&block[..end]);
                out.push_str("\n[project context truncated]\n");
                break;
            }
            remaining -= block.len();
            out.push_str(&block);
        }
        self.rendered = if out == "# Project context\n" {
            String::new()
        } else {
            out
        };
    }
}

fn context_boundary(cwd: &Path, home: Option<&Path>) -> PathBuf {
    for dir in cwd.ancestors() {
        if dir.join(".git").exists() {
            return dir.to_path_buf();
        }
    }
    match home {
        Some(home) if cwd.starts_with(home) => home.to_path_buf(),
        _ => cwd.to_path_buf(),
    }
}

fn initial_dirs(cwd: &Path, boundary: &Path) -> BTreeSet<PathBuf> {
    let mut dirs = Vec::new();
    for dir in cwd.ancestors() {
        dirs.push(dir.to_path_buf());
        if dir == boundary {
            break;
        }
    }
    if !dirs.iter().any(|dir| dir == boundary) {
        dirs.push(boundary.to_path_buf());
    }
    dirs.reverse();
    dirs.into_iter().collect()
}

fn select_in_dir(dir: &Path, boundary: &Path) -> Option<PathBuf> {
    CONTEXT_FILE_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|path| {
            path.is_file()
                && path
                    .canonicalize()
                    .is_ok_and(|canonical| canonical.starts_with(boundary))
        })
}

fn entry_stale(entry: &ContextEntry, path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return true;
    };
    if metadata.len() != entry.len || metadata.modified().ok() != entry.modified {
        return true;
    }
    for dep in &entry.deps {
        let Ok(metadata) = fs::metadata(&dep.path) else {
            return true;
        };
        if metadata.len() != dep.len || metadata.modified().ok() != dep.modified {
            return true;
        }
    }
    false
}

fn read_text_limited(path: &Path, limit: usize) -> std::io::Result<(String, bool, Metadata)> {
    let metadata = fs::metadata(path)?;
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > limit || metadata.len() > limit as u64;
    if bytes.len() > limit {
        bytes.truncate(limit);
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text.to_string(),
        Err(error) => String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned(),
    };
    Ok((text, truncated, metadata))
}

#[allow(clippy::too_many_arguments)]
fn expand_imports(
    content: &str,
    base_dir: &Path,
    allowed_root: &Path,
    home: Option<&Path>,
    depth: usize,
    seen: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<String>,
) -> (String, Vec<DepStamp>, usize) {
    let mut out = String::with_capacity(content.len());
    let mut deps = Vec::new();
    let mut imports = 0;
    let mut fence: Option<String> = None;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(marker) = fence.as_deref() {
            out.push_str(line);
            if trimmed.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        let marker: String = trimmed
            .chars()
            .take_while(|ch| *ch == '`' || *ch == '~')
            .collect();
        if marker.len() >= 3 {
            fence = Some(marker);
            out.push_str(line);
            continue;
        }
        let (expanded, count, line_deps) =
            expand_line(line, base_dir, allowed_root, home, depth, seen, warnings);
        out.push_str(&expanded);
        imports += count;
        deps.extend(line_deps);
    }
    (out, deps, imports)
}

#[allow(clippy::too_many_arguments)]
fn expand_line(
    line: &str,
    base_dir: &Path,
    allowed_root: &Path,
    home: Option<&Path>,
    depth: usize,
    seen: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<String>,
) -> (String, usize, Vec<DepStamp>) {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut deps = Vec::new();
    let mut imports = 0;
    let mut in_code = false;
    let mut previous_whitespace = true;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '`' {
            let mut run = 1;
            while index + run < chars.len() && chars[index + run] == '`' {
                run += 1;
            }
            in_code = !in_code;
            out.extend(&chars[index..index + run]);
            index += run;
            previous_whitespace = false;
            continue;
        }
        if ch == '@' && previous_whitespace && !in_code {
            let mut end = index + 1;
            while end < chars.len() && !chars[end].is_whitespace() {
                end += 1;
            }
            if end > index + 1 {
                let token: String = chars[index + 1..end].iter().collect();
                let trimmed = token.trim_end_matches(|ch: char| {
                    matches!(
                        ch,
                        '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"' | '\'' | '`'
                    )
                });
                if !trimmed.is_empty() {
                    let token_len = trimmed.chars().count();
                    let token_end = index + 1 + token_len;
                    if depth < MAX_IMPORT_DEPTH {
                        if let Some(canonical) =
                            resolve_import(trimmed, base_dir, home, allowed_root)
                        {
                            if !seen.contains(&canonical) {
                                if let Ok((text, truncated, metadata)) =
                                    read_text_limited(&canonical, MAX_CONTEXT_FILE_BYTES)
                                {
                                    if truncated {
                                        push_warning(
                                            warnings,
                                            format!("import truncated: {}", canonical.display()),
                                        );
                                    }
                                    seen.insert(canonical.clone());
                                    let child_base =
                                        canonical.parent().unwrap_or_else(|| Path::new("."));
                                    let (nested, nested_deps, nested_count) = expand_imports(
                                        &text,
                                        child_base,
                                        allowed_root,
                                        home,
                                        depth + 1,
                                        seen,
                                        warnings,
                                    );
                                    out.push_str(&nested);
                                    deps.push(dep_stamp(canonical.as_path(), &metadata));
                                    deps.extend(nested_deps);
                                    imports += 1 + nested_count;
                                    index = token_end;
                                    previous_whitespace = false;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        out.push(ch);
        previous_whitespace = ch.is_whitespace();
        index += 1;
    }
    (out, imports, deps)
}

fn resolve_import(
    token: &str,
    base_dir: &Path,
    home: Option<&Path>,
    allowed_root: &Path,
) -> Option<PathBuf> {
    let path = if token == "~" {
        home?.to_path_buf()
    } else if let Some(rest) = token.strip_prefix("~/") {
        home?.join(rest)
    } else if Path::new(token).is_absolute() {
        PathBuf::from(token)
    } else {
        base_dir.join(token)
    };
    let canonical = normalize_path(&path).canonicalize().ok()?;
    canonical.starts_with(allowed_root).then_some(canonical)
}

fn dep_stamp(path: &Path, metadata: &Metadata) -> DepStamp {
    DepStamp {
        path: path.to_path_buf(),
        len: metadata.len(),
        modified: metadata.modified().ok(),
    }
}

fn sort_key<'a>(context: &ProjectContext, path: &'a Path) -> (bool, usize, &'a Path) {
    let global = context
        .entries
        .get(path)
        .map(|entry| entry.global)
        .unwrap_or(false);
    (!global, path.components().count(), path)
}

fn config_base(home: &Path) -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
}

fn absolute(path: &Path) -> PathBuf {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let Ok(canonical) = candidate.canonicalize() {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name()) {
        if let Ok(parent) = parent.canonicalize() {
            return parent.join(name);
        }
    }
    normalize_path(&candidate)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonical_or(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| normalize_path(path))
}

fn truncate_str(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn push_warning(warnings: &mut Vec<String>, warning: String) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "tcode-context-{tag}-{}-{stamp}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, relative: &str, content: &str) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }

        fn mkdir(&self, relative: &str) {
            fs::create_dir_all(self.0.join(relative)).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn project(temp: &TempDir, relative: &str) -> PathBuf {
        let cwd = temp.path().join(relative);
        temp.mkdir(relative);
        cwd
    }

    #[test]
    fn loads_global_project_and_precedence() {
        let temp = TempDir::new("precedence");
        temp.write(".git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "sub");
        temp.write("AGENTS.md", "root rules");
        temp.write("sub/CLAUDE.md", "claude rules");
        temp.write("sub/AGENTS.md", "agents rules");

        let context = ProjectContext::new(&cwd, None, false);
        let rendered = context.render().expect("context");
        assert!(rendered.contains("root rules"));
        assert!(rendered.contains("agents rules"));
        assert!(!rendered.contains("claude rules"));
        assert!(rendered.contains("<project_instructions path="));
        assert!(rendered.contains("</project_instructions>"));

        temp.write("sub/AGENTS.override.md", "override rules");
        temp.write("sub/AGENTS.md", "agents rules");
        let context = ProjectContext::new(&cwd, None, false);
        let rendered = context.render().expect("context");
        assert!(rendered.contains("override rules"));
        assert!(!rendered.contains("agents rules"));
    }

    #[test]
    fn global_file_falls_back_to_claude() {
        let temp = TempDir::new("global");
        let home = temp.path().join("home");
        let cwd = project(&temp, "repo");
        temp.write(".git", "gitdir: elsewhere\n");
        temp.write("home/.claude/CLAUDE.md", "claude global");
        let global_base = home.join(".config/tcode");

        let context = ProjectContext::with_global_base(&cwd, Some(home), Some(global_base));
        let rendered = context.render().expect("context");
        assert!(rendered.contains("claude global"));

        temp.write("home/.config/tcode/AGENTS.md", "native global");
        let context = ProjectContext::with_global_base(
            &cwd,
            Some(temp.path().join("home")),
            Some(temp.path().join("home/.config/tcode")),
        );
        let rendered = context.render().expect("context");
        assert!(rendered.contains("native global"));
        assert!(!rendered.contains("claude global"));
    }

    #[test]
    fn walk_stops_at_repository_root() {
        let temp = TempDir::new("walk");
        temp.write("AGENTS.md", "outside rules");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        temp.write("repo/AGENTS.md", "repo rules");
        let cwd = project(&temp, "repo/packages/app");
        let context = ProjectContext::new(&cwd, None, false);
        let rendered = context.render().expect("context");
        assert!(rendered.contains("repo rules"));
        assert!(!rendered.contains("outside rules"));
    }

    #[test]
    fn walk_uses_home_boundary_without_a_repository() {
        let temp = TempDir::new("home-walk");
        let home = temp.path().join("home");
        let cwd = project(&temp, "home/code/app");
        temp.write("home/AGENTS.md", "home rules");
        temp.write("home/code/AGENTS.md", "code rules");
        temp.write("home/code/app/AGENTS.md", "app rules");

        let context = ProjectContext::new(&cwd, Some(home), false);
        let rendered = context.render().expect("context");
        assert!(rendered.contains("home rules"));
        assert!(rendered.contains("code rules"));
        assert!(rendered.contains("app rules"));
    }

    #[test]
    fn imports_expand_relative_to_the_importing_file() {
        let temp = TempDir::new("imports");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "repo");
        temp.write(
            "repo/AGENTS.md",
            "root\n@docs/guide.md\nand @missing.md here\n",
        );
        temp.write("repo/docs/guide.md", "guide\n@more.md\n");
        temp.write("repo/docs/more.md", "more");

        let context = ProjectContext::new(&cwd, None, false);
        let rendered = context.render().expect("context");
        assert!(rendered.contains("guide"));
        assert!(rendered.contains("more"));
        assert!(rendered.contains("@missing.md"));
    }

    #[test]
    fn imports_skip_code_fences_and_code_spans() {
        let temp = TempDir::new("imports-code");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "repo");
        temp.write(
            "repo/AGENTS.md",
            "```\n@docs/a.md\n```\n`@docs/b.md`\n@docs/c.md\n",
        );
        temp.write("repo/docs/a.md", "ANCHOR_A");
        temp.write("repo/docs/b.md", "ANCHOR_B");
        temp.write("repo/docs/c.md", "ANCHOR_C");

        let context = ProjectContext::new(&cwd, None, false);
        let rendered = context.render().expect("context");
        assert!(rendered.contains("@docs/a.md"));
        assert!(rendered.contains("@docs/b.md"));
        assert!(rendered.contains("ANCHOR_C"));
        assert!(!rendered.contains("ANCHOR_A"));
        assert!(!rendered.contains("ANCHOR_B"));
    }

    #[test]
    fn imports_respect_depth_cycle_and_workspace_boundary() {
        let temp = TempDir::new("imports-boundary");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "repo");
        temp.write("repo/AGENTS.md", "@docs/f1.md\n@../secret.md\n");
        temp.write("secret.md", "SECRET");
        temp.write("repo/docs/f1.md", "@f2.md\n");
        temp.write("repo/docs/f2.md", "@f3.md\n@f1.md\n");
        temp.write("repo/docs/f3.md", "@f4.md\n");
        temp.write("repo/docs/f4.md", "@f5.md\n");
        temp.write("repo/docs/f5.md", "@f6.md\n");
        temp.write("repo/docs/f6.md", "TOO_DEEP");

        let context = ProjectContext::new(&cwd, None, false);
        let rendered = context.render().expect("context");
        assert!(!rendered.contains("SECRET"));
        assert!(rendered.contains("@../secret.md"));
        assert!(rendered.contains("@f6.md"));
        assert!(!rendered.contains("TOO_DEEP"));
    }

    #[test]
    fn nested_context_loads_only_when_accessed() {
        let temp = TempDir::new("nested");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "repo");
        temp.write("repo/AGENTS.md", "root rules");
        temp.write("repo/packages/api/AGENTS.md", "api rules");
        temp.write("repo/packages/api/src/lib.rs", "fn main() {}\n");

        let mut context = ProjectContext::new(&cwd, None, false);
        assert!(!context.render().unwrap().contains("api rules"));

        let loaded = context.nested_for(&cwd.join("packages/api/src/lib.rs"));
        assert_eq!(loaded.len(), 1);
        assert!(context.render().unwrap().contains("api rules"));
        assert_eq!(
            context.nested_for(&cwd.join("packages/api/src/lib.rs")),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn refresh_reloads_changed_files_and_imports() {
        let temp = TempDir::new("refresh");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "repo");
        temp.write("repo/AGENTS.md", "@docs/a.md\n");
        temp.write("repo/docs/a.md", "first");

        let mut context = ProjectContext::new(&cwd, None, false);
        assert!(context.render().unwrap().contains("first"));

        temp.write("repo/docs/a.md", "second");
        let changes = context.refresh();
        assert!(!changes.is_empty());
        assert!(context.render().unwrap().contains("second"));

        temp.write("repo/AGENTS.md", "replaced");
        let changes = context.refresh();
        assert!(!changes.is_empty());
        assert!(context.render().unwrap().contains("replaced"));
        assert!(!context.render().unwrap().contains("second"));
    }

    #[test]
    fn refresh_loads_a_missing_import_when_it_appears() {
        let temp = TempDir::new("refresh-import");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "repo");
        temp.write("repo/AGENTS.md", "@docs/later.md\n");

        let mut context = ProjectContext::new(&cwd, None, false);
        assert!(context.render().unwrap().contains("@docs/later.md"));

        temp.write("repo/docs/later.md", "LATER");
        let changes = context.refresh();
        assert!(!changes.is_empty());
        assert!(context.render().unwrap().contains("LATER"));
    }

    #[test]
    fn empty_higher_precedence_file_shadows_lower_ones() {
        let temp = TempDir::new("empty");
        temp.write("repo/.git", "gitdir: elsewhere\n");
        let cwd = project(&temp, "repo");
        temp.write("repo/AGENTS.md", "");
        temp.write("repo/CLAUDE.md", "claude rules");

        let context = ProjectContext::new(&cwd, None, false);
        assert!(context.render().is_none());
        assert!(context.report().contains("empty"));
    }
}
