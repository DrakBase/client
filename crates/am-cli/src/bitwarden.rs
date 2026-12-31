//! Bitwarden, par `bw`, son outil en ligne de commande : les entrées des clés vont dans le dossier
//! « Drakbase - Apps Market » du coffre (voir [`crate::vault`]).
//!
//! Le compte est connecté à la main, une fois (`bw login`). Si le coffre est verrouillé, l'outil
//! demande le mot de passe principal, le passe à `bw unlock` par une variable d'environnement de
//! cette seule commande, garde la clé de session le temps de la commande, puis reverrouille le
//! coffre. Une entrée arrive à `bw` encodée sur son entrée standard, jamais en argument.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::password::PasswordSource;
use crate::vault::{
    self, Config, GROUP, Manager, Program, RawEntry, Runner, Store, failed, parse_json,
};

/// Chemin de `bw`, à la place de la recherche dans le PATH.
pub const CLI_VAR: &str = "APPSMARKET_BITWARDEN_CLI";
/// Variable qui porte le mot de passe principal jusqu'à `bw unlock`, et à lui seul.
const PASSWORD_VAR: &str = "APPSMARKET_BW_PASSWORD";
/// Variable de la clé de session de `bw`.
const SESSION_VAR: &str = "BW_SESSION";

pub fn find_cli() -> Result<PathBuf> {
    vault::find_program(
        CLI_VAR,
        "bw",
        "installe Bitwarden CLI (brew install bitwarden-cli)",
    )
}

/// `bw status`.
#[derive(Deserialize)]
struct Status {
    status: String,
    #[serde(default, rename = "userEmail")]
    email: Option<String>,
}

/// Un dossier ou une entrée, dans `bw list` ou ce que rend `bw create`.
#[derive(Deserialize)]
struct Object {
    id: String,
    name: String,
}

/// Une entrée complète, dans `bw get item`.
#[derive(Deserialize)]
struct Item {
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    login: Option<Login>,
}

#[derive(Deserialize)]
struct Login {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

/// Le coffre ouvert, et les entrées de son dossier.
pub struct Bitwarden {
    runner: Box<dyn Runner>,
    email: Option<String>,
    /// La clé de session, si l'outil a déverrouillé le coffre lui-même ; il le reverrouille à la
    /// fin.
    session: Option<String>,
    folder: Option<String>,
    items: Vec<Object>,
}

impl Bitwarden {
    /// Trouve `bw`, déverrouille le coffre s'il le faut, le synchronise et lit le dossier.
    pub fn open(source: &mut dyn PasswordSource) -> Result<Self> {
        Self::open_with(Box::new(Program(find_cli()?)), source)
    }

    fn open_with(runner: Box<dyn Runner>, source: &mut dyn PasswordSource) -> Result<Self> {
        let mut bw = Self {
            runner,
            email: None,
            session: None,
            folder: None,
            items: Vec::new(),
        };
        let status: Status = parse_json(&bw.run(&["status"], None)?, "bw status")?;
        bw.email = status.email;
        let account = bw
            .email
            .as_deref()
            .map_or("Bitwarden".to_owned(), |email| format!("Bitwarden {email}"));
        match status.status.as_str() {
            "unlocked" => {}
            "locked" => {
                let password =
                    source.read(&format!("Mot de passe principal du compte {account} : "))?;
                bw.session = Some(bw.unlock(&password, &account)?);
            }
            "unauthenticated" => bail!(
                "Bitwarden CLI n'est connecté à aucun compte : lance « bw login » dans ce terminal, puis recommence"
            ),
            other => bail!("bw status : état « {other} » inconnu"),
        }
        bw.run(&["sync"], None)?;
        let folders: Vec<Object> = parse_json(
            &bw.run(&["list", "folders", "--search", GROUP], None)?,
            "bw list folders",
        )?;
        bw.folder = folders
            .into_iter()
            .find(|folder| folder.name == GROUP)
            .map(|folder| folder.id);
        bw.items = bw.list()?;
        Ok(bw)
    }

