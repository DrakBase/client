//! Sauvegarde des clés dans le gestionnaire de mots de passe du développeur : KeePassXC, 1Password
//! ou Bitwarden, chacun par son outil en ligne de commande (`keepassxc-cli`, `op`, `bw`).
//!
//! Chaque clé y a son entrée, « translate - clé principale » ou « translate - clé de secours »,
//! rangée sous « Drakbase - Apps Market » (groupe, étiquette ou dossier selon le gestionnaire) :
//! l'identifiant de la clé en nom d'utilisateur, son mot de passe, et dans les notes la clé secrète
//! et la clé publique au format Tauri. Une entrée écrite est relue, et sa clé ouverte avec le mot
//! de passe relu : une sauvegarde ne compte que si elle sert.
//!
//! Le gestionnaire choisi, et sa base ou son coffre, sont retenus dans `config.json`, dans le
//! dossier de l'outil. Aucun secret ne passe en argument d'une commande : les mots de passe et les
//! entrées vont sur l'entrée standard, ou dans une variable d'environnement de la seule commande.

use std::env;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use am_protocol::signature::{KeyId, PublicKey};
use am_protocol::signing;
use anyhow::{Context, Result, anyhow, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::bitwarden::Bitwarden;
use crate::files;
use crate::home::{AppSlug, Home, KeyRole};
use crate::keepassxc::{self, KeePassXc};
use crate::onepassword::{self, OnePassword};
use crate::password::{self, PasswordSource};
use crate::sign;

/// Groupe (KeePassXC), étiquette (1Password) ou dossier (Bitwarden) des entrées.
pub const GROUP: &str = "Drakbase - Apps Market";

/// Les gestionnaires de mots de passe où l'outil sait sauvegarder les clés.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
pub enum Manager {
    #[value(name = "keepassxc")]
    #[serde(rename = "keepassxc")]
    KeePassXc,
    #[value(name = "1password")]
    #[serde(rename = "1password")]
    OnePassword,
    #[value(name = "bitwarden")]
    #[serde(rename = "bitwarden")]
    Bitwarden,
}

impl Manager {
    pub const ALL: [Manager; 3] = [Manager::KeePassXc, Manager::OnePassword, Manager::Bitwarden];

    /// Son nom, pour les messages : « KeePassXC ».
    pub fn name(self) -> &'static str {
        match self {
            Manager::KeePassXc => "KeePassXC",
            Manager::OnePassword => "1Password",
            Manager::Bitwarden => "Bitwarden",
        }
    }

    /// Sa valeur pour `--password-manager` : « keepassxc ».
    fn id(self) -> &'static str {
        match self {
            Manager::KeePassXc => "keepassxc",
            Manager::OnePassword => "1password",
            Manager::Bitwarden => "bitwarden",
        }
    }

    /// Vrai si son outil en ligne de commande est sur ce Mac.
    pub fn installed(self) -> bool {
        match self {
            Manager::KeePassXc => keepassxc::find_cli().is_ok(),
            Manager::OnePassword => onepassword::find_cli().is_ok(),
            Manager::Bitwarden => crate::bitwarden::find_cli().is_ok(),
        }
    }
}

/// Options des commandes qui sauvegardent ou relisent les clés.
#[derive(clap::Args, Clone, Default)]
pub struct VaultArgs {
    /// Gestionnaire de mots de passe des sauvegardes : keepassxc, 1password ou bitwarden ; retenu
    /// pour les fois suivantes [défaut : celui retenu, sinon demandé]
    #[arg(
        long = "password-manager",
        value_name = "GESTIONNAIRE",
        hide_possible_values = true
    )]
    manager: Option<Manager>,

    #[command(flatten)]
    keepassxc: keepassxc::Args,

    #[command(flatten)]
    onepassword: onepassword::Args,
}

/// Le gestionnaire à employer, choisi ailleurs qu'en ligne de commande : dans l'app de bureau.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    KeePassXc { database: PathBuf },
    OnePassword { vault: String },
    Bitwarden,
}

