//! Resolve a headless review's Git scope before opening a daemon connection.
use crate::{run_turn, say, Options};
use serde::Serialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const REVIEW_PROMPT: &str = "Review only the scope below. Inspect the changes and relevant
surrounding code without modifying files. Report actionable findings from most to least
severe, with the file and line, what can go wrong, and when. If you find no issues, say so.";

pub fn prompt(scope: &str) -> String {
    format!("{REVIEW_PROMPT}\n\nScope: {scope}")
}

#[derive(Debug, PartialEq)]
pub enum Target {
    Base(String),
    Commit(String),
    Uncommitted,
    Custom(String),
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Scope {
    Base {
        base: String,
        #[serde(rename = "mergeBase")]
        merge_base: String,
        head: String,
    },
    Commit {
        commit: String,
    },
    Uncommitted,
    Custom {
        #[serde(skip)]
        instructions: String,
    },
}

impl Scope {
    fn instructions(&self) -> String {
        match self {
            Self::Base {
                merge_base, head, ..
            } => format!(
                "Only the committed changes from merge base {merge_base} to {head}. Inspect with \
                 `git diff --no-ext-diff --no-textconv {merge_base} {head} --`. Read committed \
                 context at {head} so local edits do not affect the review."
            ),
            Self::Commit { commit } => format!(
                "Only Git commit {commit}. Inspect with `git show --root --diff-merges=first-parent \
                 --no-ext-diff --no-textconv {commit} --`. Read surrounding code at {commit}."
            ),
            Self::Uncommitted => "Uncommitted changes: staged (`git diff --cached --`), unstaged \
                (`git diff --`) and untracked files (`git ls-files --others --exclude-standard`)."
                .to_owned(),
            Self::Custom { instructions } => instructions.clone(),
        }
    }
}

pub fn run(options: &Options, target: &Target) -> u8 {
    let resolved = std::env::current_dir()
        .map_err(|e| trf!("current folder: {e}", "dossier courant : {e}"))
        .and_then(|folder| resolve(&folder, target));
    let (root, scope, has_changes) = match resolved {
        Ok(resolved) => resolved,
        Err(error) => {
            report_error(options, "invalid_scope", None, &error);
            return 2;
        }
    };
    if !has_changes {
        let result = tr!("No uncommitted changes.", "Aucun changement non commité.");
        if options.json {
            write_status("no_changes", Some(&scope), Some(result), None);
        } else {
            say(result);
        }
        return 0;
    }
    match run_turn(options, prompt(&scope.instructions()), root, Some(&scope)) {
        Ok(code) => code,
        Err(error) => {
            report_error(options, "failed", Some(&scope), &error);
            1
        }
    }
}

fn report_error(options: &Options, status: &str, scope: Option<&Scope>, error: &str) {
    if options.json {
        write_status(status, scope, None, Some(error));
    } else {
        eprintln!("{}", trf!("error: {error}", "erreur : {error}"));
    }
}

pub fn write_status(
    status: &str,
    scope: Option<&Scope>,
    result: Option<&str>,
    error: Option<&str>,
) {
    say(json!({
        "status": status, "scope": scope, "isError": error.is_some(),
        "result": result, "error": error,
    }));
}

fn resolve(folder: &Path, target: &Target) -> Result<(PathBuf, Scope, bool), String> {
    let root = worktree_root(folder)?;
    let scope = match target {
        Target::Base(reference) => {
            let base = commit(&root, reference)?;
            let head = commit(&root, "HEAD")?;
            let bases = git(&root, &["merge-base", "--all", &base, &head]).map_err(|error| {
                trf!(
                    "No merge base with {reference:?}: {error}",
                    "Aucune base commune avec {reference:?} : {error}"
                )
            })?;
            let bases = String::from_utf8_lossy(&bases.stdout);
            let mut bases = bases.lines();
            let merge_base = bases
                .next()
                .filter(|_| bases.next().is_none())
                .ok_or_else(|| {
                    trf!(
                        "No unique merge base with {reference:?}",
                        "Pas de base commune unique avec {reference:?}"
                    )
                })?;
            Scope::Base {
                base,
                merge_base: merge_base.to_owned(),
                head,
            }
        }
        Target::Commit(reference) => Scope::Commit {
            commit: commit(&root, reference)?,
        },
        Target::Uncommitted => {
            let status = git(
                &root,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ],
            )?;
            return Ok((root, Scope::Uncommitted, !status.stdout.is_empty()));
        }
        Target::Custom(instructions) => Scope::Custom {
            instructions: instructions.clone(),
        },
    };
    Ok((root, scope, true))
}

pub(crate) fn worktree_root(folder: &Path) -> Result<PathBuf, String> {
    let output = git(folder, &["rev-parse", "--show-toplevel"])?;
    let root = std::str::from_utf8(&output.stdout).map_err(|_| {
        tr!(
            "The Git worktree path is not valid UTF-8",
            "Le chemin du worktree Git n’est pas en UTF-8 valide"
        )
        .to_owned()
    })?;
    Ok(PathBuf::from(root.strip_suffix('\n').unwrap_or(root)))
}

fn commit(root: &Path, reference: &str) -> Result<String, String> {
    let resolve = |revision: &str| {
        git(
            root,
            &["rev-parse", "--verify", "--end-of-options", revision],
        )
        .and_then(|output| {
            // Git can exit successfully after warning that a short name matches several refs.
            if output.stderr.is_empty() {
                Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
            } else {
                Err(String::from_utf8_lossy(&output.stderr)
                    .trim_end()
                    .to_owned())
            }
        })
    };
    // Peel the resolved ID so a rev:path expression cannot interpret ^{commit} as a path suffix.
    resolve(reference)
        .and_then(|oid| resolve(&format!("{oid}^{{commit}}")))
        .map_err(|error| {
            trf!(
                "Invalid or ambiguous Git commit reference {reference:?}: {error}",
                "Référence de commit Git invalide ou ambiguë {reference:?} : {error}"
            )
        })
}

fn git(folder: &Path, args: &[&str]) -> Result<Output, String> {
    // Status can refresh the index by default. Scope validation must leave it untouched.
    let output = Command::new("git")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.warnAmbiguousRefs=true",
        ])
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(args)
        .current_dir(folder)
        .output()
        .map_err(|e| trf!("could not run Git: {e}", "impossible de lancer Git : {e}"))?;
    if output.status.success() {
        return Ok(output);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    if error.is_empty() {
        let status = output.status;
        Err(trf!("Git failed ({status})", "Git a échoué ({status})"))
    } else {
        Err(error.trim_end().to_owned())
    }
}
