//! orcli: a terminal client of the orcharness-kernel daemon.
//!
//! - [`install`]: orcli's folder and the harness package it starts
//! - [`daemon`]: `orcharness-kerneld --stdio` as a child, its life and its log
//! - [`client`]: the JSON lines of the RPC
//! - [`tui`]: the interactive session, full screen in the terminal
//! - [`print`]: one turn without the interface (`-p`)
#[macro_use]
mod i18n;
mod choices;
mod client;
mod completions;
mod config;
mod daemon;
mod doctor;
mod install;
mod interrupt;
mod mcp;
mod plugin;
mod print;
mod review;
mod sessions;
mod trace;
mod tui;
mod update;
mod upgrade;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The usage, in the language of the interface.
fn usage() -> String {
    let help = tr!(
        "\
orcli [options]            Open an interactive session in the current folder
orcli [options] <prompt>   Open with a draft. Use -- if the prompt starts with a command name
orcli resume               Pick a past session
orcli -p <prompt>          One turn without the interface, its answer on standard output
orcli <command> [options]

  status                 Start the harness and show its version, sandbox and RPC protocol
  doctor                 What the harness says of itself and of each engine, and why one cannot run
  review                 Review a Git scope in read-only Plan mode without the interface
                         Choose --base <ref>, --commit <ref>, --uncommitted, or review instructions
  login <engine>         Sign in to a Bash engine (add device to use a code)
  call <method> [JSON]   One raw RPC call, its JSON answer on standard output
  sessions list          List the current folder's sessions (every folder with --all)
                         Add --archived to include archived sessions
  sessions delete <id>   Delete a session and its worktree after confirmation (skip with --yes)
  sessions archive <id>  Hide a session from the regular list (restore with sessions unarchive <id>)
  sessions export <id>   Write a transcript as Markdown or JSON. Choose [path] or --output
                         Use --force to overwrite an existing file
  sessions wait <id>     Observe an existing session (alias: task wait)
                         --timeout <seconds> (default: 120), --json for the observed status
  plugin add <directory> Install a local plugin without running it
  plugin list            List installed plugins
  plugin update <name>   Refresh an installed plugin from its local source
  plugin remove <name>   Remove an installed plugin
  plugin mcp <name> <id> Show a plugin’s MCP declaration for review
  plugin enable-mcp      Register that server with the local harness
                         <name> <id> --confirm
  mcp list               The MCP servers of your file and of this folder, with their status (--json: raw)
  mcp add <name> [opts]  Add an MCP server to the harness's mcp.json. [opts]: --url URL
                         [--header name=value]... (remote), or [--env name=value]... -- command... (local)
  mcp remove <name>      Remove an MCP server from the harness's file
  mcp enable <name>      Enable an MCP server in the harness's file (disable turns it off)
  mcp test <name>        Connect to an MCP server and list its tools
  mcp auth <name>        Sign in to an MCP server with OAuth: its page in the browser
  mcp logout <name>      Remove the OAuth credentials of an MCP server
                         auth, logout, test: [--source claude|codex|opencode|user], the declaration of a
                         name two agents declare differently (the source mcp list shows)
  completions <shell>    Write a completion script (bash, zsh, fish, powershell)
  check-package <path>   Check the installed harness package or Bash binary (installers)
  upgrade harness        Update only the compatible harness (alias: harness update)
  upgrade [<version>]    Update orcli and its harness from their releases (alias: update)
                         Add --check to check for updates without installing them
  help, --help, -h       This help

Session
  --engine <id>          Engine (default: the one last used, else the first announced)
  --model <id>           Model (default: last choice for the engine, else its own default)
  --effort <level>       Reasoning effort: minimal, low, medium, high, xhigh, max
  --mode <mode>          Permissions: plan, auto (default), or full
  --yolo                 Alias for full mode. The Kernel harness runs its kernel outside the sandbox
  -c, --continue         Continue the latest session in this folder
  -s, --session <id>     Continue the session with this ID
  --fork                 Continue from a new copy of the session's latest checkpoint (Kernel)
  --all                  Show every folder's sessions in resume or sessions list
  --placement <place>    worktree or folder (default: folder, in place)
  --workers              Enable writing workers in a Kernel worktree session
  --add-dir <folder>     Request access to an extra folder for a new Kernel session (repeatable)

Options
  --harness <bash|path>  Bash or an RPC executable to run instead of the installed package (also ORCLI_HARNESS)
                         Bash is included in the Linux package and needs Bubblewrap. Override its path
                         with ORCLI_BASH_HARNESS. Bash supports Plan, Auto and YOLO in Bubblewrap
  --data <folder>        Data folder (defaults under the orcli folder: data for Kernel, bash-data for Bash)
  --cd <folder>          Run from this working folder
  --ssh <host>           Resume sessions on an OpenSSH host with orcharness-kernel-server on its PATH
  --lang <en|fr>         Language of the interface (default: en; also ORCLI_LANG)
  --profile <name>       Defaults from a named profile (also ORCLI_PROFILE)
  -p, --print            One turn, no interface. A pipe supplies the prompt or adds context
  --timeout <seconds>    Maximum duration of a -p turn (default: 3600) or of sessions wait
  --max-cost <dollars>   Stop a -p turn at the specified cost (Kernel)
  --max-steps <count>    Stop a -p turn at the specified step count (Kernel)
  --ephemeral            With -p, run a fresh session without keeping it for resume
  --archived             With -p, archive the session when the turn ends (Kernel)
  -i, --image <file>     Attach an image to a -p turn (repeatable, Kernel)
  --json                 status: harness_status and local updates; doctor: diagnostics and local updates; -p or review: one JSON object
                         A JSON array for sessions list. A JSON file for sessions export
  --json-stream          -p: live JSON events, one object per line, then the result
  --output-schema <file> -p: validate the final JSON reply against a schema (Kernel Codex)
  -o, --output <file>    Destination file for sessions export, -p, or review
  --debug                Keep every RPC line in <orcli folder>/debug.log (also ORCLI_DEBUG=1)
  --channel <name>       Update channel: stable (default) or latest
  --version              Version of orcli",
        "\
orcli [options]            Ouvre une session interactive dans le dossier courant
orcli [options] <consigne> Ouvre avec un brouillon. Utilise -- si le texte commence par un nom de commande
orcli resume               Choisit une session passée
orcli -p <consigne>        Un tour sans l’interface, sa réponse sur la sortie standard
orcli <commande> [options]

  status                 Démarre le harness et affiche sa version, sa sandbox et son protocole RPC
  doctor                 Ce que le harness dit de lui et de chaque moteur, et pourquoi l’un ne tourne pas
  review                 Relit un périmètre Git en mode Plan, en lecture seule et sans interface
                         Choisis --base <réf>, --commit <réf>, --uncommitted ou des consignes de revue
  login <moteur>         Connecte un moteur Bash (ajoute device pour utiliser un code)
  call <méthode> [JSON]  Un appel RPC brut, réponse JSON sur la sortie standard
  sessions list          Liste les sessions du dossier courant (tous les dossiers avec --all)
                         Ajoute --archived pour inclure les sessions archivées
  sessions delete <id>   Supprime la session et son worktree après confirmation (passe-la avec --yes)
  sessions archive <id>  Masque la session dans la liste (rétablis-la avec sessions unarchive <id>)
  sessions export <id>   Écrit une transcription en Markdown ou JSON. Indique [chemin] ou --output
                         Utilise --force pour remplacer un fichier existant
  sessions wait <id>     Observe une session existante (alias : task wait)
                         --timeout <secondes> (120 par défaut), --json pour l’état observé
  plugin add <dossier>   Installe un plugin local sans l’exécuter
  plugin list            Liste les plugins installés
  plugin update <nom>    Actualise un plugin depuis sa source locale
  plugin remove <nom>    Retire un plugin installé
  plugin mcp <nom> <id>  Affiche la déclaration MCP d’un plugin pour examen
  plugin enable-mcp      Enregistre ce serveur auprès du harness local
                         <nom> <id> --confirm
  mcp list               Les serveurs MCP de ton fichier et de ce dossier, avec leur état (--json : brut)
  mcp add <nom> [opts]   Ajoute un serveur MCP au mcp.json du harness. [opts] : --url URL
                         [--header nom=valeur]... (distant), ou [--env nom=valeur]... -- commande... (local)
  mcp remove <nom>       Retire un serveur MCP du fichier du harness
  mcp enable <nom>       Active un serveur MCP dans le fichier du harness (disable le désactive)
  mcp test <nom>         Se connecte à un serveur MCP et liste ses outils
  mcp auth <nom>         Se connecter à un serveur MCP par OAuth : sa page dans le navigateur
  mcp logout <nom>       Supprime les identifiants OAuth d’un serveur MCP
                         auth, logout, test : [--source claude|codex|opencode|user], la déclaration d’un
                         nom que deux agents déclarent différemment (la source qu’affiche mcp list)
  completions <shell>    Écrit un script de complétion (bash, zsh, fish, powershell)
  check-package <chemin> Vérifie le paquet du harness ou le binaire Bash (installeurs)
  upgrade harness        Met à jour uniquement le harness compatible (alias : harness update)
  upgrade [<version>]    Met à jour orcli et son harness depuis leurs releases (alias : update)
                         Ajoute --check pour vérifier les mises à jour sans les installer
  help, --help, -h       Cette aide

Session
  --engine <id>          Moteur (défaut : le dernier utilisé, sinon le premier annoncé)
  --model <id>           Modèle (défaut : dernier choix pour le moteur, sinon son modèle par défaut)
  --effort <niveau>      Effort de raisonnement : minimal, low, medium, high, xhigh, max
  --mode <mode>          Permissions : plan, auto (défaut) ou full
  --yolo                 Alias du mode full. Le harness Kernel exécute son noyau hors sandbox
  -c, --continue         Reprendre la dernière session de ce dossier
  -s, --session <id>     Reprendre la session avec cet identifiant
  --fork                 Reprend une nouvelle copie du dernier checkpoint de la session (Kernel)
  --all                  Affiche les sessions de tous les dossiers avec resume ou sessions list
  --placement <lieu>     worktree ou folder (défaut : folder, sur place)
  --workers              Active les travailleurs sur un worktree Kernel
  --add-dir <dossier>    Demande l’accès à un dossier supplémentaire pour une nouvelle session Kernel (répétable)

Options
  --harness <bash|prog>  Bash ou un exécutable RPC à lancer au lieu du paquet installé (aussi ORCLI_HARNESS)
                         Bash est inclus dans le paquet Linux et nécessite Bubblewrap. Change son chemin
                         avec ORCLI_BASH_HARNESS. Bash propose Plan, Auto et YOLO dans Bubblewrap
  --data <dossier>       Données (par défaut dans le dossier de orcli : data pour Kernel, bash-data pour Bash)
  --cd <dossier>         Lance la commande depuis ce dossier de travail
  --ssh <hôte>           Reprend les sessions sur un hôte OpenSSH avec orcharness-kernel-server dans son PATH
  --lang <en|fr>         Langue de l’interface (défaut : en ; aussi ORCLI_LANG)
  --profile <nom>        Valeurs d’un profil nommé (aussi ORCLI_PROFILE)
  -p, --print            Un tour sans interface. Un pipe fournit la consigne ou ajoute du contexte
  --timeout <secondes>   Durée maximale d’un tour -p (3600 par défaut) ou de sessions wait
  --max-cost <dollars>   Arrête un tour -p au coût indiqué (Kernel)
  --max-steps <nombre>   Arrête un tour -p au nombre d’étapes indiqué (Kernel)
  --ephemeral            Avec -p, lance une nouvelle session sans la conserver pour la reprise
  --archived             Avec -p, archive la session à la fin du tour (Kernel)
  -i, --image <fichier>  Joint une image à un tour -p (répétable, Kernel)
  --json                 status : réponse de harness_status et mises à jour locales ; doctor : diagnostic et mises à jour locales ; -p ou review : un objet JSON
                         Un tableau JSON pour sessions list. Un fichier JSON pour sessions export
  --json-stream          -p : événements JSON en direct, un objet par ligne, puis le résultat
  --output-schema <JSON> -p : valide la réponse finale selon le schéma du fichier (Kernel Codex)
  -o, --output <fichier> Destination de sessions export, -p ou review
  --debug                Garde chaque ligne RPC dans <dossier de orcli>/debug.log (aussi ORCLI_DEBUG=1)
  --channel <nom>        Canal de mise à jour : stable (par défaut) ou latest
  --version              Version de orcli"
    );
    let config = configuration_location();
    format!("{help}\n\n{config}")
}

