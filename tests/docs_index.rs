//! Checks `docs/README.md` completeness and relative links/anchors in
//! `docs/README.md` and `docs/architecture.md`.
//!
//! This file uses only the standard library so `scripts/ci-docs.sh` compiles
//! and runs it on Linux without Cargo or the crate (which builds only on
//! macOS). It starts no subprocess and reads only files in the repository.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Docs whose relative links and `#anchor` fragments must resolve.
const CHECKED_LINK_DOCS: [&str; 2] = ["docs/README.md", "docs/architecture.md"];

/// Removes fenced code blocks (` ``` ` / `~~~`) and keeps line numbers intact.
fn strip_code_fences(markdown: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for (idx, line) in markdown.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some((ch, min_len)) = fence {
            let run = trimmed.chars().take_while(|&c| c == ch).count();
            if run >= min_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        let first = trimmed.chars().next();
        if matches!(first, Some('`') | Some('~')) {
            let ch = first.unwrap();
            let run = trimmed.chars().take_while(|&c| c == ch).count();
            if run >= 3 {
                fence = Some((ch, run));
                continue;
            }
        }
        out.push((idx + 1, line.to_owned()));
    }
    out
}

/// Removes inline code spans (`` `...` ``) from a single line.
fn strip_inline_code(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            let ticks = chars[i..].iter().take_while(|&&c| c == '`').count();
            let mut j = i + ticks;
            let mut closed = false;
            while j < chars.len() {
                if chars[j] == '`' {
                    let run = chars[j..].iter().take_while(|&&c| c == '`').count();
                    if run == ticks {
                        i = j + run;
                        closed = true;
                        break;
                    }
                    j += run;
                } else {
                    j += 1;
                }
            }
            if !closed {
                for _ in 0..ticks {
                    out.push('`');
                }
                i += ticks;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Collects reference-link definitions `[label]: target` outside code fences.
/// Reference definitions whose target wraps onto the next line are not checked.
fn collect_ref_defs(lines: &[(usize, String)]) -> BTreeMap<String, String> {
    let mut defs = BTreeMap::new();
    for (_, raw) in lines {
        let trimmed = raw.trim_start();
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some((label, after)) = rest.split_once("]:") {
                let target = clean_link_target(after.trim());
                if !label.trim().is_empty() && !target.is_empty() {
                    defs.entry(label.trim().to_lowercase()).or_insert(target);
                }
            }
        }
    }
    defs
}

fn is_ref_def_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((label, after)) = rest.split_once("]:") {
            return !label.trim().is_empty() && !after.trim().is_empty();
        }
    }
    false
}

/// Extracts inline markdown link targets `[text](target)` and reference links
/// `[text][ref]`, `[text][]`, and `[ref]` from `markdown`, skipping fenced
/// code blocks and inline code spans.
fn extract_links(markdown: &str) -> Vec<(usize, String)> {
    let lines = strip_code_fences(markdown);
    let defs = collect_ref_defs(&lines);
    let mut links = Vec::new();
    for (line_no, raw_line) in &lines {
        if is_ref_def_line(raw_line) {
            continue;
        }
        let line = strip_inline_code(raw_line);
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'[' {
                // Find matching closing `]`, respecting nested brackets such as `[API [v2]]`.
                let mut j = i + 1;
                let mut bdepth = 1usize;
                while j < bytes.len() {
                    if bytes[j] == b'\\' && j + 1 < bytes.len() {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == b'[' {
                        bdepth += 1;
                    } else if bytes[j] == b']' {
                        bdepth -= 1;
                        if bdepth == 0 {
                            break;
                        }
                    }
                    j += 1;
                }
                if bdepth != 0 {
                    i += 1;
                    continue;
                }
                let text = &line[i + 1..j];
                let next = bytes.get(j + 1).copied();
                if next == Some(b'(') {
                    let start = j + 2;
                    let mut k = start;
                    let mut depth = 1usize;
                    while k < bytes.len() {
                        match bytes[k] {
                            b'\\' if k + 1 < bytes.len() => k += 2,
                            b'(' => {
                                depth += 1;
                                k += 1;
                            }
                            b')' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                                k += 1;
                            }
                            _ => k += 1,
                        }
                    }
                    if depth == 0 {
                        let target = clean_link_target(line[start..k].trim());
                        if !target.is_empty() {
                            links.push((*line_no, target));
                        }
                        i = k + 1;
                        continue;
                    }
                } else if next == Some(b'[') {
                    let start = j + 2;
                    if let Some(rel_end) = line[start..].find(']') {
                        let ref_label = &line[start..start + rel_end];
                        let key = if ref_label.trim().is_empty() {
                            text.trim().to_lowercase()
                        } else {
                            ref_label.trim().to_lowercase()
                        };
                        if let Some(target) = defs.get(&key) {
                            links.push((*line_no, target.clone()));
                        }
                        i = start + rel_end + 1;
                        continue;
                    }
                } else {
                    let key = text.trim().to_lowercase();
                    if let Some(target) = defs.get(&key) {
                        links.push((*line_no, target.clone()));
                        i = j + 1;
                        continue;
                    }
                }
                i = j + 1;
                continue;
            }
            i += 1;
        }
    }
    links
}

