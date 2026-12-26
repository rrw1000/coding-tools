use crate::diff::{FileDiff, FileStatus, LineKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Type of dependency relationship between two changed files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    Import,
    Module,
    Symbol,
}

impl EdgeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EdgeKind::Import => "import",
            EdgeKind::Module => "module",
            EdgeKind::Symbol => "symbol",
        }
    }
}

/// Directed dependency edge: `from` depends on `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyEdge {
    pub from: String,
    pub to: String,
    pub from_file_id: String,
    pub to_file_id: String,
    pub kind: EdgeKind,
    pub reason: String,
    pub symbols: Vec<String>,
    pub from_hunks: Vec<usize>,
    pub to_hunks: Vec<usize>,
}

/// Classification of a disjoint section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SectionKind {
    Coupled,
    Standalone,
}

/// Summary of a file within a disjoint dependency section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionFile {
    pub path: String,
    pub file_id: String,
    pub file_index: usize,
    pub status: FileStatus,
    pub language: String,
    pub additions: usize,
    pub deletions: usize,
    pub hunk_count: usize,
    pub defined_symbols: Vec<String>,
}

/// A single disjoint connected component of the diff dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisjointSection {
    pub id: String,
    pub title: String,
    pub kind: SectionKind,
    pub summary: String,
    pub files: Vec<SectionFile>,
    pub edges: Vec<DependencyEdge>,
    pub total_additions: usize,
    pub total_deletions: usize,
}

/// Complete dependency analysis output dividing the diff into disjoint sections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyAnalysis {
    pub total_files: usize,
    pub total_sections: usize,
    pub coupled_sections: usize,
    pub standalone_sections: usize,
    pub total_edges: usize,
    pub sections: Vec<DisjointSection>,
}

#[derive(Debug, Clone)]
struct RawEdge {
    from_idx: usize,
    to_idx: usize,
    kind: EdgeKind,
    reason: String,
    symbol: Option<String>,
    from_hunks: BTreeSet<usize>,
    to_hunks: BTreeSet<usize>,
}

/// Analyze dependencies strictly from the parsed `FileDiff`s.
pub fn analyze_dependencies(files: &[FileDiff]) -> DependencyAnalysis {
    analyze_dependencies_with_sources(files, None)
}