fn configuration_location() -> String {
    let path = config::path().map_or_else(
        |_| tr!("~/.orcli/config.json", "~/.orcli/config.json").to_owned(),
        |path| path.display().to_string(),
    );
    trf!(
        "Configuration file: {path}",
        "Fichier de configuration : {path}"
    )
}

const EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];
const MODES: [&str; 3] = ["plan", "auto", "full"];
/// The mode of a session that names none: sensitive calls ask, the rest runs in the sandbox.
const DEFAULT_MODE: &str = "auto";

#[derive(Debug, Default, PartialEq)]
struct Options {
    harness: Option<PathBuf>,
    data: Option<PathBuf>,
    folder: Option<PathBuf>,
    extra_directories: Vec<PathBuf>,
    ssh: Option<String>,
    engine: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    mode_from_profile: bool,
    placement: Option<String>,
    workers: bool,
    lang: Option<i18n::Lang>,
    chrome: tui::chrome::Settings,
    config_origins: config::Origins,
    yolo: bool,
    last: bool,
    resume_id: Option<String>,
    fork: bool,
    all: bool,
    json: bool,
    json_stream: bool,
    /// The turn or observation deadline, in seconds.
    timeout: Option<u32>,
    turn_limits: print::Limits,
    output_schema: Option<PathBuf>,
    output: Option<PathBuf>,
    images: Vec<PathBuf>,
    force: bool,
    yes: bool,
    check_update: bool,
    update_channel: Option<update::Channel>,
    confirm: bool,
    print: bool,
    initial_prompt: Option<String>,
    ephemeral: bool,
    archived: bool,
    review: Option<review::Target>,
    debug: bool,
    /// `mcp add`: a remote server's address, and its `--header` and `--env` pairs in order.
    url: Option<String>,
    headers: Vec<(String, String)>,
    env: Vec<(String, String)>,
    /// `mcp auth`, `mcp logout`: the source of the declaration (`harness_mcp_login`).
    source: Option<String>,
    positional: Vec<String>,
}

fn unknown(option: &str, value: &str, allowed: &[&str]) -> String {
    let allowed = allowed.join(", ");
    trf!(
        "{option}: unknown {value} ({allowed})",
        "{option} : {value} inconnu ({allowed})"
    )
}

fn one_of(option: &str, value: String, allowed: &[&str]) -> Result<Option<String>, String> {
    match allowed.contains(&value.as_str()) {
        true => Ok(Some(value)),
        false => Err(unknown(option, &value, allowed)),
    }
}

/// The language `--lang` names: `en` or `fr`.
fn lang_of(option: &str, value: &str) -> Result<i18n::Lang, String> {
    i18n::parse(value).ok_or_else(|| unknown(option, value, &["en", "fr"]))
}

/// The language the command line asks for, read before anything else so that even the
/// usage and the errors of the other options speak it.
fn lang_option(args: &[impl AsRef<str>]) -> Result<Option<i18n::Lang>, String> {
    early_value(args, "--lang")?
        .map(|value| lang_of("--lang", value))
        .transpose()
}

/// Read options before parsing, skipping option values and respecting `--`.
fn early_arguments(args: &[impl AsRef<str>]) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut args = args.iter().map(AsRef::as_ref);
    std::iter::from_fn(move || {
        let arg = args.next()?;
        if arg == "--" {
            return None;
        }
        let value = if completions::takes_value(arg) {
            args.next()
        } else {
            None
        };
        Some((arg, value))
    })
}

/// Read a value before parsing localized help, errors and the rest of the options.
fn early_value<'a>(args: &'a [impl AsRef<str>], option: &str) -> Result<Option<&'a str>, String> {
    let mut chosen = None;
    for (arg, value) in early_arguments(args) {
        if arg == option {
            chosen = Some(
                value.ok_or_else(|| trf!("{arg} expects a value", "{arg} attend une valeur"))?,
            );
        }
    }
    Ok(chosen)
}

