//! 1Password, par `op`, son outil en ligne de commande (1Password CLI 2) : les entrées des clés
//! vont dans un coffre choisi, avec l'étiquette « Drakbase - Apps Market » (voir
//! [`crate::vault`]).
//!
//! `op` s'authentifie lui-même : par l'app 1Password (réglage « Intégrer à 1Password CLI »), ou
//! par `op signin` lancé avant dans le terminal. L'outil ne demande donc aucun mot de passe. Une
//! entrée lui arrive en JSON sur l'entrée standard (`op item create -`), jamais en argument.

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::password;
use crate::vault::{
    self, Config, GROUP, Manager, Output, Program, RawEntry, Runner, Store, failed, parse_json,
};

/// Chemin de `op`, à la place de la recherche dans le PATH.
pub const CLI_VAR: &str = "APPSMARKET_1PASSWORD_CLI";

/// Noms habituels du coffre personnel, proposé d'abord.
const PERSONAL_VAULTS: [&str; 4] = ["Private", "Personal", "Personnel", "Employee"];

/// Options de 1Password, des commandes qui sauvegardent ou relisent les clés.
#[derive(clap::Args, Clone, Default)]
#[group(skip)]
pub struct Args {
    /// Coffre 1Password des sauvegardes (nom ou identifiant), retenu pour les fois suivantes
    /// [défaut : celui retenu, sinon demandé]
    #[arg(long = "1password-vault", value_name = "COFFRE")]
    vault: Option<String>,

    /// Compte 1Password, s'il y en a plusieurs sur ce Mac (adresse, e-mail ou identifiant) ;
    /// retenu aussi
    #[arg(long = "1password-account", value_name = "COMPTE")]
    account: Option<String>,
}

impl Args {
    pub fn vault(name: String) -> Self {
        Self {
            vault: Some(name),
            ..Self::default()
        }
    }

    /// Vrai si une option de 1Password est donnée : elle désigne ce gestionnaire.
    pub fn given(&self) -> bool {
        self.vault.is_some() || self.account.is_some()
    }
}

/// Le coffre, et le compte s'il faut le préciser.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    vault: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
}

impl Settings {
    pub fn vault(&self) -> &str {
        &self.vault
    }

    pub(crate) fn of(vault: String) -> Self {
        Self {
            vault,
            account: None,
        }
    }
}

/// Les coffres du compte connecté, le coffre personnel d'abord.
pub fn vaults() -> Result<Vec<String>> {
    let runner = Program(find_cli()?);
    let args = ["vault", "list", "--format", "json"];
    let output = runner.run(&args, None, &[])?;
    ensure!(output.success, failed("op", &args, &output));
    let vaults: Vec<VaultInfo> = parse_json(&output.stdout, "op vault list")?;
    let mut names: Vec<String> = vaults.into_iter().map(|vault| vault.name).collect();
    let personal = proposed_vault(&names).to_owned();
    names.sort_by_key(|name| *name != personal);
    Ok(names)
}

pub fn find_cli() -> Result<PathBuf> {
    vault::find_program(
        CLI_VAR,
        "op",
        "installe 1Password CLI (https://developer.1password.com/docs/cli/get-started/)",
    )
}

/// Un coffre, dans `op vault list`.
#[derive(Deserialize)]
struct VaultInfo {
    id: String,
    name: String,
}

/// Une entrée, dans `op item list` ou ce que rend `op item create`.
#[derive(Deserialize)]
struct Item {
    id: String,
    title: String,
}

/// Une entrée complète, dans `op item get`.
#[derive(Deserialize)]
struct FullItem {
    #[serde(default)]
    fields: Vec<Field>,
}

#[derive(Deserialize)]
struct Field {
    #[serde(default)]
    id: String,
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default)]
    value: Option<String>,
}

/// Le coffre ouvert, et les entrées qu'il a sous l'étiquette.
pub struct OnePassword {
    runner: Box<dyn Runner>,
    settings: Settings,
    items: Vec<Item>,
}

impl OnePassword {
    /// Trouve `op`, vérifie qu'il est connecté, choisit le coffre et lit ses entrées.
    pub fn open(args: &Args, remembered: Option<Settings>) -> Result<Self> {
        Self::open_with(Box::new(Program(find_cli()?)), args, remembered, ask_vault)
    }