    /// `bw unlock`, le mot de passe dans une variable d'environnement : rend la clé de session.
    fn unlock(&self, password: &str, account: &str) -> Result<String> {
        let args = [
            "unlock",
            "--passwordenv",
            PASSWORD_VAR,
            "--raw",
            "--nointeraction",
        ];
        let output = self.runner.run(&args, None, &[(PASSWORD_VAR, password)])?;
        let session = output.stdout.trim();
        ensure!(
            output.success && !session.is_empty(),
            "Bitwarden n'a pas déverrouillé le coffre du compte {account} : mot de passe principal faux ? ({})",
            output.message()
        );
        Ok(session.to_owned())
    }

    /// `bw <arguments> --nointeraction`, avec la clé de session de l'outil s'il en a une, et
    /// `input` sur l'entrée standard. Rend la sortie.
    fn run(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        let mut full = args.to_vec();
        full.push("--nointeraction");
        let env: Vec<(&str, &str)> = self
            .session
            .iter()
            .map(|session| (SESSION_VAR, session.as_str()))
            .collect();
        let output = self.runner.run(&full, input, &env)?;
        if output.success {
            Ok(output.stdout)
        } else {
            Err(failed("bw", args, &output))
        }
    }

    /// Les entrées du dossier, s'il existe.
    fn list(&self) -> Result<Vec<Object>> {
        let Some(folder) = &self.folder else {
            return Ok(Vec::new());
        };
        parse_json(
            &self.run(&["list", "items", "--folderid", folder], None)?,
            "bw list items",
        )
    }

    /// Crée un objet : son JSON, encodé par `bw encode`, passe sur l'entrée standard.
    fn create(&self, kind: &str, object: &Value) -> Result<Object> {
        let encoded = self.run(&["encode"], Some(&object.to_string()))?;
        parse_json(
            &self.run(&["create", kind], Some(encoded.trim()))?,
            &format!("bw create {kind}"),
        )
    }

    /// Le modèle d'un objet, d'après `bw get template`.
    fn template(&self, kind: &str) -> Result<Value> {
        parse_json(
            &self.run(&["get", "template", kind], None)?,
            &format!("bw get template {kind}"),
        )
    }

    /// L'identifiant de l'entrée de ce titre, qui doit être seule à le porter.
    fn id(&self, title: &str) -> Result<&str> {
        let mut found = self.items.iter().filter(|item| item.name == title);
        let item = found
            .next()
            .with_context(|| format!("pas d'entrée « {title} » dans le dossier « {GROUP} »"))?;
        ensure!(
            found.next().is_none(),
            "plusieurs entrées « {title} » dans le dossier Bitwarden « {GROUP} » : garde la bonne"
        );
        Ok(&item.id)
    }
}

impl Drop for Bitwarden {
    /// Reverrouille le coffre que l'outil a déverrouillé : la clé de session ne sert plus.
    fn drop(&mut self) {
        if self.session.is_some() {
            let _ = self.run(&["lock"], None);
        }
    }
}

impl Store for Bitwarden {
    fn manager(&self) -> Manager {
        Manager::Bitwarden
    }

    fn describe(&self) -> String {
        match &self.email {
            Some(email) => format!("Bitwarden ({email})"),
            None => "Bitwarden".to_owned(),
        }
    }

    fn titles(&self) -> Result<Option<Vec<String>>> {
        Ok(self
            .folder
            .as_ref()
            .map(|_| self.items.iter().map(|item| item.name.clone()).collect()))
    }

    fn create_group(&mut self) -> Result<()> {
        let mut folder = self.template("folder")?;
        folder["name"] = GROUP.into();
        let created = self.create("folder", &folder)?;
        ensure!(
            created.name == GROUP,
            "bw create folder : dossier « {} » créé au lieu de « {GROUP} »",
            created.name
        );
        self.folder = Some(created.id);
        Ok(())
    }