fn help_asked(args: &[String]) -> bool {
    early_arguments(args)
        .take_while(|(arg, _)| !matches!(*arg, "-p" | "--print"))
        .any(|(arg, _)| matches!(arg, "-h" | "--help"))
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    let mut literal_prompt = false;
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| trf!("{arg} expects a value", "{arg} attend une valeur"))
        };
        match arg.as_str() {
            "--harness" => options.harness = Some(value()?.into()),
            "--data" => options.data = Some(value()?.into()),
            "--cd" => options.folder = Some(value()?.into()),
            "--add-dir" => options.extra_directories.push(value()?.into()),
            "--ssh" => {
                let host = value()?;
                if host.is_empty()
                    || host.starts_with('-')
                    || !host.bytes().all(|c| {
                        c.is_ascii_alphanumeric()
                            || matches!(c, b'.' | b'-' | b'_' | b'@' | b':' | b'[' | b']')
                    })
                {
                    return Err(tr!(
                        "--ssh expects an OpenSSH host name or alias",
                        "--ssh attend un nom d’hôte ou un alias OpenSSH"
                    )
                    .to_owned());
                }
                options.ssh = Some(host);
            }
            "--engine" => options.engine = Some(value()?),
            "--model" => options.model = Some(value()?),
            "--effort" => options.effort = one_of(&arg, value()?, &EFFORTS)?,
            "--mode" => options.mode = one_of(&arg, value()?, &MODES)?,
            "--placement" => options.placement = one_of(&arg, value()?, &["worktree", "folder"])?,
            "--workers" => options.workers = true,
            "--lang" => options.lang = Some(lang_of(&arg, &value()?)?),
            // Read before parsing so the profile can supply the language of errors and help.
            "--profile" => drop(value()?),
            // As Codex names it, too.
            "--yolo" | "--dangerously-bypass-approvals-and-sandbox" => options.yolo = true,
            "-c" | "--continue" | "--last" => options.last = true,
            "-s" | "--session" | "--resume" => options.resume_id = Some(value()?),
            "--fork" => options.fork = true,
            "--all" => options.all = true,
            "--json" => options.json = true,
            "--json-stream" => options.json_stream = true,
            "--confirm" => options.confirm = true,
            "--timeout" => {
                options.timeout = Some(
                    value()?
                        .parse::<u32>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            tr!(
                                "--timeout expects a positive whole number of seconds",
                                "--timeout attend un nombre entier positif de secondes"
                            )
                            .to_owned()
                        })?,
                );
            }
            "--output-schema" => {
                let file = value()?;
                if file.is_empty() || file.starts_with('-') {
                    return Err(tr!(
                        "--output-schema expects a file path",
                        "--output-schema attend un chemin de fichier"
                    )
                    .to_owned());
                }
                options.output_schema = Some(file.into());
            }
            "--max-cost" => {
                options.turn_limits.max_cost = Some(
                    value()?
                        .parse::<f64>()
                        .ok()
                        .filter(|cost| cost.is_finite() && *cost > 0.0)
                        .ok_or_else(|| {
                            tr!(
                                "--max-cost expects a finite positive amount in US dollars",
                                "--max-cost attend un montant positif et fini en dollars US"
                            )
                            .to_owned()
                        })?,
                );
            }
            "--max-steps" => {
                options.turn_limits.max_steps = Some(
                    value()?
                        .parse::<u32>()
                        .ok()
                        .filter(|steps| *steps > 0)
                        .ok_or_else(|| {
                            tr!(
                                "--max-steps expects a positive whole number of steps",
                                "--max-steps attend un nombre entier positif d’étapes"
                            )
                            .to_owned()
                        })?,
                );
            }
            "-o" | "--output" => options.output = Some(value()?.into()),
            "-i" | "--image" => options.images.push(value()?.into()),
            "--force" => options.force = true,
            "--yes" => options.yes = true,
            "--check" => options.check_update = true,
            "--channel" => {
                let name = value()?;
                options.update_channel = Some(
                    update::Channel::of(&name)
                        .ok_or_else(|| unknown("--channel", &name, &update::Channel::NAMES))?,
                );
            }
            "--debug" => options.debug = true,
            "-p" | "--print" => options.print = true,
            "-h" | "--help" if options.print => options.positional.push(arg),
            "--ephemeral" => options.ephemeral = true,
            "--archived" => options.archived = true,
            "--base" | "--commit" | "--uncommitted" => {
                if options.review.is_some() {
                    return Err(review_scope_usage().to_owned());
                }
                options.review = Some(match arg.as_str() {
                    "--uncommitted" => review::Target::Uncommitted,
                    flag => {
                        let reference = value()?;
                        if reference.is_empty() || reference.starts_with('-') {
                            return Err(trf!(
                                "{arg} expects a Git reference",
                                "{arg} attend une référence Git"
                            ));
                        }
                        if flag == "--base" {
                            review::Target::Base(reference)
                        } else {
                            review::Target::Commit(reference)
                        }
                    }
                });
            }
            "--url" => options.url = Some(value()?),
            "--header" => options.headers.push(mcp::pair(&arg, &value()?)?),
            "--env" => options.env.push(mcp::pair(&arg, &value()?)?),
            "--source" => options.source = one_of(&arg, value()?, &mcp::SOURCES)?,
            // What follows is words, never options: a prompt or the command of `mcp add`.
            "--" => {
                literal_prompt = options.positional.is_empty();
                options.positional.extend(args.by_ref());
            }
            flag if flag.starts_with("--") => {
                return Err(trf!("unknown option: {flag}", "option inconnue : {flag}"))
            }
            _ => options.positional.push(arg),
        }
    }
    if !options.print
        && options
            .positional
            .first()
            .is_some_and(|word| literal_prompt || !completions::is_command(word))
    {
        options.initial_prompt = Some(std::mem::take(&mut options.positional).join(" "));
    }
    if options.yolo && options.mode.as_deref().is_some_and(|mode| mode != "full") {
        return Err(tr!(
            "--yolo is the full mode: it does not go with another --mode",
            "--yolo est le mode full : il ne va pas avec un autre --mode"
        )
        .to_owned());
    }
    if options.resume_id.is_some()
        && (options.last || (!options.print && !options.positional.is_empty()))
    {
        return Err(tr!(
            "--session opens one session: use it on its own or with -p",
            "--session ouvre une session : utilise-le seul ou avec -p"
        )
        .to_owned());
    }
    if options.fork
        && (options.resume_id.is_none() && !options.last
            || !options.print && !options.positional.is_empty())
    {
        return Err(tr!(
            "--fork requires --continue or --session",
            "--fork exige --continue ou --session"
        )
        .to_owned());
    }
    if options.json_stream && (!options.print || options.json) {
        return Err(tr!(
            "--json-stream needs -p and cannot be combined with --json",
            "--json-stream demande -p et ne se combine pas avec --json"
        )
        .to_owned());
    }
    if options.output_schema.is_some() && !options.print {
        return Err(tr!("--output-schema needs -p", "--output-schema demande -p").to_owned());
    }
    if options.turn_limits.active() && !options.print {
        return Err(tr!(
            "--max-cost and --max-steps need -p",
            "--max-cost et --max-steps demandent -p"
        )
        .to_owned());
    }
    if !options.extra_directories.is_empty()
        && (options.last
            || options.resume_id.is_some()
            || options.ssh.is_some()
            || !options.print && !options.positional.is_empty())
    {
        return Err(tr!(
            "--add-dir requires a new local Kernel session",
            "--add-dir exige une nouvelle session Kernel locale"
        )
        .to_owned());
    }
    if !options.images.is_empty() && !options.print {
        return Err(tr!("--image needs -p", "--image demande -p").to_owned());
    }
    if options.ephemeral {
        if !options.print {
            return Err(tr!("--ephemeral requires -p", "--ephemeral demande -p").to_owned());
        }
        if options.last || options.resume_id.is_some() {
            return Err(tr!(
                "--ephemeral cannot be combined with --continue or --session",
                "--ephemeral ne se combine pas avec --continue ni --session"
            )
            .to_owned());
        }
        if options.workers {
            return Err(tr!(
                "--ephemeral cannot be combined with --workers",
                "--ephemeral ne se combine pas avec --workers"
            )
            .to_owned());
        }
    }
    let session_action = match options.positional.as_slice() {
        [command, action, ..]
            if command == "sessions" || (command == "task" && action == "wait") =>
        {
            Some(action.as_str())
        }
        _ => None,
    };
    let session_export = session_action == Some("export");
    if options.print
        && matches!(
            session_action,
            Some("list" | "export" | "wait" | "delete" | "archive" | "unarchive")
        )
    {
        return Err(tr!(
            "sessions cannot be combined with -p",
            "sessions ne se combine pas avec -p"
        )
        .to_owned());
    }
    if options.archived && (!options.print && session_action != Some("list") || options.ephemeral) {
        return Err(tr!(
            "--archived needs -p or sessions list and cannot be combined with --ephemeral",
            "--archived demande -p ou sessions list et ne se combine pas avec --ephemeral"
        )
        .to_owned());
    }
    if options.yes && session_action != Some("delete") {
        return Err(tr!(
            "--yes needs sessions delete",
            "--yes demande sessions delete"
        )
        .to_owned());
    }
    if options.update_channel.is_some()
        && (options.print
            || !matches!(
                options
                    .positional
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
                ["upgrade" | "update"] | ["upgrade" | "update", _] | ["harness", "update"]
            ))
    {
        return Err(tr!(
            "--channel requires an update command",
            "--channel demande une commande de mise à jour"
        )
        .to_owned());
    }
    if options.check_update
        && (options.print
            || !matches!(options.positional.as_slice(), [command] if command == "update" || command == "upgrade"))
    {
        return Err(tr!(
            "--check requires update or upgrade without a version",
            "--check demande update ou upgrade sans numéro de version"
        )
        .to_owned());
    }
    if options.timeout.is_some() && !options.print && session_action != Some("wait") {
        return Err(tr!(
            "--timeout needs -p or sessions wait",
            "--timeout demande -p ou sessions wait"
        )
        .to_owned());
    }
    let review_command = options
        .positional
        .first()
        .is_some_and(|word| word == "review");
    if options.output.is_some() && !(options.print || session_export || review_command) {
        return Err(tr!(
            "--output needs -p, review, or sessions export",
            "--output demande -p, review ou sessions export"
        )
        .to_owned());
    }
    if options.force && !session_export {
        return Err(tr!(
            "--force needs sessions export",
            "--force demande sessions export"
        )
        .to_owned());
    }
    if options.confirm
        && (options.print
            || options.positional.len() != 4
            || options.positional[..2] != ["plugin", "enable-mcp"])
    {
        return Err(tr!(
            "--confirm requires plugin enable-mcp <plugin> <server>",
            "--confirm demande plugin enable-mcp <plugin> <serveur>"
        )
        .to_owned());
    }
    let mcp_add = options.positional.len() >= 2 && options.positional[..2] == ["mcp", "add"];
    if (options.url.is_some() || !options.headers.is_empty() || !options.env.is_empty())
        && (!mcp_add || options.print)
    {
        return Err(tr!(
            "--url, --header and --env go with mcp add",
            "--url, --header et --env vont avec mcp add"
        )
        .to_owned());
    }
    let chooses_source = options.positional.len() >= 2
        && options.positional[0] == "mcp"
        && ["auth", "logout", "test"].contains(&options.positional[1].as_str());
    if options.source.is_some() && (!chooses_source || options.print) {
        return Err(tr!(
            "--source goes with mcp auth, mcp logout or mcp test",
            "--source va avec mcp auth, mcp logout ou mcp test"
        )
        .to_owned());
    }
    if !options.print && options.positional.len() > 1 && options.positional[0] == "review" {
        let instructions = options.positional.split_off(1).join(" ");
        if options.review.is_some() || instructions.trim().is_empty() {
            return Err(review_scope_usage().to_owned());
        }
        options.review = Some(review::Target::Custom(instructions));
    }
    if options.review.is_some() {
        if options.print || options.positional != ["review"] {
            return Err(tr!(
                "Git review options require orcli review",
                "Les options de revue Git demandent orcli review"
            )
            .to_owned());
        }
        if options.yolo
            || options.mode.as_deref().is_some_and(|mode| mode != "plan")
            || options.placement.as_deref() == Some("worktree")
            || options.workers
            || options.last
            || options.all
        {
            return Err(tr!(
                "Review starts a new read-only Plan session in the current Git worktree",
                "La revue ouvre une nouvelle session Plan en lecture seule dans le worktree Git courant"
            )
            .to_owned());
        }
    } else if !options.print
        && options
            .positional
            .first()
            .is_some_and(|word| word == "review")
    {
        return Err(review_scope_usage().to_owned());
    }
    if options.workers {
        if options.placement.as_deref() == Some("folder") {
            return Err(tr!(
                "--workers requires a Git worktree",
                "--workers exige un worktree Git"
            )
            .to_owned());
        }
        options.placement = Some("worktree".into());
    }
    if options.ssh.is_some() {
        if matches!(
            (
                options.positional.first().map(String::as_str),
                options.positional.get(1).map(String::as_str)
            ),
            (Some("sessions" | "task"), Some("wait"))
        ) {
            return Err(tr!(
                "sessions wait requires a local shared daemon",
                "sessions wait exige un daemon partagé local"
            )
            .to_owned());
        }
        if options.data.is_some() || options.harness.is_some() || options.folder.is_some() {
            return Err(tr!(
                "--ssh cannot be combined with --data, --harness or --cd",
                "--ssh ne se combine pas avec --data, --harness ni --cd"
            )
            .to_owned());
        }
        if options.print {
            if options.resume_id.is_none() {
                return Err(tr!(
                    "-p over SSH requires --session <id>",
                    "-p via SSH exige --session <id>"
                )
                .to_owned());
            }
        } else if options.positional.first().is_some_and(|command| {
            !matches!(
                command.as_str(),
                "resume" | "status" | "doctor" | "call" | "sessions"
            )
        }) {
            return Err(tr!(
                "--ssh is available for resume, status, doctor, call and sessions",
                "--ssh est disponible pour resume, status, doctor, call et sessions"
            )
            .to_owned());
        }
    }
    Ok(options)
}

