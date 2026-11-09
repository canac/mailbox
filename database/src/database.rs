use crate::Backend;
use crate::filter::Filter;
use crate::mailbox::Mailbox;
use crate::message::{Message, State};
use crate::new_message::NewMessage;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

const MAX_CONTENT_LENGTH: usize = 64 * 1024;

fn sanitize(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\t' | '\n' | '\r' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

fn validate_message(message: &NewMessage) -> Result<()> {
    if message.content.is_empty() {
        bail!("content must not be empty");
    }
    if message.content.len() > MAX_CONTENT_LENGTH {
        bail!("content must not exceed {MAX_CONTENT_LENGTH} bytes");
    }

    Ok(())
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MailboxInfo {
    pub name: Mailbox,
    pub message_count: usize,
}

pub struct Database<B: Backend + Sized> {
    backend: B,
}

impl<B: Backend + Sized> Database<B> {
    // Create a new Database that uses the provided backend
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    // Add multiple new messages, returning the new messages
    pub async fn add_messages(&self, mut messages: Vec<NewMessage>) -> Result<Vec<Message>> {
        for message in &mut messages {
            message.content = sanitize(&message.content);
            validate_message(message)?;
        }

        self.backend.add_messages(messages).await
    }

    // Load all messages that match the filter
    pub async fn load_messages(&self, filter: Filter) -> Result<Vec<Message>> {
        self.backend.load_messages(filter).await
    }

    // Move messages that match the filter from their old state into new_state, returning the
    // modified messages
    pub async fn change_state(&self, filter: Filter, new_state: State) -> Result<Vec<Message>> {
        self.backend.change_state(filter, new_state).await
    }

    // Delete messages that match the filter, returning the deleted messages
    pub async fn delete_messages(&self, filter: Filter) -> Result<Vec<Message>> {
        self.backend.delete_messages(filter).await
    }

    // Given all messages that match the filter, determine the names and sizes of all mailboxes
    // used by those messages
    pub async fn load_mailboxes(&self, filter: Filter) -> Result<Vec<MailboxInfo>> {
        self.backend.load_mailboxes(filter).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize() {
        assert_eq!(sanitize("foo\x1b[2J\tbar\r\nbaz"), "foo[2J bar  baz");
        assert_eq!(sanitize("plain ⭐"), "plain ⭐");
    }

    #[test]
    fn test_validate() {
        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: String::new(),
                state: None,
            })
            .is_err()
        );

        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: String::from("message"),
                state: None,
            })
            .is_ok()
        );

        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: "a".repeat(MAX_CONTENT_LENGTH),
                state: None,
            })
            .is_ok()
        );

        assert!(
            validate_message(&NewMessage {
                mailbox: "mailbox".try_into().unwrap(),
                content: "a".repeat(MAX_CONTENT_LENGTH + 1),
                state: None,
            })
            .is_err()
        );
    }
}