/// Analyze dependencies using parsed `FileDiff`s and optional full file contents at head commit.
pub fn analyze_dependencies_with_sources(
    files: &[FileDiff],
    full_sources: Option<&HashMap<String, String>>,
) -> DependencyAnalysis {
    if files.is_empty() {
        return DependencyAnalysis {
            total_files: 0,
            total_sections: 0,
            coupled_sections: 0,
            standalone_sections: 0,
            total_edges: 0,
            sections: Vec::new(),
        };
    }

    let path_to_idx: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.as_str(), i))
        .collect();

    // 1. Extract defined symbols per file from diff hunks (and record which hunks define them)
    let mut file_defined_symbols: Vec<BTreeMap<String, BTreeSet<usize>>> =
        vec![BTreeMap::new(); files.len()];
    let mut symbol_providers: HashMap<String, Vec<usize>> = HashMap::new();

    for (idx, file) in files.iter().enumerate() {
        if file.is_binary {
            continue;
        }
        for hunk in &file.hunks {
            for line in &hunk.lines {
                if matches!(line.kind, LineKind::Added | LineKind::Deleted) {
                    for sym in extract_defined_symbols(&file.language, &line.content) {
                        if !is_noise_symbol(&sym) {
                            file_defined_symbols[idx]
                                .entry(sym)
                                .or_default()
                                .insert(hunk.index);
                        }
                    }
                }
            }
        }
        for sym in file_defined_symbols[idx].keys() {
            symbol_providers.entry(sym.clone()).or_default().push(idx);
        }
    }

    let local_rust_crates = collect_local_rust_crates(files, full_sources);

    let mut raw_edges: Vec<RawEdge> = Vec::new();

    // 2. Language-aware import / module / include edges
    for (from_idx, file) in files.iter().enumerate() {
        if file.is_binary {
            continue;
        }
        let mut lines_with_hunk: Vec<(String, Option<usize>)> = Vec::new();

        // Full source lines first (if available) to catch imports outside hunks
        if let Some(sources) = full_sources {
            if let Some(src) = sources.get(&file.path) {
                for l in src.lines() {
                    lines_with_hunk.push((l.to_string(), None));
                }
            }
        }

        // Diff hunk lines (with exact hunk indices)
        for hunk in &file.hunks {
            for dl in &hunk.lines {
                lines_with_hunk.push((dl.content.clone(), Some(hunk.index)));
            }
        }

        let import_edges = extract_import_edges(
            from_idx,
            file,
            &lines_with_hunk,
            files,
            &path_to_idx,
            &local_rust_crates,
        );
        raw_edges.extend(import_edges);
    }

    // 3. Cross-file symbol definition -> usage edges
    // Only link symbols defined by at most 2 changed files to prevent generic collisions.
    for (from_idx, file) in files.iter().enumerate() {
        if file.is_binary {
            continue;
        }
        let mut used_in_hunks: HashMap<String, BTreeSet<usize>> = HashMap::new();
        for hunk in &file.hunks {
            for dl in &hunk.lines {
                // Check added/deleted/context lines in hunks for references to changed symbols
                if dl.kind == LineKind::NoNewline {
                    continue;
                }
                for tok in tokenize_identifiers(&dl.content) {
                    if let Some(providers) = symbol_providers.get(tok) {
                        if providers.len() <= 2 {
                            used_in_hunks
                                .entry(tok.to_string())
                                .or_default()
                                .insert(hunk.index);
                        }
                    }
                }
            }
        }

        for (sym, from_hunks) in used_in_hunks {
            if let Some(providers) = symbol_providers.get(&sym) {
                for &to_idx in providers {
                    if to_idx == from_idx {
                        continue;
                    }
                    // Skip if `from_idx` also defines the exact same symbol itself
                    if file_defined_symbols[from_idx].contains_key(&sym) {
                        continue;
                    }
                    // Only link files of compatible languages (or tests/docs referencing code symbols)
                    if !languages_can_share_symbols(&file.language, &files[to_idx].language) {
                        continue;
                    }
                    let to_hunks = file_defined_symbols[to_idx]
                        .get(&sym)
                        .cloned()
                        .unwrap_or_default();
                    raw_edges.push(RawEdge {
                        from_idx,
                        to_idx,
                        kind: EdgeKind::Symbol,
                        reason: format!("references symbol `{sym}`"),
                        symbol: Some(sym.clone()),
                        from_hunks: from_hunks.clone(),
                        to_hunks,
                    });
                }
            }
        }
    }

    // 4. Merge edges per (from_idx, to_idx, kind) so the graph stays crisp and readable
    let merged_edges = merge_edges(raw_edges, files);

    // 5. Partition files into disjoint connected components via Union-Find
    let mut uf = UnionFind::new(files.len());
    for (from_idx, to_idx, _) in &merged_edges {
        uf.union(*from_idx, *to_idx);
    }

    let mut comp_files: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..files.len() {
        let root = uf.find(idx);
        comp_files.entry(root).or_default().push(idx);
    }

    let mut comp_edges: HashMap<usize, Vec<DependencyEdge>> = HashMap::new();
    for (from_idx, _to_idx, edge) in merged_edges {
        let root = uf.find(from_idx);
        comp_edges.entry(root).or_default().push(edge);
    }

    // Build section structs
    let mut raw_sections: Vec<DisjointSection> = Vec::new();
    for (root, mut member_indices) in comp_files {
        member_indices.sort_by(|&a, &b| files[a].path.cmp(&files[b].path));
        let mut edges = comp_edges.remove(&root).unwrap_or_default();
        edges.sort_by(|a, b| {
            a.from
                .cmp(&b.from)
                .then_with(|| a.to.cmp(&b.to))
                .then_with(|| a.kind.cmp(&b.kind))
        });

        let kind = if member_indices.len() > 1 {
            SectionKind::Coupled
        } else {
            SectionKind::Standalone
        };

        let mut section_files = Vec::with_capacity(member_indices.len());
        let mut total_additions = 0usize;
        let mut total_deletions = 0usize;

        for idx in &member_indices {
            let f = &files[*idx];
            total_additions += f.additions;
            total_deletions += f.deletions;
            let defined_symbols: Vec<String> = file_defined_symbols[*idx]
                .keys()
                .take(12)
                .cloned()
                .collect();
            section_files.push(SectionFile {
                path: f.path.clone(),
                file_id: f.id.clone(),
                file_index: f.index,
                status: f.status,
                language: f.language.clone(),
                additions: f.additions,
                deletions: f.deletions,
                hunk_count: f.hunks.len(),
                defined_symbols,
            });
        }

        let (title, summary) = build_section_metadata(kind, &section_files, &edges);
        raw_sections.push(DisjointSection {
            id: String::new(),
            title,
            kind,
            summary,
            files: section_files,
            edges,
            total_additions,
            total_deletions,
        });
    }

    // Deterministic ordering: coupled groups first (largest file count, then edge count, then first path),
    // followed by standalone files sorted alphabetically by path.
    raw_sections.sort_by(|a, b| {
        let a_coupled = a.kind == SectionKind::Coupled;
        let b_coupled = b.kind == SectionKind::Coupled;
        b_coupled
            .cmp(&a_coupled)
            .then_with(|| b.files.len().cmp(&a.files.len()))
            .then_with(|| b.edges.len().cmp(&a.edges.len()))
            .then_with(|| {
                let ap = a.files.first().map(|f| f.path.as_str()).unwrap_or("");
                let bp = b.files.first().map(|f| f.path.as_str()).unwrap_or("");
                ap.cmp(bp)
            })
    });

    let mut coupled_sections = 0usize;
    let mut standalone_sections = 0usize;
    let mut total_edges = 0usize;

    for (i, sec) in raw_sections.iter_mut().enumerate() {
        sec.id = format!("section-{}", i + 1);
        total_edges += sec.edges.len();
        match sec.kind {
            SectionKind::Coupled => coupled_sections += 1,
            SectionKind::Standalone => standalone_sections += 1,
        }
    }

    DependencyAnalysis {
        total_files: files.len(),
        total_sections: raw_sections.len(),
        coupled_sections,
        standalone_sections,
        total_edges,
        sections: raw_sections,
    }
}