fn review_scope_usage() -> &'static str {
    tr!(
        "Review requires exactly one scope: --base <ref>, --commit <ref>, --uncommitted, or review instructions",
        "La revue exige un seul périmètre : --base <réf>, --commit <réf>, --uncommitted ou des consignes de revue"
    )
}

/// The harness of this command: `--harness`, `ORCLI_HARNESS`, else the installed package.
fn harness(options: &Options) -> Result<(install::Harness, PathBuf), String> {
    harness_with_default(options, install::installed)
}

fn harness_with_default(
    options: &Options,
    default_package: impl FnOnce(&Path) -> Result<install::Harness, String>,
) -> Result<(install::Harness, PathBuf), String> {
    let given = options.harness.clone().or_else(|| {
        std::env::var_os("ORCLI_HARNESS")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    });
    let harness = match given {
        Some(program) => install::selected(program),
        None => default_package(&install::home()?),
    }?;
    let data = match &options.data {
        Some(data) => data.clone(),
        None => install::home()?.join(harness.kind.data_folder()),
    };
    let data = if harness.kind == install::HarnessKind::Bash {
        std::path::absolute(data).map_err(|error| {
            trf!(
                "Bash data path: {error}",
                "chemin des données Bash : {error}"
            )
        })?
    } else {
        data
    };
    Ok((harness, data))
}

fn endpoint(options: &Options) -> Result<daemon::Endpoint, String> {
    if let Some(host) = &options.ssh {
        return Ok(daemon::Endpoint::Ssh(host.clone()));
    }
    let (harness, data) = harness_with_default(options, install::ensure_installed)?;
    Ok(daemon::Endpoint::Local { harness, data })
}

fn session_mode(options: &Options, kind: install::HarnessKind) -> Result<String, String> {
    let mode = if options.yolo {
        "full"
    } else {
        options.mode.as_deref().unwrap_or(DEFAULT_MODE)
    };
    if options.workers && kind == install::HarnessKind::Bash {
        return Err(workers_unavailable().to_owned());
    }
    if options.workers && mode == "plan" {
        return Err(tr!(
            "--workers requires Auto or Full access",
            "--workers exige le mode Auto ou Accès complet"
        )
        .to_owned());
    }
    if kind == install::HarnessKind::Bash {
        if !matches!(mode, "plan" | "auto" | "full") {
            return Err(tr!(
                "Bash supports --mode plan, --mode auto or --yolo",
                "Bash accepte --mode plan, --mode auto ou --yolo"
            )
            .to_owned());
        }
        if mode == "full" && options.mode_from_profile && !options.yolo {
            return Err(tr!(
                "Select Bash YOLO explicitly with --yolo or --mode full",
                "Sélectionne YOLO pour Bash avec --yolo ou --mode full"
            )
            .to_owned());
        }
    }
    Ok(mode.to_owned())
}

pub(crate) fn workers_unavailable() -> &'static str {
    tr!(
        "Writing workers are unavailable on the selected harness",
        "Les travailleurs qui modifient le code sont indisponibles sur ce harness"
    )
}

fn start_daemon(options: &Options) -> Result<daemon::Daemon, String> {
    endpoint(options)?.start(|_| {})
}

fn status(options: &Options) -> Result<(), String> {
    let endpoint = endpoint(options)?;
    let daemon = endpoint.start(|_| {})?;
    let version = daemon.call("server_version", Value::Null)?;
    let mut status = daemon.call("harness_status", Value::Null)?;
    let updates = upgrade::cached_report(
        install::home().ok().as_deref(),
        options.chrome.update_channel.unwrap_or_default(),
    );
    if options.json {
        let updates = serde_json::json!(updates);
        if let Some(fields) = status.as_object_mut() {
            fields.insert("updates".into(), updates);
            say(status);
        } else {
            say(serde_json::json!({"status": status, "updates": updates}));
        }
        return Ok(());
    }
    let unknown = tr!("unknown", "inconnu");
    let text = |value: &Value| match value {
        Value::Null => unknown.to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    // Each label padded to the same column, in either language.
    let row = |label: &str, value: &dyn std::fmt::Display| say(format_args!("{label:<13}{value}"));
    row("orcli", &env!("CARGO_PKG_VERSION"));
    row("harness", &text(&version));
    for (label, value) in updates.rows() {
        row(&format!("{label}: "), &value);
    }
    match endpoint {
        daemon::Endpoint::Local { harness, data } => {
            if let Some(announced) = harness
                .version
                .filter(|v| Some(v.as_str()) != version.as_str())
            {
                row(
                    "",
                    &trf!(
                        "the package announces {announced}",
                        "le paquet annonce {announced}"
                    ),
                );
            }
            row(tr!("program", "programme"), &harness.program.display());
            row(tr!("data", "données"), &data.display());
        }
        daemon::Endpoint::Ssh(host) => row("SSH", &host),
    }
    row("sandbox", &doctor::sandbox_line(&status));
    // Why it confines partially, or not at all, as the harness said it.
    if let Some(reason) = doctor::sandbox_reason(&status) {
        row("", &reason);
    }
    let protocol = text(&status["rpcProtocol"]);
    let ours = orcharness_rpc::PROTOCOL_VERSION;
    row(
        tr!("protocol", "protocole"),
        &trf!("{protocol} (orcli: {ours})", "{protocol} (orcli : {ours})"),
    );
    row(
        tr!("available", "disponible"),
        &match status["available"].as_bool() {
            Some(true) => tr!("yes", "oui"),
            Some(false) => tr!("no", "non"),
            None => unknown,
        },
    );
    Ok(())
}

/// Whether this run keeps a trace: `--debug`, or `ORCLI_DEBUG` set to anything but `0`.
fn debug_asked(options: &Options, env: Option<&str>) -> bool {
    options.debug || env.is_some_and(|value| !value.is_empty() && value != "0")
}

/// Turns the trace on. A trace that cannot be opened is said and the command goes on
/// without it: a diagnosis must not fail for want of its own log.
/// The command as the trace's header says it. The words of a prompt stay out; the trace
/// holds its call anyway, its secrets masked. The parameters of `call` too: they may hold a
/// key, and the header is written as it is.
fn traced_command(options: &Options) -> Vec<String> {
    match (
        options.print,
        options.positional.first().map(String::as_str),
    ) {
        (true, _) => Vec::new(),
        (false, Some("call")) => options.positional.iter().take(2).cloned().collect(),
        // The command of `mcp add` may hold a key: its name is enough.
        (false, Some("mcp")) => options.positional.iter().take(3).cloned().collect(),
        (false, _) => options.positional.clone(),
    }
}

fn start_trace(options: &Options) {
    let header = serde_json::json!({
        "orcli": env!("CARGO_PKG_VERSION"),
        "command": traced_command(options),
        "print": options.print,
        "engine": options.engine,
        "model": options.model,
        "mode": options.mode,
        "yolo": options.yolo,
    });
    let started = install::home().and_then(|home| trace::start(&home.join("debug.log"), header));
    if let Err(error) = started {
        eprintln!("{}", trf!("no trace: {error}", "pas de trace : {error}"));
    }
}

/// How long each call of the diagnosis may take: a daemon that hangs is reported, not
/// waited for 300 s a call.
const DOCTOR_CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether the terminal takes the keyboard enhancement the interface asks for (Ctrl+Enter
/// told apart from Enter); `None` without a terminal on both ends to ask, or when it does
/// not answer.
fn keyboard_enhancement() -> Option<bool> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return None;
    }
    ratatui::crossterm::terminal::supports_keyboard_enhancement().ok()
}