fn clean_link_target(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix('<') {
        if let Some((inside, _)) = rest.split_once('>') {
            return inside.trim().to_owned();
        }
    }
    raw.split_whitespace().next().unwrap_or("").to_owned()
}

fn is_external_link(target: &str) -> bool {
    if target.starts_with('#') {
        return false;
    }
    let before_delim = target.split(['/', '?', '#']).next().unwrap_or(target);
    before_delim.contains(':')
}

fn split_target(target: &str) -> (&str, Option<&str>) {
    fn without_query(s: &str) -> &str {
        s.split('?').next().unwrap_or(s)
    }
    match target.split_once('#') {
        Some((path, anchor)) => (without_query(path), Some(anchor)),
        None => (without_query(target), None),
    }
}

/// Decodes `%XX` UTF-8 percent-encoding in an anchor fragment.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Replaces inline markdown links `[label](url)` with `label` for slugging.
fn unwrap_inline_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_close) = text[i + 1..].find("](") {
                let close = i + 1 + rel_close;
                if let Some(rel_end) = text[close + 2..].find(')') {
                    out.push_str(&text[i + 1..close]);
                    i = close + 2 + rel_end + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Produces a GitHub-style heading slug.
fn slugify_heading(heading: &str) -> String {
    let plain = unwrap_inline_links(heading).replace('`', "");
    let mut slug = String::new();
    for ch in plain.trim().to_lowercase().chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            slug.push(ch);
        } else if ch.is_whitespace() {
            slug.push('-');
        }
    }
    slug
}

fn is_setext_underline(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let ch = trimmed.chars().next().unwrap();
    (ch == '=' || ch == '-') && trimmed.chars().all(|c| c == ch)
}

fn can_be_setext_heading(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with(['#', '>', '|'])
        && !trimmed.starts_with("- ")
        && !trimmed.starts_with("* ")
        && !is_setext_underline(trimmed)
}

fn record_heading(seen: &mut BTreeMap<String, usize>, anchors: &mut BTreeSet<String>, text: &str) {
    let base = slugify_heading(text);
    if !base.is_empty() {
        let count = seen.entry(base.clone()).or_insert(0);
        let slug = if *count == 0 {
            base
        } else {
            format!("{base}-{count}")
        };
        *count += 1;
        anchors.insert(slug);
    }
}

/// Collects ATX/Setext heading anchors and explicit HTML `id=`/`name=` anchors
/// outside code fences and inline code spans.
fn collect_anchors(markdown: &str) -> BTreeSet<String> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut anchors = BTreeSet::new();
    let lines = strip_code_fences(markdown);
    let mut prev: Option<(usize, &str)> = None;
    for (line_no, line) in &lines {
        let trimmed = line.trim_start();
        let leading = line.len() - trimmed.len();
        let mut consumed_as_setext = false;
        if let Some((prev_no, prev_text)) = prev {
            if *line_no == prev_no + 1
                && is_setext_underline(trimmed)
                && can_be_setext_heading(prev_text)
            {
                record_heading(&mut seen, &mut anchors, prev_text);
                consumed_as_setext = true;
            }
        }
        if !consumed_as_setext && leading <= 3 {
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) {
                let after = &trimmed[hashes..];
                if after.starts_with([' ', '\t']) || after.is_empty() {
                    let mut text = after.trim();
                    let stripped = text.trim_end_matches('#');
                    if stripped.len() < text.len()
                        && (stripped.is_empty() || stripped.ends_with([' ', '\t']))
                    {
                        text = stripped.trim_end();
                    }
                    record_heading(&mut seen, &mut anchors, text);
                }
            }
        }
        // Strip inline code so examples like `` `id="gone"` `` do not count as anchors.
        let clean = strip_inline_code(line);
        for attr in ["id=\"", "name=\""] {
            let mut rest = clean.as_str();
            while let Some(pos) = rest.find(attr) {
                let val_start = &rest[pos + attr.len()..];
                if let Some((id, tail)) = val_start.split_once('"') {
                    if !id.is_empty() {
                        anchors.insert(id.to_owned());
                    }
                    rest = tail;
                } else {
                    break;
                }
            }
        }
        prev = if consumed_as_setext {
            None
        } else {
            Some((*line_no, line.as_str()))
        };
    }
    anchors
}

