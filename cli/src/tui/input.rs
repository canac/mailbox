use super::app::{App, Focus, Pane, SearchEdit};
use super::input_event::InputEvent;
use super::mailbox_picker::MailboxPicker;
use super::multiselect_list::SelectionMode;
use super::navigable_list::NavigableList;
use anyhow::Result;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use database::{Message, State};
use linkify::{LinkFinder, LinkKind};
use ratatui::layout::Position;
use tui_input::backend::crossterm::EventHandler;
use tui_input::{Input, InputRequest};

pub enum KeyOutcome {
    Quit,
    Handled(bool),
}

/// Route a key press to whatever has focus
pub fn handle_key(app: &mut App, key: KeyEvent) -> Result<KeyOutcome> {
    let handled = match app.focus {
        Focus::Picker(_) => handle_picker_key(app, key)?,
        Focus::Search(_) => handle_search_key(app, key)?,
        Focus::Preview { .. } | Focus::Panes | Focus::Help => {
            let event = InputEvent::from_event(key);
            if event.key == KeyCode::Char('q') {
                return Ok(KeyOutcome::Quit);
            }
            if matches!(app.focus, Focus::Preview { .. }) {
                handle_preview_key(app, &event)
            } else {
                handle_global_key(app, &event)? || handle_pane_key(app, &event)?
            }
        }
    };
    Ok(KeyOutcome::Handled(handled))
}

/// Respond to mouse clicks and scrolling
/// Return true if an event was processed
pub fn handle_mouse(
    app: &mut App,
    event: MouseEvent,
    click_position: &mut Option<Position>,
) -> Result<bool> {
    if event.kind == MouseEventKind::Down(MouseButton::Left) {
        // Changing panes under an open input could move the mailbox cursor behind it
        if app.focus.is_input() {
            return Ok(false);
        }
        // Save the click position to activate the clicked pane during rendering because we only know the
        // pane areas during rendering
        *click_position = Some(Position {
            x: event.column,
            y: event.row,
        });
        return Ok(true);
    }
    let key = match event.kind {
        MouseEventKind::ScrollDown => KeyCode::Down,
        MouseEventKind::ScrollUp => KeyCode::Up,
        _ => return Ok(false),
    };
    let input_event = InputEvent::from_key(key);
    Ok(match &mut app.focus {
        Focus::Picker(picker) => {
            let mailboxes = app.mailboxes.get_items();
            if key == KeyCode::Down {
                picker.next(mailboxes);
            } else {
                picker.previous(mailboxes);
            }
            true
        }
        Focus::Preview { .. } => handle_preview_key(app, &input_event),
        Focus::Panes | Focus::Help | Focus::Search(_) => handle_pane_key(app, &input_event)?,
    })
}

/// Pass a key to a text input and return whether its value changed
fn handle_input_key(input: &mut Input, mut key: KeyEvent) -> bool {
    // tui-input binds Alt+d to deleting the previous word, but it should delete the next one
    if key.code == KeyCode::Char('d') && key.modifiers == KeyModifiers::ALT {
        return input
            .handle(InputRequest::DeleteNextWord)
            .is_some_and(|change| change.value);
    }
    // tui-input binds word keys to META, but terminals report Option and Esc prefixes as ALT
    if matches!(key.code, KeyCode::Char(_)) && key.modifiers == KeyModifiers::ALT {
        key.modifiers = KeyModifiers::META;
    }
    input
        .handle_event(&Event::Key(key))
        .is_some_and(|change| change.value)
}

/// Respond to keyboard presses for all panes
/// Return true if an event was processed
fn handle_global_key(app: &mut App, event: &InputEvent) -> Result<bool> {
    let control = event.control;
    match event.key {
        KeyCode::Char('?') => app.focus = Focus::Help,
        KeyCode::Esc if matches!(app.focus, Focus::Help) => app.focus = Focus::Panes,
        KeyCode::Char('1') => app.activate_pane(Pane::Mailboxes),
        KeyCode::Char('2') => app.activate_pane(Pane::Messages),
        KeyCode::Right | KeyCode::Left => {
            app.activate_pane(if matches!(app.active_pane, Pane::Mailboxes) {
                Pane::Messages
            } else {
                Pane::Mailboxes
            });
        }
        KeyCode::Char('R') => {
            app.update_mailboxes()?;
            app.update_messages()?;
        }
        KeyCode::Char('u') if control => app.toggle_active_state(State::Unread)?,
        KeyCode::Char('r') if control => app.toggle_active_state(State::Read)?,
        KeyCode::Char('a') if control => app.toggle_active_state(State::Archived)?,
        _ => return Ok(false),
    }

    Ok(true)
}