/// `orcli doctor`: the diagnosis on the data folder's daemon (on Windows, one of its own:
/// while a session holds the data folder that one stops at once, its log says why, and
/// `/doctor` there gives the report).
fn doctor(options: &Options) -> Result<(), String> {
    let endpoint = endpoint(options)?;
    let (daemon, mut head) = match &endpoint {
        daemon::Endpoint::Local { harness, data } => (
            open_for_doctor(harness, data)?,
            vec![
                (
                    tr!("program", "programme").to_owned(),
                    harness.program.display().to_string(),
                ),
                (
                    tr!("data", "données").to_owned(),
                    data.display().to_string(),
                ),
            ],
        ),
        daemon::Endpoint::Ssh(host) => (
            endpoint.start(|_| {})?,
            vec![("SSH".to_owned(), host.clone())],
        ),
    };
    let mut report =
        doctor::collect(&|method, params| daemon.call_within(method, params, DOCTOR_CALL_LIMIT));
    report["terminal"] = doctor::terminal(keyboard_enhancement());
    report["configuration"] = serde_json::json!(&options.config_origins);
    let updates = upgrade::cached_report(
        install::home().ok().as_deref(),
        options.chrome.update_channel.unwrap_or_default(),
    );
    report["updates"] = serde_json::json!(updates);
    if options.json {
        say(report);
        return Ok(());
    }
    head.extend(updates.rows());
    if let Some(path) = trace::path() {
        head.push(("trace".to_owned(), path.display().to_string()));
    }
    for line in doctor::render(&report, &head) {
        say(line);
    }
    Ok(())
}

fn open_for_doctor(harness: &install::Harness, data: &Path) -> Result<daemon::Daemon, String> {
    let mut daemon = daemon::Daemon::open(harness, data, |_| {})?;
    // The protocol must be confirmed before collecting the diagnostic report.
    if let Err(refusal) = daemon.check(&harness.program, daemon::PROTOCOL_WAIT, || {}) {
        // A shared daemon that stops is said by `Daemon::open`; only Windows' own one is
        // explained here.
        if cfg!(unix) || !client::says_lost(&refusal) {
            return Err(refusal);
        }
        let last = daemon::log_tail(data, 1).pop().unwrap_or_default();
        return Err(trf!(
            "{refusal}\nthe daemon stopped as it started; its log ends with:\n  {last}\nIf a \
             orcli session is open on this data folder, type /doctor in it: one harness \
             per data folder.",
            "{refusal}\nle daemon s’est arrêté en démarrant ; son journal finit par :\n  {last}\nSi \
             une session orcli est ouverte sur ce dossier de données, tape /diagnostic \
             dedans : un seul harness par dossier de données."
        ));
    }
    Ok(daemon)
}

/// `orcli check-package <folder>`, which the installers run before a package becomes
/// the active one: its manifest, then its daemon asked `--rpc-protocol`, which must print
/// orcli's RPC protocol within `daemon::PROTOCOL_WAIT`. A stale daemon beside a fresh
/// manifest is refused, as one older than the flag or one that does not answer. Nothing is
/// written: the daemon opens no data folder for this flag.
fn check_package(folder: &Path) -> Result<(), String> {
    if folder.is_file() {
        #[cfg(target_os = "linux")]
        {
            daemon::check_bash_program(folder, daemon::PROTOCOL_WAIT)?;
            return daemon::check_program(folder, daemon::PROTOCOL_WAIT);
        }
        #[cfg(not(target_os = "linux"))]
        return Err(tr!(
            "the Bash harness requires Linux and Bubblewrap",
            "le harness Bash nécessite Linux et Bubblewrap"
        )
        .to_owned());
    }
    let harness = install::package(folder)?;
    daemon::check_program(&harness.program, daemon::PROTOCOL_WAIT)
}

/// `orcli upgrade [<version>]`, each step on its own line.
fn upgrade(version: Option<&str>, channel: update::Channel) -> Result<(), String> {
    for line in upgrade::upgrade(&install::home()?, version, channel)?.lines {
        say(line);
    }
    Ok(())
}

/// One raw call, for a script or to look at what the harness answers.
fn call(options: &Options, method: &str, params: Option<&str>) -> Result<(), String> {
    let params = match params {
        Some(text) => {
            serde_json::from_str(text).map_err(|e| trf!("params: {e}", "paramètres : {e}"))?
        }
        None => Value::Null,
    };
    let daemon = start_daemon(options)?;
    say(daemon.call(method, params)?);
    Ok(())
}

/// `orcli mcp list`: the servers of the user's files and of the current folder.
fn mcp_list(options: &Options) -> Result<(), String> {
    let folder = std::env::current_dir()
        .map_err(|e| trf!("current folder: {e}", "dossier courant : {e}"))?;
    let daemon = start_daemon(options)?;
    let listing = daemon.call(
        "harness_mcp_servers",
        serde_json::json!({ "folders": [folder] }),
    )?;
    // The folder's project, as the `/mcp` report finds it; a folder outside any is none.
    let project = daemon
        .call(
            "harness_project_trust",
            serde_json::json!({ "folder": folder }),
        )
        .ok();
    let project = project.as_ref().and_then(|trust| trust["project"].as_str());
    if options.json {
        say(listing);
        return Ok(());
    }
    if let Some(error) = listing["error"].as_str() {
        eprintln!("{error}");
    }
    for line in mcp::list_lines(&mcp::folder_servers(&listing, project, mcp::Agents::All)) {
        say(line);
    }
    Ok(())
}

/// `orcli mcp add <name> …`: into the harness's own `mcp.json`.
fn mcp_add(options: &Options, name: &str, command: &[String]) -> Result<(), String> {
    let config = mcp::server_config(
        options.url.as_deref(),
        command,
        &options.headers,
        &options.env,
    )?;
    let daemon = start_daemon(options)?;
    let params = serde_json::json!({ "name": name, "config": config });
    daemon.call("harness_mcp_add", params)?;
    let listing = daemon.call("harness_mcp_servers", serde_json::json!({}))?;
    let file = listing["file"].as_str().unwrap_or("mcp.json");
    say(trf!(
        "MCP server \"{name}\" added to {file}",
        "Serveur MCP « {name} » ajouté à {file}"
    ));
    Ok(())
}

fn mcp_edit(options: &Options, name: &str, action: &str) -> Result<(), String> {
    let (method, params) = match action {
        "remove" => ("harness_mcp_remove", serde_json::json!({ "name": name })),
        "enable" | "disable" => (
            "harness_mcp_enable",
            serde_json::json!({ "name": name, "enabled": action == "enable" }),
        ),
        _ => unreachable!("only MCP edit commands reach this handler"),
    };
    start_daemon(options)?.call(method, params)?;
    Ok(())
}

fn mcp_test(options: &Options, name: &str) -> Result<(), String> {
    let params = mcp::server_ref(name, options.source.as_deref());
    let probe = start_daemon(options)?.call("harness_mcp_probe", params)?;
    let (status, error) = mcp::status_of(&probe);
    if status != "connected" {
        return Err(error.map_or_else(
            || {
                trf!(
                    "MCP probe ended with status {status}",
                    "Le test MCP a renvoyé l’état {status}"
                )
            },
            str::to_owned,
        ));
    }
    let label = probe["name"].as_str().unwrap_or(name);
    say(trf!(
        "MCP server \"{label}\" connected",
        "Serveur MCP « {label} » connecté"
    ));
    for tool in probe["tools"].as_array().into_iter().flatten() {
        if let Some(name) = tool["name"].as_str() {
            say(name);
        }
    }
    Ok(())
}

fn enable_plugin_mcp(options: &Options, plugin: &str, server: &str) -> Result<(), String> {
    if !options.confirm {
        return Err(tr!(
            "Review the declaration with plugin mcp, then confirm this server with --confirm.",
            "Examine la déclaration avec plugin mcp, puis confirme ce serveur avec --confirm."
        )
        .to_owned());
    }
    if options.ssh.is_some() {
        return Err(tr!(
            "Register plugin servers with the local harness.",
            "Enregistre les serveurs des plugins auprès du harness local."
        )
        .to_owned());
    }
    let config = plugin::mcp(&install::user()?, plugin, server)?;
    let name = format!("{plugin}-{server}");
    let daemon = start_daemon(options)?;
    daemon.call(
        "harness_mcp_add",
        serde_json::json!({ "name": name, "config": config }),
    )?;
    say(trf!(
        "MCP server {name} registered",
        "Serveur MCP {name} enregistré"
    ));
    Ok(())
}

/// `orcli mcp auth <name>`, `orcli mcp logout <name>`.
fn mcp_auth(options: &Options, name: &str, logout: bool) -> Result<(), String> {
    let daemon = start_daemon(options)?;
    if !logout {
        return mcp::auth(&daemon, name, options.source.as_deref());
    }
    let params = mcp::server_ref(name, options.source.as_deref());
    let answer = daemon.call("harness_mcp_logout", params)?;
    say(mcp::logout_line(name, &answer));
    Ok(())
}

