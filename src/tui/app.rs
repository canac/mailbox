use super::mailbox_picker::MailboxPicker;
use super::multiselect_list::MultiselectList;
use super::navigable_list::{Keyed, NavigableList};
use super::tree_list::{Depth, TreeList};
use crate::database::{Database, Filter, MailboxInfo, Message, State};
use anyhow::Result;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use tui_input::Input;

#[derive(Debug, Eq, PartialEq)]
pub enum Pane {
    Mailboxes,
    Messages,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Mailbox {
    /// The name of the mailbox
    #[allow(clippy::struct_field_names)]
    pub mailbox: crate::database::Mailbox,

    /// Root mailbox = 0, child mailbox = 1, grandchild mailbox = 2
    pub depth: usize,

    /// The number of messages in the mailbox and its children
    pub message_count: usize,
}

impl Depth for Mailbox {
    fn get_depth(&self) -> usize {
        self.depth
    }
}

impl Keyed for Mailbox {
    fn get_key(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        hasher.write(self.mailbox.as_ref().as_bytes());
        hasher.finish()
    }
}

impl Keyed for Message {
    fn get_key(&self) -> u64 {
        u64::from(self.id)
    }
}

pub struct SearchEdit {
    pub input: Input,
    pub previous: Option<String>,
}

/// What is focused and receives key presses
pub enum Focus {
    Panes,
    Help,
    Preview { scroll: u16 },
    Picker(MailboxPicker),
    Search(SearchEdit),
}

impl Focus {
    /// Whether an input is focused
    pub fn is_input(&self) -> bool {
        matches!(self, Self::Picker(_) | Self::Search(_))
    }
}

pub struct App {
    pub(crate) mailboxes: TreeList<Mailbox>,
    pub(crate) messages: MultiselectList<Message>,
    pub(crate) active_pane: Pane,
    pub(crate) active_states: HashSet<State>,
    pub(crate) message_search: Option<String>,
    pub(crate) focus: Focus,
    db: Database,
}

impl App {
    pub fn new(
        db: Database,
        initial_mailbox: Option<crate::database::Mailbox>,
        initial_states: Vec<State>,
        initial_search: Option<String>,
    ) -> Result<Self> {
        let mut app = Self {
            active_pane: Pane::Messages,
            mailboxes: TreeList::new(),
            messages: MultiselectList::new(),
            active_states: initial_states.into_iter().collect(),
            message_search: initial_search,
            focus: Focus::Panes,
            db,
        };
        app.reload_mailboxes()?;
        if let Some(initial_mailbox) = initial_mailbox {
            // A missing initial mailbox leaves the cursor empty, so no mailbox filter applies
            let position = app
                .mailboxes
                .get_items()
                .iter()
                .position(|mailbox| mailbox.mailbox == initial_mailbox);
            app.mailboxes.set_cursor(position);
        }
        app.reload_messages()?;
        Ok(app)
    }

    /// Change the active pane
    pub fn activate_pane(&mut self, pane: Pane) {
        self.active_pane = pane;
    }

    /// Toggle whether a message state is active
    pub fn toggle_active_state(&mut self, state: State) -> Result<()> {
        if self.active_states.contains(&state) {
            self.active_states.remove(&state);
        } else {
            self.active_states.insert(state);
        }
        self.reload()
    }

    /// Generate the mailboxes list
    pub(crate) fn build_mailbox_list(mailbox_sizes: Vec<MailboxInfo>) -> Vec<Mailbox> {
        let mut mailboxes = HashMap::<crate::database::Mailbox, Mailbox>::new();
        for MailboxInfo {
            name: mailbox,
            message_count: count,
        } in mailbox_sizes
        {
            for (index, full_name) in mailbox.iter_ancestors().enumerate() {
                // Children mailboxes contribute to the size of their parents
                mailboxes
                    .entry(full_name.clone())
                    .or_insert(Mailbox {
                        mailbox: full_name,
                        depth: index,
                        message_count: 0,
                    })
                    .message_count += count;
            }
        }
        let mut mailboxes = mailboxes.into_values().collect::<Vec<_>>();
        mailboxes.sort_by(|mailbox1, mailbox2| mailbox1.mailbox.cmp(&mailbox2.mailbox));
        mailboxes
    }

