//! Local plugin packages are validated and registered as data.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MAX_FILE: u64 = 512 * 1024;
const MAX_ENTRIES: usize = 100;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    name: String,
    #[serde(default)]
    mcp: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Package {
    pub name: String,
    source: PathBuf,
    pub commands: BTreeMap<String, String>,
    pub skills: BTreeMap<String, String>,
    mcp: BTreeMap<String, Value>,
}

fn error(path: &Path, why: impl std::fmt::Display) -> String {
    format!("{}: {why}", path.display())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'-' | b'_'))
}

fn directory(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(error(path, tr!("expected a directory", "dossier attendu"))),
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(failure) => Err(error(path, failure)),
    }
}

fn read_text(path: &Path, limit: u64) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path).map_err(|why| error(path, why))?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(error(
            path,
            tr!(
                "expected a regular file within the size limit",
                "fichier ordinaire sous la limite de taille attendu"
            ),
        ));
    }
    let file = fs::File::open(path).map_err(|why| error(path, why))?;
    let mut buffer = String::new();
    file.take(limit + 1)
        .read_to_string(&mut buffer)
        .map_err(|why| error(path, why))?;
    if buffer.len() as u64 > limit {
        return Err(error(
            path,
            tr!("file too large", "fichier trop volumineux"),
        ));
    }
    Ok(buffer)
}

fn files(root: &Path, skills: bool) -> Result<BTreeMap<String, String>, String> {
    let mut result = BTreeMap::new();
    if !directory(root)? {
        return Ok(result);
    }
    for entry in fs::read_dir(root).map_err(|why| error(root, why))? {
        let path = entry.map_err(|why| error(root, why))?.path();
        let name = if skills {
            path.file_name()
        } else if path.extension().is_some_and(|ext| ext == "md") {
            path.file_stem()
        } else {
            continue;
        };
        let name = name
            .and_then(|name| name.to_str())
            .filter(|name| valid_name(name))
            .ok_or_else(|| {
                error(
                    &path,
                    tr!(
                        "invalid plugin entry name",
                        "nom d’entrée de plugin invalide"
                    ),
                )
            })?;
        if result.len() >= MAX_ENTRIES {
            return Err(error(
                root,
                tr!("too many plugin entries", "trop d’entrées dans le plugin"),
            ));
        }
        let text = if skills {
            if !directory(&path)? {
                return Err(error(
                    &path,
                    tr!("missing skill directory", "dossier de compétence absent"),
                ));
            }
            read_text(&path.join("SKILL.md"), MAX_FILE)?
        } else {
            read_text(&path, MAX_FILE)?
        };
        result.insert(name.to_owned(), text);
    }
    Ok(result)
}

impl Package {
    fn read(source: &Path) -> Result<Self, String> {
        if !directory(source)? {
            return Err(error(
                source,
                tr!("plugin folder not found", "dossier du plugin introuvable"),
            ));
        }
        let source = fs::canonicalize(source).map_err(|why| error(source, why))?;
        let path = source.join("plugin.json");
        let text = read_text(&path, MAX_FILE)?;
        let manifest: Manifest = serde_json::from_str(&text).map_err(|why| error(&path, why))?;
        if !valid_name(&manifest.name) || manifest.mcp.keys().any(|name| !valid_name(name)) {
            return Err(error(
                &path,
                tr!(
                    "invalid plugin or MCP name",
                    "nom de plugin ou MCP invalide"
                ),
            ));
        }
        Ok(Self {
            name: manifest.name,
            commands: files(&source.join("commands"), false)?,
            skills: files(&source.join("skills"), true)?,
            mcp: manifest.mcp,
            source,
        })
    }
}

fn registry(user: &Path) -> Result<PathBuf, String> {
    let registry = user.join("plugins");
    directory(&registry)?;
    Ok(registry)
}

fn record(user: &Path, name: &str) -> Result<PathBuf, String> {
    let root = registry(user)?;
    if !valid_name(name) {
        return Err(tr!("invalid plugin name", "nom de plugin invalide").to_owned());
    }
    Ok(root.join(format!("{name}.json")))
}

fn stored(path: &Path) -> Result<Package, String> {
    let text = read_text(path, MAX_FILE * (1 + 2 * MAX_ENTRIES as u64) * 2)?;
    #[derive(Deserialize)]
    struct Record {
        package: Package,
    }
    let record: Record = serde_json::from_str(&text).map_err(|why| error(path, why))?;
    Ok(record.package)
}