    fn open_with(
        runner: Box<dyn Runner>,
        args: &Args,
        remembered: Option<Settings>,
        ask: impl FnOnce(&[String]) -> Result<String>,
    ) -> Result<Self> {
        let account = args.account.clone().or_else(|| {
            remembered
                .as_ref()
                .and_then(|settings| settings.account.clone())
        });
        let mut op = Self {
            runner,
            settings: Settings {
                vault: String::new(),
                account,
            },
            items: Vec::new(),
        };
        op.run(&["whoami"], None).context(
            "1Password CLI n'est pas connecté : active « Intégrer à 1Password CLI » dans les réglages Développeur de l'app 1Password, ou lance « eval $(op signin) » dans ce terminal",
        )?;
        let vaults: Vec<VaultInfo> = parse_json(
            &op.run(&["vault", "list", "--format", "json"], None)?,
            "op vault list",
        )?;
        let names: Vec<String> = vaults.iter().map(|vault| vault.name.clone()).collect();
        let wanted = match (&args.vault, remembered) {
            (Some(vault), _) => vault.clone(),
            (None, Some(remembered)) => remembered.vault,
            (None, None) => ask(&names)?,
        };
        let found = vaults
            .iter()
            .find(|vault| vault.name == wanted || vault.id == wanted)
            .with_context(|| {
                format!(
                    "pas de coffre « {wanted} » dans 1Password : {}",
                    if names.is_empty() {
                        "ce compte n'en a aucun".to_owned()
                    } else {
                        format!("il y a {}", names.join(", "))
                    }
                )
            })?;
        op.settings.vault = found.name.clone();
        op.items = op.list()?;
        Ok(op)
    }

    /// `op <arguments> [--account <compte>]`, `input` sur l'entrée standard. Rend la sortie.
    fn run(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        let mut full = args.to_vec();
        if let Some(account) = &self.settings.account {
            full.extend(["--account", account]);
        }
        let output: Output = self.runner.run(&full, input, &[])?;
        if output.success {
            Ok(output.stdout)
        } else {
            Err(failed("op", args, &output))
        }
    }

    /// Les entrées du coffre qui ont l'étiquette.
    fn list(&self) -> Result<Vec<Item>> {
        let text = self.run(
            &[
                "item",
                "list",
                "--vault",
                &self.settings.vault,
                "--tags",
                GROUP,
                "--format",
                "json",
            ],
            None,
        )?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        parse_json(&text, "op item list")
    }

    /// L'identifiant de l'entrée de ce titre, qui doit être seule à le porter.
    fn id(&self, title: &str) -> Result<&str> {
        let mut found = self.items.iter().filter(|item| item.title == title);
        let item = found.next().with_context(|| {
            format!(
                "pas d'entrée « {title} » dans le coffre 1Password « {} »",
                self.settings.vault
            )
        })?;
        ensure!(
            found.next().is_none(),
            "plusieurs entrées « {title} » dans le coffre 1Password « {} », avec l'étiquette « {GROUP} » : garde la bonne",
            self.settings.vault
        );
        Ok(&item.id)
    }
}

impl Store for OnePassword {
    fn manager(&self) -> Manager {
        Manager::OnePassword
    }

    fn describe(&self) -> String {
        format!("1Password (coffre « {} »)", self.settings.vault)
    }

    fn entry_label(&self, title: &str) -> String {
        title.to_owned()
    }

    fn titles(&self) -> Result<Option<Vec<String>>> {
        Ok(Some(
            self.items.iter().map(|item| item.title.clone()).collect(),
        ))
    }

    fn create_group(&mut self) -> Result<()> {
        // Une étiquette n'a pas à être créée.
        Ok(())
    }