    /// Move the mailbox cursor to the mailbox
    pub fn select_mailbox(&mut self, index: usize) -> Result<()> {
        self.mailboxes.set_cursor(Some(index));
        self.reload()?;
        self.activate_pane(Pane::Messages);
        Ok(())
    }

    /// Reload the mailboxes and messages from the database
    pub fn reload(&mut self) -> Result<()> {
        self.reload_mailboxes()?;
        self.reload_messages()
    }

    /// Reload the mailboxes list from the database
    fn reload_mailboxes(&mut self) -> Result<()> {
        let mailboxes = self.db.load_mailboxes(self.get_mailbox_filter())?;
        self.mailboxes
            .replace_items(Self::build_mailbox_list(mailboxes));
        Ok(())
    }

    /// Get the filter for mailbox counts, which ignore the message search
    fn get_mailbox_filter(&self) -> Filter {
        Filter::new().with_states(self.get_active_states())
    }

    /// Reload the messages list from the database
    pub fn reload_messages(&mut self) -> Result<()> {
        let messages = self.db.load_messages(self.get_display_filter())?;
        self.messages.replace_items(messages);
        Ok(())
    }

    /// Return a vector of the active states
    fn get_active_states(&self) -> Vec<State> {
        self.active_states.iter().copied().collect()
    }

    /// Get the filter representing which messages should be displayed
    pub fn get_display_filter(&self) -> Filter {
        Filter::new()
            .with_mailbox_option(
                self.mailboxes
                    .get_cursor_item()
                    .map(|mailbox| mailbox.mailbox.clone()),
            )
            .with_states(self.get_active_states())
            .with_search_option(self.message_search.clone())
    }

    /// Get the filter representing which messages are selected and should be acted upon
    fn get_action_filter(&self) -> Filter {
        let selected_items = self
            .messages
            .get_selected_items()
            .map(|message| message.id)
            .collect::<Vec<_>>();
        let active_ids = if selected_items.is_empty() {
            // If no items are selected, then act on the active item
            self.messages
                .get_cursor_item()
                .map(|message| message.id)
                .into_iter()
                .collect()
        } else {
            selected_items
        };
        Filter::new().with_ids(active_ids)
    }

    /// Change the state of all selected messages
    pub fn set_selected_message_states(&mut self, new_state: State) -> Result<()> {
        self.db.change_state(self.get_action_filter(), new_state)?;
        self.reload()
    }

    /// Change the state of all messages in a mailbox with an active state, ignoring the message search
    pub fn set_mailbox_message_state(
        &mut self,
        mailbox: crate::database::Mailbox,
        new_state: State,
    ) -> Result<()> {
        let filter = Filter::new()
            .with_mailbox(mailbox)
            .with_states(self.get_active_states());
        self.db.change_state(filter, new_state)?;
        self.reload()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_mailbox_list() -> Result<()> {
        let mailboxes = vec![
            MailboxInfo {
                name: "a".try_into()?,
                message_count: 1,
            },
            MailboxInfo {
                name: "a/b".try_into()?,
                message_count: 1,
            },
            MailboxInfo {
                name: "c".try_into()?,
                message_count: 1,
            },
            MailboxInfo {
                name: "b".try_into()?,
                message_count: 1,
            },
            MailboxInfo {
                name: "b/d/e".try_into()?,
                message_count: 1,
            },
            MailboxInfo {
                name: "b/c".try_into()?,
                message_count: 1,
            },
            MailboxInfo {
                name: "b/d".try_into()?,
                message_count: 1,
            },
        ];
        assert_eq!(
            App::build_mailbox_list(mailboxes),
            vec![
                Mailbox {
                    mailbox: "a".try_into()?,
                    depth: 0,
                    message_count: 2,
                },
                Mailbox {
                    mailbox: "a/b".try_into()?,
                    depth: 1,
                    message_count: 1,
                },
                Mailbox {
                    mailbox: "b".try_into()?,
                    depth: 0,
                    message_count: 4,
                },
                Mailbox {
                    mailbox: "b/c".try_into()?,
                    depth: 1,
                    message_count: 1,
                },
                Mailbox {
                    mailbox: "b/d".try_into()?,
                    depth: 1,
                    message_count: 2,
                },
                Mailbox {
                    mailbox: "b/d/e".try_into()?,
                    depth: 2,
                    message_count: 1,
                },
                Mailbox {
                    mailbox: "c".try_into()?,
                    depth: 0,
                    message_count: 1,
                }
            ]
        );
        Ok(())
    }
}