impl VaultArgs {
    pub fn chosen(choice: Choice) -> Self {
        let mut args = Self::default();
        args.manager = Some(match choice {
            Choice::KeePassXc { database } => {
                args.keepassxc = keepassxc::Args::database(&database);
                Manager::KeePassXc
            }
            Choice::OnePassword { vault } => {
                args.onepassword = onepassword::Args::vault(vault);
                Manager::OnePassword
            }
            Choice::Bitwarden => Manager::Bitwarden,
        });
        args
    }

    #[cfg(test)]
    pub fn keepassxc(database: &Path) -> Self {
        Self {
            keepassxc: keepassxc::Args::database(database),
            ..Self::default()
        }
    }

    /// Le gestionnaire de l'option, sinon celui qu'impliquent les options d'un gestionnaire,
    /// sinon celui retenu, sinon celui que tu indiques.
    fn manager(&self, remembered: Option<Manager>) -> Result<Manager> {
        let implied: Vec<Manager> = [
            (self.keepassxc.given(), Manager::KeePassXc),
            (self.onepassword.given(), Manager::OnePassword),
        ]
        .into_iter()
        .filter_map(|(given, manager)| given.then_some(manager))
        .collect();
        ensure!(
            implied.len() < 2,
            "les options --keepassxc… et --1password-… désignent deux gestionnaires : choisis-en un"
        );
        let implied = implied.first().copied();
        if let (Some(chosen), Some(implied)) = (self.manager, implied) {
            ensure!(
                chosen == implied,
                "--password-manager {} ne va pas avec les options de {}",
                chosen.id(),
                implied.name()
            );
        }
        match self.manager.or(implied).or(remembered) {
            Some(manager) => Ok(manager),
            None => ask_manager(),
        }
    }
}

/// Demande le gestionnaire au terminal, en proposant le premier qui est installé.
fn ask_manager() -> Result<Manager> {
    let guess = Manager::ALL.into_iter().find(|manager| manager.installed());
    let prompt = format!(
        "Gestionnaire de mots de passe où sauvegarder les clés (keepassxc, 1password ou bitwarden){} : ",
        guess
            .map(|manager| format!(" [{}]", manager.id()))
            .unwrap_or_default()
    );
    let answer = password::ask_line(
        &prompt,
        "le gestionnaire de mots de passe",
        "indique-le avec --password-manager keepassxc, 1password ou bitwarden",
    )?;
    parse_manager(&answer, guess)
}

/// Une réponse : le nom d'un gestionnaire, sans souci de la casse, ou rien pour la proposition.
fn parse_manager(answer: &str, guess: Option<Manager>) -> Result<Manager> {
    let answer = answer.trim();
    if answer.is_empty() {
        return guess.context("aucun gestionnaire de mots de passe indiqué");
    }
    Manager::from_str(answer, true)
        .map_err(|_| anyhow!("« {answer} » : keepassxc, 1password ou bitwarden attendu"))
}

/// `config.json` du dossier de l'outil.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(
        default,
        rename = "password_manager",
        skip_serializing_if = "Option::is_none"
    )]
    pub manager: Option<Manager>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepassxc: Option<keepassxc::Settings>,
    #[serde(default, rename = "1password", skip_serializing_if = "Option::is_none")]
    pub onepassword: Option<onepassword::Settings>,
}

impl Config {
    /// Le gestionnaire retenu ; une configuration d'avant, sans lui, ne retenait que KeePassXC.
    fn remembered(&self) -> Option<Manager> {
        self.manager
            .or_else(|| self.keepassxc.as_ref().map(|_| Manager::KeePassXc))
    }
}

/// Le gestionnaire retenu et ce qui l'ouvre, s'il y en a un.
pub fn remembered(home: &Home) -> Result<Option<Choice>> {
    let config = load_config(home)?;
    Ok(config.remembered().and_then(|manager| match manager {
        Manager::KeePassXc => config.keepassxc.map(|settings| Choice::KeePassXc {
            database: settings.database().to_owned(),
        }),
        Manager::OnePassword => config.onepassword.map(|settings| Choice::OnePassword {
            vault: settings.vault().to_owned(),
        }),
        Manager::Bitwarden => Some(Choice::Bitwarden),
    }))
}

