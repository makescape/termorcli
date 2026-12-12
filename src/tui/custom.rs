//! Markdown prompt commands from the user's and project's command directories.
use std::collections::BTreeMap;
use std::path::Path;

use super::dialog::{command_of, Choice};

pub struct Custom {
    body: String,
    description: String,
    project: bool,
    plugin: Option<String>,
}

pub fn commands(user: Option<&Path>, folder: Option<&Path>) -> BTreeMap<String, Custom> {
    let mut commands = BTreeMap::new();
    for (directory, project) in user
        .map(|path| (path.join("commands"), false))
        .into_iter()
        .chain(folder.map(|path| (path.join(".orcli/commands"), true)))
    {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        let mut paths: Vec<_> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        for path in paths {
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if name.is_empty() || name.contains(|ch: char| ch.is_whitespace() || ch.is_control()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (body, description) = prompt(&text);
            commands.insert(
                name.to_lowercase(),
                Custom {
                    body: body.to_owned(),
                    description: description.to_owned(),
                    project,
                    plugin: None,
                },
            );
        }
    }
    commands
}

fn prompt(text: &str) -> (&str, &str) {
    let mut lines = text.split_inclusive('\n');
    let mut body = text;
    let mut description = None;
    if let Some(first) = lines.next().filter(|line| line.trim_end() == "---") {
        let mut offset = first.len();
        for line in lines {
            offset += line.len();
            if line.trim_end() == "---" {
                body = &text[offset..];
                break;
            }
            if let Some(value) = line.trim().strip_prefix("description:") {
                let value = value.trim();
                description = Some(
                    value
                        .strip_prefix('"')
                        .and_then(|rest| rest.strip_suffix('"'))
                        .or_else(|| {
                            value
                                .strip_prefix('\'')
                                .and_then(|rest| rest.strip_suffix('\''))
                        })
                        .unwrap_or(value),
                );
            }
        }
    }
    if body.len() == text.len() {
        description = None;
    }
    (
        body,
        description.unwrap_or_else(|| body.lines().next().unwrap_or_default()),
    )
}

impl Custom {
    pub fn from_plugin(plugin: &str, text: &str) -> Self {
        let (body, description) = prompt(text);
        Self {
            body: body.to_owned(),
            description: description.to_owned(),
            project: false,
            plugin: Some(plugin.to_owned()),
        }
    }

    pub fn choice(&self, name: &str) -> Choice {
        let mut hint = self.description.clone();
        for note in [
            self.project
                .then_some(tr!("project", "projet"))
                .map(str::to_owned),
            self.plugin
                .as_deref()
                .map(|name| trf!("plugin {name}", "plugin {name}")),
            command_of(name)
                .is_some()
                .then_some(tr!("built-in name reserved", "nom intégré réservé"))
                .map(str::to_owned),
        ]
        .into_iter()
        .flatten()
        {
            if !hint.is_empty() {
                hint.push_str(" · ");
            }
            hint.push_str(&note);
        }
        Choice::new(&format!("custom:{name}"), &format!("/{name}"), &hint)
    }

    pub fn expand(&self, arguments: &str) -> Result<String, &'static str> {
        let words = words(arguments)?;
        let mut remaining = self.body.as_str();
        let mut draft = String::new();
        while let Some((before, after)) = remaining.split_once('$') {
            draft.push_str(before);
            if let Some(rest) = after
                .strip_prefix("ARGUMENTS")
                .filter(|rest| !rest.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_'))
            {
                draft.push_str(arguments);
                remaining = rest;
                continue;
            }
            let end = after.bytes().take_while(u8::is_ascii_digit).count();
            if end == 0 {
                draft.push('$');
            } else if let Some(word) = after[..end]
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| words.get(index))
            {
                draft.push_str(word);
            }
            remaining = &after[end..];
        }
        draft.push_str(remaining);
        Ok(draft)
    }
}

pub fn words(text: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut word = None::<String>;
    let mut quote = None;
    for ch in text.chars() {
        match quote {
            Some(delimiter) if ch == delimiter => quote = None,
            Some(_) => word.get_or_insert_with(String::new).push(ch),
            None if matches!(ch, '\'' | '"') && word.is_none() => {
                quote = Some(ch);
                word = Some(String::new());
            }
            None if ch.is_whitespace() => words.extend(word.take()),
            None => word.get_or_insert_with(String::new).push(ch),
        }
    }
    if quote.is_some() {
        return Err(tr!(
            "close the quoted argument",
            "ferme l’argument entre guillemets"
        ));
    }
    words.extend(word);
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{self, Lang};

    #[test]
    fn expands_complete_argument_names_and_indexes() {
        for (body, arguments, expected) in [
            ("$1:$2:$0", "", "::"),
            (
                "$ARGUMENTS<$1><$2>",
                "'one two' \"\"",
                "'one two' \"\"<one two><>",
            ),
            ("$10/$1/$11", "a b c d e f g h i j", "j/a/"),
            ("$ARGUMENTS_X $", "one", "$ARGUMENTS_X $"),
        ] {
            let custom = Custom {
                body: body.into(),
                description: String::new(),
                project: false,
                plugin: None,
            };
            assert_eq!(custom.expand(arguments).unwrap(), expected, "{body}");
        }
        let malformed = "---\ndescription: hidden\nbody";
        assert_eq!(prompt(malformed), (malformed, "---"));
        for (lang, expected) in [
            (Lang::Fr, "ferme l’argument entre guillemets"),
            (Lang::En, "close the quoted argument"),
        ] {
            i18n::with(lang, || assert_eq!(words("'not closed"), Err(expected)));
        }
    }
}