fn interactive(options: &Options, resume: Option<tui::Resume>) -> Result<(), String> {
    let extra_directories = extra_directories(options)?;
    let endpoint = endpoint(options)?;
    let mode = session_mode(options, endpoint.kind())?;
    let engine = match (endpoint.kind(), options.engine.as_deref()) {
        (install::HarnessKind::Bash, Some("claude")) => Some("claude-bash".into()),
        (install::HarnessKind::Bash, Some("chatgpt")) => Some("codex".into()),
        _ => options.engine.clone(),
    };
    let (folder, resume) = if options.ssh.is_some() {
        let resume = match resume {
            Some(id @ tui::Resume::Id(_)) => id,
            Some(tui::Resume::Last { .. }) => tui::Resume::Last { all: true },
            Some(tui::Resume::Pick { .. }) | None => tui::Resume::Pick { all: true },
        };
        (PathBuf::new(), Some(resume))
    } else {
        let folder = std::env::current_dir()
            .map_err(|e| trf!("current folder: {e}", "dossier courant : {e}"))?;
        (folder, resume)
    };
    tui::run(
        &endpoint,
        tui::Settings {
            placement: options.placement.clone(),
            workers: options.workers,
            folder,
            engine,
            model: options.model.clone(),
            effort: options.effort.clone(),
            mode,
            resume,
            // Kept in orcli's own folder, as Codex keeps `~/.codex/history.jsonl`.
            history: install::home().ok().map(|home| home.join("history.jsonl")),
            last: choices::path(),
            user: install::user().ok(),
            chrome: options.chrome.clone(),
        },
        options.initial_prompt.as_deref(),
        options.fork,
        extra_directories,
    )
}

fn extra_directories(options: &Options) -> Result<Vec<String>, String> {
    options
        .extra_directories
        .iter()
        .map(|directory| {
            let absolute = std::path::absolute(directory).map_err(|error| {
                let directory = directory.display();
                trf!(
                    "could not resolve folder {directory}: {error}",
                    "impossible de résoudre le dossier {directory} : {error}"
                )
            })?;
            absolute
                .into_os_string()
                .into_string()
                .map_err(|directory| {
                    let directory = Path::new(&directory).display();
                    trf!(
                        "folder path is not valid UTF-8: {directory}",
                        "le chemin du dossier n’est pas en UTF-8 valide : {directory}"
                    )
                })
        })
        .collect()
}

/// `-p`: a prompt from the command line, standard input, or both.
fn print_turn(options: &Options) -> Result<u8, String> {
    let prompt = options.positional.join(" ");
    let mut stdin = std::io::stdin();
    let mut input = String::new();
    if !std::io::IsTerminal::is_terminal(&stdin) {
        std::thread::scope(|scope| {
            let (done, reading) = std::sync::mpsc::channel::<()>();
            scope.spawn(move || {
                if reading.recv_timeout(std::time::Duration::from_millis(500))
                    == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    eprintln!(
                        "{}",
                        tr!(
                            "Waiting for standard input to close before sending the prompt.",
                            "En attente de la fermeture de l’entrée standard avant l’envoi de la consigne."
                        )
                    );
                }
            });
            let read = std::io::Read::read_to_string(&mut stdin, &mut input);
            let _ = done.send(());
            read
        })
        .map_err(|e| trf!("standard input: {e}", "entrée standard : {e}"))?;
    }
    let prompt = match prompt.trim() {
        "" => input.trim().to_owned(),
        prompt if input.is_empty() => prompt.to_owned(),
        prompt => {
            let newline = if input.ends_with('\n') { "" } else { "\n" };
            format!("{prompt}\n\n<stdin>\n{input}{newline}</stdin>")
        }
    };
    if prompt.is_empty() {
        return Err(tr!(
            "-p expects a prompt, as argument or on standard input",
            "-p attend une consigne, en argument ou sur l’entrée standard"
        )
        .to_owned());
    }
    let folder = if options.ssh.is_some() {
        PathBuf::new()
    } else {
        std::env::current_dir().map_err(|e| trf!("current folder: {e}", "dossier courant : {e}"))?
    };
    run_turn(options, prompt, folder, None)
}

fn run_turn(
    options: &Options,
    prompt: String,
    folder: PathBuf,
    review_scope: Option<&review::Scope>,
) -> Result<u8, String> {
    let output_schema = options
        .output_schema
        .as_deref()
        .map(|path| {
            let file = std::fs::read(path).map_err(|error| {
                let path = path.display();
                trf!(
                    "--output-schema: could not read {path}: {error}",
                    "--output-schema : impossible de lire {path} : {error}"
                )
            })?;
            let document: Value = serde_json::from_slice(&file).map_err(|error| {
                let path = path.display();
                trf!(
                    "--output-schema: invalid JSON in {path}: {error}",
                    "--output-schema : JSON invalide dans {path} : {error}"
                )
            })?;
            if !document.is_object() {
                let path = path.display();
                return Err(trf!(
                    "--output-schema: {path} must contain a JSON object",
                    "--output-schema : {path} doit contenir un objet JSON"
                ));
            }
            Ok(document)
        })
        .transpose()?;
    let images = tui::attachment::from_paths(&options.images)?;
    let extra_directories = extra_directories(options)?;
    let endpoint = endpoint(options)?;
    if !images.is_empty() && endpoint.kind() == install::HarnessKind::Bash {
        return Err(tr!(
            "--image requires the Kernel harness",
            "--image exige le harness Kernel"
        )
        .to_owned());
    }
    let mode = if review_scope.is_some() {
        "plan".to_owned()
    } else {
        session_mode(options, endpoint.kind())?
    };
    print::run(
        &endpoint,
        print::Request {
            prompt,
            folder,
            engine: options.engine.clone(),
            model: options.model.clone(),
            effort: options.effort.clone(),
            mode,
            placement: options.placement.clone(),
            workers: options.workers,
            ephemeral: options.ephemeral,
            archived: options.archived,
            fork: options.fork,
            timeout: options
                .timeout
                .map(|seconds| std::time::Duration::from_secs(u64::from(seconds))),
            limits: options.turn_limits,
            extra_directories,
            format: match (options.json, options.json_stream) {
                (_, true) => print::Format::JsonStream,
                (true, false) => print::Format::Json,
                (false, false) => print::Format::Text,
            },
            resume: options
                .resume_id
                .clone()
                .map(print::Resume::Id)
                .or(options.last.then_some(print::Resume::Last)),
            output: options.output.clone(),
            output_schema,
            images,
            review_scope,
        },
    )
}

/// A line on standard output. Read through a pipe that closed (`| head`), it ends
/// orcli quietly, as a command line tool does, where `println!` panicked.
pub fn say(text: impl std::fmt::Display) {
    use std::io::Write;
    if let Err(error) = writeln!(std::io::stdout(), "{text}") {
        if error.kind() != std::io::ErrorKind::BrokenPipe {
            eprintln!(
                "{}",
                trf!(
                    "error: standard output: {error}",
                    "erreur : sortie standard : {error}"
                )
            );
        }
        std::process::exit(match error.kind() {
            std::io::ErrorKind::BrokenPipe => 0,
            _ => 1,
        });
    }
}