    fn read(&self, title: &str) -> Result<RawEntry> {
        let item: Item = parse_json(
            &self.run(&["get", "item", self.id(title)?], None)?,
            "bw get item",
        )?;
        let login = item
            .login
            .ok_or_else(|| anyhow!("l'entrée « {title} » de Bitwarden n'est pas un identifiant"))?;
        Ok(RawEntry {
            username: login.username.unwrap_or_default(),
            password: login.password.unwrap_or_default(),
            notes: item.notes.unwrap_or_default(),
        })
    }

    fn add(&mut self, title: &str, entry: &RawEntry) -> Result<()> {
        let folder = self
            .folder
            .clone()
            .context("dossier Bitwarden des clés pas encore créé")?;
        // Le modèle donne les champs que `bw` attend ; l'identifiant est construit ici, sans les
        // valeurs d'exemple du sien (TOTP compris).
        let mut item = self.template("item")?;
        item["type"] = 1.into();
        item["name"] = title.into();
        item["notes"] = entry.notes.as_str().into();
        item["folderId"] = folder.into();
        item["favorite"] = false.into();
        item["login"] = json!({
            "uris": [],
            "username": entry.username,
            "password": entry.password,
            "totp": null,
        });
        let created = self.create("item", &item)?;
        self.items.push(created);
        Ok(())
    }

    fn remember(&self, _config: &mut Config) {
        // Rien à retenir : `bw` sait à quel compte il est connecté.
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::password::Lines;
    use crate::vault::Output;
    use crate::vault::Vault;
    use crate::vault::tests::store_contract;

    const MASTER: &str = "principal-essai";
    const SESSION: &str = "c2Vzc2lvbi1lc3NhaQ==";

    /// Un faux `bw`, d'après sa documentation : un compte connecté, au coffre verrouillé ou non,
    /// ses dossiers et ses entrées. Il refuse tout mot de passe des essais en argument, et toute
    /// commande sans la clé de session une fois le coffre déverrouillé par l'outil.
    #[derive(Default)]
    struct FakeBw {
        /// L'état sans la clé de session de l'outil : « unlocked » si l'utilisateur a la sienne.
        status: &'static str,
        /// Vrai entre le déverrouillage par l'outil et le verrouillage.
        session_valid: bool,
        folders: Vec<Value>,
        items: Vec<Value>,
        locks: usize,
    }

    #[derive(Clone)]
    struct Shared(Rc<RefCell<FakeBw>>);

    impl Shared {
        fn new(status: &'static str) -> Self {
            Self(Rc::new(RefCell::new(FakeBw {
                status,
                ..FakeBw::default()
            })))
        }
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
            stderr: message.to_owned(),
        }
    }