/// Retient ce gestionnaire pour les prochaines sauvegardes, sans l'ouvrir ; `None` : n'en retient plus
/// aucun. Les clés déjà sauvegardées restent où elles sont.
pub fn retain(home: &Home, choice: Option<Choice>) -> Result<()> {
    let mut config = match choice {
        Some(_) => load_config(home)?,
        None => Config::default(),
    };
    match choice {
        Some(Choice::KeePassXc { database }) => {
            config.manager = Some(Manager::KeePassXc);
            // La même base garde son fichier clé et sa YubiKey.
            if config.keepassxc.as_ref().map(|it| it.database()) != Some(&database) {
                config.keepassxc = Some(keepassxc::Settings::of(database));
            }
        }
        Some(Choice::OnePassword { vault }) => {
            config.manager = Some(Manager::OnePassword);
            if config.onepassword.as_ref().map(|it| it.vault()) != Some(&vault) {
                config.onepassword = Some(onepassword::Settings::of(vault));
            }
        }
        Some(Choice::Bitwarden) => config.manager = Some(Manager::Bitwarden),
        None => {}
    }
    files::write_private_json(&home.config_file(), &config)
}

fn load_config(home: &Home) -> Result<Config> {
    let config = files::read_json(
        &home.config_file(),
        " : corrige-le, ou retire-le pour que l'outil redemande le gestionnaire de mots de passe",
    )?;
    Ok(config.unwrap_or_default())
}

/// Une entrée telle que le gestionnaire la garde.
#[derive(Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub username: String,
    pub password: String,
    pub notes: String,
}

/// Ce que chaque gestionnaire sait faire des entrées, sous « Drakbase - Apps Market ».
pub trait Store {
    fn manager(&self) -> Manager;

    /// « KeePassXC (<base>) », « 1Password (coffre « Private ») »…
    fn describe(&self) -> String;

    /// L'entrée pour les messages, entre « » : `Drakbase - Apps Market/<titre>` par défaut.
    fn entry_label(&self, title: &str) -> String {
        format!("{GROUP}/{title}")
    }

    /// La base KeePassXC, s'il s'agit d'elle.
    fn database(&self) -> Option<&Path> {
        None
    }

    /// Les titres des entrées, ou `None` tant que leur groupe n'existe pas.
    fn titles(&self) -> Result<Option<Vec<String>>>;

    /// Crée le groupe des entrées.
    fn create_group(&mut self) -> Result<()>;

    /// Lit une entrée qui existe.
    fn read(&self, title: &str) -> Result<RawEntry>;

    /// Ajoute une entrée, qui n'existe pas encore.
    fn add(&mut self, title: &str, entry: &RawEntry) -> Result<()>;

    /// Retient ce qui l'ouvre, dans la configuration.
    fn remember(&self, config: &mut Config);
}

/// Titre de l'entrée d'une clé : « translate - clé principale ».
pub fn title(app: &AppSlug, role: KeyRole) -> String {
    format!("{app} - {}", role.label())
}

/// Le gestionnaire de mots de passe ouvert, et les titres des entrées qu'il garde.
pub struct Vault {
    store: Box<dyn Store>,
    /// Titres des entrées, ou `None` tant que leur groupe n'existe pas.
    titles: Option<Vec<String>>,
}

