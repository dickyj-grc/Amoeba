//! Local admin CLI: users in `/etc/amoeba/users.json`, encrypted backups of
//! `/etc/amoeba`, and a setup check.
//!
//! Usage:
//!   amoeba-admin add-user <username> <password> --roles r1,r2 --org <org_id> [--users-file <path>]
//!   amoeba-admin delete-user <username> [--users-file <path>]
//!   amoeba-admin update-user <username> [--password <new>] [--roles r1,r2] [--org <org_id>] [--users-file <path>]
//!   amoeba-admin backup <file|-> [--dir /etc/amoeba] [--passphrase-file <f> | --recipient <age1…>]
//!   amoeba-admin restore <file|-> [--dir /etc/amoeba] [--passphrase-file <f> | --identity <keyfile>] [--force]
//!   amoeba-admin doctor [--dir /etc/amoeba] [--no-docker]
//!   amoeba-admin check-app <package-dir>... | --all [--root <repo>]
//!   amoeba-admin new-app <name> --kind mcp|http --lang python|node|rust [--dir <path>] [--author <name>]
//!   amoeba-admin upgrade <version> [--compose-dir /opt/amoeba] [options]
//!   amoeba-admin upgrade --binary <new amoeba> --restart-cmd <cmd> [options]

use amoeba::auth::users::{UserStore, UsersFileLock};
use std::env;
use std::io::{Read, Write};
use std::process::ExitCode;

const DEFAULT_USERS_FILE: &str = "/etc/amoeba/users.json";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    let result = match args.first().map(String::as_str) {
        Some("add-user") => run_add_user(&args[1..]),
        Some("delete-user") => run_delete_user(&args[1..]),
        Some("update-user") => run_update_user(&args[1..]),
        Some("backup") => run_backup(&args[1..]),
        Some("restore") => run_restore(&args[1..]),
        Some("lockdown") => run_lockdown(&args[1..]),
        Some("unlock") => run_unlock(&args[1..]),
        Some("encryption-key") => run_encryption_key(&args[1..]),
        Some("doctor") => return run_doctor(&args[1..]),
        Some("check-app") => return run_check_app(&args[1..]),
        Some("new-app") => return run_new_app(&args[1..]),
        Some("upgrade") => return run_upgrade(&args[1..]),
        _ => {
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!(
        "Usage:\n\
         \x20 amoeba-admin add-user <username> <password> --roles r1,r2 --org <org_id> [--users-file <path>]\n\
         \x20 amoeba-admin delete-user <username> [--users-file <path>]\n\
         \x20 amoeba-admin update-user <username> [--password <new>] [--roles r1,r2] [--org <org_id>] [--users-file <path>]\n\
         \x20 amoeba-admin backup <file|-> [--dir /etc/amoeba] [--passphrase-file <f> | --recipient <age1...>]\n\
         \x20 amoeba-admin restore <file|-> [--dir /etc/amoeba] [--passphrase-file <f> | --identity <keyfile>] [--force]\n\
         \x20 amoeba-admin lockdown [--reason <text>] [--dir /etc/amoeba]\n\
         \x20 amoeba-admin unlock [--force] [--dir /etc/amoeba]\n\
         \x20 amoeba-admin encryption-key [--set <file|->]\n\
         \x20 amoeba-admin doctor [--dir /etc/amoeba] [--no-docker]\n\
         \x20 amoeba-admin check-app <package-dir>... | --all [--root <repo>]\n\
         \x20 amoeba-admin new-app <name> --kind mcp|http --lang python|node|rust [--dir <path>] [--author <name>]\n\
         \x20 amoeba-admin upgrade <version> [--compose-dir /opt/amoeba] [--container amoeba] [options]\n\
         \x20 amoeba-admin upgrade --binary <new amoeba> --restart-cmd <cmd> [--stop-cmd <cmd>] [--installed /usr/local/bin/amoeba] [--env-file F] [--dir /etc/amoeba] [options]\n\
         \x20   options: [--backup-dir D] [--passphrase-file F | --recipient age1... --identity KEYFILE]\n\
         \x20            [--health-url http://127.0.0.1:8080/readyz] [--timeout 120]\n\
         \n\
         backup/restore read the passphrase from AMOEBA_BACKUP_PASSPHRASE when no key option is given."
    );
}

struct Flags {
    positional: Vec<String>,
    users_file: String,
    password: Option<String>,
    roles: Option<Vec<String>>,
    org: Option<String>,
}

fn parse_flags(args: &[String]) -> Result<Flags, String> {
    let mut positional = Vec::new();
    let mut users_file = DEFAULT_USERS_FILE.to_string();
    let mut password = None;
    let mut roles = None;
    let mut org = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--users-file" => users_file = next_value(args, &mut i, "--users-file")?,
            "--password" => password = Some(next_value(args, &mut i, "--password")?),
            "--roles" => {
                let raw = next_value(args, &mut i, "--roles")?;
                roles = Some(raw.split(',').map(|s| s.trim().to_string()).collect());
            }
            "--org" => org = Some(next_value(args, &mut i, "--org")?),
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }

    Ok(Flags {
        positional,
        users_file,
        password,
        roles,
        org,
    })
}

