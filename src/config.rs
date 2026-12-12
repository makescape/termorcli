//! The file's defaults and the selected profile, before explicit command-line options.
use crate::{
    i18n, install,
    tui::{chrome, keymap, theme},
    EFFORTS, MODES,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const PROJECT_SYSTEM_FILE: &str = ".orcli/system.json";
const PROJECT_CONFIG_FILE: &str = ".orcli/config.json";

#[derive(Debug, Deserialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProjectSystem {
    id: String,
    digest: String,
}

impl ProjectSystem {
    pub fn require_support(status: &Value) -> Result<(), String> {
        if status["systemDigestProtocol"].as_u64() == Some(1) {
            return Ok(());
        }
        Err(trf!(
            "{PROJECT_SYSTEM_FILE} requires a harness that supports exact system digests",
            "{PROJECT_SYSTEM_FILE} exige un harness qui prend en charge les empreintes exactes des systèmes"
        ))
    }

    pub fn put(&self, params: &mut Value) {
        params["system"] = Value::String(self.id.clone());
        params["systemDigest"] = Value::String(self.digest.clone());
    }
}

/// Read from the current Git worktree, or from the working folder outside Git.
pub fn project_system(folder: &Path) -> Result<Option<ProjectSystem>, String> {
    let root = crate::review::worktree_root(folder).unwrap_or_else(|_| folder.to_owned());
    let path = root.join(PROJECT_SYSTEM_FILE);
    let failed = |error: std::io::Error| invalid(&path, "$", &error.to_string());
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(invalid(
                &path,
                "$",
                tr!("expected a regular file", "fichier ordinaire attendu"),
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    }
    let text = std::fs::read_to_string(&path).map_err(failed)?;
    let system: ProjectSystem =
        serde_json::from_str(&text).map_err(|error| invalid(&path, "$", &error.to_string()))?;
    if system.id.trim().is_empty() {
        return Err(invalid(
            &path,
            "id",
            tr!("expected a package ID", "identifiant de paquet attendu"),
        ));
    }
    if system.digest.len() != 64
        || !system
            .digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid(
            &path,
            "digest",
            tr!(
                "expected the full SHA-256 digest in lowercase hexadecimal",
                "empreinte SHA-256 complète en hexadécimal minuscule attendue"
            ),
        ));
    }
    Ok(Some(system))
}

#[derive(Default)]
pub struct Defaults {
    pub engine: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub lang: Option<i18n::Lang>,
    pub chrome: chrome::Settings,
}

pub fn path() -> Result<PathBuf, String> {
    Ok(install::user()?.join("config.json"))
}

#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct Origins {
    pub user: Option<PathBuf>,
    pub project: Option<PathBuf>,
    pub profile: Option<String>,
    pub settings: BTreeMap<String, PathBuf>,
}

pub fn project_path(folder: &Path) -> PathBuf {
    crate::review::worktree_root(folder)
        .unwrap_or_else(|_| folder.to_owned())
        .join(PROJECT_CONFIG_FILE)
}

#[cfg(test)]
fn load(path: &Path, profile: Option<&str>) -> Result<Defaults, String> {
    resolve(Some(path), None, profile).map(|(defaults, _)| defaults)
}

fn read_file(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|error| invalid(path, "$", &error.to_string()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(error) => Err(invalid(path, "$", &error.to_string())),
    }
}