impl Vault {
    /// Choisit le gestionnaire, l'ouvre (en demandant son mot de passe s'il en a un), et lit les
    /// titres des entrées. Le gestionnaire est alors retenu pour les fois suivantes.
    pub fn open(home: &Home, args: &VaultArgs, source: &mut dyn PasswordSource) -> Result<Self> {
        let mut config = load_config(home)?;
        let manager = args.manager(config.remembered())?;
        let store: Box<dyn Store> = match manager {
            Manager::KeePassXc => Box::new(KeePassXc::open(
                &args.keepassxc,
                config.keepassxc.clone(),
                source,
            )?),
            Manager::OnePassword => Box::new(OnePassword::open(
                &args.onepassword,
                config.onepassword.clone(),
            )?),
            Manager::Bitwarden => Box::new(Bitwarden::open(source)?),
        };
        let vault = Self::with_store(store)?;
        let before = config.clone();
        config.manager = Some(manager);
        vault.store.remember(&mut config);
        if config != before {
            files::write_private_json(&home.config_file(), &config)?;
            say!(
                "Sauvegarde des clés retenue pour les fois suivantes : {}",
                vault.describe()
            );
        }
        Ok(vault)
    }

    /// Un gestionnaire déjà ouvert.
    pub fn with_store(store: Box<dyn Store>) -> Result<Self> {
        let titles = store.titles()?;
        Ok(Self { store, titles })
    }

    /// « KeePassXC », « 1Password », « Bitwarden ».
    pub fn name(&self) -> &'static str {
        self.store.manager().name()
    }

    pub fn describe(&self) -> String {
        self.store.describe()
    }

    /// La base KeePassXC, s'il s'agit d'elle.
    pub fn database(&self) -> Option<&Path> {
        self.store.database()
    }

    /// L'entrée d'une clé, pour les messages.
    pub fn entry_label(&self, app: &AppSlug, role: KeyRole) -> String {
        self.store.entry_label(&title(app, role))
    }

    pub fn has_entry(&self, app: &AppSlug, role: KeyRole) -> bool {
        let title = title(app, role);
        self.titles
            .as_ref()
            .is_some_and(|titles| titles.contains(&title))
    }

    /// L'entrée d'une clé, lue dans le gestionnaire, ou `None` si elle n'y est pas. Son contenu
    /// est lu, pas encore vérifié : voir [`KeyEntry::check`].
    pub fn read(&self, app: &AppSlug, role: KeyRole) -> Result<Option<KeyEntry>> {
        if !self.has_entry(app, role) {
            return Ok(None);
        }
        let raw = self.store.read(&title(app, role))?;
        KeyEntry::parse(role, &raw.username, &raw.password, &raw.notes)
            .map(Some)
            .with_context(|| {
                format!(
                    "entrée « {} » de {}",
                    self.entry_label(app, role),
                    self.name()
                )
            })
    }

    /// Écrit ces entrées, qui ne doivent pas exister encore, sous « Drakbase - Apps Market »,
    /// créé s'il manque ; puis relit chacune, et vérifie que sa clé s'ouvre avec le mot de passe
    /// relu.
    pub fn save(&mut self, app: &AppSlug, entries: &[&KeyEntry]) -> Result<()> {
        for entry in entries {
            entry.check()?;
            ensure!(
                !self.has_entry(app, entry.role),
                "l'entrée « {} » existe déjà dans {} : je ne la remplace pas",
                self.entry_label(app, entry.role),
                self.name()
            );
        }
        if self.titles.is_none() {
            self.store.create_group()?;
            self.titles = Some(Vec::new());
        }
        for entry in entries {
            let label = self.entry_label(app, entry.role);
            self.store.add(&title(app, entry.role), &entry.raw(app))?;
            if let Some(titles) = &mut self.titles {
                titles.push(title(app, entry.role));
            }
            let read = self
                .read(app, entry.role)?
                .with_context(|| format!("entrée « {label} » introuvable après son écriture"))?;
            ensure!(
                read == **entry,
                "l'entrée « {label} » relue diffère de ce qui a été écrit : vérifie-la dans {}",
                self.name()
            );
            read.check()
                .with_context(|| format!("entrée « {label} » relue"))?;
        }
        Ok(())
    }
}

/// Ce que l'entrée d'une clé garde dans le gestionnaire.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyEntry {
    pub role: KeyRole,
    pub key_id: KeyId,
    /// Le mot de passe qui ouvre la clé secrète.
    pub password: String,
    /// La clé secrète au format Tauri : le contenu du fichier `.key`.
    pub secret: String,
    /// La clé publique au format Tauri : le contenu du fichier `.key.pub`.
    pub public: String,
}