fn next_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    let value = args
        .get(*i + 1)
        .ok_or_else(|| format!("missing value for {flag}"))?
        .clone();
    *i += 2;
    Ok(value)
}

fn run_add_user(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let [username, password] = flags.positional.as_slice() else {
        return Err("usage: add-user <username> <password> --roles r1,r2 --org <org_id>".into());
    };
    let roles = flags.roles.ok_or("missing required --roles")?;
    let org = flags.org.ok_or("missing required --org")?;
    amoeba::routing::admin::validate_username(username).map_err(|(_, e)| e)?;

    let _lock = UsersFileLock::acquire(&flags.users_file).map_err(|e| e.to_string())?;
    let mut store = UserStore::load(&flags.users_file).map_err(|e| e.to_string())?;
    store
        .add_user(username, password, roles, org)
        .map_err(|e| e.to_string())?;
    store.save(&flags.users_file).map_err(|e| e.to_string())?;

    println!("added user '{username}' to {}", flags.users_file);
    Ok(())
}

fn run_delete_user(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let [username] = flags.positional.as_slice() else {
        return Err("usage: delete-user <username>".into());
    };

    let _lock = UsersFileLock::acquire(&flags.users_file).map_err(|e| e.to_string())?;
    let mut store = UserStore::load(&flags.users_file).map_err(|e| e.to_string())?;
    store.delete_user(username).map_err(|e| e.to_string())?;
    store.save(&flags.users_file).map_err(|e| e.to_string())?;

    println!("deleted user '{username}' from {}", flags.users_file);
    Ok(())
}