/// Read the user defaults, a local project, then the selected user profile.
pub fn resolve(
    user: Option<&Path>,
    project: Option<&Path>,
    profile: Option<&str>,
) -> Result<(Defaults, Origins), String> {
    let mut defaults = Defaults::default();
    let mut origins = Origins {
        user: user.map(Path::to_owned),
        project: project.map(Path::to_owned),
        profile: profile.map(str::to_owned),
        ..Origins::default()
    };
    let mut selected = None;
    if let Some(path) = user {
        let file = read_file(path)?;
        let root = object(&file, path, "$")?;
        defaults = read_layer(root, path, None, path.parent())?;
        origins.record(path, root);
        if let Some(profiles) = root.get("profiles") {
            for (name, value) in object(profiles, path, "profiles")? {
                let key = format!("profiles.{name}");
                let layer = object(value, path, &key)?;
                let choices = read_layer(layer, path, Some(name), path.parent())?;
                if profile == Some(name.as_str()) {
                    selected = Some((choices, path, layer.clone()));
                }
            }
        }
        if let Some(name) = profile.filter(|_| selected.is_none()) {
            return Err(invalid(
                path,
                &format!("profiles.{name}"),
                tr!("unknown profile", "profil inconnu"),
            ));
        }
    }

    let mut keys_from = user;
    if let Some(path) = project {
        let file = read_file(path)?;
        let root = object(&file, path, "$")?;
        let project_only = |key| {
            invalid(
                path,
                key,
                tr!(
                    "allowed only in user configuration",
                    "réservé à la configuration utilisateur"
                ),
            )
        };
        for key in ["profiles", "notify", "hooks", "updates"] {
            if root.contains_key(key) {
                return Err(project_only(key));
            }
        }
        let choices = read_layer(root, path, None, user.and_then(Path::parent))?;
        if choices.mode.as_deref() == Some("full")
            || (choices.mode.as_deref() == Some("auto") && defaults.mode.as_deref() == Some("plan"))
        {
            return Err(invalid(
                path,
                "mode",
                tr!(
                    "project settings cannot widen permissions",
                    "les réglages du projet ne peuvent pas élargir les permissions"
                ),
            ));
        }
        if choices.chrome.update == Some(crate::upgrade::Policy::Auto) {
            return Err(project_only("update"));
        }
        if !choices.chrome.keys.is_empty() {
            keys_from = Some(path);
        }
        defaults.overlay(choices);
        origins.record(path, root);
    }
    if let Some((choices, path, layer)) = selected {
        if !choices.chrome.keys.is_empty() {
            keys_from = Some(path);
        }
        defaults.overlay(choices);
        origins.record(path, &layer);
    }
    if let Some(path) = keys_from {
        keymap::Keys::new(&defaults.chrome.keys)
            .validate(false)
            .map_err(|why| invalid(path, "keys", &why))?;
    }
    Ok((defaults, origins))
}

impl Origins {
    fn record(&mut self, path: &Path, layer: &Map<String, Value>) {
        for (key, value) in layer {
            if key == "keys" {
                if let Some(keys) = value.as_object() {
                    for action in keys.keys() {
                        self.settings
                            .insert(format!("keys.{action}"), path.to_owned());
                    }
                }
            } else if key == "updates" {
                if value.get("channel").is_some() {
                    self.settings
                        .insert("updates.channel".into(), path.to_owned());
                }
            } else if key != "profiles" {
                self.settings.insert(key.clone(), path.to_owned());
            }
        }
    }
}

impl Defaults {
    fn overlay(&mut self, layer: Self) {
        macro_rules! prefer {
            ($base:expr, $new:expr; $($field:ident),+ $(,)?) => {
                $(if $new.$field.is_some() {
                    $base.$field = $new.$field;
                })+
            };
        }
        prefer!(self, layer; engine, model, effort, mode, lang);
        prefer!(self.chrome, layer.chrome;
            alerts, notify, hooks, terminal_title, theme, reduced_motion, mouse, queue_during_turn, vim,
            composer_context, status_line, timestamps, density, snap_prompt_to_top, update, update_channel,
        );
        self.chrome.keys.extend(layer.chrome.keys);
    }
}

/// Sets `key` to `value` at the top of the file at `path`, keeping its other keys (in the
/// order `serde_json` writes them: alphabetical). A file that does not parse is left as it
/// is and the error says why; nothing is written when the value is already there. The new
/// text replaces the old one in one rename, so an interrupted write leaves the old file.
pub fn set(path: &Path, key: &str, value: Value) -> Result<(), String> {
    set_with_publish(path, key, value, |fresh, path| std::fs::rename(fresh, path))
}

fn set_with_publish(
    path: &Path,
    key: &str,
    value: Value,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let mut file: Value = match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|error| invalid(path, "$", &error.to_string()))?
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Value::Object(Map::new()),
        Err(error) => return Err(invalid(path, "$", &error.to_string())),
    };
    let Some(root) = file.as_object_mut() else {
        return Err(invalid(
            path,
            "$",
            tr!("expected an object", "objet attendu"),
        ));
    };
    if root.get(key) == Some(&value) {
        return Ok(());
    }
    root.insert(key.to_owned(), value);
    let mut text = serde_json::to_string_pretty(&file).expect("a JSON value serializes");
    text.push('\n');
    let failed = |error: std::io::Error| invalid(path, key, &error.to_string());
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(failed)?;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let fresh = path.with_extension(format!("json.{}.{unique}", std::process::id()));
    std::fs::write(&fresh, text).map_err(failed)?;
    publish(&fresh, path).map_err(|error| {
        let _ = std::fs::remove_file(&fresh);
        failed(error)
    })
}