/// Normalizes `.` and `..` components without touching the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Lists every `.md` regular file directly under `<root>/docs/`, excluding `README.md`.
fn docs_files(root: &Path) -> BTreeSet<String> {
    let mut files = BTreeSet::new();
    let docs_dir = root.join("docs");
    for entry in fs::read_dir(&docs_dir).expect("docs/ exists") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".md") && name != "README.md" {
            files.insert(name);
        }
    }
    files
}

/// Returns lines inside the `## All documents` section (with original 1-based line numbers).
fn all_documents_lines(markdown: &str) -> Vec<(usize, String)> {
    let mut inside = false;
    let mut out = Vec::new();
    for (line_no, line) in strip_code_fences(markdown) {
        let trimmed = line.trim();
        if trimmed == "## All documents" {
            inside = true;
            continue;
        }
        if inside && trimmed.starts_with("## ") {
            break;
        }
        if inside {
            out.push((line_no, line));
        }
    }
    out
}

const LEGEND_STATUSES: [&str; 4] = ["active", "partial", "embedded", "historical"];

fn check_entry_status_and_summary(bullet_line: &str) -> Result<(), &'static str> {
    let mut parts = bullet_line.split(" — ");
    let _link = parts.next();
    let status = parts.next().map(str::trim).unwrap_or("");
    let summary: String = parts.collect::<Vec<_>>().join(" — ");
    if status.is_empty() || summary.trim().is_empty() {
        return Err("must include status and summary");
    }
    let first_word = status
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches('`');
    if !LEGEND_STATUSES.contains(&first_word) {
        return Err("must use a status from the legend");
    }
    Ok(())
}

/// Validates that `docs/README.md` indexes every `docs/*.md` file under
/// `## All documents` (using only each entry's first link) with a legend status
/// and a summary, and lists no missing file.
fn check_index(root: &Path) -> Vec<String> {
    let mut errors = Vec::new();
    let readme_path = root.join("docs/README.md");
    let readme = match fs::read_to_string(&readme_path) {
        Ok(text) => text,
        Err(err) => return vec![format!("docs/README.md: cannot read: {err}")],
    };
    let actual = docs_files(root);
    let mut listed = BTreeSet::new();
    let docs_dir = normalize_path(&root.join("docs"));
    for (line_no, line) in all_documents_lines(&readme) {
        let trimmed = line.trim_start();
        if !(trimmed.starts_with("- ") || trimmed.starts_with("* ")) {
            continue;
        }
        // Only the first link on the entry line counts as the indexed document.
        let Some((_, target)) = extract_links(&line).into_iter().next() else {
            continue;
        };
        if is_external_link(&target) {
            continue;
        }
        let (path_part, _) = split_target(&target);
        if path_part.is_empty() {
            continue;
        }
        let resolved = normalize_path(&docs_dir.join(path_part));
        if resolved.parent() == Some(docs_dir.as_path()) {
            if let Some(name) = resolved.file_name().and_then(|n| n.to_str()) {
                if name.ends_with(".md") && name != "README.md" {
                    listed.insert(name.to_owned());
                    if !resolved.is_file() {
                        errors.push(format!(
                            "docs/README.md:{line_no}: lists nonexistent file docs/{name}"
                        ));
                    } else if let Err(reason) = check_entry_status_and_summary(trimmed) {
                        errors.push(format!(
                            "docs/README.md:{line_no}: entry for docs/{name} {reason}"
                        ));
                    }
                }
            }
        }
    }
    for missing in actual.difference(&listed) {
        errors.push(format!("docs/README.md: missing entry for docs/{missing}"));
    }
    errors
}