    fn read(&self, title: &str) -> Result<RawEntry> {
        let id = self.id(title)?;
        let item: FullItem = parse_json(
            &self.run(
                &[
                    "item",
                    "get",
                    id,
                    "--vault",
                    &self.settings.vault,
                    "--reveal",
                    "--format",
                    "json",
                ],
                None,
            )?,
            "op item get",
        )?;
        let value = |purpose: &str, id: &str| {
            item.fields
                .iter()
                .find(|field| field.purpose.as_deref() == Some(purpose))
                .or_else(|| item.fields.iter().find(|field| field.id == id))
                .and_then(|field| field.value.clone())
                .unwrap_or_default()
        };
        Ok(RawEntry {
            username: value("USERNAME", "username"),
            password: value("PASSWORD", "password"),
            notes: value("NOTES", "notesPlain"),
        })
    }

    fn add(&mut self, title: &str, entry: &RawEntry) -> Result<()> {
        let template = json!({
            "title": title,
            "category": "LOGIN",
            "fields": [
                {"id": "username", "type": "STRING", "purpose": "USERNAME", "label": "username", "value": entry.username},
                {"id": "password", "type": "CONCEALED", "purpose": "PASSWORD", "label": "password", "value": entry.password},
                {"id": "notesPlain", "type": "STRING", "purpose": "NOTES", "label": "notesPlain", "value": entry.notes},
            ],
        });
        let created = self.run(
            &[
                "item",
                "create",
                "-",
                "--vault",
                &self.settings.vault,
                "--tags",
                GROUP,
                "--format",
                "json",
            ],
            Some(&template.to_string()),
        )?;
        match parse_json::<Item>(&created, "op item create") {
            Ok(item) if item.title == title => self.items.push(item),
            _ => self.items = self.list()?,
        }
        Ok(())
    }

    fn remember(&self, config: &mut Config) {
        config.onepassword = Some(self.settings.clone());
    }
}

/// Demande le coffre au terminal, en proposant le coffre personnel, sinon le premier.
fn ask_vault(names: &[String]) -> Result<String> {
    if names.is_empty() {
        bail!("ce compte 1Password n'a aucun coffre");
    }
    let guess = proposed_vault(names);
    let answer = password::ask_line(
        &format!(
            "Coffre 1Password où sauvegarder les clés ({}) [{guess}] : ",
            names.join(", ")
        ),
        "le coffre 1Password",
        "indique-le avec --1password-vault <coffre>",
    )?;
    Ok(if answer.is_empty() {
        guess.to_owned()
    } else {
        answer
    })
}

