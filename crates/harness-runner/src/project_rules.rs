//! **The project's instruction files, given to every agent step.**
//!
//! Each repository's `AGENTS.md` / `CLAUDE.md` holds the rules a contributor
//! gets wrong on their first day: how to verify a change, which layer owns
//! what. An agent CLI only finds them on its own from its working directory,
//! and in a multi-repo run that is the container holding the checkouts, which
//! has none. So the runner puts them in front of the task itself:
//!
//! - the **root** instruction files of each repo (and the harness-wide ones in
//!   `~/.harness/`) in full, capped at [`MAX_INLINED_BYTES`];
//! - the **area** instruction files deeper in each repo (`apps/web/CLAUDE.md`,
//!   `packages/api/AGENTS.md`) by path, with the rule to read the ones on the
//!   path of a file before changing it. Inlining every one would fill a
//!   monorepo's prompt with rules for code the step never touches.
//!
//! `AGENTS.override.md` replaces what came before it at its level, as the
//! project-rules docs describe.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The most of the root files' text put into one prompt. Past it the text is
/// cut, and the block says so, so an agent knows to read the rest.
pub const MAX_INLINED_BYTES: usize = 32 * 1024;

/// How many area files are listed; past it the list says how many it left out.
const MAX_AREA_FILES: usize = 100;

/// How deep the search for area files goes below a repo's root.
const MAX_DEPTH: usize = 6;

/// Folders that hold no rules of the project's own: dependencies, build
/// output, caches.
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    ".next",
    ".turbo",
    "vendor",
    "bin",
    "obj",
    ".venv",
    "venv",
    "__pycache__",
    ".harness",
    "coverage",
];

const RULE_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
const OVERRIDE_FILE: &str = "AGENTS.override.md";

/// One repository the step can work in: its folder as the agent should name
/// it (`""` for a single-repo run, where the repo is the working directory),
/// and where it is on disk.
struct Repo {
    label: String,
    dir: PathBuf,
}

/// The block to put before a step's task, or `""` when the project has no
/// instruction files at all.
///
/// `skip_root_claude_md`: the agent loads the working directory's
/// `CLAUDE.md` by itself (Claude Code in a single-repo run), so inlining it
/// again would only repeat it.
pub fn preamble(
    workspace: &Path,
    env: &HashMap<String, String>,
    skip_root_claude_md: bool,
) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    preamble_with_home(workspace, env, home.as_deref(), skip_root_claude_md)
}