    impl Runner for Shared {
        fn run(&self, args: &[&str], input: Option<&str>, env: &[(&str, &str)]) -> Result<Output> {
            let mut bw = self.0.borrow_mut();
            assert!(
                args.iter()
                    .all(|arg| !arg.contains("mot-de-passe") && !arg.contains(MASTER)),
                "secret en argument : {args:?}"
            );
            assert_eq!(args.last(), Some(&"--nointeraction"), "{args:?}");
            let session = env
                .iter()
                .find(|(name, _)| *name == SESSION_VAR)
                .map(|(_, value)| *value);
            if let ["unlock", ..] = args {
                let password = env
                    .iter()
                    .find(|(name, _)| *name == PASSWORD_VAR)
                    .unwrap()
                    .1;
                if password != MASTER {
                    return Ok(error("Invalid master password."));
                }
                bw.session_valid = true;
                return Ok(ok(SESSION.to_owned()));
            }
            let unlocked =
                bw.status == "unlocked" || (bw.session_valid && session == Some(SESSION));
            if let ["status", ..] = args {
                let status = if unlocked { "unlocked" } else { bw.status };
                return Ok(ok(
                    json!({"status": status, "userEmail": "dev@exemple.fr"}).to_string()
                ));
            }
            if !unlocked {
                return Ok(error("Vault is locked."));
            }
            let decode = |text: &str| -> Value {
                serde_json::from_slice(&STANDARD.decode(text).unwrap()).unwrap()
            };
            Ok(match args {
                ["sync", ..] => ok("Syncing complete.".to_owned()),
                ["lock", ..] => {
                    bw.session_valid = false;
                    bw.locks += 1;
                    ok("Your vault is locked.".to_owned())
                }
                ["list", "folders", "--search", term, ..] => {
                    let found: Vec<&Value> = bw
                        .folders
                        .iter()
                        .filter(|folder| folder["name"].as_str().unwrap().contains(term))
                        .collect();
                    ok(serde_json::to_string(&found).unwrap())
                }
                ["list", "items", "--folderid", id, ..] => {
                    let found: Vec<&Value> = bw
                        .items
                        .iter()
                        .filter(|item| item["folderId"] == *id)
                        .collect();
                    ok(serde_json::to_string(&found).unwrap())
                }
                ["get", "template", "folder", ..] => ok(r#"{"name":"Folder name"}"#.to_owned()),
                ["get", "template", "item", ..] => ok(r#"{"organizationId":null,"collectionIds":null,"folderId":null,"type":1,"name":"Item name","notes":"Some notes about this item.","favorite":false,"fields":[],"login":null,"secureNote":null,"card":null,"identity":null,"reprompt":0}"#.to_owned()),
                ["get", "item", id, ..] => match bw.items.iter().find(|item| item["id"] == *id) {
                    Some(item) => ok(item.to_string()),
                    None => error("Not found."),
                },
                ["encode", ..] => ok(STANDARD.encode(input.unwrap())),
                ["create", "folder", ..] => {
                    let mut folder = decode(input.unwrap());
                    folder["object"] = "folder".into();
                    folder["id"] = format!("dossier{}", bw.folders.len()).into();
                    bw.folders.push(folder.clone());
                    ok(folder.to_string())
                }
                ["create", "item", ..] => {
                    let mut item = decode(input.unwrap());
                    assert_eq!(item["login"]["totp"], Value::Null);
                    item["object"] = "item".into();
                    item["id"] = format!("entrée{}", bw.items.len()).into();
                    bw.items.push(item.clone());
                    ok(item.to_string())
                }
                _ => panic!("commande inattendue : {args:?}"),
            })
        }
    }

    fn open(fake: &Shared, input: &str) -> Result<Bitwarden> {
        Bitwarden::open_with(Box::new(fake.clone()), &mut Lines(input.as_bytes()))
    }

    #[test]
    fn a_locked_vault_is_unlocked_then_locked_again() {
        let fake = Shared::new("locked");
        // Un autre dossier au nom proche ne trompe pas l'outil.
        fake.0.borrow_mut().folders.push(
            json!({"object": "folder", "id": "autre", "name": "Drakbase - Apps Market (ancien)"}),
        );
        let bw = open(&fake, &format!("{MASTER}\n")).unwrap();
        assert_eq!(bw.describe(), "Bitwarden (dev@exemple.fr)");
        store_contract(Vault::with_store(Box::new(bw)).unwrap(), || {
            Vault::with_store(Box::new(open(&fake, &format!("{MASTER}\n")).unwrap())).unwrap()
        });
        let fake = fake.0.borrow();
        assert!(!fake.session_valid);
        assert_eq!(fake.locks, 2);
        assert_eq!(fake.folders.len(), 2);
        assert_eq!(fake.items.len(), 2);
        assert!(fake.items.iter().all(|item| item["folderId"] == "dossier1"));
    }

    #[test]
    fn an_unlocked_vault_stays_unlocked() {
        let fake = Shared::new("unlocked");
        drop(open(&fake, "").unwrap());
        assert_eq!(fake.0.borrow().locks, 0);
    }

    #[test]
    fn a_wrong_password_or_no_account_says_what_to_do() {
        let fake = Shared::new("locked");
        let error = format!("{:#}", open(&fake, "faux\n").err().unwrap());
        assert!(error.contains("mot de passe principal faux"), "{error}");
        assert!(error.contains("dev@exemple.fr"), "{error}");

        let fake = Shared::new("unauthenticated");
        let error = format!("{:#}", open(&fake, "").err().unwrap());
        assert!(error.contains("bw login"), "{error}");
    }
}