fn run_update_user(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let [username] = flags.positional.as_slice() else {
        return Err(
            "usage: update-user <username> [--password <new>] [--roles r1,r2] [--org <org_id>]"
                .into(),
        );
    };

    if flags.password.is_none() && flags.roles.is_none() && flags.org.is_none() {
        return Err("nothing to update: pass --password, --roles, and/or --org".into());
    }

    let _lock = UsersFileLock::acquire(&flags.users_file).map_err(|e| e.to_string())?;
    let mut store = UserStore::load(&flags.users_file).map_err(|e| e.to_string())?;
    let roles_before = store.users.get(username).map(|u| u.roles.clone());
    store
        .update_user(username, flags.password.as_deref(), flags.roles, flags.org)
        .map_err(|e| e.to_string())?;
    // Tokens carry the roles they were made with, and whoever knew the old
    // password may have made some.
    let mut ended = false;
    if let Some(user) = store.users.get_mut(username)
        && (flags.password.is_some() || roles_before.as_ref() != Some(&user.roles))
    {
        user.end_tokens(amoeba::auth::issued::now_secs());
        ended = true;
    }
    store.save(&flags.users_file).map_err(|e| e.to_string())?;

    println!("updated user '{username}' in {}", flags.users_file);
    if ended {
        println!(
            "their sign-ins, personal tokens and AI app connections end within seconds; they sign \
             in and connect again"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_flag_after_one_with_a_value_counts() {
        let flags = parse_ops_flags(&args(&["--dir", "/x", "--force", "a.age"])).unwrap();
        assert_eq!(flags.dir.as_deref(), Some("/x"));
        assert!(flags.force);
        assert_eq!(flags.positional, ["a.age"]);
    }

    #[test]
    fn parses_add_user_flags() {
        let flags = parse_flags(&args(&[
            "dicky",
            "hunter2",
            "--roles",
            "admin,analyst",
            "--org",
            "org_hq",
        ]))
        .unwrap();

        assert_eq!(
            flags.positional,
            vec!["dicky".to_string(), "hunter2".to_string()]
        );
        assert_eq!(
            flags.roles,
            Some(vec!["admin".to_string(), "analyst".to_string()])
        );
        assert_eq!(flags.org, Some("org_hq".to_string()));
        assert_eq!(flags.users_file, DEFAULT_USERS_FILE);
    }

    #[test]
    fn parses_custom_users_file() {
        let flags = parse_flags(&args(&["dicky", "--users-file", "/tmp/users.json"])).unwrap();
        assert_eq!(flags.users_file, "/tmp/users.json");
    }

    #[test]
    fn errors_when_flag_value_missing() {
        assert!(parse_flags(&args(&["dicky", "--roles"])).is_err());
    }

    // @lat: [[users#Safety rules#The CLI checks new usernames]]
    #[test]
    fn add_user_refuses_the_usernames_the_api_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("users.json");
        let add = |name: &str| {
            run_add_user(&args(&[
                name,
                "a-long-password",
                "--roles",
                "analyst",
                "--org",
                "org",
                "--users-file",
                file.to_str().unwrap(),
            ]))
        };
        for name in ["si:ti", "mcp:reports", "../x", ""] {
            let err = add(name).unwrap_err();
            assert!(err.contains("username must be"), "{name}: {err}");
        }
        assert!(!file.exists(), "nothing was written");
        add("si.ti").unwrap();
        let store = UserStore::load(file.to_str().unwrap()).unwrap();
        assert!(store.users.contains_key("si.ti"));
    }

    #[test]
    fn update_user_requires_at_least_one_field() {
        let err = run_update_user(&args(&["dicky"])).unwrap_err();
        assert!(err.contains("nothing to update"));
    }
}

const DEFAULT_STATE_DIR: &str = "/etc/amoeba";

/// Options shared by backup, restore and doctor.
#[derive(Default)]
struct OpsFlags {
    positional: Vec<String>,
    dir: Option<String>,
    passphrase_file: Option<String>,
    recipient: Option<String>,
    identity: Option<String>,
    force: bool,
    no_docker: bool,
}

fn parse_ops_flags(args: &[String]) -> Result<OpsFlags, String> {
    let mut flags = OpsFlags::default();
    let mut i = 0;
    while i < args.len() {
        // `next_value` moves past a flag and its value, so only the others
        // move on by one here.
        match args[i].as_str() {
            "--dir" => flags.dir = Some(next_value(args, &mut i, "--dir")?),
            "--passphrase-file" => {
                flags.passphrase_file = Some(next_value(args, &mut i, "--passphrase-file")?)
            }
            "--recipient" => flags.recipient = Some(next_value(args, &mut i, "--recipient")?),
            "--identity" => flags.identity = Some(next_value(args, &mut i, "--identity")?),
            "--force" => {
                flags.force = true;
                i += 1;
            }
            "--no-docker" => {
                flags.no_docker = true;
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
            other => {
                flags.positional.push(other.to_string());
                i += 1;
            }
        }
    }
    Ok(flags)
}

fn state_dir(flags: &OpsFlags) -> std::path::PathBuf {
    std::path::PathBuf::from(flags.dir.as_deref().unwrap_or(DEFAULT_STATE_DIR))
}

/// The passphrase from `--passphrase-file` or `AMOEBA_BACKUP_PASSPHRASE`.
/// Never from the command line, where `ps` and shell history would see it.
fn passphrase(flags: &OpsFlags) -> Result<Option<String>, String> {
    if let Some(path) = &flags.passphrase_file {
        let p = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
        let p = p.trim_end_matches(['\n', '\r']).to_string();
        if p.is_empty() {
            return Err(format!("{path} is empty"));
        }
        return Ok(Some(p));
    }
    Ok(env::var("AMOEBA_BACKUP_PASSPHRASE")
        .ok()
        .filter(|p| !p.is_empty()))
}

fn run_backup(args: &[String]) -> Result<(), String> {
    use amoeba::ops::backup::{Key, create};
    let flags = parse_ops_flags(args)?;
    let [out] = &flags.positional[..] else {
        return Err("usage: amoeba-admin backup <file|-> [--dir D] [--passphrase-file F | --recipient age1...]".into());
    };
    let key = match (&flags.recipient, passphrase(&flags)?) {
        // Classic X25519 keys are what `age-keygen` gives today; keep them working.
        #[allow(deprecated)]
        (Some(r), None) => Key::Recipient(
            r.parse::<age::x25519::Recipient>()
                .map_err(|e| format!("--recipient is not an age public key: {e}"))?,
        ),
        (None, Some(p)) => {
            if p.len() < 12 {
                return Err("use a passphrase of at least 12 characters".into());
            }
            Key::Passphrase(p)
        }
        (Some(_), Some(_)) => return Err("give a recipient or a passphrase, not both".into()),
        (None, None) => {
            return Err(
                "a backup holds every secret, so it is always encrypted: set \
                 AMOEBA_BACKUP_PASSPHRASE, or pass --passphrase-file or --recipient"
                    .into(),
            );
        }
    };
    let dir = state_dir(&flags);
    let exclude = (out != "-").then(|| std::path::Path::new(out));
    let (bytes, count) = create(&dir, exclude, key)?;
    if out == "-" {
        std::io::stdout()
            .write_all(&bytes)
            .map_err(|e| e.to_string())?;
    } else {
        write_private(out, &bytes)?;
    }
    eprintln!(
        "backed up {count} files from {} ({} bytes, encrypted)",
        dir.display(),
        bytes.len()
    );
    if amoeba::sealed::census(&dir, None).is_ok_and(|c| c.sealed > 0) {
        eprintln!(
            "the apps' keys in it also need the encryption key, which is not in the backup: keep \
             a copy of it elsewhere (amoeba-admin encryption-key)"
        );
    }
    Ok(())
}

fn run_restore(args: &[String]) -> Result<(), String> {
    use amoeba::ops::backup::{Unlock, restore};
    let flags = parse_ops_flags(args)?;
    let [input] = &flags.positional[..] else {
        return Err("usage: amoeba-admin restore <file|-> [--dir D] [--passphrase-file F | --identity KEYFILE] [--force]".into());
    };
    let unlock = match (&flags.identity, passphrase(&flags)?) {
        (Some(path), None) => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
            let key = text
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("AGE-SECRET-KEY-"))
                .ok_or_else(|| format!("{path} holds no AGE-SECRET-KEY"))?;
            Unlock::Identity(key.parse().map_err(|e| format!("{path}: {e}"))?)
        }
        (None, Some(p)) => Unlock::Passphrase(p),
        (Some(_), Some(_)) => return Err("give an identity or a passphrase, not both".into()),
        (None, None) => {
            return Err(
                "set AMOEBA_BACKUP_PASSPHRASE, or pass --passphrase-file or --identity".into(),
            );
        }
    };
    let bytes = if input == "-" {
        let mut b = Vec::new();
        std::io::stdin()
            .read_to_end(&mut b)
            .map_err(|e| e.to_string())?;
        b
    } else {
        std::fs::read(input).map_err(|e| format!("cannot read {input}: {e}"))?
    };
    let dir = state_dir(&flags);
    let count = restore(&bytes, unlock, &dir, flags.force)?;
    eprintln!(
        "restored {count} files into {}; start the gateway to use them",
        dir.display()
    );
    let ring = match amoeba::sealed::key_file() {
        Some(file) => amoeba::sealed::read_key_file(&file)?,
        None => None,
    };
    let census = amoeba::sealed::census(&dir, ring.as_ref())?;
    if !census.closed.is_empty() {
        eprintln!(
            "WARNING: {} saved keys in this backup need the encryption key they were made with. \
             The gateway does not start until you put your recovery copy back: \
             amoeba-admin encryption-key --set -",
            census.closed.len()
        );
    }
    Ok(())
}

