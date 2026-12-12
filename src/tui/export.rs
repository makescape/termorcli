use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::transcript::{Item, Transcript};

#[derive(Debug, Clone, PartialEq)]
pub struct Export {
    pub path: PathBuf,
    format: Format,
    force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Format {
    #[default]
    Markdown,
    Json,
    Html,
}

impl Export {
    pub fn parse(args: &str, task: &str, folder: &Path) -> Result<Self, &'static str> {
        let mut path = None;
        let mut format = Format::Markdown;
        let mut force = false;
        let mut flags = true;
        for word in super::custom::words(args)? {
            match word.as_str() {
                "--json" if flags && format != Format::Html => format = Format::Json,
                "--html" if flags && format != Format::Json => format = Format::Html,
                "--force" if flags => force = true,
                "--" if flags => flags = false,
                path_word
                    if !path_word.is_empty()
                        && path.is_none()
                        && !(flags && path_word.starts_with("--")) =>
                {
                    path = Some(word);
                }
                _ => {
                    return Err(tr!(
                        "Usage: /export [--json|--html] [--force] [path]",
                        "Utilisation : /exporter [--json|--html] [--force] [chemin]"
                    ))
                }
            }
        }
        Ok(Self::with_format(
            task,
            folder,
            path.as_deref().map(Path::new),
            format,
            force,
        ))
    }

    pub fn new(task: &str, folder: &Path, path: Option<&Path>, json: bool, force: bool) -> Self {
        let format = if json { Format::Json } else { Format::Markdown };
        Self::with_format(task, folder, path, format, force)
    }

    fn with_format(
        task: &str,
        folder: &Path,
        path: Option<&Path>,
        format: Format,
        force: bool,
    ) -> Self {
        let suffix = match format {
            Format::Markdown => "md",
            Format::Json => "json",
            Format::Html => "html",
        };
        Self {
            path: path.map_or_else(
                || folder.join(format!("{task}.{suffix}")),
                |path| folder.join(path),
            ),
            format,
            force,
        }
    }

    pub fn write(&self, entries: &Value) -> io::Result<()> {
        let body = match self.format {
            Format::Json => serde_json::to_string_pretty(entries).map_err(io::Error::other)? + "\n",
            Format::Markdown => render(entries, false),
            Format::Html => render(entries, true),
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(self.force)
            .truncate(self.force)
            .create_new(!self.force)
            .open(&self.path)?;
        file.write_all(body.as_bytes())
    }
}

fn render(entries: &Value, html: bool) -> String {
    let mut transcript = Transcript::default();
    transcript.history(entries, None);
    let mut out = String::new();
    if html {
        let lang = if crate::i18n::lang() == crate::i18n::Lang::En {
            "en"
        } else {
            "fr"
        };
        let title = tr!("orcli session", "Session orcli");
        let _ = write!(
            out,
            r#"<!doctype html>
<html lang="{lang}">
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
  :root {{ color-scheme: light dark; font-family: system-ui, sans-serif; }}
  main {{ max-width: 76ch; margin: 2rem auto; padding: 0 1rem; }}
  pre {{ white-space: pre-wrap; overflow-wrap: anywhere; font: inherit; }}
</style>
<main>
<h1>{title}</h1>
"#
        );
    }
    let message = |out: &mut String, role: &str, text: &str| {
        if html {
            let _ = writeln!(
                out,
                "<section><h2>{role}</h2><pre>{}</pre></section>",
                escaped(text)
            );
        } else {
            let _ = writeln!(out, "## {role}\n\n{text}\n");
        }
    };
    for item in transcript.items {
        match item {
            Item::User(text) => message(&mut out, tr!("User", "Utilisateur"), &text),
            Item::Assistant { text, .. } => message(&mut out, "Assistant", &text),
            Item::Plan(text) => message(&mut out, "Plan", &text),
            Item::Tool(tool) => {
                let title = if tool.target.is_empty() {
                    tool.name
                } else {
                    format!("{} · {}", tool.name, tool.target)
                };
                let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
                let state = match tool.status.as_deref() {
                    Some("ok") => tr!("done", "terminé"),
                    Some("error") => tr!("failed", "échoué"),
                    Some(state) => state,
                    None => tr!("running", "en cours"),
                };
                if html {
                    let _ = writeln!(out, "<p>{} ({})</p>", escaped(&title), escaped(state));
                } else {
                    let _ = writeln!(out, "- {title} ({state})");
                }
            }
            _ => {}
        }
    }
    if html {
        out.push_str("</main>\n</html>\n");
    }
    out
}

fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{self, Lang};
    use serde_json::json;

    #[test]
    fn quoted_export_paths_and_markdown_work_in_both_languages() {
        let directory = tempfile::tempdir().unwrap();
        let entries = json!([
            {"role": "user", "content": [{"type": "text", "text": "Question"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "Reply"}]},
        ]);
        for (lang, user, usage) in [
            (
                Lang::En,
                "User",
                "Usage: /export [--json|--html] [--force] [path]",
            ),
            (
                Lang::Fr,
                "Utilisateur",
                "Utilisation : /exporter [--json|--html] [--force] [chemin]",
            ),
        ] {
            i18n::with(lang, || {
                let export = Export::parse(
                    r#"--force -- "--notes test.md""#,
                    "desk-a",
                    directory.path(),
                )
                .unwrap();
                assert_eq!(export.path, directory.path().join("--notes test.md"));
                export.write(&entries).unwrap();
                assert_eq!(
                    std::fs::read_to_string(&export.path).unwrap(),
                    format!("## {user}\n\nQuestion\n\n## Assistant\n\nReply\n\n")
                );
                assert_eq!(
                    Export::parse("--unsupported bad.md", "desk-a", directory.path()),
                    Err(usage)
                );
                assert!(!directory.path().join("bad.md").exists());
                let missing =
                    Export::parse("'missing parent/file.md'", "desk-a", directory.path()).unwrap();
                assert_eq!(
                    missing.write(&entries).unwrap_err().kind(),
                    io::ErrorKind::NotFound
                );
            });
        }
    }

    #[test]
    fn html_export_writes_a_standalone_file_with_inert_transcript_text() {
        let directory = tempfile::tempdir().unwrap();
        let export = Export::parse("--html", "desk-a", directory.path()).unwrap();
        assert_eq!(export.path, directory.path().join("desk-a.html"));
        let entries = json!([
            {"role": "user", "content": [{"type": "text", "text": "<script>alert(1)</script> & é"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "</pre><img src=x>"}]},
        ]);
        export.write(&entries).unwrap();
        let html = std::fs::read_to_string(&export.path).unwrap();
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("default-src 'none'"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; é"));
        assert!(html.contains("&lt;/pre&gt;&lt;img src=x&gt;"));
        assert!(!html.contains("<script") && !html.contains("<img"));
        assert_eq!(
            export.write(&entries).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(Export::parse("--json --html", "desk-a", directory.path()).is_err());
    }
}
