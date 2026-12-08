use super::mailbox_picker::MailboxPicker;
use super::multiselect_list::MultiselectList;
use super::navigable_list::{Keyed, NavigableList};
use super::tree_list::{Depth, TreeList};
use super::worker::{Receiver, Request, Response, Sender, spawn};
use anyhow::Result;
use database::{Backend, Database, Filter, MailboxInfo, Message, State};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::TryRecvError;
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
    pub mailbox: database::Mailbox,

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
    pub(crate) pending_requests: Arc<AtomicUsize>,
    worker_tx: Sender,
    worker_rx: Receiver,
}

impl App {
    pub fn new<B: Backend + Send + Sync + 'static>(
        db: Database<B>,
        initial_mailbox: Option<database::Mailbox>,
        initial_states: Vec<State>,
        initial_search: Option<String>,
    ) -> Result<Self> {
        let db = Arc::new(db);
        let pending_requests = Arc::new(AtomicUsize::new(0));
        let (worker_tx, worker_rx) = spawn(Arc::clone(&db), Arc::clone(&pending_requests));
        let app = Self {
            active_pane: Pane::Messages,
            mailboxes: TreeList::new(),
            messages: MultiselectList::new(),
            active_states: initial_states.into_iter().collect(),
            message_search: initial_search,
            focus: Focus::Panes,
            worker_tx,
            worker_rx,
            pending_requests,
        };
        app.worker_tx.send(Request::InitialLoad {
            mailbox_filter: app.get_mailbox_filter(),
            message_filter: app.get_display_filter(),
            initial_mailbox,
        })?;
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
        self.update_mailboxes()?;
        self.update_messages()?;
        Ok(())
    }

    /// Generate the mailboxes list
    pub(crate) fn build_mailbox_list(mailbox_sizes: Vec<MailboxInfo>) -> Vec<Mailbox> {
        let mut mailboxes = HashMap::<database::Mailbox, Mailbox>::new();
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
        self.update_messages()?;
        self.activate_pane(Pane::Messages);
        Ok(())
    }

    /// Update the messages list based on the mailbox and other filters
    pub fn filter_messages(&mut self) {
        let filter = self.get_display_filter();
        self.messages.replace_items(
            self.messages
                .get_items()
                .iter()
                .filter(|&item| filter.matches_message(item))
                .cloned()
                .collect(),
        );
    }

    /// Update the mailboxes list
    pub fn update_mailboxes(&self) -> Result<()> {
        self.worker_tx
            .send(Request::LoadMailboxes(self.get_mailbox_filter()))?;
        Ok(())
    }

    /// Get the filter for mailbox counts, which ignore the message search
    fn get_mailbox_filter(&self) -> Filter {
        Filter::new().with_states(self.get_active_states())
    }

    /// Update the messages list based on the mailbox and other filters
    pub fn update_messages(&self) -> Result<()> {
        let filter = self.get_display_filter();
        self.worker_tx.send(Request::LoadMessages(filter))?;
        Ok(())
    }

    /// Handle any pending worker responses without blocking
    /// Return true if any responses were processed
    pub fn handle_worker_responses(&mut self) -> Result<bool> {
        let mut received = false;
        loop {
            let res = match self.worker_rx.try_recv() {
                Ok(res) => res,
                Err(TryRecvError::Empty) => return Ok(received),
                Err(err) => return Err(err.into()),
            };

            received = true;
            match res {
                Response::InitialLoad {
                    messages,
                    mailboxes,
                    initial_mailbox,
                } => {
                    self.mailboxes
                        .replace_items(Self::build_mailbox_list(mailboxes));
                    if let Some(ref initial_mailbox) = initial_mailbox {
                        self.mailboxes.set_cursor(
                            self.mailboxes
                                .get_items()
                                .iter()
                                .position(|mailbox| &mailbox.mailbox == initial_mailbox),
                        );
                    }
                    if initial_mailbox.is_some() && self.mailboxes.get_cursor().is_none() {
                        // The provided initial mailbox does not exist, so discard the messages loaded with the invalid
                        // mailbox and reload them without a mailbox filter
                        self.update_messages()?;
                    } else {
                        self.messages.replace_items(messages);
                    }
                }
                Response::LoadMessages(messages) => self.messages.replace_items(messages),
                Response::LoadMailboxes(mailboxes) => {
                    let old_display_filter = self.get_display_filter();
                    self.mailboxes
                        .replace_items(Self::build_mailbox_list(mailboxes));
                    if old_display_filter != self.get_display_filter() {
                        // If changing the mailbox list changed the active mailbox, refresh the message list
                        self.update_messages()?;
                    }
                }
                Response::Mutated { refresh } => {
                    if refresh {
                        // A change or delete messages mutation has completed that changed the active mailbox, so now
                        // refresh the mailbox and message lists. We have to wait for the mutation to complete first to
                        // avoid loading the unchanged messages.
                        self.update_mailboxes()?;
                        self.update_messages()?;
                    }
                }
            }
        }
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

    /// // Get the filter representing which messages are selected and should be acted upon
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
        let action_filter = self.get_action_filter();
        self.set_message_states(action_filter, new_state, false)
    }

    /// Change the state of all messages in a mailbox with an active state, ignoring the message search
    pub fn set_mailbox_message_state(
        &mut self,
        mailbox: database::Mailbox,
        new_state: State,
    ) -> Result<()> {
        let action_filter = Filter::new()
            .with_mailbox(mailbox)
            .with_states(self.get_active_states());
        // When the messages are filtered, hidden messages may change state, we can't know how to adjust the counts,
        // so we must reload
        let force_refresh = self.message_search.is_some();
        self.set_message_states(action_filter, new_state, force_refresh)
    }

    /// Delete all selected messages
    pub fn delete_selected_messages(&mut self) -> Result<()> {
        let filter = self.get_action_filter();

        // Optimistically update the message list
        let (deleted, remaining) = self
            .messages
            .get_items()
            .iter()
            .cloned()
            .partition(|message| filter.matches_message(message));
        self.messages.replace_items(remaining);

        // Optimistically update the mailbox list
        let old_display_filter = self.get_display_filter();
        self.remove_messages_from_mailboxes(deleted);

        // Apply the mutation
        self.worker_tx.send(Request::DeleteMessages {
            filter,
            // If changing the mailbox list changed the active mailbox, the message list needs to be refreshed
            // The actual refreshing is done when handle_worker_response receives the Mutated response
            refresh: self.get_display_filter() != old_display_filter,
        })?;

        Ok(())
    }

    /// Change the state of all messages matching the filter
    fn set_message_states(
        &mut self,
        action_filter: Filter,
        new_state: State,
        force_refresh: bool,
    ) -> Result<()> {
        // Optimistically update the messages list
        let display_filter = self.get_display_filter();
        let (remaining, removed) = self
            .messages
            .get_items()
            .iter()
            .cloned()
            .map(|message| {
                if action_filter.matches_message(&message) {
                    Message {
                        state: new_state,
                        ..message
                    }
                } else {
                    // This message is not being changed, so keep it
                    message
                }
            })
            .partition(|message| display_filter.matches_message(message));
        self.messages.replace_items(remaining);

        // Optimistically update the mailbox list
        let old_display_filter = self.get_display_filter();
        self.remove_messages_from_mailboxes(removed);

        // Apply the mutation
        self.worker_tx.send(Request::ChangeMessageStates {
            filter: action_filter,
            new_state,
            // If changing the mailbox list changed the active mailbox, the message list needs to be refreshed
            // The actual refreshing is done when handle_worker_response receives the Mutated response
            refresh: force_refresh || self.get_display_filter() != old_display_filter,
        })?;

        Ok(())
    }

    /// Update the mailbox list to reflect the removal of the messages from the message list
    fn remove_messages_from_mailboxes(&mut self, messages: Vec<Message>) {
        // First determine which mailboxes are losing messages and how many
        let mut count_decreases = HashMap::<database::Mailbox, usize>::new();
        for message in messages {
            for mailbox in message.mailbox.iter_ancestors() {
                *count_decreases.entry(mailbox).or_default() += 1;
            }
        }
        // Then decrease the message count for those messages, removing empty mailboxes
        self.mailboxes.replace_items(
            self.mailboxes
                .get_items()
                .iter()
                .filter_map(|mailbox| {
                    let message_count = mailbox.message_count.saturating_sub(
                        count_decreases
                            .get(&mailbox.mailbox)
                            .copied()
                            .unwrap_or_default(),
                    );
                    if message_count == 0 {
                        None
                    } else {
                        Some(Mailbox {
                            mailbox: mailbox.mailbox.clone(),
                            depth: mailbox.depth,
                            message_count,
                        })
                    }
                })
                .collect(),
        );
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