/// Locks the gateway down from the server; a running one notices within
/// seconds, a stopped one at its next start.
fn run_lockdown(args: &[String]) -> Result<(), String> {
    let mut reason = String::new();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--reason" {
            reason = next_value(args, &mut i, "--reason")?;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    let flags = parse_ops_flags(&rest)?;
    if !flags.positional.is_empty() {
        return Err("usage: amoeba-admin lockdown [--reason <text>] [--dir D]".into());
    }
    let dir = state_dir(&flags);
    amoeba::lockdown::lock(&dir, "amoeba-admin", &reason)?;
    eprintln!(
        "locked down. The gateway restarts within seconds: every sign-in, token and AI app \
         connection ends, and no app can be called.\n\
         Next:\n\
         1. If someone may have root on this server, disconnect it: they can undo this.\n\
         2. Set a new admin password (amoeba-admin update-user) and sign in to the console.\n\
         3. Revoke each saved key at its vendor and save the new one there.\n\
         4. amoeba-admin unlock"
    );
    Ok(())
}

fn run_unlock(args: &[String]) -> Result<(), String> {
    let flags = parse_ops_flags(args)?;
    if !flags.positional.is_empty() {
        return Err("usage: amoeba-admin unlock [--force] [--dir D]".into());
    }
    amoeba::lockdown::unlock(&state_dir(&flags), flags.force)?;
    eprintln!("unlocked; the gateway opens within seconds, and everyone signs in again");
    Ok(())
}