/// Validates relative links and `#anchor` fragments in the specified docs.
fn check_links(root: &Path, docs: &[&str]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut anchor_cache: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    for doc in docs {
        let doc_path = root.join(doc);
        let text = match fs::read_to_string(&doc_path) {
            Ok(text) => text,
            Err(err) => {
                errors.push(format!("{doc}: cannot read: {err}"));
                continue;
            }
        };
        let base_dir = normalize_path(doc_path.parent().unwrap_or(root));
        for (line_no, target) in extract_links(&text) {
            if is_external_link(&target) {
                continue;
            }
            let (path_part, anchor) = split_target(&target);
            let resolved = if path_part.is_empty() {
                normalize_path(&doc_path)
            } else {
                normalize_path(&base_dir.join(path_part))
            };
            if !path_part.is_empty() && !resolved.exists() {
                errors.push(format!("{doc}:{line_no}: broken relative link `{target}`"));
                continue;
            }
            if let Some(anchor) = anchor {
                if anchor.is_empty() {
                    continue;
                }
                if resolved.extension().and_then(|e| e.to_str()) == Some("md") && resolved.is_file()
                {
                    let anchors = anchor_cache.entry(resolved.clone()).or_insert_with(|| {
                        let body = fs::read_to_string(&resolved).unwrap_or_default();
                        collect_anchors(&body)
                    });
                    let decoded = percent_decode(anchor);
                    if !anchors.contains(&decoded.to_lowercase()) && !anchors.contains(&decoded) {
                        errors.push(format!(
                            "{doc}:{line_no}: broken anchor `{anchor}` in `{target}`"
                        ));
                    }
                }
            }
        }
    }
    errors
}

#[test]
fn docs_index_lists_every_doc_and_no_missing_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let errors = check_index(root);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn readme_and_architecture_links_and_anchors_resolve() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let errors = check_links(root, &CHECKED_LINK_DOCS);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

// ---- unit tests ----

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("rusterm-docs-index-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("docs")).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn detects_missing_doc_in_index() {
    let repo = TempRepo::new("missing");
    repo.write(
        "docs/README.md",
        "## All documents\n\n- [Alpha](alpha.md) — `active` — Alpha summary.\n",
    );
    repo.write("docs/alpha.md", "# Alpha\n");
    repo.write("docs/beta.md", "# Beta\n");
    let errors = check_index(&repo.0);
    assert_eq!(
        errors,
        vec!["docs/README.md: missing entry for docs/beta.md"]
    );
}

#[test]
fn detects_nonexistent_file_in_index() {
    let repo = TempRepo::new("extra");
    repo.write(
        "docs/README.md",
        "## All documents\n\n- [Alpha](alpha.md) — `active` — Alpha summary.\n- [Ghost](ghost.md) — `active` — Missing doc.\n",
    );
    repo.write("docs/alpha.md", "# Alpha\n");
    let errors = check_index(&repo.0);
    assert_eq!(
        errors,
        vec!["docs/README.md:4: lists nonexistent file docs/ghost.md"]
    );
}

#[test]
fn detects_broken_relative_link_and_anchor() {
    let repo = TempRepo::new("links");
    repo.write(
        "docs/README.md",
        "- [Arch](architecture.md#valid-heading)\n- [Bad](architecture.md#nope)\n- [Miss](../src/none.rs)\n- [Ext](https://example.com/#x)\n```md\n[Ignored](missing.md#bad)\n```\nInline `[also](ignored.md)`\n",
    );
    repo.write(
        "docs/architecture.md",
        "# Architecture\n\n## Valid Heading\n\nSee [self](#valid-heading-1) and [dup](#valid-heading).\n\n## Valid Heading\n",
    );
    let errors = check_links(&repo.0, &CHECKED_LINK_DOCS);
    assert_eq!(
        errors,
        vec![
            "docs/README.md:2: broken anchor `nope` in `architecture.md#nope`",
            "docs/README.md:3: broken relative link `../src/none.rs`",
        ]
    );
}

#[test]
fn slugifies_headings_with_punctuation_code_and_unicode() {
    let anchors = collect_anchors(
        "# A & B\n## `rustermd` Lifecycle\n### 正式版 / Preview\n#### [Link](x.md) Title\n<a id=\"custom\"></a>\n",
    );
    for expected in [
        "a--b",
        "rustermd-lifecycle",
        "正式版--preview",
        "link-title",
        "custom",
    ] {
        assert!(
            anchors.contains(expected),
            "missing {expected} in {anchors:?}"
        );
    }
}

