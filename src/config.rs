use crate::database::{Mailbox, NewMessage, State};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::{collections::HashMap, io::ErrorKind, path::PathBuf};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Override {
    Unread,
    Read,
    Archived,
    Ignored,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    #[serde(default)]
    overrides: HashMap<String, Override>,

    archive_retention_days: Option<u32>,
}

const DEFAULT_ARCHIVE_RETENTION_DAYS: u32 = 90;

impl Config {
    /// Load the configuration file from the provided path
    pub fn load(path: &PathBuf) -> Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(contents) => Ok(Some(toml::from_str(&contents).with_context(|| {
                format!("Failed to parse config file {}", path.to_string_lossy())
            })?)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).context("Failed to read config file"),
        }
    }

    /// Return the configured override for the given mailbox if there is one
    pub fn get_override(&self, mailbox: &Mailbox) -> Option<Override> {
        let sections = mailbox.as_ref().split('/').collect::<Vec<_>>();
        (0..sections.len())
            .rev()
            .find_map(|index| self.overrides.get(&sections[0..=index].join("/")))
            .copied()
    }

    /// Take an iterator of new messages and apply the overrides defined in
    /// this config, returning the new iterator
    pub fn apply_override(&self, message: NewMessage) -> Option<NewMessage> {
        let overridden_state = self.get_override(&message.mailbox);
        let state = match overridden_state {
            Some(Override::Unread) => Some(State::Unread),
            Some(Override::Read) => Some(State::Read),
            Some(Override::Archived) => Some(State::Archived),
            // Skip this message entirely
            Some(Override::Ignored) => return None,
            None => message.state,
        };
        Some(NewMessage { state, ..message })
    }

    /// Return how many days archived messages are kept before being deleted
    pub fn archive_retention_days(&self) -> u32 {
        self.archive_retention_days
            .unwrap_or(DEFAULT_ARCHIVE_RETENTION_DAYS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_config(toml: &str) -> Result<Config> {
        Ok(toml::from_str(toml)?)
    }

    fn apply_override(config: &Config, mailbox: &str) -> Option<NewMessage> {
        config.apply_override(NewMessage {
            mailbox: mailbox.try_into().unwrap(),
            content: String::from("Content"),
            state: Some(State::Unread),
        })
    }

    #[test]
    fn test_empty() {
        assert!(load_config("").is_ok());
    }

    #[test]
    fn test_archive_retention_days() -> Result<()> {
        assert_eq!(Config::default().archive_retention_days(), 90);
        assert_eq!(load_config("")?.archive_retention_days(), 90);
        assert_eq!(
            load_config("archiveRetentionDays = 7")?.archive_retention_days(),
            7
        );
        assert!(load_config("archiveRetentionDays = -1").is_err());
        Ok(())
    }

    #[test]
    fn test_load_overrides() {
        assert!(load_config("[overrides]\nfoo = 'unread'\n").is_ok());
        assert!(load_config("[overrides]\nfoo = 'bar'\n").is_err());
    }

    #[test]
    fn test_get_overrides() -> Result<()> {
        let config = load_config("[overrides]\n'a/b/c' = 'ignored'\n'a' = 'read'")?;
        assert_eq!(
            config.get_override(&"a/b/c/d".try_into()?),
            Some(Override::Ignored)
        );
        assert_eq!(
            config.get_override(&"a/b/c".try_into()?),
            Some(Override::Ignored)
        );
        assert_eq!(
            config.get_override(&"a/b".try_into()?),
            Some(Override::Read)
        );
        assert_eq!(config.get_override(&"a".try_into()?), Some(Override::Read));
        assert_eq!(config.get_override(&"b".try_into()?), None);
        Ok(())
    }

    #[test]
    fn test_apply_override() -> Result<()> {
        let config = load_config("[overrides]\n'a/b/c' = 'ignored'\n'a' = 'read'")?;
        assert!(apply_override(&config, "a/b/c/d").is_none());
        assert!(apply_override(&config, "a/b/c").is_none());
        assert_eq!(
            apply_override(&config, "a/b").unwrap().state,
            Some(State::Read)
        );
        assert_eq!(
            apply_override(&config, "a").unwrap().state,
            Some(State::Read)
        );
        assert_eq!(
            apply_override(&config, "b").unwrap().state,
            Some(State::Unread)
        );
        Ok(())
    }
}