/// Prints the encryption key for the recovery copy, or puts one back.
fn run_encryption_key(args: &[String]) -> Result<(), String> {
    use amoeba::sealed;
    let file = sealed::key_file().ok_or_else(|| {
        format!(
            "{} is not set here; run this inside the gateway's container",
            sealed::KEY_FILE_ENV
        )
    })?;
    match args {
        [] => {
            let text = std::fs::read_to_string(&file)
                .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            eprintln!(
                "Save this in your password manager, not on this server. Without it, a backup's \
                 saved keys cannot be opened; whoever has it and a copy of the state can read them."
            );
            print!("{text}");
            Ok(())
        }
        [flag, from] if flag == "--set" => {
            let mut text = String::new();
            if from == "-" {
                std::io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|e| e.to_string())?;
            } else {
                text = std::fs::read_to_string(from)
                    .map_err(|e| format!("cannot read {from}: {e}"))?;
            }
            if file.exists() {
                return Err(format!(
                    "{} is there already and is never replaced; remove it first if it is the wrong one",
                    file.display()
                ));
            }
            sealed::write_key_file(&file, &text)?;
            eprintln!("wrote {}; start the gateway", file.display());
            Ok(())
        }
        _ => Err("usage: amoeba-admin encryption-key [--set <file|->]".into()),
    }
}

fn run_doctor(args: &[String]) -> ExitCode {
    use amoeba::ops::doctor::{Level, Setup, run};
    let flags = match parse_ops_flags(args) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let setup = Setup::from_env(state_dir(&flags));
    let findings = run(&setup, !flags.no_docker);
    println!("amoeba {}", env!("CARGO_PKG_VERSION"));
    for f in &findings {
        let tag = match f.level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        println!("{tag}  {:<16} {}", f.check, f.detail);
    }
    if findings.iter().any(|f| f.level == Level::Fail) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Writes `bytes` readable by the owner only.
fn write_private(path: &str, bytes: &[u8]) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot write {path}: {e}"))?;
    file.write_all(bytes)
        .map_err(|e| format!("cannot write {path}: {e}"))
}