/// Sans le mot de passe ni la clé secrète.
impl fmt::Debug for KeyEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyEntry({}, {})", self.role.label(), self.key_id)
    }
}

impl KeyEntry {
    /// Une clé et son mot de passe ; l'identifiant est celui de la clé publique.
    pub fn new(role: KeyRole, password: String, secret: &str, public: &str) -> Result<Self> {
        let key_id = PublicKey::from_tauri(public.trim())
            .context("clé publique illisible (format Tauri attendu)")?
            .key_id();
        Ok(Self {
            role,
            key_id,
            password,
            secret: secret.trim().to_owned(),
            public: public.trim().to_owned(),
        })
    }

    /// Vérifie que le mot de passe ouvre la clé secrète, et que c'est la paire de la clé publique.
    pub fn check(&self) -> Result<()> {
        let id = signing::secret_key_id(&self.secret, &self.password)
            .map_err(|_| anyhow!("le mot de passe n'ouvre pas la clé secrète"))?;
        ensure!(
            id == self.key_id,
            "la clé secrète {id} n'est pas celle de la clé publique {}",
            self.key_id
        );
        Ok(())
    }

    /// L'entrée à écrire dans le gestionnaire.
    fn raw(&self, app: &AppSlug) -> RawEntry {
        RawEntry {
            username: self.key_id.to_string(),
            password: self.password.clone(),
            notes: self.notes(app),
        }
    }

    /// Les notes de l'entrée : de quoi refaire les fichiers à la main, sans l'outil.
    fn notes(&self, app: &AppSlug) -> String {
        let (role, file, restore) = match self.role {
            KeyRole::Main => (
                "Clé principale",
                format!("{app}.key"),
                format!("drakbase restore {app}"),
            ),
            KeyRole::Backup => (
                "Clé de secours",
                format!("{app}.backup.key"),
                format!("drakbase restore {app} --backup-key"),
            ),
        };
        format!(
            "{role} de l'app {app}, qui signe ses mises à jour pour DrakBase - Apps Market. Le mot de passe de cette entrée ouvre la clé secrète.\n\nClé secrète, contenu du fichier {file} :\n{}\n\nClé publique, contenu du fichier {file}.pub :\n{}\n\nPour la réinstaller sur un Mac : {restore}\n",
            self.secret, self.public
        )
    }

    /// Relit une entrée : les clés sont les lignes des notes qui en sont, où qu'elles soient.
    fn parse(role: KeyRole, username: &str, password: &str, notes: &str) -> Result<Self> {
        let lines = || notes.lines().map(str::trim);
        let public = lines()
            .find(|line| PublicKey::from_tauri(line).is_ok())
            .context("pas de clé publique dans les notes")?;
        let secret = lines()
            .find(|line| sign::is_secret_key(line))
            .context("pas de clé secrète dans les notes")?;
        let entry = Self::new(role, password.to_owned(), secret, public)?;
        ensure!(
            username.trim().eq_ignore_ascii_case(&entry.key_id.to_hex()),
            "nom d'utilisateur « {} », alors que la clé publique des notes est {}",
            username.trim(),
            entry.key_id
        );
        Ok(entry)
    }
}

/// Ce que rend une commande d'un gestionnaire.
pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// Le message d'erreur : la sortie d'erreur, sinon la sortie ordinaire.
    pub fn message(&self) -> String {
        let stderr = self.stderr.trim();
        if stderr.is_empty() {
            self.stdout.trim().to_owned()
        } else {
            stderr.to_owned()
        }
    }
}

/// Lance l'outil d'un gestionnaire : `op` ou `bw`. Une interface, pour que les essais le simulent.
pub trait Runner {
    /// Lance l'outil avec ces arguments, `input` sur son entrée standard (rien sinon), et ces
    /// variables d'environnement en plus des nôtres.
    fn run(&self, args: &[&str], input: Option<&str>, env: &[(&str, &str)]) -> Result<Output>;
}

/// Un vrai programme.
pub struct Program(pub PathBuf);