fn preamble_with_home(
    workspace: &Path,
    env: &HashMap<String, String>,
    home: Option<&Path>,
    skip_root_claude_md: bool,
) -> String {
    let repos = repos(workspace, env);
    let multi = repos.iter().any(|r| !r.label.is_empty());

    // The text inlined, in order: harness-wide first, then each repo's root.
    let mut inlined: Vec<(String, String)> = Vec::new();
    if let Some(home) = home {
        let dir = home.join(".harness");
        for (name, text) in root_files(&dir, false) {
            inlined.push((format!("~/.harness/{name}"), text));
        }
    }
    let mut areas: Vec<String> = Vec::new();
    for repo in &repos {
        // In a multi-repo run no agent finds a repo's root file by itself,
        // whatever its CLI.
        let skip = skip_root_claude_md && !multi;
        for (name, text) in root_files(&repo.dir, skip) {
            inlined.push((display(&repo.label, &name), text));
        }
        for rel in area_files(&repo.dir) {
            areas.push(display(&repo.label, &rel));
        }
    }
    if inlined.is_empty() && areas.is_empty() {
        return String::new();
    }

    let mut out = String::from(
        "## Project rules (from the repositories' instruction files)\n\n\
         These are the project's own rules for anyone changing it. They apply to \
         this step: follow them over your defaults.",
    );
    let mut budget = MAX_INLINED_BYTES;
    for (path, text) in &inlined {
        out.push_str(&format!("\n\n### `{path}`\n\n"));
        let text = text.trim();
        if text.len() <= budget {
            out.push_str(text);
            budget -= text.len();
        } else {
            out.push_str(cut(text, budget));
            out.push_str(&format!(
                "\n\n… (cut here: the project rules are capped at {} KB per step. \
                 Read `{path}` for the rest.)",
                MAX_INLINED_BYTES / 1024
            ));
            budget = 0;
        }
    }
    if !areas.is_empty() {
        let shown = areas.len().min(MAX_AREA_FILES);
        out.push_str(
            "\n\n### Area rules\n\nThese folders have rules of their own. Before you \
             change a file, read each of these in a folder that contains it: they \
             hold that code's known traps.\n\n",
        );
        out.push_str(
            &areas[..shown]
                .iter()
                .map(|a| format!("- `{a}`"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        if areas.len() > shown {
            out.push_str(&format!(
                "\n- … and {} more: list them with `find . -name AGENTS.md -o -name CLAUDE.md`",
                areas.len() - shown
            ));
        }
    }
    out
}

/// The repositories of this run: each folder in `HARNESS_REPOS`, or the
/// working directory itself.
fn repos(workspace: &Path, env: &HashMap<String, String>) -> Vec<Repo> {
    let from_env: Vec<Repo> = env
        .get("HARNESS_REPOS")
        .and_then(|raw| serde_json::from_str::<Vec<serde_json::Value>>(raw).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r.get("folder").and_then(|f| f.as_str()))
        .filter(|f| !f.is_empty() && !f.contains(".."))
        .map(|f| Repo {
            label: f.trim_end_matches('/').to_string(),
            dir: workspace.join(f),
        })
        .collect();
    if from_env.is_empty() {
        vec![Repo {
            label: String::new(),
            dir: workspace.to_path_buf(),
        }]
    } else {
        from_env
    }
}

/// The instruction files at the top of `dir`, by name, in order. An
/// `AGENTS.override.md` there stands for all of them.
fn root_files(dir: &Path, skip_claude_md: bool) -> Vec<(String, String)> {
    if let Some(text) = read(&dir.join(OVERRIDE_FILE)) {
        return vec![(OVERRIDE_FILE.to_string(), text)];
    }
    RULE_FILES
        .iter()
        .filter(|name| !(skip_claude_md && **name == "CLAUDE.md"))
        .filter_map(|name| read(&dir.join(name)).map(|t| (name.to_string(), t)))
        .collect()
}

/// Instruction files below the root of `repo`, as paths relative to it,
/// sorted so the prompt is the same from run to run (and caches).
fn area_files(repo: &Path) -> Vec<String> {
    let mut found = Vec::new();
    walk(repo, repo, 0, &mut found);
    found.sort();
    found
}

fn walk(root: &Path, dir: &Path, depth: usize, found: &mut Vec<String>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // No symlinks: a link out of the repo would list someone else's rules.
        if kind.is_dir() {
            if !SKIP_DIRS.contains(&name.as_ref()) {
                walk(root, &entry.path(), depth + 1, found);
            }
        } else if kind.is_file()
            && depth > 0
            && (RULE_FILES.contains(&name.as_ref()) || name == OVERRIDE_FILE)
        {
            if let Ok(rel) = entry.path().strip_prefix(root) {
                found.push(rel.to_string_lossy().into_owned());
            }
        }
    }
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .filter(|t| !t.trim().is_empty())
}

fn display(repo_label: &str, rel: &str) -> String {
    if repo_label.is_empty() {
        rel.to_string()
    } else {
        format!("{repo_label}/{rel}")
    }
}

/// The longest prefix of `text` no longer than `max` bytes, cut on a
/// character boundary.
fn cut(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn multi_env(folders: &[&str]) -> HashMap<String, String> {
        let repos: Vec<serde_json::Value> = folders
            .iter()
            .map(|f| serde_json::json!({ "folder": f, "url": "u" }))
            .collect();
        HashMap::from([(
            "HARNESS_REPOS".to_string(),
            serde_json::to_string(&repos).unwrap(),
        )])
    }

    #[test]
    fn nothing_to_say_without_instruction_files() {
        let ws = tempfile::tempdir().unwrap();
        assert_eq!(
            preamble_with_home(ws.path(), &HashMap::new(), None, false),
            ""
        );
    }

    #[test]
    fn a_multi_repo_run_gets_each_repos_root_rules_and_its_area_files() {
        let ws = tempfile::tempdir().unwrap();
        write(&ws.path().join("frontend/CLAUDE.md"), "Run pnpm verify.");
        write(&ws.path().join("frontend/apps/web/CLAUDE.md"), "web rules");
        write(
            &ws.path().join("frontend/node_modules/x/CLAUDE.md"),
            "not ours",
        );
        write(&ws.path().join("backend/AGENTS.md"), "Use dotnet format.");
        write(&ws.path().join("backend/src/Api/AGENTS.md"), "api rules");
        let block = preamble_with_home(
            ws.path(),
            &multi_env(&["frontend", "backend"]),
            None,
            // Claude, but not in the repo: its CLI finds none of these.
            true,
        );
        assert!(
            block.contains("### `frontend/CLAUDE.md`\n\nRun pnpm verify."),
            "{block}"
        );
        assert!(
            block.contains("### `backend/AGENTS.md`\n\nUse dotnet format."),
            "{block}"
        );
        // Area files by path only, outside src/ too, dependencies left out.
        assert!(block.contains("- `frontend/apps/web/CLAUDE.md`"), "{block}");
        assert!(block.contains("- `backend/src/Api/AGENTS.md`"), "{block}");
        assert!(!block.contains("web rules") && !block.contains("api rules"));
        assert!(!block.contains("node_modules"), "{block}");
    }

    #[test]
    fn a_claude_step_in_one_repo_is_not_given_the_claude_md_it_already_loads() {
        let ws = tempfile::tempdir().unwrap();
        write(&ws.path().join("CLAUDE.md"), "claude rules");
        write(&ws.path().join("AGENTS.md"), "agents rules");
        let claude = preamble_with_home(ws.path(), &HashMap::new(), None, true);
        assert!(!claude.contains("claude rules") && claude.contains("agents rules"));
        let other = preamble_with_home(ws.path(), &HashMap::new(), None, false);
        assert!(other.contains("claude rules") && other.contains("agents rules"));
    }

    #[test]
    fn an_override_stands_for_the_files_beside_it() {
        let ws = tempfile::tempdir().unwrap();
        write(&ws.path().join("AGENTS.md"), "base");
        write(&ws.path().join("AGENTS.override.md"), "only this");
        let block = preamble_with_home(ws.path(), &HashMap::new(), None, false);
        assert!(
            block.contains("only this") && !block.contains("base"),
            "{block}"
        );
    }

    #[test]
    fn harness_wide_rules_come_first() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write(&home.path().join(".harness/AGENTS.md"), "everywhere");
        write(&ws.path().join("AGENTS.md"), "here");
        let block = preamble_with_home(ws.path(), &HashMap::new(), Some(home.path()), false);
        let (a, b) = (
            block.find("everywhere").unwrap(),
            block.find("here").unwrap(),
        );
        assert!(a < b, "{block}");
    }

    #[test]
    fn the_inlined_text_is_capped_on_a_character_boundary() {
        let ws = tempfile::tempdir().unwrap();
        // Two bytes per char, so the cap lands inside one unless cut with care.
        write(&ws.path().join("AGENTS.md"), &"é".repeat(MAX_INLINED_BYTES));
        let block = preamble_with_home(ws.path(), &HashMap::new(), None, false);
        assert!(block.contains("cut here"), "the cut is said, not silent");
        assert!(block.len() < MAX_INLINED_BYTES + 1024);
    }

    #[test]
    fn a_folder_path_cannot_leave_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        write(&ws.path().join("AGENTS.md"), "root");
        let env = multi_env(&["../elsewhere"]);
        // The bad entry is ignored, so this falls back to the working directory.
        let block = preamble_with_home(ws.path(), &env, None, false);
        assert!(block.contains("root"), "{block}");
    }
}