/// Scaffolds an app package, then checks it like `check-app` does.
fn run_new_app(args: &[String]) -> ExitCode {
    use amoeba::apps::scaffold::{Kind, Lang, render, validate_name, write};
    let parsed = (|| -> Result<_, String> {
        let (mut name, mut kind, mut lang, mut dir, mut author) = (None, None, None, None, None);
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--kind" => kind = Some(Kind::parse(&next_value(args, &mut i, "--kind")?)?),
                "--lang" => lang = Some(Lang::parse(&next_value(args, &mut i, "--lang")?)?),
                "--dir" => dir = Some(next_value(args, &mut i, "--dir")?),
                "--author" => author = Some(next_value(args, &mut i, "--author")?),
                other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
                other if name.is_none() => {
                    name = Some(other.to_string());
                    i += 1;
                }
                other => return Err(format!("unexpected argument {other}")),
            }
        }
        let usage = "usage: amoeba-admin new-app <name> --kind mcp|http --lang python|node|rust [--dir <path>] [--author <name>]";
        let name = name.ok_or(usage)?;
        validate_name(&name)?;
        let dir = std::path::PathBuf::from(dir.unwrap_or_else(|| name.clone()));
        Ok((
            name,
            kind.ok_or(usage)?,
            lang.ok_or(usage)?,
            dir,
            author.unwrap_or_else(|| "Your team".into()),
        ))
    })();
    let (name, kind, lang, dir, author) = match parsed {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let files = render(&name, kind, lang, &author);
    if let Err(e) = write(&dir, &files) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    for (path, _) in &files {
        println!("wrote  {}", dir.join(path).display());
    }
    let report = amoeba::apps::check::check_package(&dir);
    for e in &report.errors {
        println!("error  {e}");
    }
    for w in &report.warnings {
        println!("warn   {w}");
    }
    println!(
        "check-app: {} errors, {} warnings",
        report.errors.len(),
        report.warnings.len()
    );
    if report.errors.is_empty() {
        println!(
            "next: cd {} and run the tests, then deploy it with amoeba-mcp's deploy_service",
            dir.display()
        );
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Checks app packages: `check-app library/<id>` or `check-app --all`.
/// Exits non-zero when any package has an error; warnings only print.
fn run_check_app(args: &[String]) -> ExitCode {
    use amoeba::apps::check::{Report, check_all, check_package, find_repo_root};
    let mut all = false;
    let mut root = None;
    let mut dirs = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => all = true,
            "--root" => match args.get(i + 1) {
                Some(r) => {
                    root = Some(std::path::PathBuf::from(r));
                    i += 1;
                }
                None => {
                    eprintln!("error: missing value for --root");
                    return ExitCode::FAILURE;
                }
            },
            other if other.starts_with("--") => {
                eprintln!("error: unknown flag {other}");
                return ExitCode::FAILURE;
            }
            other => dirs.push(std::path::PathBuf::from(other)),
        }
        i += 1;
    }
    if all == !dirs.is_empty() {
        eprintln!("usage: amoeba-admin check-app <package-dir>... | --all [--root <repo>]");
        return ExitCode::FAILURE;
    }

    let mut reports: Vec<(String, Report)> = Vec::new();
    let mut global = Vec::new();
    if all {
        let start = root.unwrap_or_else(|| std::path::PathBuf::from("."));
        let Some(root) = find_repo_root(&start) else {
            eprintln!(
                "error: no library/index.json at or above {}",
                start.display()
            );
            return ExitCode::FAILURE;
        };
        (reports, global) = check_all(&root);
    } else {
        for dir in dirs {
            let r = check_package(&dir);
            reports.push((dir.display().to_string(), r));
        }
    }

    let (mut errors, mut warnings) = (global.len(), 0);
    for g in &global {
        println!("error  {g}");
    }
    for (name, r) in &reports {
        errors += r.errors.len();
        warnings += r.warnings.len();
        let status = if !r.errors.is_empty() {
            "FAIL"
        } else if !r.warnings.is_empty() {
            "warn"
        } else {
            "ok  "
        };
        println!("{status}  {name}");
        for e in &r.errors {
            println!("      error: {e}");
        }
        for w in &r.warnings {
            println!("      warning: {w}");
        }
    }
    println!(
        "{} package(s) checked: {errors} error(s), {warnings} warning(s)",
        reports.len()
    );
    if errors > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

const DEFAULT_COMPOSE_DIR: &str = "/opt/amoeba";
/// The upgrade waits for the new gateway to be ready to serve (`/readyz`:
/// catalog loads, JWKS keys cached, Docker answers when used), not only for
/// its process to answer (`/healthz`).
const DEFAULT_HEALTH_URL: &str = "http://127.0.0.1:8080/readyz";

#[derive(Debug, Default, PartialEq)]
struct UpgradeFlags {
    version: Option<String>,
    binary: Option<String>,
    compose_dir: Option<String>,
    container: Option<String>,
    installed: Option<String>,
    dir: Option<String>,
    restart_cmd: Option<String>,
    stop_cmd: Option<String>,
    env_file: Option<String>,
    backup_dir: Option<String>,
    passphrase_file: Option<String>,
    recipient: Option<String>,
    identity: Option<String>,
    health_url: Option<String>,
    timeout: Option<u64>,
}

fn parse_upgrade_flags(args: &[String]) -> Result<UpgradeFlags, String> {
    let mut f = UpgradeFlags::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let slot = match flag {
            "--binary" => &mut f.binary,
            "--compose-dir" => &mut f.compose_dir,
            "--container" => &mut f.container,
            "--installed" => &mut f.installed,
            "--dir" => &mut f.dir,
            "--restart-cmd" => &mut f.restart_cmd,
            "--stop-cmd" => &mut f.stop_cmd,
            "--env-file" => &mut f.env_file,
            "--backup-dir" => &mut f.backup_dir,
            "--passphrase-file" => &mut f.passphrase_file,
            "--recipient" => &mut f.recipient,
            "--identity" => &mut f.identity,
            "--health-url" => &mut f.health_url,
            "--timeout" => {
                let v = next_value(args, &mut i, flag)?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--timeout takes seconds, not {v}"))?;
                if secs == 0 {
                    return Err("--timeout must be at least 1 second".into());
                }
                f.timeout = Some(secs);
                continue;
            }
            other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
            other => {
                if f.version.replace(other.to_string()).is_some() {
                    return Err("give one version".into());
                }
                i += 1;
                continue;
            }
        };
        *slot = Some(next_value(args, &mut i, flag)?);
    }
    match (&f.version, &f.binary) {
        (Some(_), Some(_)) => Err("give a version (Compose) or --binary, not both".into()),
        (None, None) => Err(
            "usage: amoeba-admin upgrade <version> (Docker Compose install) \
             or amoeba-admin upgrade --binary <new amoeba> --restart-cmd <cmd>"
                .into(),
        ),
        (None, Some(_)) if f.restart_cmd.is_none() => Err(
            "--binary needs --restart-cmd, the command that restarts the gateway \
             (e.g. 'systemctl restart amoeba')"
                .into(),
        ),
        _ => Ok(f),
    }
}