fn object<'a>(value: &'a Value, path: &Path, key: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| invalid(path, key, tr!("expected an object", "objet attendu")))
}

fn read_layer(
    layer: &Map<String, Value>,
    path: &Path,
    profile: Option<&str>,
    user_root: Option<&Path>,
) -> Result<Defaults, String> {
    let mut defaults = Defaults::default();
    for (name, value) in layer {
        if name == "profiles" && profile.is_none() {
            continue;
        }
        let key = profile.map_or_else(
            || name.clone(),
            |profile| format!("profiles.{profile}.{name}"),
        );
        let text = || {
            value
                .as_str()
                .ok_or_else(|| invalid(path, &key, tr!("expected a string", "chaîne attendue")))
        };
        let choice = |allowed: &[&str]| {
            let value = text()?;
            if allowed.contains(&value) {
                return Ok(value.to_owned());
            }
            let allowed = allowed.join(", ");
            let why = trf!("expected one of {allowed}", "valeurs attendues : {allowed}");
            Err(invalid(path, &key, &why))
        };
        match name.as_str() {
            "engine" => defaults.engine = Some(text()?.to_owned()),
            "model" => defaults.model = Some(text()?.to_owned()),
            "effort" => defaults.effort = Some(choice(&EFFORTS)?),
            "mode" if value.as_str() == Some("ask") => defaults.mode = Some("auto".into()),
            "mode" => defaults.mode = Some(choice(&MODES)?),
            "alerts" => {
                defaults.chrome.alerts = match choice(&["desktop", "bell", "off"])?.as_str() {
                    "desktop" => Some(chrome::Alerts::Desktop),
                    "bell" => Some(chrome::Alerts::Bell),
                    _ => Some(chrome::Alerts::Off),
                };
            }
            "notify" => defaults.chrome.notify = Some(command(value, path, &key)?),
            "hooks" => {
                let mut hooks = chrome::Hooks::default();
                for (event, argv) in object(value, path, &key)? {
                    let event_key = format!("{key}.{event}");
                    let field = match event.as_str() {
                        "session_start" => &mut hooks.session_start,
                        "turn_end" => &mut hooks.turn_end,
                        _ => {
                            return Err(invalid(
                                path,
                                &event_key,
                                tr!("unknown client hook", "hook client inconnu"),
                            ))
                        }
                    };
                    *field = Some(command(argv, path, &event_key)?);
                }
                defaults.chrome.hooks = Some(hooks);
            }
            "terminal_title" => defaults.chrome.terminal_title = Some(boolean(value, path, &key)?),
            "theme" => {
                defaults.chrome.theme = Some(
                    theme::Preference::read(text()?, user_root)
                        .map_err(|why| invalid(path, &key, &why))?,
                );
            }
            "reduced_motion" => defaults.chrome.reduced_motion = Some(boolean(value, path, &key)?),
            "mouse" => defaults.chrome.mouse = Some(boolean(value, path, &key)?),
            "queue_during_turn" => {
                defaults.chrome.queue_during_turn = Some(boolean(value, path, &key)?)
            }
            "vim" => defaults.chrome.vim = Some(boolean(value, path, &key)?),
            "composer_context" => {
                defaults.chrome.composer_context = Some(boolean(value, path, &key)?)
            }
            "status_line" => {
                let items = value
                    .as_array()
                    .ok_or_else(|| invalid(path, &key, tr!("expected a list", "liste attendue")))?;
                let mut status = Vec::new();
                for item in items {
                    let name = item.as_str().ok_or_else(|| {
                        invalid(
                            path,
                            &key,
                            tr!("expected item names", "noms des éléments attendus"),
                        )
                    })?;
                    let field = chrome::StatusItem::parse(name).ok_or_else(|| {
                        invalid(
                            path,
                            &key,
                            &trf!("unknown item {name}", "élément inconnu {name}"),
                        )
                    })?;
                    status.push(field);
                }
                defaults.chrome.status_line = Some(status);
            }
            "timestamps" => defaults.chrome.timestamps = Some(boolean(value, path, &key)?),
            "density" => {
                let ids = chrome::Density::ALL.map(chrome::Density::id);
                defaults.chrome.density = chrome::Density::of(&choice(&ids)?);
            }
            "snap_prompt_to_top" => {
                defaults.chrome.snap_prompt_to_top = Some(boolean(value, path, &key)?)
            }
            "keys" => {
                for (action, value) in object(value, path, &key)? {
                    let name = format!("{key}.{action}");
                    let chord = value.as_str().ok_or_else(|| {
                        invalid(path, &name, tr!("expected a string", "chaîne attendue"))
                    })?;
                    let binding = keymap::override_key(action, chord)
                        .map_err(|why| invalid(path, &name, why))?;
                    defaults.chrome.keys.insert(action.to_owned(), binding);
                }
            }
            "updates" => {
                for (setting, value) in object(value, path, &key)? {
                    let field = format!("{key}.{setting}");
                    match setting.as_str() {
                        "channel" => {
                            defaults.chrome.update_channel = Some(
                                value
                                    .as_str()
                                    .and_then(crate::update::Channel::of)
                                    .ok_or_else(|| {
                                        invalid(
                                            path,
                                            &field,
                                            tr!(
                                                "expected stable or latest",
                                                "stable ou latest attendu"
                                            ),
                                        )
                                    })?,
                            );
                        }
                        _ => return Err(invalid(path, &field, tr!("unknown key", "clé inconnue"))),
                    }
                }
            }
            "update" => {
                defaults.chrome.update =
                    crate::upgrade::Policy::of(&choice(&crate::upgrade::Policy::NAMES)?);
            }
            "lang" => {
                defaults.lang = Some(i18n::parse(text()?).ok_or_else(|| {
                    invalid(
                        path,
                        &key,
                        tr!("expected en or fr", "langue attendue : en ou fr"),
                    )
                })?);
            }
            _ => return Err(invalid(path, &key, tr!("unknown key", "clé inconnue"))),
        }
    }
    Ok(defaults)
}

