//! KeePassXC, par `keepassxc-cli`, l'outil en ligne de commande fourni avec l'app : les entrées
//! des clés vont dans le groupe « Drakbase - Apps Market », à la racine de la base (voir
//! [`crate::vault`]).
//!
//! Le mot de passe de la base est demandé une fois par commande, puis passé à keepassxc-cli sur
//! son entrée standard ; il n'est jamais écrit. La base choisie est retenue dans `config.json`.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::password::{self, PasswordSource};
use crate::vault::{Config, GROUP, Manager, RawEntry, Store};

/// Chemin de keepassxc-cli, à la place de la recherche : pour une installation ailleurs que dans
/// Applications.
pub const CLI_VAR: &str = "APPSMARKET_KEEPASSXC_CLI";
/// keepassxc-cli est dans l'app.
const CLI_IN_APP: &str = "KeePassXC.app/Contents/MacOS/keepassxc-cli";

/// Options de KeePassXC, des commandes qui sauvegardent ou relisent les clés.
#[derive(clap::Args, Clone, Default)]
#[group(skip)]
pub struct Args {
    /// Base KeePassXC des sauvegardes (.kdbx), retenue pour les fois suivantes [défaut : celle
    /// retenue, sinon demandée]
    #[arg(long = "keepassxc", value_name = "FICHIER")]
    database: Option<PathBuf>,

    /// Fichier clé de la base KeePassXC, si elle en demande un ; retenu aussi
    #[arg(long = "keepassxc-key-file", value_name = "FICHIER")]
    key_file: Option<PathBuf>,

    /// YubiKey de la base KeePassXC, si elle en demande une : son emplacement, suivi de « : » et
    /// de son numéro de série s'il le faut ; retenue aussi
    #[arg(long = "keepassxc-yubikey", value_name = "EMPLACEMENT")]
    yubikey: Option<String>,
}

impl Args {
    pub fn database(path: &Path) -> Self {
        Self {
            database: Some(path.to_owned()),
            ..Self::default()
        }
    }

    /// Vrai si une option de KeePassXC est donnée : elle désigne ce gestionnaire.
    pub fn given(&self) -> bool {
        self.database.is_some() || self.key_file.is_some() || self.yubikey.is_some()
    }

    /// La base des options, sinon celle retenue, sinon celle que tu indiques, avec la dernière
    /// qu'a ouverte KeePassXC comme proposition.
    fn settings(&self, remembered: Option<Settings>) -> Result<Settings> {
        let mut settings = match (&self.database, remembered) {
            (Some(database), Some(remembered)) if remembered.database == *database => remembered,
            (Some(database), _) => Settings::of(database.clone()),
            (None, Some(remembered)) => remembered,
            (None, None) => Settings::of(ask_database()?),
        };
        if self.key_file.is_some() {
            settings.key_file.clone_from(&self.key_file);
        }
        if self.yubikey.is_some() {
            settings.yubikey.clone_from(&self.yubikey);
        }
        Ok(settings)
    }
}

/// La base KeePassXC, et ce qui l'ouvre en plus de son mot de passe.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    database: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yubikey: Option<String>,
}

impl Settings {
    pub fn database(&self) -> &Path {
        &self.database
    }

    pub(crate) fn of(database: PathBuf) -> Self {
        Self {
            database,
            key_file: None,
            yubikey: None,
        }
    }
}

/// Demande la base au terminal ; une réponse vide prend la dernière qu'a ouverte KeePassXC.
fn ask_database() -> Result<PathBuf> {
    let guess = last_database();
    let prompt = match &guess {
        Some(path) => format!(
            "Base KeePassXC où sauvegarder les clés [{}] : ",
            path.display()
        ),
        None => "Base KeePassXC où sauvegarder les clés (fichier .kdbx) : ".to_owned(),
    };
    let answer = password::ask_line(
        &prompt,
        "la base KeePassXC",
        "indique-la avec --keepassxc <fichier.kdbx>",
    )?;
    match (typed_path(&answer), guess) {
        (Some(path), _) | (None, Some(path)) => Ok(path),
        (None, None) => bail!("aucune base KeePassXC indiquée"),
    }
}

/// Un chemin tapé, ou glissé depuis le Finder : le Terminal protège alors les espaces par des
/// barres obliques inverses, et ajoute une espace finale. `~/` désigne le dossier personnel.
fn typed_path(answer: &str) -> Option<PathBuf> {
    let text = answer.trim().trim_matches(['"', '\'']).replace("\\ ", " ");
    if text.is_empty() {
        return None;
    }
    match (text.strip_prefix("~/"), env::home_dir()) {
        (Some(rest), Some(home)) => Some(home.join(rest)),
        _ => Some(PathBuf::from(text)),
    }
}