/// The backup key for an upgrade: a passphrase, or a recipient together
/// with the identity a rollback needs to open the backup again.
fn upgrade_key(f: &UpgradeFlags) -> Result<amoeba::ops::upgrade::BackupKey, String> {
    use amoeba::ops::upgrade::BackupKey;
    let ops = OpsFlags {
        passphrase_file: f.passphrase_file.clone(),
        ..Default::default()
    };
    match (&f.recipient, &f.identity, passphrase(&ops)?) {
        (Some(_), _, Some(_)) => Err("give a recipient or a passphrase, not both".into()),
        (Some(r), Some(id), None) => Ok(BackupKey::Recipient {
            recipient: r.clone(),
            identity: id.into(),
        }),
        (Some(_), None, None) => {
            Err("--recipient needs --identity too: a rollback must open the backup again".into())
        }
        (None, _, Some(p)) if p.len() < 12 => {
            Err("use a passphrase of at least 12 characters".into())
        }
        (None, _, Some(p)) => Ok(BackupKey::Passphrase(p)),
        (None, _, None) => Err(
            "upgrade backs up first, and a backup is always encrypted: set \
             AMOEBA_BACKUP_PASSPHRASE, or pass --passphrase-file, or --recipient with --identity"
                .into(),
        ),
    }
}