fn command(value: &Value, path: &Path, key: &str) -> Result<Vec<String>, String> {
    let wrong = || {
        invalid(
            path,
            key,
            tr!(
                "expected a program and string arguments",
                "programme et arguments texte attendus"
            ),
        )
    };
    let argv: Vec<String> = value
        .as_array()
        .ok_or_else(wrong)?
        .iter()
        .map(|arg| {
            arg.as_str()
                .filter(|arg| !arg.contains('\0'))
                .map(str::to_owned)
                .ok_or_else(wrong)
        })
        .collect::<Result<_, _>>()?;
    let Some(program) = argv.first().filter(|program| !program.trim().is_empty()) else {
        return Err(wrong());
    };
    let executable = Path::new(program);
    if !executable.is_absolute()
        && !matches!(
            executable.components().collect::<Vec<_>>().as_slice(),
            [std::path::Component::Normal(_)]
        )
    {
        return Err(invalid(
            path,
            key,
            tr!(
                "use an absolute path or a program on PATH",
                "utilise un chemin absolu ou un programme du PATH"
            ),
        ));
    }
    Ok(argv)
}

fn boolean(value: &Value, path: &Path, key: &str) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| invalid(path, key, tr!("expected a boolean", "booléen attendu")))
}

fn invalid(path: &Path, key: &str, why: &str) -> String {
    let path = path.display();
    trf!("{path}: {key}: {why}", "{path} : {key} : {why}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_system_requires_both_fields_when_the_declaration_exists() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project_system(dir.path()), Ok(None));
        let path = dir.path().join(PROJECT_SYSTEM_FILE);
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        for invalid in [
            r#"{"id":"example"}"#,
            r#"{"id":"","digest":"abc"}"#,
            r#"{"id":"example","digest":"abc"}"#,
        ] {
            std::fs::write(&path, invalid).unwrap();
            let error = project_system(dir.path()).unwrap_err();
            assert!(error.contains("system.json"), "{error}");
        }
    }

    #[test]
    fn project_defaults_sit_between_the_user_and_the_selected_profile() {
        let folder = tempfile::tempdir().unwrap();
        let user = folder.path().join("user.json");
        let project = project_path(folder.path());
        std::fs::create_dir(project.parent().unwrap()).unwrap();
        std::fs::write(
            &user,
            r#"{
            "engine": "user", "model": "user", "mode": "auto",
            "keys": {"commands": "f2"},
            "profiles": {"fixture": {"model": "profile", "effort": "high"}}
        }"#,
        )
        .unwrap();
        std::fs::write(&project, r#"{"engine": "project", "model": "project", "mode": "plan", "keys": {"editor": "f5"}}"#).unwrap();

        let (defaults, origins) = resolve(Some(&user), Some(&project), Some("fixture")).unwrap();
        assert_eq!(defaults.engine.as_deref(), Some("project"));
        assert_eq!(defaults.model.as_deref(), Some("profile"));
        assert_eq!(defaults.mode.as_deref(), Some("plan"));
        assert_eq!(defaults.effort.as_deref(), Some("high"));
        assert_eq!(origins.settings["engine"], project);
        assert_eq!(origins.settings["mode"], project);
        assert_eq!(origins.settings["model"], user);
        assert_eq!(origins.settings["effort"], user);
        assert_eq!(origins.settings["keys.commands"], user);
        assert_eq!(origins.settings["keys.editor"], project);
        assert_eq!(origins.profile.as_deref(), Some("fixture"));

        for (input, key) in [
            (r#"{"mode": "full"}"#, "mode"),
            (r#"{"update": "auto"}"#, "update"),
            (r#"{"notify": ["fixture"]}"#, "notify"),
            (r#"{"hooks": {"session_start": ["fixture"]}}"#, "hooks"),
            (r#"{"profiles": {}}"#, "profiles"),
            (r#"{"theme": true}"#, "theme"),
            (r#"{"composer_context": "on"}"#, "composer_context"),
            (r#"{"status_line": ["imaginary"]}"#, "status_line"),
        ] {
            std::fs::write(&project, input).unwrap();
            let Err(error) = resolve(Some(&user), Some(&project), None) else {
                panic!("{input} was accepted");
            };
            assert!(
                error.contains(&project.display().to_string()) && error.contains(key),
                "{error}"
            );
        }

        std::fs::write(&user, r#"{"mode": "plan"}"#).unwrap();
        std::fs::write(&project, r#"{"mode": "auto"}"#).unwrap();
        let Err(error) = resolve(Some(&user), Some(&project), None) else {
            panic!("a project widened the user's plan mode");
        };
        assert!(error.contains("mode") && error.contains(&project.display().to_string()));
    }

    #[test]
    fn the_update_setting_takes_opencode_s_three_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(&path, r#"{ "update": "auto" }"#).unwrap();
        let policy = load(&path, None).unwrap().chrome.update;
        assert_eq!(policy, Some(crate::upgrade::Policy::Auto));
        std::fs::write(&path, r#"{ "update": "sometimes" }"#).unwrap();
        let Err(error) = crate::i18n::with(crate::i18n::Lang::En, || load(&path, None)) else {
            panic!("an unknown update policy was accepted");
        };
        assert!(
            error.contains("update") && error.contains("notify, auto, disable"),
            "{error}"
        );
    }

    #[test]
    fn only_a_user_or_profile_can_select_latest_updates() {
        use crate::update::Channel;
        let folder = tempfile::tempdir().unwrap();
        let user = folder.path().join("config.json");
        let project = folder.path().join("project.json");
        std::fs::write(
            &user,
            r#"{
            "updates":{"channel":"stable"},
            "profiles":{"preview":{"updates":{"channel":"latest"}}}
        }"#,
        )
        .unwrap();
        assert_eq!(
            load(&user, None).unwrap().chrome.update_channel,
            Some(Channel::Stable)
        );
        let (settings, origins) = resolve(Some(&user), None, Some("preview")).unwrap();
        assert_eq!(settings.chrome.update_channel, Some(Channel::Latest));
        assert_eq!(origins.settings["updates.channel"], user);

        std::fs::write(&project, r#"{"updates":{"channel":"latest"}}"#).unwrap();
        let refusal = resolve(Some(&user), Some(&project), None).err().unwrap();
        assert!(refusal.contains("updates"), "{refusal}");

        std::fs::write(&user, r#"{"updates":{"channel":"nightly"}}"#).unwrap();
        let refusal = load(&user, None).err().unwrap();
        assert!(
            refusal.contains("updates.channel")
                && refusal.contains("stable")
                && refusal.contains("latest"),
            "{refusal}"
        );
    }

    #[test]
    fn a_failed_publication_preserves_the_original_config_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        let original = b"{  \"theme\": \"dark\" }\n";
        std::fs::write(&path, original).unwrap();
        let error = set_with_publish(
            &path,
            "theme",
            Value::from("light"),
            |fresh, destination| {
                assert_ne!(std::fs::read(fresh).unwrap(), original);
                assert_eq!(destination, path);
                Err(std::io::Error::other("fixture publication failure"))
            },
        )
        .unwrap_err();
        assert!(error.contains("fixture publication failure"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_profile_overrides_every_interface_setting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        let base = serde_json::json!({
            "alerts": "bell", "terminal_title": false, "theme": "dark", "composer_context": false,
            "reduced_motion": false, "mouse": false, "queue_during_turn": false,
            "vim": false, "status_line": ["engine"], "timestamps": false, "density": "compact", "snap_prompt_to_top": false,
            "keys": {"commands": "f2"}, "update": "disable"
        });
        let override_layer = serde_json::json!({
            "alerts": "off", "terminal_title": true, "theme": "light", "composer_context": true,
            "reduced_motion": true, "mouse": true, "queue_during_turn": true,
            "vim": true, "status_line": ["clock", "cost"], "timestamps": true, "density": "detailed", "snap_prompt_to_top": true,
            "keys": {"commands": "f8"}, "update": "notify"
        });
        std::fs::write(&path, override_layer.to_string()).unwrap();
        let expected = load(&path, None).unwrap().chrome;
        std::fs::write(&path, base.to_string()).unwrap();
        let root = load(&path, None).unwrap().chrome;
        assert_ne!(root, expected);
        let mut layered = base;
        layered["profiles"] = serde_json::json!({ "fixture": override_layer });
        std::fs::write(&path, layered.to_string()).unwrap();
        assert_eq!(load(&path, Some("fixture")).unwrap().chrome, expected);
    }

    #[test]
    fn timestamps_are_a_switch_of_the_file_and_of_a_profile() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            r#"{ "timestamps": false, "profiles": { "times": { "timestamps": true } } }"#,
        )
        .unwrap();
        assert_eq!(load(&path, None).unwrap().chrome.timestamps, Some(false));
        assert_eq!(
            load(&path, Some("times")).unwrap().chrome.timestamps,
            Some(true)
        );
        std::fs::write(&path, r#"{ "timestamps": "oui" }"#).unwrap();
        let Err(error) = load(&path, None) else {
            panic!("a timestamps that is no boolean was accepted");
        };
        assert!(error.contains("timestamps"), "{error}");
    }

    #[test]
    fn density_and_snapping_are_read_and_density_is_written_keeping_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            r#"{ "theme": "dark", "snap_prompt_to_top": false, "keys": { "commands": "f2" } }"#,
        )
        .unwrap();
        let read = load(&path, None).unwrap().chrome;
        assert_eq!(read.density, None);
        assert_eq!(read.snap_prompt_to_top, Some(false));
        set(&path, "density", Value::from("compact")).unwrap();
        let read = load(&path, None).unwrap().chrome;
        assert_eq!(read.density, Some(chrome::Density::Compact));
        assert_eq!(read.theme, Some(theme::Preference::Dark));
        assert_eq!(read.keys.len(), 1);
        // A file that does not parse is left alone, and the error names it.
        std::fs::write(&path, "{ oops").unwrap();
        let error = set(&path, "density", Value::from("detailed")).unwrap_err();
        assert!(error.contains("config.json"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ oops");
        // A missing file is created with the one key.
        let fresh = directory.path().join("new").join("config.json");
        set(&fresh, "density", Value::from("detailed")).unwrap();
        assert_eq!(
            load(&fresh, None).unwrap().chrome.density,
            Some(chrome::Density::Detailed)
        );
        std::fs::write(&path, r#"{ "density": "dense" }"#).unwrap();
        let Err(error) = load(&path, None) else {
            panic!("an unknown density was accepted");
        };
        assert!(
            error.contains("density") && error.contains("compact"),
            "{error}"
        );
    }

    #[test]
    fn profiles_can_move_a_binding_between_actions_and_conflicts_name_both() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
            "keys": {"commands": "F2"},
            "profiles": {
                "moved": {"keys": {"commands": "", "find": "F2"}},
                "conflict": {"keys": {"find": "f2"}}
            }
        }"#,
        )
        .unwrap();
        let moved = keymap::Keys::new(&load(&path, Some("moved")).unwrap().chrome.keys);
        assert_eq!(moved.label(keymap::Action::Commands), None);
        assert_eq!(moved.label(keymap::Action::Find).as_deref(), Some("F2"));
        let Err(conflict) = load(&path, Some("conflict")) else {
            panic!("the same key was accepted for both actions");
        };
        assert!(conflict.contains("commands") && conflict.contains("find"));
    }
}