pub fn installed(user: &Path) -> Result<Vec<Package>, String> {
    let root = registry(user)?;
    if !directory(&root)? {
        return Ok(Vec::new());
    }
    let mut packages = Vec::new();
    for entry in fs::read_dir(&root).map_err(|why| error(&root, why))? {
        let path = entry.map_err(|why| error(&root, why))?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            packages.push(stored(&path)?);
        }
    }
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(packages)
}

fn store(path: &Path, package: &Package) -> Result<(), String> {
    let value = serde_json::to_value(package).map_err(|why| error(path, why))?;
    crate::config::set(path, "package", value)
}

pub fn add(user: &Path, source: &Path) -> Result<String, String> {
    let package = Package::read(source)?;
    let path = record(user, &package.name)?;
    match fs::symlink_metadata(&path) {
        Err(why) if why.kind() == io::ErrorKind::NotFound => {}
        Err(why) => return Err(error(&path, why)),
        Ok(_) => {
            return Err(error(
                &path,
                tr!("plugin already installed", "plugin déjà installé"),
            ))
        }
    }
    store(&path, &package)?;
    Ok(package.name)
}

pub fn update(user: &Path, name: &str) -> Result<(), String> {
    let path = record(user, name)?;
    let previous = stored(&path)?;
    let package = Package::read(&previous.source)?;
    if package.name != name {
        return Err(error(
            &previous.source,
            tr!("the package name changed", "le nom du paquet a changé"),
        ));
    }
    store(&path, &package)
}

pub fn remove(user: &Path, name: &str) -> Result<(), String> {
    let path = record(user, name)?;
    fs::remove_file(&path).map_err(|why| error(&path, why))
}

pub fn mcp(user: &Path, plugin: &str, name: &str) -> Result<Value, String> {
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
    enum Declaration {
        Local { command: Vec<String> },
        Remote { url: String },
    }
    let path = record(user, plugin)?;
    let value = stored(&path)?.mcp.remove(name).ok_or_else(|| {
        error(
            &path,
            tr!("unknown MCP declaration", "déclaration MCP inconnue"),
        )
    })?;
    let declaration = serde_json::from_value(value).map_err(|why| error(&path, why))?;
    let (url, command) = match &declaration {
        Declaration::Local { command } => (None, command.as_slice()),
        Declaration::Remote { url } => (Some(url.as_str()), &[][..]),
    };
    crate::mcp::server_config(url, command, &[], &[]).map_err(|why| error(&path, why))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn local_package_lifecycle_uses_validated_inert_snapshots() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("checkout");
        let user = fixture.path().join("user");
        fs::create_dir_all(source.join("commands")).unwrap();
        fs::create_dir_all(source.join("skills/review")).unwrap();
        let manifest = source.join("plugin.json");
        fs::write(
            &manifest,
            r#"{"name":"team","mcp":{"fixture":{"type":"local","command":["unrun"]}}}"#,
        )
        .unwrap();
        let path = source.join("commands/check.md");
        fs::write(&path, "First $1").unwrap();
        fs::write(source.join("skills/review/SKILL.md"), "Review the tests.").unwrap();
        assert_eq!(add(&user, &source), Ok("team".to_owned()));
        assert!(add(&user, &source).is_err());
        assert_eq!(
            installed(&user).unwrap()[0].skills["review"],
            "Review the tests."
        );
        assert_eq!(
            mcp(&user, "team", "fixture"),
            Ok(json!({"type":"local","command":["unrun"]}))
        );
        let commands = || installed(&user).unwrap()[0].commands["check"].clone();
        assert_eq!(commands(), "First $1");
        fs::write(&path, "Updated").unwrap();
        assert_eq!(commands(), "First $1");
        fs::write(&manifest, r#"{"name":"other"}"#).unwrap();
        assert!(update(&user, "team").is_err());
        assert_eq!(commands(), "First $1");
        fs::write(&manifest, r#"{"name":"team"}"#).unwrap();
        update(&user, "team").unwrap();
        assert_eq!(commands(), "Updated");
        assert!(remove(&user, "../team").is_err());
        remove(&user, "team").unwrap();
        assert!(installed(&user).unwrap().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_plugin_files_are_refused_before_any_installation() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("checkout");
        let user = fixture.path().join("user");
        fs::create_dir_all(source.join("commands")).unwrap();
        fs::write(source.join("plugin.json"), r#"{"name":"fixture"}"#).unwrap();
        let elsewhere = fixture.path().join("elsewhere");
        fs::write(&elsewhere, "fixture content").unwrap();
        std::os::unix::fs::symlink(elsewhere, source.join("commands/other.md")).unwrap();
        assert!(add(&user, &source).unwrap_err().contains("other.md"));
        assert!(!user.exists());
    }
}