/// `amoeba-admin upgrade`: exits 0 when the new version is up, 1 when it
/// was refused, rolled back or the rollback failed.
fn run_upgrade(args: &[String]) -> ExitCode {
    use amoeba::ops::upgrade::{
        HealthWait, Outcome,
        binary::Binary,
        compose::Compose,
        run,
        shell::{HttpProbe, RealShell},
    };
    use std::path::PathBuf;
    let fail = |e: String| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    };
    let flags = match parse_upgrade_flags(args) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let key = match upgrade_key(&flags) {
        Ok(k) => k,
        Err(e) => return fail(e),
    };
    let url = flags.health_url.as_deref().unwrap_or(DEFAULT_HEALTH_URL);
    let probe = match HttpProbe::new(url) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let probe = Box::new(move || probe.check());
    let mut wait = HealthWait::default();
    if let Some(t) = flags.timeout {
        wait.timeout = std::time::Duration::from_secs(t);
    }

    let result = if let Some(new) = &flags.binary {
        let mut p = Binary {
            shell: RealShell,
            installed: flags
                .installed
                .as_deref()
                .unwrap_or("/usr/local/bin/amoeba")
                .into(),
            state_dir: flags.dir.as_deref().unwrap_or(DEFAULT_STATE_DIR).into(),
            backup_dir: flags
                .backup_dir
                .as_deref()
                .unwrap_or("/var/backups/amoeba")
                .into(),
            key,
            restart_cmd: flags.restart_cmd.clone().unwrap_or_default(),
            stop_cmd: flags.stop_cmd.clone(),
            env_file: flags.env_file.as_ref().map(Into::into),
            probe,
            check_timeout: std::time::Duration::from_secs(30),
        };
        run(&mut p, new, wait)
    } else {
        let version = flags.version.clone().unwrap_or_default();
        let dir = PathBuf::from(flags.compose_dir.as_deref().unwrap_or(DEFAULT_COMPOSE_DIR));
        let backup_dir = flags
            .backup_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("backups"));
        let mut p = Compose::new(
            RealShell,
            dir,
            flags.container.clone().unwrap_or_else(|| "amoeba".into()),
            backup_dir,
            key,
            probe,
        );
        run(&mut p, &version, wait)
    };

    match result {
        Ok(Outcome::Upgraded { from, to, backup }) => {
            println!(
                "upgraded {from} -> {to}; healthy at {url}. Backup from before: {}",
                backup.display()
            );
            ExitCode::SUCCESS
        }
        Ok(Outcome::RolledBack {
            from,
            to,
            backup,
            reason,
            healthy,
        }) => {
            eprintln!(
                "upgrade to {to} failed ({reason}); rolled back to {from} and restored the state from {}",
                backup.display()
            );
            if healthy {
                eprintln!("the previous version is healthy again at {url}");
            } else {
                eprintln!(
                    "the previous version is NOT healthy at {url} yet; check the gateway's logs"
                );
            }
            ExitCode::FAILURE
        }
        Err(e) => fail(e.to_string()),
    }
}

#[cfg(test)]
mod upgrade_tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn compose_and_binary_forms() {
        let f = parse_upgrade_flags(&args(&["0.1.11", "--timeout", "60"])).unwrap();
        assert_eq!(f.version.as_deref(), Some("0.1.11"));
        assert_eq!(f.timeout, Some(60));
        let f = parse_upgrade_flags(&args(&[
            "--binary",
            "/tmp/new/amoeba",
            "--restart-cmd",
            "systemctl restart amoeba",
        ]))
        .unwrap();
        assert_eq!(f.binary.as_deref(), Some("/tmp/new/amoeba"));
        assert_eq!(f.restart_cmd.as_deref(), Some("systemctl restart amoeba"));
    }

    #[test]
    fn refuses_ambiguous_or_incomplete_requests() {
        assert!(parse_upgrade_flags(&args(&[])).is_err());
        assert!(
            parse_upgrade_flags(&args(&["0.2", "--binary", "x", "--restart-cmd", "y"])).is_err()
        );
        let err = parse_upgrade_flags(&args(&["--binary", "x"])).unwrap_err();
        assert!(err.contains("--restart-cmd"), "{err}");
        assert!(parse_upgrade_flags(&args(&["0.2", "--timeout", "0"])).is_err());
        assert!(parse_upgrade_flags(&args(&["0.2", "--bogus"])).is_err());
    }

    #[test]
    fn the_upgrade_waits_for_readyz_by_default() {
        assert!(
            DEFAULT_HEALTH_URL.ends_with("/readyz"),
            "{DEFAULT_HEALTH_URL}"
        );
        let f = parse_upgrade_flags(&args(&["0.2", "--health-url", "http://h:1/healthz"])).unwrap();
        assert_eq!(
            f.health_url.as_deref(),
            Some("http://h:1/healthz"),
            "still overridable"
        );
    }

    #[test]
    fn recipient_needs_an_identity_for_the_rollback() {
        let f = parse_upgrade_flags(&args(&["0.2", "--recipient", "age1xyz"])).unwrap();
        let err = upgrade_key(&f).err().unwrap();
        assert!(err.contains("--identity"), "{err}");
    }
}