#[test]
fn ignores_links_outside_all_documents_section() {
    let repo = TempRepo::new("outside-all-docs");
    repo.write(
        "docs/README.md",
        "## Start here\n\n- [Alpha](alpha.md) — intro\n\n## All documents\n\n- [Beta](beta.md) — `active` — Beta summary.\n",
    );
    repo.write("docs/alpha.md", "# Alpha\n");
    repo.write("docs/beta.md", "# Beta\n");
    let errors = check_index(&repo.0);
    assert_eq!(
        errors,
        vec!["docs/README.md: missing entry for docs/alpha.md"]
    );
}

#[test]
fn requires_status_and_summary_in_all_documents_entries() {
    let repo = TempRepo::new("entry-format");
    repo.write(
        "docs/README.md",
        "## All documents\n\n- [Alpha](alpha.md)\n- [Beta](beta.md) — `active` —\n- [Gamma](gamma.md) — `active` — Gamma summary.\n",
    );
    repo.write("docs/alpha.md", "# Alpha\n");
    repo.write("docs/beta.md", "# Beta\n");
    repo.write("docs/gamma.md", "# Gamma\n");
    let errors = check_index(&repo.0);
    assert_eq!(
        errors,
        vec![
            "docs/README.md:3: entry for docs/alpha.md must include status and summary",
            "docs/README.md:4: entry for docs/beta.md must include status and summary",
        ]
    );
}

#[test]
fn detects_broken_reference_links() {
    let repo = TempRepo::new("ref-links");
    repo.write(
        "docs/README.md",
        "See [ok][good], [bad][missing], and [shortcut].\n\n[good]: architecture.md\n[missing]: nope.md\n[shortcut]: also-nope.md#sec\n",
    );
    repo.write("docs/architecture.md", "# Architecture\n");
    let errors = check_links(&repo.0, &CHECKED_LINK_DOCS);
    assert_eq!(
        errors,
        vec![
            "docs/README.md:1: broken relative link `nope.md`",
            "docs/README.md:1: broken relative link `also-nope.md#sec`",
        ]
    );
}

#[test]
fn ignores_html_anchors_inside_inline_code() {
    let anchors = collect_anchors("Use `<a id=\"gone\"></a>` or `name=\"nope\"` in docs.\n");
    assert!(!anchors.contains("gone"), "{anchors:?}");
    assert!(!anchors.contains("nope"), "{anchors:?}");
}

#[test]
fn accepts_setext_headings_and_percent_encoded_unicode_anchors() {
    let repo = TempRepo::new("setext-percent");
    repo.write(
        "docs/README.md",
        "- [One](architecture.md#title-one)\n- [Two](architecture.md#section-two)\n- [Zh](architecture.md#%E6%AD%A3%E5%BC%8F%E7%89%88)\n- [Bad](architecture.md#not-a-heading)\n",
    );
    repo.write(
        "docs/architecture.md",
        "Title One\n===\n\nSection Two\n---\n\n# 正式版\n\n---\n",
    );
    let errors = check_links(&repo.0, &CHECKED_LINK_DOCS);
    assert_eq!(
        errors,
        vec!["docs/README.md:4: broken anchor `not-a-heading` in `architecture.md#not-a-heading`"]
    );
}

#[test]
fn summary_links_do_not_count_as_index_entries_and_status_must_match_legend() {
    let repo = TempRepo::new("first-link-status");
    repo.write(
        "docs/README.md",
        "## All documents\n\n- [Alpha](alpha.md) — `active` — See [Beta](beta.md) for details.\n- [Gamma](gamma.md) — `unknown` — Gamma summary.\n",
    );
    repo.write("docs/alpha.md", "# Alpha\n");
    repo.write("docs/beta.md", "# Beta\n");
    repo.write("docs/gamma.md", "# Gamma\n");
    let errors = check_index(&repo.0);
    assert_eq!(
        errors,
        vec![
            "docs/README.md:4: entry for docs/gamma.md must use a status from the legend",
            "docs/README.md: missing entry for docs/beta.md",
        ]
    );
}

#[test]
fn detects_broken_inline_link_with_nested_brackets() {
    let repo = TempRepo::new("nested-brackets");
    repo.write("docs/README.md", "See [API [v2]](missing.md).\n");
    repo.write("docs/architecture.md", "# Architecture\n");
    let errors = check_links(&repo.0, &CHECKED_LINK_DOCS);
    assert_eq!(
        errors,
        vec!["docs/README.md:1: broken relative link `missing.md`"]
    );
}