fn main() -> ExitCode {
    // Choose the language from still-readable arguments before reporting a bad OS argument.
    let env = std::env::var("ORCLI_LANG").ok();
    i18n::set(i18n::chosen(None, env.as_deref()));
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let readable: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
    let lang = lang_option(&readable);
    if let Ok(lang) = lang {
        i18n::set(i18n::chosen(lang, env.as_deref()));
    }
    // An argument that is not UTF-8 is refused by name rather than with a panic.
    let args: Vec<String> = match args.into_iter().map(|arg| arg.into_string()).collect() {
        Ok(args) => args,
        Err(arg) => {
            let arg = arg.to_string_lossy();
            eprintln!(
                "{}",
                trf!(
                    "error: the argument {arg:?} is not valid UTF-8",
                    "erreur : l’argument {arg:?} n’est pas de l’UTF-8 valide"
                )
            );
            return ExitCode::from(2);
        }
    };
    let lang = match lang {
        Ok(lang) => lang,
        Err(error) => {
            eprintln!("{error}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };
    let defaults = (|| {
        let profile = early_value(&args, "--profile")?
            .map(str::to_owned)
            .or_else(|| std::env::var("ORCLI_PROFILE").ok());
        let user = match config::path() {
            Ok(path) => Some(path),
            Err(error) if profile.is_some() => return Err(error),
            Err(_) => None,
        };
        let project = if early_value(&args, "--ssh")?.is_none() {
            let folder = std::env::current_dir()
                .ok()
                .map(|directory| {
                    early_value(&args, "--cd")
                        .map(|asked| asked.map_or(directory.clone(), |path| directory.join(path)))
                })
                .transpose()?;
            folder.as_deref().map(config::project_path)
        } else {
            None
        };
        config::resolve(user.as_deref(), project.as_deref(), profile.as_deref())
    })();
    let (defaults, mut config_origins) = match defaults {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("{}", trf!("error: {error}", "erreur : {error}"));
            return ExitCode::from(2);
        }
    };
    i18n::set(i18n::chosen(lang.or(defaults.lang), env.as_deref()));
    if help_asked(&args) {
        say(usage());
        return ExitCode::SUCCESS;
    }
    if args == ["--version"] {
        say(format_args!("orcli {}", env!("CARGO_PKG_VERSION")));
        return ExitCode::SUCCESS;
    }
    let mut options = match parse(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };
    if let Some(folder) = &options.folder {
        if let Err(error) = std::env::set_current_dir(folder) {
            let folder = folder.display();
            return command_exit(Err(trf!(
                "could not enter working folder {folder}: {error}",
                "impossible d’entrer dans le dossier de travail {folder} : {error}"
            )));
        }
    }
    for (key, explicit) in [
        ("engine", options.engine.is_some()),
        ("model", options.model.is_some()),
        ("effort", options.effort.is_some()),
        ("mode", options.mode.is_some() || options.yolo),
        ("lang", lang.is_some()),
    ] {
        if explicit {
            config_origins.settings.remove(key);
        }
    }
    options.config_origins = config_origins;
    options.engine = options.engine.or(defaults.engine);
    options.model = options.model.or(defaults.model);
    options.effort = options.effort.or(defaults.effort);
    if options.mode.is_none() {
        options.mode_from_profile = defaults.mode.is_some();
        options.mode = defaults.mode;
    }
    options.chrome = defaults.chrome;
    let channel = options
        .update_channel
        .or(options.chrome.update_channel)
        .unwrap_or_default();
    if debug_asked(&options, std::env::var("ORCLI_DEBUG").ok().as_deref()) {
        start_trace(&options);
    }
    if let Some(target) = &options.review {
        return ExitCode::from(review::run(&options, target));
    }
    if options.print {
        return command_exit(print_turn(&options));
    }
    let positional: Vec<&str> = options.positional.iter().map(String::as_str).collect();
    let result = match positional.as_slice() {
        [] if options.resume_id.is_some() => {
            interactive(&options, options.resume_id.clone().map(tui::Resume::Id))
        }
        [] if options.last => interactive(&options, Some(tui::Resume::Last { all: options.all })),
        [] => interactive(&options, None),
        ["resume"] => interactive(
            &options,
            Some(match options.last {
                true => tui::Resume::Last { all: options.all },
                false => tui::Resume::Pick { all: options.all },
            }),
        ),
        ["resume", id] => interactive(&options, Some(tui::Resume::Id((*id).to_owned()))),
        ["status"] => status(&options),
        ["doctor"] => {
            doctor(&options).map_err(|error| format!("{error}\n{}", configuration_location()))
        }
        ["login", engine] => {
            harness(&options).and_then(|(harness, _)| harness.bash_login(engine, false))
        }
        ["login", engine, "device"] => {
            harness(&options).and_then(|(harness, _)| harness.bash_login(engine, true))
        }
        ["call", method] => call(&options, method, None),
        ["call", method, params] => call(&options, method, Some(params)),
        ["sessions", "list"] => sessions::list(&options),
        ["sessions", "delete", id] => sessions::delete(&options, id),
        ["sessions", action @ ("archive" | "unarchive"), id] => {
            sessions::archive(&options, id, *action == "archive")
        }
        ["sessions", "export", id, path @ ..] if path.len() <= 1 => {
            sessions::export(&options, id, path.first().copied().map(Path::new))
        }
        ["sessions" | "task", "wait", id] => {
            return command_exit(sessions::wait::run(&options, id))
        }
        ["plugin", "add", source] => install::user()
            .and_then(|user| plugin::add(&user, Path::new(source)))
            .map(say),
        ["plugin", "list"] => install::user()
            .and_then(|user| plugin::installed(&user))
            .map(|packages| {
                for package in packages {
                    say(package.name);
                }
            }),
        ["plugin", "update", name] => install::user().and_then(|user| plugin::update(&user, name)),
        ["plugin", "remove", name] => install::user().and_then(|user| plugin::remove(&user, name)),
        ["plugin", "mcp", name, server] => install::user()
            .and_then(|user| plugin::mcp(&user, name, server))
            .map(say),
        ["plugin", "enable-mcp", name, server] => enable_plugin_mcp(&options, name, server),
        ["mcp", "list"] => mcp_list(&options),
        ["mcp", "add", name, command @ ..] => {
            let command: Vec<String> = command.iter().map(|word| (*word).to_owned()).collect();
            mcp_add(&options, name, &command)
        }
        ["mcp", action @ ("remove" | "enable" | "disable"), name] => {
            mcp_edit(&options, name, action)
        }
        ["mcp", "test", name] => mcp_test(&options, name),
        ["mcp", "auth", name] => mcp_auth(&options, name, false),
        ["mcp", "logout", name] => mcp_auth(&options, name, true),
        ["completions", shell] => completions::script(shell).map(say),
        ["check-package", folder] => {
            interrupt::catch();
            let result = check_package(Path::new(folder));
            let exit = command_exit(result.map(|()| 0));
            return if interrupt::caught() {
                ExitCode::from(130)
            } else {
                exit
            };
        }
        ["__install-release"] => install::home()
            .and_then(|home| upgrade::install_release(&home))
            .map(say),
        ["upgrade" | "update"] if options.check_update => install::home()
            .and_then(|home| upgrade::check(&home, channel))
            .map(say),
        ["upgrade" | "update", "harness"] | ["harness", "update"] => install::home()
            .and_then(|home| update::for_channel(&home, channel))
            .map(say),
        ["upgrade" | "update"] => upgrade(None, channel),
        ["upgrade" | "update", version] => {
            // A pinned CLI can predate channel-aware harness updates.
            upgrade(Some(version), options.update_channel.unwrap_or_default())
        }
        ["help"] => {
            say(usage());
            Ok(())
        }
        _ => {
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
    };
    command_exit(result.map(|()| 0))
}

fn command_exit(result: Result<u8, String>) -> ExitCode {
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("{}", trf!("error: {error}", "erreur : {error}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_is_still_literal_prompt_text_in_print_mode() {
        let options = parse(["-p", "review"].map(String::from)).unwrap();
        assert!(options.print);
        assert!(options.review.is_none());
        assert_eq!(options.positional, ["review"]);
    }

    /// `orcli --debug call <method> '{"apiKey":…}'`: the header of the trace names the
    /// method, never its parameters, which are written unmasked there.
    #[test]
    fn the_trace_header_keeps_the_parameters_of_a_call_out() {
        let options = parse(
            [
                "call",
                "harness_provider_instance_add",
                r#"{"apiKey":"sk-secret"}"#,
            ]
            .map(String::from),
        )
        .unwrap();
        assert_eq!(
            traced_command(&options),
            ["call", "harness_provider_instance_add"]
        );
        let options = parse(["resume", "desk-1"].map(String::from)).unwrap();
        assert_eq!(traced_command(&options), ["resume", "desk-1"]);
    }

    /// `doctor` checks identity and protocol before any diagnostic call reaches the daemon.
    #[cfg(unix)]
    #[test]
    fn the_doctor_asks_nothing_of_a_daemon_it_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let asked = crate::daemon::tests::socket_daemon(
            &data,
            serde_json::json!("0.2.14+kernel"),
            serde_json::json!({ "sandbox": "x" }),
        );
        let options = Options {
            harness: Some(dir.path().join("missing-orcharness-kerneld")),
            data: Some(data),
            ..Options::default()
        };
        let error = doctor(&options).unwrap_err();
        assert!(
            error.contains("harness_status n’a pas de rpcProtocol"),
            "{error}"
        );
        assert_eq!(
            asked.try_iter().collect::<Vec<_>>(),
            ["server_version", "harness_status"]
        );
    }

    #[test]
    fn bash_offers_three_modes_with_an_explicit_yolo() {
        use install::HarnessKind::{Bash, Kernel};
        let options = Options::default();
        assert_eq!(session_mode(&options, Kernel), Ok("auto".to_owned()));
        assert_eq!(session_mode(&options, Bash), Ok("auto".to_owned()));
        for mode in ["plan", "auto"] {
            let options = parse(["--mode", mode].map(String::from)).unwrap();
            assert_eq!(session_mode(&options, Bash), Ok(mode.to_owned()));
        }
        assert!(parse(["--mode", "ask"].map(String::from)).is_err());
        let options = parse(["--mode", "full"].map(String::from)).unwrap();
        assert_eq!(session_mode(&options, Bash), Ok("full".to_owned()));
        let options = Options {
            mode_from_profile: true,
            ..options
        };
        assert!(session_mode(&options, Bash).is_err());
        assert_eq!(session_mode(&options, Kernel), Ok("full".to_owned()));
        let options = parse(["--yolo"].map(String::from)).unwrap();
        assert_eq!(session_mode(&options, Bash), Ok("full".to_owned()));
    }

    /// `mcp add`: the words after `--` are the command, its own options included; the
    /// options of a server go with `mcp add` alone.
    #[test]
    fn mcp_add_takes_its_command_after_the_double_dash() {
        let args = [
            "mcp", "add", "docs", "--env", "KEY=a=b", "--data", "d", "--", "npx", "-y", "srv",
            "--stdio",
        ];
        let options = parse(args.map(String::from)).unwrap();
        assert_eq!(
            options.positional,
            ["mcp", "add", "docs", "npx", "-y", "srv", "--stdio"]
        );
        assert_eq!(options.env, [("KEY".to_owned(), "a=b".to_owned())]);
        assert_eq!(options.data, Some("d".into()));
        assert_eq!(traced_command(&options), ["mcp", "add", "docs"]);
        let remote = [
            "mcp",
            "add",
            "web",
            "--url",
            "https://h/mcp",
            "--header",
            "X=1",
        ];
        let options = parse(remote.map(String::from)).unwrap();
        assert_eq!(options.url.as_deref(), Some("https://h/mcp"));
        assert_eq!(options.headers, [("X".to_owned(), "1".to_owned())]);
        for refused in [
            &["mcp", "list", "--url", "https://h/mcp"][..],
            &["status", "--env", "A=1"],
            &["mcp", "add", "x", "--header", "novalue"],
            &["-p", "mcp", "add", "--url", "https://h"],
        ] {
            assert!(
                parse(refused.iter().map(|word| (*word).to_owned())).is_err(),
                "{refused:?}"
            );
        }
    }

    /// `--source` names the declaration of `mcp auth` and `mcp logout`, among the harness's
    /// four sources; anywhere else it is refused.
    #[test]
    fn source_goes_with_mcp_auth_logout_and_test() {
        let words = |words: &[&str]| {
            words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>()
        };
        for source in mcp::SOURCES {
            for command in ["auth", "logout", "test"] {
                let options = parse(words(&["mcp", command, "both", "--source", source])).unwrap();
                assert_eq!(options.source.as_deref(), Some(source));
                assert_eq!(options.positional, ["mcp", command, "both"]);
            }
        }
        assert_eq!(parse(words(&["mcp", "auth", "x"])).unwrap().source, None);
        for refused in [
            &["mcp", "auth", "x", "--source", ".mcp.json"][..],
            &["mcp", "auth", "x", "--source"],
            &["mcp", "list", "--source", "codex"],
            &[
                "mcp",
                "add",
                "x",
                "--source",
                "codex",
                "--url",
                "https://h/mcp",
            ],
            &["status", "--source", "user"],
            &["-p", "mcp", "auth", "x", "--source", "claude"],
        ] {
            assert!(parse(words(refused)).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn options_and_positionals_are_told_apart() {
        let args = [
            "status",
            "--json",
            "--data",
            "d",
            "--harness",
            "h",
            "--mode",
            "auto",
        ]
        .map(String::from);
        assert_eq!(
            parse(args),
            Ok(Options {
                harness: Some("h".into()),
                data: Some("d".into()),
                mode: Some("auto".into()),
                json: true,
                positional: vec!["status".into()],
                ..Options::default()
            })
        );
    }

    #[test]
    fn continue_aliases_select_the_latest_session_interactively_and_in_print_mode() {
        for flag in ["-c", "--continue"] {
            let interactive = parse([flag].map(String::from)).unwrap();
            assert!(interactive.last && interactive.positional.is_empty());
            let headless = parse([flag, "-p", "continue"].map(String::from)).unwrap();
            assert!(headless.last && headless.print);
        }
        for flag in ["-s", "--session"] {
            let interactive = parse([flag, "desk-42"].map(String::from)).unwrap();
            assert_eq!(interactive.resume_id.as_deref(), Some("desk-42"));
            let headless = parse([flag, "desk-42", "-p", "continue"].map(String::from)).unwrap();
            assert!(headless.print && headless.resume_id.as_deref() == Some("desk-42"));
            assert!(parse(["-c", flag, "desk-42"].map(String::from)).is_err());
        }
    }

    #[test]
    fn interactive_arguments_fill_the_draft_with_or_without_a_resume() {
        let parse = |args: &[&str]| super::parse(args.iter().map(|arg| (*arg).into())).unwrap();
        for args in [
            &["text to edit"][..],
            &["-c", "text", "to", "edit"][..],
            &["-s", "past", "text to edit"][..],
        ] {
            let options = parse(args);
            assert_eq!(options.initial_prompt.as_deref(), Some("text to edit"));
            assert!(options.positional.is_empty());
        }
        assert!(parse(&["-c", "text"]).last);
        assert_eq!(
            parse(&["-s", "past", "text"]).resume_id.as_deref(),
            Some("past")
        );
        assert_eq!(parse(&["status"]).positional, ["status"]);
        assert_eq!(
            parse(&["--", "status", "-h"]).initial_prompt.as_deref(),
            Some("status -h")
        );
    }

    #[test]
    fn yolo_is_the_full_mode_and_resume_takes_its_flags() {
        let options = parse(["resume", "--yolo", "--last", "--all"].map(String::from)).unwrap();
        assert!(options.yolo && options.last && options.all);
        assert_eq!(options.positional, ["resume"]);
        assert!(parse(["--yolo", "--mode", "full"].map(String::from)).is_ok());
        assert!(parse(["--yolo", "--mode", "ask"].map(String::from)).is_err());
        let codex = parse(["--dangerously-bypass-approvals-and-sandbox".to_owned()]).unwrap();
        assert!(codex.yolo);
    }

    #[test]
    fn print_takes_the_words_that_follow_as_its_prompt() {
        let options = parse(["-p", "dis", "bonjour", "--mode", "auto"].map(String::from)).unwrap();
        assert!(options.print);
        assert_eq!(options.positional, ["dis", "bonjour"]);
        assert_eq!(options.mode.as_deref(), Some("auto"));
        assert!(parse(["--print".to_owned()]).unwrap().print);
    }

    #[test]
    fn print_only_output_options_have_localized_conflict_messages() {
        for (args, en, fr) in [
            (
                &["--json-stream"][..],
                "--json-stream needs -p and cannot be combined with --json",
                "--json-stream demande -p et ne se combine pas avec --json",
            ),
            (
                &["-p", "--json-stream", "--json", "hello"][..],
                "--json-stream needs -p and cannot be combined with --json",
                "--json-stream demande -p et ne se combine pas avec --json",
            ),
            (
                &["-o", "answer.txt"][..],
                "--output needs -p, review, or sessions export",
                "--output demande -p, review ou sessions export",
            ),
        ] {
            for (lang, expected) in [(i18n::Lang::En, en), (i18n::Lang::Fr, fr)] {
                let error =
                    i18n::with(lang, || parse(args.iter().map(|arg| (*arg).into()))).unwrap_err();
                assert_eq!(error, expected);
            }
        }
    }

    #[test]
    fn ephemeral_requires_a_fresh_print_turn_without_workers() {
        let parse = |args: &[&str]| super::parse(args.iter().map(|arg| (*arg).to_owned()));
        assert!(
            parse(&["--print", "--ephemeral", "hello"])
                .unwrap()
                .ephemeral
        );
        assert!(!parse(&["-p", "--", "--ephemeral"]).unwrap().ephemeral);
        for args in [
            &["--ephemeral"][..],
            &["resume", "--ephemeral"],
            &["-p", "--ephemeral", "--workers"],
        ] {
            assert!(parse(args).unwrap_err().contains("--ephemeral"));
        }
        for flag in ["-c", "--continue", "--last"] {
            let error = parse(&["-p", "--ephemeral", flag, "hello"]).unwrap_err();
            assert!(error.contains("--continue") && error.contains("--session"));
        }
        for flag in ["-s", "--session", "--resume"] {
            let error = parse(&["-p", "--ephemeral", flag, "desk-1", "hello"]).unwrap_err();
            assert!(error.contains("--continue") && error.contains("--session"));
        }
    }

    #[test]
    fn an_unknown_option_value_or_a_missing_one_is_an_error() {
        assert!(parse(["--nope".to_owned()]).is_err());
        assert!(parse(["--data".to_owned()]).is_err());
        assert!(parse(["--mode", "yolo"].map(String::from)).is_err());
        assert!(parse(["--placement", "cloud"].map(String::from)).is_err());
    }

    #[test]
    fn debug_is_asked_by_its_option_or_its_variable() {
        let options = parse(["doctor", "--debug"].map(String::from)).unwrap();
        assert!(options.debug);
        assert_eq!(options.positional, ["doctor"]);
        assert!(debug_asked(&options, None));
        let plain = Options::default();
        assert!(!debug_asked(&plain, None));
        assert!(!debug_asked(&plain, Some("")) && !debug_asked(&plain, Some("0")));
        assert!(debug_asked(&plain, Some("1")));
    }

    #[test]
    fn lang_names_english_or_french_and_nothing_else() {
        use i18n::Lang;
        let options = parse(["--lang", "en", "status"].map(String::from)).unwrap();
        assert_eq!(options.lang, Some(Lang::En));
        assert_eq!(options.positional, ["status"]);
        assert_eq!(
            lang_option(&["--help", "--lang", "fr"].map(String::from)),
            Ok(Some(Lang::Fr))
        );
        assert_eq!(lang_option(&["--help".to_owned()]), Ok(None));
        assert!(lang_option(&["--lang".to_owned()]).is_err());
        let error = i18n::with(Lang::En, || {
            parse(["--lang", "de"].map(String::from)).unwrap_err()
        });
        assert_eq!(error, "--lang: unknown de (en, fr)");
        assert!(lang_option(&["--lang", "de"].map(String::from)).is_err());
    }

    #[test]
    fn the_usage_is_whole_in_english_and_documents_the_language() {
        let english = i18n::with(i18n::Lang::En, usage);
        assert!(english.starts_with("orcli [options]            Open an interactive session"));
        assert!(english.contains("  --lang <en|fr>         Language of the interface"));
        assert!(english.contains("ORCLI_LANG"));
        assert!(!english.contains("Moteur"));
        let french = usage();
        assert!(french.contains("  --lang <en|fr>         Langue de l’interface"));
        // The two say the same lines, each description in the same column.
        assert_eq!(english.lines().count(), french.lines().count());
        for line in english.lines().chain(french.lines()) {
            if line.starts_with("  ") {
                let at = |n| line.chars().nth(n);
                assert!(at(24) == Some(' ') && at(25) != Some(' '), "{line}");
            }
        }
    }
}
