use crate::tools::{MAX_FILE_BYTES, allowed_name, count, is_link, key_path, read};
use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};
use tokio::sync::oneshot;

const MAX_OUTPUT: usize = 32_000;
const MAX_ENTRIES: usize = 25_000;
const MAX_SCAN_BYTES: u64 = 64 * 1024 * 1024;

pub async fn run(root: PathBuf, name: &str, input: &Value) -> Result<String> {
    let root = root.canonicalize()?;
    let pattern = input["pattern"]
        .as_str()
        .context("Missing search pattern")?;
    ensure!(
        !pattern.is_empty() && pattern.len() <= 1024,
        "Invalid search pattern length"
    );
    let (regex, glob, limit, context) = if name == "grep" {
        let literal = input
            .get("literal")
            .map_or(Some(false), Value::as_bool)
            .context("literal must be a boolean")?;
        let ignore_case = input
            .get("ignoreCase")
            .map_or(Some(false), Value::as_bool)
            .context("ignoreCase must be a boolean")?;
        let escaped = literal.then(|| regex::escape(pattern));
        let regex = RegexBuilder::new(escaped.as_deref().unwrap_or(pattern))
            .case_insensitive(ignore_case)
            .size_limit(2 * 1024 * 1024)
            .build()?;
        let glob = input
            .get("glob")
            .map(|value| -> Result<_> {
                compile_glob(value.as_str().context("glob must be text")?, false)
            })
            .transpose()?;
        (
            Some(regex),
            glob,
            count(input, "limit", 100, 1, 1000)?,
            count(input, "context", 0, 0, 10)?,
        )
    } else {
        ensure!(root.is_dir(), "Find requires a directory");
        (
            None,
            Some(compile_glob(pattern, true)?),
            count(input, "limit", 1000, 1, 1000)?,
            0,
        )
    };
    let (alive, mut stopped) = oneshot::channel::<()>();
    let result =
        tokio::task::spawn_blocking(move || scan(&root, glob, regex, limit, context, &mut stopped))
            .await?;
    drop(alive);
    result
}

fn compile_glob(pattern: &str, smart_case: bool) -> Result<(GlobMatcher, bool)> {
    ensure!(
        !pattern.is_empty() && pattern.len() <= 1024,
        "Invalid glob length"
    );
    #[cfg(windows)]
    let pattern = pattern.replace('\\', "/");
    let pattern = pattern.trim_start_matches("./");
    let basename = !pattern.contains('/');
    let pattern = pattern.trim_end_matches('/');
    ensure!(!pattern.is_empty(), "Invalid glob pattern");
    Ok((
        GlobBuilder::new(pattern)
            .literal_separator(true)
            .case_insensitive(smart_case && pattern == pattern.to_lowercase())
            .build()?
            .compile_matcher(),
        basename,
    ))
}

fn scan(
    root: &Path,
    glob: Option<(GlobMatcher, bool)>,
    regex: Option<Regex>,
    mut remaining: usize,
    context: usize,
    cancelled: &mut oneshot::Receiver<()>,
) -> Result<String> {
    ensure!(root.canonicalize()? == root, "Search directory changed");
    let private = crate::home()?.canonicalize()?;
    let key = key_path()?;
    let eligible = |path: &Path| !path.starts_with(&private) && key.as_deref() != Some(path);
    let mut walk = ignore::WalkBuilder::new(root);
    let walk_private = private.clone();
    let walk_key = key.clone();
    walk.hidden(false)
        .follow_links(false)
        .git_global(false)
        .require_git(false)
        .filter_entry(move |entry| {
            let path = entry.path();
            entry.depth() == 0
                || (allowed_name(entry.file_name())
                    && !path.starts_with(&walk_private)
                    && walk_key.as_deref() != Some(path)
                    && entry
                        .metadata()
                        .is_ok_and(|meta| !is_link(&meta) && (meta.is_dir() || meta.is_file())))
        });
    let mut output = String::new();
    let mut budget = MAX_SCAN_BYTES;
    for (index, entry) in walk.build().enumerate() {
        if !matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            anyhow::bail!("Search cancelled");
        }
        if index == MAX_ENTRIES {
            output.push_str("[Search entry limit reached. Narrow the path or glob.]\n");
            break;
        }
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let relative = if path == root {
            if root.is_dir() {
                continue;
            }
            Path::new(entry.file_name())
        } else {
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            relative
        };
        if glob.as_ref().is_some_and(|(glob, basename)| {
            let candidate = if *basename {
                Path::new(entry.file_name())
            } else {
                relative
            };
            !glob.is_match(candidate)
        }) {
            continue;
        }
        let Ok(target) = path.canonicalize() else {
            continue;
        };
        if !eligible(&target)
            || !target.strip_prefix(root).is_ok_and(|below| {
                below
                    .components()
                    .all(|component| allowed_name(component.as_os_str()))
            })
        {
            continue;
        }
        let name = relative.to_string_lossy();
        #[cfg(windows)]
        let name = name.replace('\\', "/");
        let complete = if let Some(regex) = &regex {
            let Ok(meta) = target.metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_FILE_BYTES as u64 {
                continue;
            }
            if meta.len() > budget {
                output.push_str("[Search byte limit reached. Narrow the path or glob.]\n");
                break;
            }
            budget -= meta.len();
            let Ok(text) = read(&target) else { continue };
            grep_lines(&text, &name, regex, context, &mut remaining, &mut output)
        } else {
            if target.is_file() && crate::tools::open_file(&target).is_err() {
                continue;
            }
            remaining -= 1;
            append(&mut output, &name) && remaining > 0
        };
        if !complete {
            output.push_str(
                "[Result limit reached. Narrow the path or glob, or increase the match limit.]\n",
            );
            break;
        }
    }
    if output.is_empty() {
        output.push_str("No matches.");
    }
    Ok(output)
}

fn append(output: &mut String, line: &str) -> bool {
    if output.len() + line.len() + 1 > MAX_OUTPUT {
        return false;
    }
    output.push_str(line);
    output.push('\n');
    true
}

fn grep_lines(
    text: &str,
    name: &str,
    regex: &Regex,
    context: usize,
    remaining: &mut usize,
    output: &mut String,
) -> bool {
    let mut previous = VecDeque::with_capacity(context);
    let mut shown = 0;
    let mut after = 0;
    let print = |output: &mut String, n: usize, line: &str, marker: char| {
        let end = line.floor_char_boundary(500);
        let tail = if end < line.len() { "…" } else { "" };
        append(
            output,
            &format!("{name}{marker}{n}{marker} {}{tail}", &line[..end]),
        )
    };
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        if *remaining == 0 && number > after {
            return false;
        }
        if *remaining > 0 && regex.is_match(line) {
            for &(before, line) in &previous {
                if before > shown && !print(output, before, line, '-') {
                    return false;
                }
            }
            if !print(output, number, line, ':') {
                return false;
            }
            shown = number;
            after = number + context;
            *remaining -= 1;
        } else if number <= after {
            if !print(output, number, line, '-') {
                return false;
            }
            shown = number;
        }
        if context > 0 {
            if previous.len() == context {
                previous.pop_front();
            }
            previous.push_back((number, line));
        }
    }
    *remaining > 0
}
