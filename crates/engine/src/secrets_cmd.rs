//! `prism-engine secrets …`: put broker credentials into the keychain until
//! the settings screen exists. Values are read from stdin, never from an
//! argument, so they stay out of shell history and process lists.

use prism_secrets::{SecretName, SecretStore, SecretString};
use std::io::{self, BufRead, IsTerminal, Write};

#[derive(clap::Subcommand, Debug)]
pub enum SecretsCmd {
    /// Store a secret. The value is read from stdin with echo off.
    Set {
        /// For example dhan_sandbox.access_token.
        name: String,
    },
    /// Show which secrets are stored (names only, never values).
    List,
    /// Remove a stored secret.
    Delete { name: String },
}

/// Reads the value for `name`: hidden input on a terminal, one line when
/// piped.
pub fn read_value(name: SecretName) -> io::Result<String> {
    if io::stdin().is_terminal() {
        eprint!("Value for {name} (input hidden): ");
        io::stderr().flush()?;
        rpassword::read_password()
    } else {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }
}

pub fn run(
    store: &dyn SecretStore,
    cmd: &SecretsCmd,
    read: impl FnOnce(SecretName) -> io::Result<String>,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    match cmd {
        SecretsCmd::Set { name } => {
            let name = SecretName::parse(name)?;
            let value = read(name)?;
            if value.trim().is_empty() {
                anyhow::bail!("blank value: nothing stored for {name}");
            }
            store.set(name, &SecretString::from(value))?;
            writeln!(out, "stored {name}")?;
        }
        SecretsCmd::List => {
            for name in SecretName::all() {
                let state = if store.get(name)?.is_some() {
                    "set"
                } else {
                    "not set"
                };
                writeln!(out, "{name:<28} {state}")?;
            }
        }
        SecretsCmd::Delete { name } => {
            let name = SecretName::parse(name)?;
            if store.delete(name)? {
                writeln!(out, "deleted {name}")?;
            } else {
                writeln!(out, "{name} was not set")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_secrets::{ExposeSecret, MemoryStore};

    fn exec(store: &MemoryStore, cmd: SecretsCmd, input: &str) -> anyhow::Result<String> {
        let mut out = Vec::new();
        let input = input.to_owned();
        run(store, &cmd, move |_| Ok(input), &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn set_list_delete() {
        let store = MemoryStore::default();
        let set = SecretsCmd::Set {
            name: "dhan_sandbox.access_token".into(),
        };
        assert_eq!(
            exec(&store, set, "tok-123").unwrap(),
            "stored dhan_sandbox.access_token\n"
        );
        let name = SecretName::parse("dhan_sandbox.access_token").unwrap();
        assert_eq!(store.get(name).unwrap().unwrap().expose_secret(), "tok-123");

        let list = exec(&store, SecretsCmd::List, "").unwrap();
        assert!(list.contains("dhan_sandbox.access_token    set\n"));
        assert!(list.contains("dhan_sandbox.client_id       not set\n"));
        // Names only: the value never appears.
        assert!(!list.contains("tok-123"));

        let delete = || SecretsCmd::Delete {
            name: "dhan_sandbox.access_token".into(),
        };
        assert_eq!(
            exec(&store, delete(), "").unwrap(),
            "deleted dhan_sandbox.access_token\n"
        );
        assert_eq!(
            exec(&store, delete(), "").unwrap(),
            "dhan_sandbox.access_token was not set\n"
        );
    }

    #[test]
    fn refuses_unknown_names_and_empty_values() {
        let store = MemoryStore::default();
        let typo = SecretsCmd::Set {
            name: "dhan.token".into(),
        };
        assert!(exec(&store, typo, "x").is_err());
        let empty = SecretsCmd::Set {
            name: "dhan_sandbox.client_id".into(),
        };
        assert!(exec(&store, empty, "").is_err());
        let blank = SecretsCmd::Set {
            name: "dhan_sandbox.client_id".into(),
        };
        assert!(exec(&store, blank, "  \t ").is_err());
        let name = SecretName::parse("dhan_sandbox.client_id").unwrap();
        assert!(store.get(name).unwrap().is_none());
    }
}