fn proposed_vault(names: &[String]) -> &str {
    PERSONAL_VAULTS
        .iter()
        .find_map(|personal| names.iter().find(|name| name.as_str() == *personal))
        .or(names.first())
        .map_or("", String::as_str)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use serde_json::Value;

    use super::*;
    use crate::vault::Vault;
    use crate::vault::tests::store_contract;

    /// Un faux `op`, d'après sa documentation : un compte connecté, deux coffres, et les entrées
    /// créées. Il refuse tout mot de passe des essais en argument.
    #[derive(Default)]
    struct FakeOp {
        signed_out: bool,
        items: Vec<(String, String, Value)>,
        calls: Vec<Vec<String>>,
    }

    #[derive(Clone, Default)]
    struct Shared(Rc<RefCell<FakeOp>>);

    fn flag<'a>(args: &'a [&str], name: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| *arg == name)
            .and_then(|index| args.get(index + 1).copied())
    }

    fn ok(stdout: String) -> Output {
        Output {
            success: true,
            stdout,
            stderr: String::new(),
        }
    }

    fn error(message: &str) -> Output {
        Output {
            success: false,
            stdout: String::new(),
            stderr: format!("[ERROR] 2026/11/24 12:00:00 {message}"),
        }
    }

    impl Runner for Shared {
        fn run(&self, args: &[&str], input: Option<&str>, _env: &[(&str, &str)]) -> Result<Output> {
            let mut op = self.0.borrow_mut();
            assert!(
                args.iter().all(|arg| !arg.contains("mot-de-passe")),
                "secret en argument : {args:?}"
            );
            op.calls
                .push(args.iter().map(|arg| (*arg).to_owned()).collect());
            if op.signed_out {
                return Ok(error("You are not currently signed in."));
            }
            Ok(match args {
                ["whoami", ..] => ok("URL: https://my.1password.com\n".to_owned()),
                ["vault", "list", ..] => {
                    ok(r#"[{"id":"v1","name":"Partagé"},{"id":"v2","name":"Private"}]"#.to_owned())
                }
                ["item", "list", ..] => {
                    let vault = flag(args, "--vault").unwrap();
                    let tag = flag(args, "--tags").unwrap();
                    let found: Vec<Value> = op
                        .items
                        .iter()
                        .filter(|(in_vault, _, item)| {
                            in_vault == vault && item["tags"].as_array().unwrap().contains(&tag.into())
                        })
                        .map(|(_, _, item)| json!({"id": item["id"], "title": item["title"], "tags": item["tags"]}))
                        .collect();
                    ok(serde_json::to_string(&found).unwrap())
                }
                ["item", "get", id, ..] => {
                    assert!(args.contains(&"--reveal"));
                    match op.items.iter().find(|(_, item_id, _)| item_id == id) {
                        Some((_, _, item)) => ok(item.to_string()),
                        None => error("isn't an item"),
                    }
                }
                ["item", "create", "-", ..] => {
                    let vault = flag(args, "--vault").unwrap().to_owned();
                    let id = format!("id{}", op.items.len());
                    let mut item: Value = serde_json::from_str(input.unwrap()).unwrap();
                    item["id"] = id.clone().into();
                    item["tags"] = json!([flag(args, "--tags").unwrap()]);
                    // Comme op, la réponse ajoute ce que le modèle n'avait pas.
                    item["vault"] = json!({"id": "v2", "name": vault});
                    item["fields"][1]["password_details"] = json!({"strength": "FANTASTIC"});
                    op.items.push((vault, id, item.clone()));
                    ok(item.to_string())
                }
                _ => panic!("commande inattendue : {args:?}"),
            })
        }
    }

    fn open(fake: &Shared, args: &Args, remembered: Option<Settings>) -> Result<OnePassword> {
        OnePassword::open_with(Box::new(fake.clone()), args, remembered, |names| {
            Ok(proposed_vault(names).to_owned())
        })
    }

    #[test]
    fn entries_are_written_read_back_and_checked() {
        let fake = Shared::default();
        let op = open(&fake, &Args::default(), None).unwrap();
        assert_eq!(op.describe(), "1Password (coffre « Private »)");
        let mut config = Config::default();
        op.remember(&mut config);
        let settings = config.onepassword.clone().unwrap();
        store_contract(Vault::with_store(Box::new(op)).unwrap(), || {
            let op = open(&fake, &Args::default(), Some(settings.clone())).unwrap();
            Vault::with_store(Box::new(op)).unwrap()
        });
        let items = &fake.0.borrow().items;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|(vault, _, _)| vault == "Private"));
    }

    #[test]
    fn the_vault_and_the_account_come_from_the_options() {
        let fake = Shared::default();
        let args = Args {
            vault: Some("v1".to_owned()),
            account: Some("moi.1password.com".to_owned()),
        };
        let op = open(&fake, &args, None).unwrap();
        assert_eq!(op.settings.vault, "Partagé");
        assert!(
            fake.0
                .borrow()
                .calls
                .iter()
                .all(|call| call
                    .ends_with(&["--account".to_owned(), "moi.1password.com".to_owned()]))
        );

        let args = Args {
            vault: Some("Absent".to_owned()),
            account: None,
        };
        let error = format!("{:#}", open(&fake, &args, None).err().unwrap());
        assert!(error.contains("il y a Partagé, Private"), "{error}");
    }

    #[test]
    fn a_signed_out_cli_says_how_to_sign_in() {
        let fake = Shared::default();
        fake.0.borrow_mut().signed_out = true;
        let error = format!("{:#}", open(&fake, &Args::default(), None).err().unwrap());
        assert!(error.contains("op signin"), "{error}");
        assert!(error.contains("not currently signed in"), "{error}");
    }

    #[test]
    fn the_personal_vault_is_proposed_first() {
        let names = |list: &[&str]| {
            list.iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(proposed_vault(&names(&["Travail", "Personal"])), "Personal");
        assert_eq!(proposed_vault(&names(&["Travail", "Famille"])), "Travail");
    }
}