/// Format a compact plain-text overview of disjoint dependency sections for LLM/agent prompts.
pub fn format_dependency_outline(analysis: &DependencyAnalysis) -> String {
    let mut out = format!(
        "Disjoint dependency sections: {} total ({} coupled groups, {} standalone files, {} dependency edges)\n",
        analysis.total_sections, analysis.coupled_sections, analysis.standalone_sections, analysis.total_edges
    );
    for sec in &analysis.sections {
        out.push_str(&format!(
            "- [{}] {} ({} files, +{} -{}): {}\n",
            sec.id,
            sec.title,
            sec.files.len(),
            sec.total_additions,
            sec.total_deletions,
            sec.files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for edge in sec.edges.iter().take(6) {
            out.push_str(&format!(
                "    {} -> {} ({}: {})\n",
                edge.from,
                edge.to,
                edge.kind.as_str(),
                edge.reason
            ));
        }
    }
    out
}

fn build_section_metadata(
    kind: SectionKind,
    files: &[SectionFile],
    edges: &[DependencyEdge],
) -> (String, String) {
    if kind == SectionKind::Standalone {
        let path = files
            .first()
            .map(|f| f.path.as_str())
            .unwrap_or("unknown");
        return (
            format!("Standalone: {path}"),
            "No direct import, module, or symbol dependencies detected with other changed files in this diff."
                .to_string(),
        );
    }

    let common_prefix = longest_common_dir_prefix(files);
    let title = if !common_prefix.is_empty() {
        format!("{common_prefix} ({} coupled files)", files.len())
    } else {
        let first_name = files
            .first()
            .map(|f| basename(&f.path))
            .unwrap_or("module");
        format!("{first_name} & {} related files", files.len() - 1)
    };

    let mut kinds: BTreeSet<&str> = BTreeSet::new();
    for e in edges {
        kinds.insert(match e.kind {
            EdgeKind::Import => "imports",
            EdgeKind::Module => "module declarations",
            EdgeKind::Symbol => "shared symbols",
        });
    }
    let kinds_str = kinds.into_iter().collect::<Vec<_>>().join(" & ");
    let summary = format!(
        "{} changed files coupled by {} directed dependency edge{} ({}).",
        files.len(),
        edges.len(),
        if edges.len() == 1 { "" } else { "s" },
        if kinds_str.is_empty() {
            "dependencies".to_string()
        } else {
            kinds_str
        }
    );

    (title, summary)
}

fn longest_common_dir_prefix(files: &[SectionFile]) -> String {
    let dir_parts: Vec<Vec<&str>> = files
        .iter()
        .map(|f| {
            let parts: Vec<&str> = f.path.split('/').collect();
            if parts.len() > 1 {
                parts[..parts.len() - 1].to_vec()
            } else {
                Vec::new()
            }
        })
        .collect();
    if dir_parts.is_empty() || dir_parts.iter().any(|p| p.is_empty()) {
        return String::new();
    }
    let min_len = dir_parts.iter().map(|p| p.len()).min().unwrap_or(0);
    let mut shared = Vec::new();
    for i in 0..min_len {
        let seg = dir_parts[0][i];
        if dir_parts.iter().all(|p| p[i] == seg) {
            shared.push(seg);
        } else {
            break;
        }
    }
    shared.join("/")
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn merge_edges(raw_edges: Vec<RawEdge>, files: &[FileDiff]) -> Vec<(usize, usize, DependencyEdge)> {
    type Key = (usize, usize, EdgeKind);
    struct Acc {
        reasons: BTreeSet<String>,
        symbols: BTreeSet<String>,
        from_hunks: BTreeSet<usize>,
        to_hunks: BTreeSet<usize>,
    }

    let mut map: BTreeMap<Key, Acc> = BTreeMap::new();
    for re in raw_edges {
        if re.from_idx == re.to_idx {
            continue;
        }
        let entry = map.entry((re.from_idx, re.to_idx, re.kind)).or_insert_with(|| Acc {
            reasons: BTreeSet::new(),
            symbols: BTreeSet::new(),
            from_hunks: BTreeSet::new(),
            to_hunks: BTreeSet::new(),
        });
        entry.reasons.insert(re.reason);
        if let Some(sym) = re.symbol {
            entry.symbols.insert(sym);
        }
        entry.from_hunks.extend(re.from_hunks);
        entry.to_hunks.extend(re.to_hunks);
    }

    let mut result = Vec::with_capacity(map.len());
    for ((from_idx, to_idx, kind), acc) in map {
        let symbols: Vec<String> = acc.symbols.into_iter().collect();
        let reason = if kind == EdgeKind::Symbol && !symbols.is_empty() {
            if symbols.len() == 1 {
                format!("references symbol `{}`", symbols[0])
            } else {
                let shown: Vec<String> = symbols.iter().take(4).map(|s| format!("`{s}`")).collect();
                let suffix = if symbols.len() > 4 {
                    format!(" (+{} more)", symbols.len() - 4)
                } else {
                    String::new()
                };
                format!("references symbols {}{suffix}", shown.join(", "))
            }
        } else {
            acc.reasons
                .into_iter()
                .take(3)
                .collect::<Vec<_>>()
                .join("; ")
        };

        result.push((
            from_idx,
            to_idx,
            DependencyEdge {
                from: files[from_idx].path.clone(),
                to: files[to_idx].path.clone(),
                from_file_id: files[from_idx].id.clone(),
                to_file_id: files[to_idx].id.clone(),
                kind,
                reason,
                symbols,
                from_hunks: acc.from_hunks.into_iter().collect(),
                to_hunks: acc.to_hunks.into_iter().collect(),
            },
        ));
    }

    result
}

fn extract_import_edges(
    from_idx: usize,
    file: &FileDiff,
    lines: &[(String, Option<usize>)],
    all_files: &[FileDiff],
    path_to_idx: &HashMap<&str, usize>,
    local_rust_crates: &HashMap<String, String>,
) -> Vec<RawEdge> {
    match file.language.as_str() {
        "rust" => extract_rust_edges(from_idx, file, lines, all_files, local_rust_crates),
        "javascript" | "jsx" | "typescript" | "tsx" => {
            extract_js_ts_edges(from_idx, file, lines, path_to_idx)
        }
        "python" => extract_python_edges(from_idx, file, lines, all_files, path_to_idx),
        "go" => extract_go_edges(from_idx, file, lines, all_files),
        "c" | "cpp" => extract_c_cpp_edges(from_idx, file, lines, all_files, path_to_idx),
        _ => Vec::new(),
    }
}

fn extract_rust_edges(
    from_idx: usize,
    file: &FileDiff,
    lines: &[(String, Option<usize>)],
    all_files: &[FileDiff],
    local_rust_crates: &HashMap<String, String>,
) -> Vec<RawEdge> {
    let mut edges = Vec::new();
    let dir = parent_dir(&file.path);
    let crate_src_root = find_rust_src_root(&file.path);

    for (line, hunk_opt) in lines {
        let trimmed = strip_line_comment(line, "//").trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut from_hunks = BTreeSet::new();
        if let Some(h) = hunk_opt {
            from_hunks.insert(*h);
        }

        // `mod foo;` or `pub mod foo;` or `pub(crate) mod foo;`
        if let Some(mod_name) = parse_rust_mod_decl(trimmed) {
            if let Some(target_idx) = resolve_rust_child_module(dir, &file.path, mod_name, all_files) {
                edges.push(RawEdge {
                    from_idx,
                    to_idx: target_idx,
                    kind: EdgeKind::Module,
                    reason: format!("declares submodule `mod {mod_name}`"),
                    symbol: None,
                    from_hunks: from_hunks.clone(),
                    to_hunks: BTreeSet::new(),
                });
            }
        }

        // `use crate::foo::bar...` or `pub use crate::foo...` or inline `crate::foo::bar`
        for path_seg in extract_rust_use_targets(trimmed) {
            if let Some((target_idx, label)) =
                resolve_rust_path_target(&path_seg, dir, crate_src_root, all_files, local_rust_crates)
            {
                if target_idx != from_idx {
                    edges.push(RawEdge {
                        from_idx,
                        to_idx: target_idx,
                        kind: EdgeKind::Import,
                        reason: format!("imports module `{label}`"),
                        symbol: None,
                        from_hunks: from_hunks.clone(),
                        to_hunks: BTreeSet::new(),
                    });
                }
            }
        }
    }
    edges
}

fn parse_rust_mod_decl(trimmed: &str) -> Option<&str> {
    let rest = if let Some(r) = trimmed.strip_prefix("mod ") {
        r
    } else {
        let pos = trimmed.find(" mod ")?;
        let prefix = trimmed[..pos].trim();
        if prefix.starts_with("pub") {
            &trimmed[pos + 5..]
        } else {
            return None;
        }
    };
    let name_part = rest.trim();
    // External module declaration ends with `;` (not inline `mod tests {`)
    let name = name_part.strip_suffix(';')?.trim();
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Some(name)
    } else {
        None
    }
}

fn extract_rust_use_targets(trimmed: &str) -> Vec<String> {
    let mut targets = Vec::new();
    // Match `use ...` or `pub use ...` or `pub(crate) use ...`
    let after_use = if let Some(r) = trimmed.strip_prefix("use ") {
        Some(r)
    } else if let Some(pos) = trimmed.find(" use ") {
        let prefix = trimmed[..pos].trim();
        if prefix.starts_with("pub") {
            Some(&trimmed[pos + 5..])
        } else {
            None
        }
    } else {
        None
    };

    if let Some(rest) = after_use {
        let clean = rest.trim_end_matches(';').trim();
        // Expand simple brace groups like `crate::{a, b}`
        if let Some((prefix, inside)) = clean.split_once('{') {
            let prefix = prefix.trim_end_matches("::");
            let inside = inside.split('}').next().unwrap_or(inside);
            for item in inside.split(',') {
                let item = item.split_whitespace().next().unwrap_or("");
                if !item.is_empty() && item != "self" && item != "*" {
                    if prefix.is_empty() {
                        targets.push(item.to_string());
                    } else {
                        targets.push(format!("{prefix}::{item}"));
                    }
                }
            }
            if !prefix.is_empty() {
                targets.push(prefix.to_string());
            }
        } else {
            let clean = clean.split_whitespace().next().unwrap_or(clean);
            targets.push(clean.to_string());
        }
    } else {
        // Inline `crate::foo::...` references in code lines
        let mut search = trimmed;
        while let Some(pos) = search.find("crate::") {
            let slice = &search[pos..];
            let end = slice
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':')
                .unwrap_or(slice.len());
            if end > "crate::".len() {
                targets.push(slice[..end].to_string());
            }
            search = &slice[end.max(1)..];
        }
    }

    targets
}

fn resolve_rust_child_module(
    dir: &str,
    from_path: &str,
    mod_name: &str,
    all_files: &[FileDiff],
) -> Option<usize> {
    let file_stem = basename(from_path).strip_suffix(".rs").unwrap_or("");
    let mut candidates = Vec::new();
    let base_dir = if file_stem == "lib" || file_stem == "main" || file_stem == "mod" {
        dir.to_string()
    } else if dir.is_empty() {
        file_stem.to_string()
    } else {
        format!("{dir}/{file_stem}")
    };

    if base_dir.is_empty() {
        candidates.push(format!("{mod_name}.rs"));
        candidates.push(format!("{mod_name}/mod.rs"));
    } else {
        candidates.push(format!("{base_dir}/{mod_name}.rs"));
        candidates.push(format!("{base_dir}/{mod_name}/mod.rs"));
    }

    for (idx, f) in all_files.iter().enumerate() {
        if candidates.contains(&f.path) {
            return Some(idx);
        }
    }
    None
}

fn is_std_rust_crate(name: &str) -> bool {
    matches!(name, "std" | "core" | "alloc" | "proc_macro" | "test")
}

fn collect_local_rust_crates(
    all_files: &[FileDiff],
    full_sources: Option<&HashMap<String, String>>,
) -> HashMap<String, String> {
    let mut crates = HashMap::new();

    // 1. Infer from `<pkg>/src/...` directory layout
    for f in all_files {
        if let Some(src_root) = find_rust_src_root(&f.path) {
            if let Some(pkg_dir) = src_root.strip_suffix("/src") {
                if let Some(dir_name) = pkg_dir.rsplit('/').next() {
                    let crate_ident = dir_name.replace('-', "_");
                    if !crate_ident.is_empty() && !is_std_rust_crate(&crate_ident) {
                        crates.insert(crate_ident, src_root.to_string());
                    }
                }
            }
        }
    }

    // 2. Parse `[package]` / `[lib]` names from any `Cargo.toml` present in diff or full_sources
    for f in all_files {
        if basename(&f.path) != "Cargo.toml" {
            continue;
        }
        let dir = parent_dir(&f.path);
        let src_root = if dir.is_empty() {
            "src".to_string()
        } else {
            format!("{dir}/src")
        };

        let mut toml_lines: Vec<&str> = Vec::new();
        if let Some(src) = full_sources.and_then(|m| m.get(&f.path)) {
            toml_lines.extend(src.lines());
        } else {
            for hunk in &f.hunks {
                for line in &hunk.lines {
                    if line.kind != LineKind::Deleted {
                        toml_lines.push(&line.content);
                    }
                }
            }
        }

        let mut section = "";
        for raw_line in toml_lines {
            let line = raw_line.split('#').next().unwrap_or(raw_line).trim();
            if line.starts_with('[') && line.ends_with(']') {
                section = &line[1..line.len() - 1];
                continue;
            }
            if section == "package" || section == "lib" {
                if let Some((key, val)) = line.split_once('=') {
                    if key.trim() == "name" {
                        if let Some(name) = extract_first_quoted(val.trim()) {
                            let crate_ident = name.replace('-', "_");
                            if !crate_ident.is_empty() && !is_std_rust_crate(&crate_ident) {
                                crates.insert(crate_ident, src_root.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    crates
}

fn resolve_rust_path_target(
    use_path: &str,
    dir: &str,
    crate_src_root: Option<&str>,
    all_files: &[FileDiff],
    local_rust_crates: &HashMap<String, String>,
) -> Option<(usize, String)> {
    let segs: Vec<&str> = use_path
        .split("::")
        .filter(|s| !s.is_empty() && *s != "*")
        .collect();
    if segs.len() < 2 {
        return None;
    }

    let (base_dir, mod_segs): (String, &[&str]) = match segs[0] {
        "crate" => (crate_src_root.unwrap_or("src").to_string(), &segs[1..]),
        "super" => (parent_dir(dir).to_string(), &segs[1..]),
        "self" => (dir.to_string(), &segs[1..]),
        crate_name => {
            if is_std_rust_crate(crate_name) {
                return None;
            }
            // Only resolve non-`crate`/`super`/`self` paths when `segs[0]` matches an actual
            // local crate name (e.g. integration tests importing the local library crate).
            let root = local_rust_crates.get(crate_name)?;
            (root.clone(), &segs[1..])
        }
    };

    if mod_segs.is_empty() {
        return None;
    }

    // Try deepest module prefix down to first segment
    for len in (1..=mod_segs.len()).rev() {
        let rel = mod_segs[..len].join("/");
        let cand_file = if base_dir.is_empty() {
            format!("{rel}.rs")
        } else {
            format!("{base_dir}/{rel}.rs")
        };
        let cand_mod = if base_dir.is_empty() {
            format!("{rel}/mod.rs")
        } else {
            format!("{base_dir}/{rel}/mod.rs")
        };
        for (idx, f) in all_files.iter().enumerate() {
            if f.path == cand_file || f.path == cand_mod {
                return Some((idx, mod_segs[..len].join("::")));
            }
        }
    }

    // Also match crate root `lib.rs` if importing a top-level item from a verified local crate
    if segs[0] != "crate" && segs[0] != "super" && segs[0] != "self" {
        let lib_path = if base_dir.is_empty() {
            "lib.rs".to_string()
        } else {
            format!("{base_dir}/lib.rs")
        };
        for (idx, f) in all_files.iter().enumerate() {
            if f.path == lib_path {
                return Some((idx, segs[0].to_string()));
            }
        }
    }

    None
}

fn find_rust_src_root(path: &str) -> Option<&str> {
    if path.starts_with("src/") {
        return Some("src");
    }
    if let Some(pos) = path.find("/src/") {
        return Some(&path[..pos + 4]);
    }
    None
}

fn extract_js_ts_edges(
    from_idx: usize,
    file: &FileDiff,
    lines: &[(String, Option<usize>)],
    path_to_idx: &HashMap<&str, usize>,
) -> Vec<RawEdge> {
    let mut edges = Vec::new();
    let dir = parent_dir(&file.path);

    for (line, hunk_opt) in lines {
        let trimmed = strip_line_comment(line, "//").trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut from_hunks = BTreeSet::new();
        if let Some(h) = hunk_opt {
            from_hunks.insert(*h);
        }

        for spec in extract_js_specifiers(trimmed) {
            if !spec.starts_with('.') {
                continue;
            }
            if let Some(target_idx) = resolve_js_relative_path(dir, &spec, path_to_idx) {
                if target_idx != from_idx {
                    edges.push(RawEdge {
                        from_idx,
                        to_idx: target_idx,
                        kind: EdgeKind::Import,
                        reason: format!("imports `{spec}`"),
                        symbol: None,
                        from_hunks: from_hunks.clone(),
                        to_hunks: BTreeSet::new(),
                    });
                }
            }
        }
    }
    edges
}

fn extract_js_specifiers(line: &str) -> Vec<String> {
    let mut specs = Vec::new();
    // Match `from '...'` / `from "..."`
    if let Some(pos) = line.find(" from ") {
        if let Some(q) = extract_first_quoted(&line[pos + 6..]) {
            specs.push(q);
        }
    } else if let Some(rest) = line.strip_prefix("import ") {
        if let Some(q) = extract_first_quoted(rest) {
            specs.push(q);
        }
    }
    // Match `require('...')` or `import('...')`
    for needle in ["require(", "import("] {
        let mut rest = line;
        while let Some(pos) = rest.find(needle) {
            let after = &rest[pos + needle.len()..];
            if let Some(q) = extract_first_quoted(after) {
                specs.push(q);
            }
            rest = after;
        }
    }
    specs
}

fn resolve_js_relative_path(
    dir: &str,
    spec: &str,
    path_to_idx: &HashMap<&str, usize>,
) -> Option<usize> {
    let joined = normalize_rel_path(dir, spec);
    let exts = ["", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"];
    for ext in exts {
        let cand = format!("{joined}{ext}");
        if let Some(&idx) = path_to_idx.get(cand.as_str()) {
            return Some(idx);
        }
    }
    for idx_file in ["index.ts", "index.tsx", "index.js", "index.jsx"] {
        let cand = format!("{joined}/{idx_file}");
        if let Some(&idx) = path_to_idx.get(cand.as_str()) {
            return Some(idx);
        }
    }
    None
}

fn extract_python_edges(
    from_idx: usize,
    file: &FileDiff,
    lines: &[(String, Option<usize>)],
    all_files: &[FileDiff],
    path_to_idx: &HashMap<&str, usize>,
) -> Vec<RawEdge> {
    let mut edges = Vec::new();
    let dir = parent_dir(&file.path);

    for (line, hunk_opt) in lines {
        let trimmed = strip_line_comment(line, "#").trim();
        let mut from_hunks = BTreeSet::new();
        if let Some(h) = hunk_opt {
            from_hunks.insert(*h);
        }

        if let Some(rest) = trimmed.strip_prefix("from ") {
            if let Some((module_spec, _)) = rest.split_once(" import ") {
                let module_spec = module_spec.trim();
                if let Some(target_idx) =
                    resolve_python_module(dir, module_spec, all_files, path_to_idx)
                {
                    if target_idx != from_idx {
                        edges.push(RawEdge {
                            from_idx,
                            to_idx: target_idx,
                            kind: EdgeKind::Import,
                            reason: format!("imports module `{module_spec}`"),
                            symbol: None,
                            from_hunks: from_hunks.clone(),
                            to_hunks: BTreeSet::new(),
                        });
                    }
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("import ") {
            for item in rest.split(',') {
                let module_spec = item
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim();
                if module_spec.is_empty() {
                    continue;
                }
                if let Some(target_idx) =
                    resolve_python_module(dir, module_spec, all_files, path_to_idx)
                {
                    if target_idx != from_idx {
                        edges.push(RawEdge {
                            from_idx,
                            to_idx: target_idx,
                            kind: EdgeKind::Import,
                            reason: format!("imports module `{module_spec}`"),
                            symbol: None,
                            from_hunks: from_hunks.clone(),
                            to_hunks: BTreeSet::new(),
                        });
                    }
                }
            }
        }
    }
    edges
}

fn resolve_python_module(
    dir: &str,
    spec: &str,
    all_files: &[FileDiff],
    path_to_idx: &HashMap<&str, usize>,
) -> Option<usize> {
    let leading_dots = spec.chars().take_while(|&c| c == '.').count();
    let remainder = &spec[leading_dots..];
    let rel_path = remainder.replace('.', "/");

    if leading_dots > 0 {
        let mut base = dir.to_string();
        for _ in 1..leading_dots {
            base = parent_dir(&base).to_string();
        }
        let target_base = if rel_path.is_empty() {
            base
        } else if base.is_empty() {
            rel_path
        } else {
            format!("{base}/{rel_path}")
        };
        for cand in [
            format!("{target_base}.py"),
            format!("{target_base}/__init__.py"),
        ] {
            if let Some(&idx) = path_to_idx.get(cand.as_str()) {
                return Some(idx);
            }
        }
        return None;
    }

    if rel_path.is_empty() {
        return None;
    }

    let suffix_py = format!("{rel_path}.py");
    let suffix_init = format!("{rel_path}/__init__.py");
    if let Some(&idx) = path_to_idx.get(suffix_py.as_str()) {
        return Some(idx);
    }
    if let Some(&idx) = path_to_idx.get(suffix_init.as_str()) {
        return Some(idx);
    }
    for (idx, f) in all_files.iter().enumerate() {
        if f.path.ends_with(&format!("/{suffix_py}"))
            || f.path.ends_with(&format!("/{suffix_init}"))
        {
            return Some(idx);
        }
    }
    None
}

fn extract_go_edges(
    from_idx: usize,
    _file: &FileDiff,
    lines: &[(String, Option<usize>)],
    all_files: &[FileDiff],
) -> Vec<RawEdge> {
    let mut edges = Vec::new();
    let mut in_import_block = false;
    let mut prev_hunk: Option<Option<usize>> = None;

    for (line, hunk_opt) in lines {
        if prev_hunk != Some(*hunk_opt) {
            in_import_block = false;
            prev_hunk = Some(*hunk_opt);
        }
        let trimmed = strip_line_comment(line, "//").trim();
        let mut from_hunks = BTreeSet::new();
        if let Some(h) = hunk_opt {
            from_hunks.insert(*h);
        }

        if trimmed.starts_with("import (") || trimmed == "import(" {
            in_import_block = true;
            continue;
        }
        if in_import_block && trimmed.starts_with(')') {
            in_import_block = false;
            continue;
        }

        let import_spec = if trimmed.starts_with("import ") || in_import_block {
            extract_first_quoted(trimmed)
        } else {
            None
        };

        if let Some(pkg) = import_spec {
            if pkg.is_empty() {
                continue;
            }
            for (target_idx, candidate) in all_files.iter().enumerate() {
                if target_idx == from_idx || candidate.language != "go" {
                    continue;
                }
                let cand_dir = parent_dir(&candidate.path);
                if !cand_dir.is_empty()
                    && (pkg == cand_dir || pkg.ends_with(&format!("/{cand_dir}")))
                {
                    edges.push(RawEdge {
                        from_idx,
                        to_idx: target_idx,
                        kind: EdgeKind::Import,
                        reason: format!("imports Go package `{pkg}`"),
                        symbol: None,
                        from_hunks: from_hunks.clone(),
                        to_hunks: BTreeSet::new(),
                    });
                }
            }
        }
    }

    edges
}

fn extract_c_cpp_edges(
    from_idx: usize,
    file: &FileDiff,
    lines: &[(String, Option<usize>)],
    all_files: &[FileDiff],
    path_to_idx: &HashMap<&str, usize>,
) -> Vec<RawEdge> {
    let mut edges = Vec::new();
    let dir = parent_dir(&file.path);

    for (line, hunk_opt) in lines {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("#include") else {
            continue;
        };
        let rest = rest.trim();
        let header = if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.split('"').next()) {
            inner
        } else if let Some(inner) = rest.strip_prefix('<').and_then(|s| s.split('>').next()) {
            inner
        } else {
            continue;
        };
        if header.is_empty() {
            continue;
        }
        let mut from_hunks = BTreeSet::new();
        if let Some(h) = hunk_opt {
            from_hunks.insert(*h);
        }

        let rel = normalize_rel_path(dir, header);
        let matched = path_to_idx
            .get(rel.as_str())
            .copied()
            .or_else(|| path_to_idx.get(header).copied())
            .or_else(|| {
                all_files
                    .iter()
                    .enumerate()
                    .find(|(_, f)| f.path.ends_with(&format!("/{header}")))
                    .map(|(i, _)| i)
            });

        if let Some(target_idx) = matched {
            if target_idx != from_idx {
                edges.push(RawEdge {
                    from_idx,
                    to_idx: target_idx,
                    kind: EdgeKind::Import,
                    reason: format!("includes `{header}`"),
                    symbol: None,
                    from_hunks,
                    to_hunks: BTreeSet::new(),
                });
            }
        }
    }

    edges
}

/// Extract symbol names defined on a single source code line.
pub fn extract_defined_symbols(language: &str, line: &str) -> Vec<String> {
    let mut syms = Vec::new();
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
        return syms;
    }

    match language {
        "rust" => {
            for kw in [
                "fn ",
                "struct ",
                "enum ",
                "trait ",
                "type ",
                "const ",
                "static ",
                "macro_rules! ",
            ] {
                if let Some(ident) = extract_ident_after_keyword(trimmed, kw) {
                    syms.push(ident);
                }
            }
        }
        "javascript" | "jsx" | "typescript" | "tsx" => {
            for kw in ["function ", "class ", "interface ", "type ", "enum "] {
                if let Some(ident) = extract_ident_after_keyword(trimmed, kw) {
                    syms.push(ident);
                }
            }
            for kw in ["export const ", "export let ", "export var ", "export async function "] {
                if let Some(ident) = extract_ident_after_keyword(trimmed, kw) {
                    syms.push(ident);
                }
            }
        }
        "python" => {
            for kw in ["def ", "async def ", "class "] {
                if let Some(rest) = trimmed.strip_prefix(kw) {
                    if let Some(ident) = take_leading_ident(rest) {
                        syms.push(ident);
                    }
                }
            }
        }
        "go" => {
            if let Some(rest) = trimmed.strip_prefix("func ") {
                let after_recv = if rest.starts_with('(') {
                    rest.split_once(')').map(|(_, r)| r.trim()).unwrap_or("")
                } else {
                    rest
                };
                if let Some(ident) = take_leading_ident(after_recv) {
                    syms.push(ident);
                }
            } else if let Some(rest) = trimmed.strip_prefix("type ") {
                if let Some(ident) = take_leading_ident(rest) {
                    syms.push(ident);
                }
            }
        }
        "c" | "cpp" => {
            for kw in ["struct ", "class ", "enum "] {
                if let Some(ident) = extract_ident_after_keyword(trimmed, kw) {
                    syms.push(ident);
                }
            }
        }
        _ => {}
    }

    syms
}

fn extract_ident_after_keyword(line: &str, keyword: &str) -> Option<String> {
    let pos = line.find(keyword)?;
    // Ensure keyword begins at start of line or after whitespace
    if pos > 0 {
        let prev = line.as_bytes()[pos - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return None;
        }
    }
    take_leading_ident(&line[pos + keyword.len()..])
}

fn take_leading_ident(s: &str) -> Option<String> {
    let trimmed = s.trim_start();
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut ident = String::new();
    ident.push(first);
    for c in chars {
        if c.is_ascii_alphanumeric() || c == '_' {
            ident.push(c);
        } else {
            break;
        }
    }
    Some(ident)
}

fn tokenize_identifiers(line: &str) -> HashSet<&str> {
    let mut out = HashSet::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i - start >= 4 {
                out.insert(&line[start..i]);
            }
        } else {
            i += 1;
        }
    }
    out
}

fn languages_can_share_symbols(from_lang: &str, to_lang: &str) -> bool {
    if from_lang == to_lang {
        return true;
    }
    matches!(
        (from_lang, to_lang),
        ("javascript" | "jsx" | "typescript" | "tsx", "javascript" | "jsx" | "typescript" | "tsx")
            | ("c" | "cpp", "c" | "cpp")
    )
}

fn is_noise_symbol(sym: &str) -> bool {
    if sym.len() < 4 {
        return true;
    }
    matches!(
        sym.to_ascii_lowercase().as_str(),
        "main"
            | "init"
            | "test"
            | "tests"
            | "default"
            | "from"
            | "into"
            | "clone"
            | "copy"
            | "build"
            | "start"
            | "stop"
            | "open"
            | "close"
            | "read"
            | "write"
            | "parse"
            | "format"
            | "error"
            | "result"
            | "value"
            | "values"
            | "item"
            | "items"
            | "data"
            | "info"
            | "name"
            | "path"
            | "file"
            | "files"
            | "line"
            | "lines"
            | "index"
            | "count"
            | "size"
            | "length"
            | "state"
            | "config"
            | "options"
            | "args"
            | "params"
            | "context"
            | "self"
            | "super"
            | "crate"
            | "none"
            | "some"
            | "true"
            | "false"
            | "return"
            | "async"
            | "await"
            | "const"
            | "static"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "class"
            | "function"
            | "export"
            | "import"
            | "module"
            | "package"
            | "public"
            | "private"
            | "update"
            | "create"
            | "delete"
            | "handle"
            | "render"
            | "setup"
            | "find"
    )
}

fn strip_line_comment<'a>(line: &'a str, marker: &str) -> &'a str {
    line.split(marker).next().unwrap_or(line)
}

fn extract_first_quoted(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\'' || b == b'"' {
            let quote = b;
            let rest = &s[i + 1..];
            if let Some(end) = rest.find(quote as char) {
                return Some(rest[..end].to_string());
            }
            return None;
        }
    }
    None
}

fn parent_dir(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    }
}

fn normalize_rel_path(base_dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, x: usize) -> usize {
        if self.parent[x] != x {
            let root = self.find(self.parent[x]);
            self.parent[x] = root;
        }
        self.parent[x]
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.rank[ra] < self.rank[rb] {
            self.parent[ra] = rb;
        } else if self.rank[ra] > self.rank[rb] {
            self.parent[rb] = ra;
        } else {
            self.parent[rb] = ra;
            self.rank[ra] += 1;
        }
    }
}