/// La dernière base qu'a ouverte KeePassXC, d'après ses réglages, si elle existe encore.
pub fn last_database() -> Option<PathBuf> {
    let home = env::home_dir()?;
    [
        "Library/Caches/KeePassXC/keepassxc.ini",
        "Library/Application Support/KeePassXC/keepassxc.ini",
    ]
    .iter()
    .filter_map(|file| fs::read_to_string(home.join(file)).ok())
    .find_map(|text| parse_last_database(&text))
    .filter(|path| path.is_file())
}

/// `LastDatabases=` des réglages de KeePassXC : une liste séparée par des virgules, la plus
/// récente d'abord.
fn parse_last_database(ini: &str) -> Option<PathBuf> {
    let value = ini
        .lines()
        .find_map(|line| line.trim().strip_prefix("LastDatabases="))?;
    let first = value.split(", ").next()?.trim().trim_matches('"');
    (!first.is_empty()).then(|| PathBuf::from(first))
}

/// keepassxc-cli : celui de `APPSMARKET_KEEPASSXC_CLI`, sinon celui de l'app, sinon celui du PATH.
pub fn find_cli() -> Result<PathBuf> {
    if let Some(path) = env::var_os(CLI_VAR).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let mut candidates = vec![Path::new("/Applications").join(CLI_IN_APP)];
    if let Some(home) = env::home_dir() {
        candidates.push(home.join("Applications").join(CLI_IN_APP));
    }
    if let Some(path) = env::var_os("PATH") {
        candidates.extend(env::split_paths(&path).map(|dir| dir.join("keepassxc-cli")));
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .with_context(|| {
            format!(
                "keepassxc-cli introuvable : installe KeePassXC (https://keepassxc.org) dans Applications, ou indique son outil avec {CLI_VAR}"
            )
        })
}

/// Une base KeePassXC ouverte : keepassxc-cli, la base et son mot de passe, gardé en mémoire le
/// temps de la commande.
pub struct KeePassXc {
    cli: PathBuf,
    settings: Settings,
    password: String,
}

impl KeePassXc {
    /// Trouve keepassxc-cli, choisit la base et demande son mot de passe. Il n'est vérifié qu'à la
    /// première lecture : celle des titres, par [`crate::vault::Vault`].
    pub fn open(
        args: &Args,
        remembered: Option<Settings>,
        source: &mut dyn PasswordSource,
    ) -> Result<Self> {
        let cli = find_cli()?;
        let settings = args.settings(remembered)?;
        ensure!(
            settings.database.is_file(),
            "base KeePassXC {} introuvable",
            settings.database.display()
        );
        if let Some(key_file) = &settings.key_file {
            ensure!(
                key_file.is_file(),
                "fichier clé {} de la base KeePassXC introuvable",
                key_file.display()
            );
        }
        let password = source.read(&format!(
            "Mot de passe de la base KeePassXC {} : ",
            settings.database.display()
        ))?;
        Ok(Self {
            cli,
            settings,
            password,
        })
    }

    /// `keepassxc-cli <commande> -q [fichier clé, YubiKey] <options> <base> <arguments>`, avec le
    /// mot de passe de la base puis `then` sur l'entrée standard. Rend la sortie.
    fn run(
        &self,
        command: &str,
        options: &[String],
        arguments: &[String],
        then: Option<&str>,
    ) -> Result<String> {
        let mut process = Command::new(&self.cli);
        process.arg(command).arg("-q");
        if let Some(key_file) = &self.settings.key_file {
            process.arg("-k").arg(key_file);
        }
        if let Some(yubikey) = &self.settings.yubikey {
            process.arg("-y").arg(yubikey);
        }
        process
            .args(options)
            .arg(&self.settings.database)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process
            .spawn()
            .with_context(|| format!("lancement de {}", self.cli.display()))?;
        let mut input = format!("{}\n", self.password);
        if let Some(line) = then {
            input.push_str(line);
            input.push('\n');
        }
        if let Some(mut stdin) = child.stdin.take() {
            // keepassxc-cli peut s'arrêter avant d'avoir tout lu : son code de sortie le dira.
            let _ = stdin.write_all(input.as_bytes());
        }
        let output = child
            .wait_with_output()
            .with_context(|| format!("keepassxc-cli {command}"))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        // Avec -q, keepassxc-cli tait les échecs d'ouverture de la base, et eux seuls.
        let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if message.is_empty() {
            bail!(
                "KeePassXC n'a pas ouvert la base {} : mot de passe faux, ou fichier clé ou YubiKey manquant",
                self.settings.database.display()
            );
        }
        bail!("keepassxc-cli {command} : {message}")
    }
}

impl Store for KeePassXc {
    fn manager(&self) -> Manager {
        Manager::KeePassXc
    }

    fn describe(&self) -> String {
        format!("KeePassXC ({})", self.settings.database.display())
    }

    fn database(&self) -> Option<&Path> {
        Some(&self.settings.database)
    }

    fn titles(&self) -> Result<Option<Vec<String>>> {
        let root = self.run("ls", &[], &[], None)?;
        if !root
            .lines()
            .any(|line| line.trim_end() == format!("{GROUP}/"))
        {
            return Ok(None);
        }
        let titles = self.run("ls", &[], &[GROUP.to_owned()], None)?;
        Ok(Some(titles.lines().map(str::to_owned).collect()))
    }

    fn create_group(&mut self) -> Result<()> {
        self.run("mkdir", &[], &[GROUP.to_owned()], None)?;
        Ok(())
    }

    fn read(&self, title: &str) -> Result<RawEntry> {
        let text = self.run(
            "show",
            &[
                "-s".to_owned(),
                "-a".to_owned(),
                "Password".to_owned(),
                "-a".to_owned(),
                "UserName".to_owned(),
                "-a".to_owned(),
                "Notes".to_owned(),
            ],
            &[format!("{GROUP}/{title}")],
            None,
        )?;
        let (password, rest) = text.split_once('\n').unwrap_or((&text, ""));
        let (username, notes) = rest.split_once('\n').unwrap_or((rest, ""));
        Ok(RawEntry {
            username: username.to_owned(),
            password: password.to_owned(),
            notes: notes.to_owned(),
        })
    }

    fn add(&mut self, title: &str, entry: &RawEntry) -> Result<()> {
        // Les notes passent en argument : elles n'ont que la clé secrète, chiffrée, et la clé
        // publique. Le mot de passe passe par l'entrée standard.
        self.run(
            "add",
            &[
                "-p".to_owned(),
                format!("--username={}", entry.username),
                format!("--notes={}", entry.notes),
            ],
            &[format!("{GROUP}/{title}")],
            Some(&entry.password),
        )?;
        Ok(())
    }

    fn remember(&self, config: &mut Config) {
        config.keepassxc = Some(self.settings.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::home::Home;
    use crate::password::Lines;
    use crate::vault::tests::store_contract;
    use crate::vault::{Vault, VaultArgs};

    /// Mot de passe des bases d'essai.
    const PASSWORD: &str = "base-essai-appsmarket";

    /// Une base KeePassXC jetable dans `dir`, rapide à ouvrir ; `None` sans keepassxc-cli, et
    /// l'essai s'arrête là.
    fn database(dir: &Path) -> Option<PathBuf> {
        let Ok(cli) = find_cli() else {
            alert!("keepassxc-cli introuvable : essai sauté");
            return None;
        };
        let path = dir.join("essai.kdbx");
        let mut child = Command::new(cli)
            .args(["db-create", "-q", "-p", "-t", "100"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{PASSWORD}\n{PASSWORD}\n").as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        Some(path)
    }

    fn open(home: &Home, args: &VaultArgs, password: &str) -> Result<Vault> {
        Vault::open(home, args, &mut Lines(format!("{password}\n").as_bytes()))
    }

    #[test]
    fn entries_are_written_read_back_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let Some(database) = database(dir.path()) else {
            return;
        };
        let home = Home::at(&dir.path().join("outil"));
        let args = VaultArgs::keepassxc(&database);

        let error = format!("{:#}", open(&home, &args, "faux").err().unwrap());
        assert!(error.contains("mot de passe faux"), "{error}");
        assert!(!home.config_file().exists());

        let vault = open(&home, &args, PASSWORD).unwrap();
        assert!(home.config_file().exists());
        // Les ouvertures suivantes partent de la base retenue.
        store_contract(vault, || {
            let vault = open(&home, &VaultArgs::default(), PASSWORD).unwrap();
            assert_eq!(vault.database(), Some(database.as_path()));
            vault
        });
    }

    #[test]
    fn the_last_database_of_keepassxc_is_proposed() {
        assert_eq!(
            parse_last_database("[General]\nLastDatabases=/a/b c.kdbx, /d/e.kdbx\n"),
            Some(PathBuf::from("/a/b c.kdbx"))
        );
        assert_eq!(parse_last_database("[General]\nLastDatabases=\n"), None);
        assert_eq!(parse_last_database("[GUI]\n"), None);
        assert_eq!(
            typed_path("/Users/moi/Mes\\ mots\\ de\\ passe.kdbx "),
            Some(PathBuf::from("/Users/moi/Mes mots de passe.kdbx"))
        );
        assert_eq!(typed_path("  "), None);
    }
}