/// Respond to keyboard presses while the mailbox picker is open
/// Return true if an event was processed
fn handle_picker_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    let Focus::Picker(picker) = &mut app.focus else {
        return Ok(false);
    };
    let mailboxes = app.mailboxes.get_items();
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => app.focus = Focus::Panes,
        KeyCode::Enter => {
            if let Some(index) = picker.selected(mailboxes) {
                app.focus = Focus::Panes;
                app.select_mailbox(index)?;
            }
        }
        KeyCode::Up => picker.previous(mailboxes),
        KeyCode::Char('p') if control => picker.previous(mailboxes),
        KeyCode::Down => picker.next(mailboxes),
        KeyCode::Char('n') if control => picker.next(mailboxes),
        _ => {
            if handle_input_key(&mut picker.input, key) {
                picker.on_query_changed(mailboxes);
            }
        }
    }
    Ok(true)
}

/// Respond to keyboard presses while the message search input is open
/// Return true if an event was processed
fn handle_search_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    let Focus::Search(search) = &mut app.focus else {
        return Ok(false);
    };
    match key.code {
        KeyCode::Esc => {
            app.message_search = search.previous.take();
            app.focus = Focus::Panes;
            app.update_messages()?;
        }
        KeyCode::Enter => app.focus = Focus::Panes,
        _ => {
            if handle_input_key(&mut search.input, key) {
                let text = search.input.value();
                app.message_search = (!text.is_empty()).then(|| text.to_owned());
                app.update_messages()?;
            }
        }
    }
    Ok(true)
}

/// Respond to keyboard presses for the message preview
/// Return true if an event was processed
fn handle_preview_key(app: &mut App, event: &InputEvent) -> bool {
    let Focus::Preview { scroll } = &mut app.focus else {
        return false;
    };
    let step = if event.control { 10 } else { 1 };
    // render_preview clamps this to the message height
    match event.key {
        KeyCode::Esc | KeyCode::Char('p') => app.focus = Focus::Panes,
        KeyCode::Char('?') => app.focus = Focus::Help,
        KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(step),
        KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(step),
        KeyCode::Char('J') => *scroll = u16::MAX,
        KeyCode::Char('K') => *scroll = 0,
        _ => return false,
    }
    true
}

/// Respond to keyboard presses for the active pane
/// Return true if an event was processed
fn handle_pane_key(app: &mut App, event: &InputEvent) -> Result<bool> {
    Ok(match app.active_pane {
        Pane::Mailboxes => handle_mailbox_key(app, event)?,
        Pane::Messages => handle_message_key(app, event)?,
    })
}