impl Runner for Program {
    fn run(&self, args: &[&str], input: Option<&str>, env: &[(&str, &str)]) -> Result<Output> {
        let mut command = Command::new(&self.0);
        command
            .args(args)
            .envs(env.iter().copied())
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| format!("lancement de {}", self.0.display()))?;
        if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
            // L'outil peut s'arrêter avant d'avoir tout lu : son code de sortie le dira.
            let _ = stdin.write_all(text.as_bytes());
        }
        let output = child
            .wait_with_output()
            .with_context(|| format!("{} {}", self.0.display(), args.first().unwrap_or(&"")))?;
        Ok(Output {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// L'outil `name` : celui de la variable `var`, sinon celui du PATH, sinon celui de Homebrew.
/// `install` dit comment l'installer.
pub fn find_program(var: &str, name: &str, install: &str) -> Result<PathBuf> {
    if let Some(path) = env::var_os(var).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|path| env::split_paths(&path).collect())
        .unwrap_or_default();
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .with_context(|| format!("{name} introuvable : {install}, ou indique-le avec {var}"))
}

/// Un JSON rendu par un outil.
pub fn parse_json<T: serde::de::DeserializeOwned>(text: &str, what: &str) -> Result<T> {
    serde_json::from_str(text.trim()).with_context(|| format!("réponse illisible de {what}"))
}

/// Erreur d'une commande ratée : `<outil> <commande> : <message>`.
pub fn failed(tool: &str, args: &[&str], output: &Output) -> anyhow::Error {
    let command: Vec<&str> = args
        .iter()
        .copied()
        .take_while(|arg| !arg.starts_with('-'))
        .take(2)
        .collect();
    anyhow!("{tool} {} : {}", command.join(" "), output.message())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    use am_protocol::signing::generate_keypair;

    pub fn slug(text: &str) -> AppSlug {
        text.parse().unwrap()
    }

    pub fn new_entry(role: KeyRole, password: &str) -> KeyEntry {
        let pair = generate_keypair(password).unwrap();
        KeyEntry::new(role, password.to_owned(), &pair.secret, &pair.public).unwrap()
    }

    /// Ce que tout gestionnaire doit tenir : les entrées s'écrivent, se relisent et s'ouvrent ;
    /// une entrée n'est jamais remplacée, et une clé qui ne s'ouvre pas n'est pas écrite.
    /// `reopen` rouvre le même gestionnaire, pour relire ce qu'il garde vraiment.
    pub fn store_contract(mut vault: Vault, reopen: impl Fn() -> Vault) {
        let app = slug("demo");
        assert!(!vault.has_entry(&app, KeyRole::Main));
        assert_eq!(vault.read(&app, KeyRole::Main).unwrap(), None);
        let main = new_entry(KeyRole::Main, "premier-mot-de-passe");
        let backup = new_entry(KeyRole::Backup, "second-mot-de-passe");
        vault.save(&app, &[&main, &backup]).unwrap();
        drop(vault);

        let mut vault = reopen();
        assert_eq!(vault.read(&app, KeyRole::Main).unwrap(), Some(main.clone()));
        assert_eq!(vault.read(&app, KeyRole::Backup).unwrap(), Some(backup));
        assert!(!vault.has_entry(&slug("autre"), KeyRole::Main));

        let error = format!("{:#}", vault.save(&app, &[&main]).unwrap_err());
        assert!(error.contains("existe déjà"), "{error}");
        let mut wrong = new_entry(KeyRole::Main, "troisième-mot-de-passe");
        wrong.password = "pas le bon".to_owned();
        let error = format!("{:#}", vault.save(&slug("autre"), &[&wrong]).unwrap_err());
        assert!(error.contains("n'ouvre pas"), "{error}");
        assert!(!vault.has_entry(&slug("autre"), KeyRole::Main));
    }

    #[test]
    fn a_manager_is_retained_replaced_then_detached() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path());
        let keepass = |name: &str| Choice::KeePassXc {
            database: name.into(),
        };
        let kept = || match remembered(&home).unwrap() {
            Some(Choice::KeePassXc { database }) => database.display().to_string(),
            Some(Choice::OnePassword { vault }) => vault,
            Some(Choice::Bitwarden) => "bitwarden".to_owned(),
            None => "aucun".to_owned(),
        };
        retain(&home, Some(keepass("/a.kdbx"))).unwrap();
        assert_eq!(kept(), "/a.kdbx");
        retain(&home, Some(keepass("/b.kdbx"))).unwrap();
        assert_eq!(kept(), "/b.kdbx");
        let vault = "Privé".to_owned();
        retain(&home, Some(Choice::OnePassword { vault })).unwrap();
        assert_eq!(kept(), "Privé");
        retain(&home, Some(Choice::Bitwarden)).unwrap();
        assert_eq!(kept(), "bitwarden");
        retain(&home, None).unwrap();
        assert_eq!(kept(), "aucun");
        assert!(home.config_file().exists());
    }

    #[test]
    fn notes_give_back_the_keys() {
        let app = slug("demo");
        let entry = new_entry(KeyRole::Backup, "mot-de-passe-de-secours");
        let notes = entry.notes(&app);
        assert!(notes.contains("demo.backup.key.pub"), "{notes}");
        assert!(
            notes.contains("drakbase restore demo --backup-key"),
            "{notes}"
        );
        let parsed = KeyEntry::parse(
            KeyRole::Backup,
            &entry.key_id.to_hex().to_lowercase(),
            &entry.password,
            &format!("Ajouté à la main.\n{notes}"),
        )
        .unwrap();
        assert_eq!(parsed, entry);
        parsed.check().unwrap();
        assert!(KeyEntry::parse(KeyRole::Backup, "0000000000000000", "x", &notes).is_err());
        assert!(KeyEntry::parse(KeyRole::Backup, "x", "x", "rien").is_err());
        assert_eq!(
            format!("{entry:?}"),
            format!("KeyEntry(clé de secours, {})", entry.key_id)
        );
    }

    #[test]
    fn the_manager_comes_from_the_options_then_the_config() {
        let none = VaultArgs::default();
        assert_eq!(
            none.manager(Some(Manager::Bitwarden)).unwrap(),
            Manager::Bitwarden
        );
        let keepassxc = VaultArgs::keepassxc(Path::new("/a.kdbx"));
        assert_eq!(
            keepassxc.manager(Some(Manager::Bitwarden)).unwrap(),
            Manager::KeePassXc
        );
        let mut conflict = keepassxc.clone();
        conflict.manager = Some(Manager::OnePassword);
        assert!(conflict.manager(None).is_err());
        let chosen = VaultArgs {
            manager: Some(Manager::OnePassword),
            ..VaultArgs::default()
        };
        assert_eq!(
            chosen.manager(Some(Manager::KeePassXc)).unwrap(),
            Manager::OnePassword
        );

        // Une configuration d'avant ne retenait que la base KeePassXC.
        let old: Config =
            serde_json::from_str(r#"{"keepassxc": {"database": "/a.kdbx"}}"#).unwrap();
        assert_eq!(old.remembered(), Some(Manager::KeePassXc));
        let new: Config = serde_json::from_str(
            r#"{"password_manager": "1password", "keepassxc": {"database": "/a.kdbx"}, "1password": {"vault": "Private"}}"#,
        )
        .unwrap();
        assert_eq!(new.remembered(), Some(Manager::OnePassword));
        assert_eq!(Config::default().remembered(), None);
    }

    #[test]
    fn answers_name_a_manager() {
        assert_eq!(
            parse_manager("1Password", None).unwrap(),
            Manager::OnePassword
        );
        assert_eq!(
            parse_manager(" bitwarden ", None).unwrap(),
            Manager::Bitwarden
        );
        assert_eq!(
            parse_manager("", Some(Manager::KeePassXc)).unwrap(),
            Manager::KeePassXc
        );
        assert!(parse_manager("", None).is_err());
        assert!(parse_manager("lastpass", None).is_err());
    }
}