/// Respond to keyboard presses for the mailbox pane
/// Return true if an event was processed
fn handle_mailbox_key(app: &mut App, event: &InputEvent) -> Result<bool> {
    let control = event.control;
    let old_active_mailbox = app
        .mailboxes
        .get_cursor_item()
        .map(|item| item.mailbox.clone());
    match event.key {
        KeyCode::Esc => {
            app.mailboxes.remove_cursor();
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if control {
                app.mailboxes.next_sibling();
            } else {
                app.mailboxes.next();
            }
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if control {
                app.mailboxes.previous_sibling();
            } else {
                app.mailboxes.previous();
            }
        }
        KeyCode::Char('K') => {
            app.mailboxes.parent();
        }
        KeyCode::Char('/') => {
            app.focus = Focus::Picker(MailboxPicker::new(old_active_mailbox));
            return Ok(true);
        }
        KeyCode::Char('a') => {
            if let Some(active_mailbox) = old_active_mailbox {
                app.set_mailbox_message_state(active_mailbox, State::Archived)?;
            }
            return Ok(true);
        }
        KeyCode::Char('r') => {
            if let Some(active_mailbox) = old_active_mailbox {
                app.set_mailbox_message_state(active_mailbox, State::Read)?;
            }
            return Ok(true);
        }
        KeyCode::Char('u') => {
            if let Some(active_mailbox) = old_active_mailbox {
                app.set_mailbox_message_state(active_mailbox, State::Unread)?;
            }
            return Ok(true);
        }
        _ => return Ok(false),
    }

    let active_mailbox = app.mailboxes.get_cursor_item().map(|item| &item.mailbox);
    if active_mailbox == old_active_mailbox.as_ref() {
        return Ok(true);
    }

    if let Some(active_mailbox) = active_mailbox {
        // If the new active mailbox is a descendant of the old one or if there wasn't an old active mailbox, the
        // messages list can be optimistically updated by filtering against the new active mailbox instead of needing
        // to refresh the whole list
        let local_update = old_active_mailbox
            .is_none_or(|old_active_mailbox| old_active_mailbox.is_ancestor_of(active_mailbox));

        if local_update {
            // Optimistically update the messages list
            app.filter_messages();
            return Ok(true);
        }
    }

    // Update the mailboxes in case updating the messages list loads new messages that change the mailbox counts
    app.update_mailboxes()?;
    app.update_messages()?;

    Ok(true)
}

/// Respond to keyboard presses for the messages pane
fn handle_message_key(app: &mut App, event: &InputEvent) -> Result<bool> {
    let control = event.control;
    match event.key {
        KeyCode::Char('s') if control => app.messages.set_selection_mode(
            if matches!(app.messages.get_selection_mode(), SelectionMode::Select) {
                SelectionMode::None
            } else {
                SelectionMode::Select
            },
        ),
        KeyCode::Char('d') if control => app.messages.set_selection_mode(
            if matches!(app.messages.get_selection_mode(), SelectionMode::Deselect) {
                SelectionMode::None
            } else {
                SelectionMode::Deselect
            },
        ),
        KeyCode::Char('g') => app.messages.set_all_selected(true),
        KeyCode::Char('G') => app.messages.set_all_selected(false),
        KeyCode::Down | KeyCode::Char('j') => {
            app.messages
                .move_cursor_relative(if control { 10 } else { 1 });
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.messages
                .move_cursor_relative(if control { -10 } else { -1 });
        }
        KeyCode::Char('J') => app.messages.last(),
        KeyCode::Char('K') => app.messages.first(),
        KeyCode::Esc => app.messages.remove_cursor(),
        KeyCode::Char(' ') => app.messages.toggle_cursor_selected(),
        KeyCode::Char('u') if !control => app.set_selected_message_states(State::Unread)?,
        KeyCode::Char('r') if !control => app.set_selected_message_states(State::Read)?,
        KeyCode::Char('a') if !control => {
            app.set_selected_message_states(State::Archived)?;
        }
        KeyCode::Char('x') if control => app.delete_selected_messages()?,
        KeyCode::Enter => {
            if let Some(message) = app.messages.get_cursor_item()
                && !open_message(message)
            {
                app.focus = Focus::Preview { scroll: 0 };
            }
        }
        KeyCode::Char('p') if app.messages.get_cursor_item().is_some() => {
            app.focus = Focus::Preview { scroll: 0 };
        }
        KeyCode::Char('/') => {
            app.focus = Focus::Search(SearchEdit {
                input: Input::new(app.message_search.clone().unwrap_or_default()),
                previous: app.message_search.clone(),
            });
        }
        _ => return Ok(false),
    }

    Ok(true)
}

/// If the message contains an https URL, open it in a web browser
/// Returns whether the message contained a URL
fn open_message(message: &Message) -> bool {
    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url]);
    let Some(link) = finder
        .links(&message.content)
        .find(|link| link.as_str().starts_with("https://"))
    else {
        return false;
    };
    // Silently ignore errors if the URL couldn't be opened
    let _ = webbrowser::open(link.as_str());
    true
}
