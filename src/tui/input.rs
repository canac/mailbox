use super::app::{App, Focus, Pane, SearchEdit};
use super::input_event::InputEvent;
use super::mailbox_picker::MailboxPicker;
use super::multiselect_list::SelectionMode;
use super::navigable_list::NavigableList;
use super::render::layout;
use crate::database::{Message, State};
use anyhow::Result;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use linkify::{LinkFinder, LinkKind};
use ratatui::layout::{Margin, Position, Rect};
use tui_input::backend::crossterm::EventHandler;
use tui_input::{Input, InputRequest};

pub enum KeyOutcome {
    Quit,
    Continue,
}

/// Route a key press to whatever has focus
pub fn handle_key(app: &mut App, key: KeyEvent) -> Result<KeyOutcome> {
    match app.focus {
        Focus::Picker(_) => handle_picker_key(app, key)?,
        Focus::Search(_) => handle_search_key(app, key)?,
        Focus::Preview { .. } | Focus::Panes | Focus::Help => {
            let event = InputEvent::from_event(key);
            if event.key == KeyCode::Char('q') {
                return Ok(KeyOutcome::Quit);
            }
            if matches!(app.focus, Focus::Preview { .. }) {
                handle_preview_key(app, &event);
            } else if !handle_global_key(app, &event)? {
                handle_pane_key(app, &event)?;
            }
        }
    }
    Ok(KeyOutcome::Continue)
}

/// Respond to mouse clicks and scrolling in a terminal of the given size
pub fn handle_mouse(app: &mut App, event: MouseEvent, area: Rect) -> Result<()> {
    if event.kind == MouseEventKind::Down(MouseButton::Left) {
        // Changing panes under an open input could move the mailbox cursor behind it
        if app.focus.is_input() {
            return Ok(());
        }
        let position = Position::new(event.column, event.row);
        let layout = layout(area);
        // List offsets are where the last render scrolled to, which is what the user sees
        if layout.mailboxes.contains(position) {
            app.activate_pane(Pane::Mailboxes);
            let offset = app.mailboxes.get_list_state().offset();
            let len = app.mailboxes.get_items().len();
            if let Some(index) = row_at(layout.mailboxes, position, offset, len) {
                app.mailboxes.set_cursor(Some(index));
                app.reload_messages()?;
            }
        } else if layout.messages.contains(position) {
            app.activate_pane(Pane::Messages);
            let offset = app.messages.get_list_state().offset();
            let len = app.messages.get_items().len();
            if let Some(index) = row_at(layout.messages, position, offset, len) {
                app.messages.set_cursor(Some(index));
            }
        }
        return Ok(());
    }
    let key = match event.kind {
        MouseEventKind::ScrollDown => KeyCode::Down,
        MouseEventKind::ScrollUp => KeyCode::Up,
        _ => return Ok(()),
    };
    let input_event = InputEvent::from_key(key);
    match &mut app.focus {
        Focus::Picker(picker) => {
            let mailboxes = app.mailboxes.get_items();
            if key == KeyCode::Down {
                picker.next(mailboxes);
            } else {
                picker.previous(mailboxes);
            }
        }
        Focus::Preview { .. } => handle_preview_key(app, &input_event),
        Focus::Panes | Focus::Help | Focus::Search(_) => handle_pane_key(app, &input_event)?,
    }
    Ok(())
}

/// Return the index of the list row drawn at the position in a bordered list
fn row_at(area: Rect, position: Position, offset: usize, len: usize) -> Option<usize> {
    let inner = area.inner(Margin::new(1, 1));
    if !inner.contains(position) {
        return None;
    }
    let index = offset + usize::from(position.y - inner.y);
    (index < len).then_some(index)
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
/// Return true if the key was handled, so the active pane should not receive it
fn handle_global_key(app: &mut App, event: &InputEvent) -> Result<bool> {
    let control = event.control;
    match event.key {
        KeyCode::Char('?') => app.focus = Focus::Help,
        KeyCode::Esc if matches!(app.focus, Focus::Help) => app.focus = Focus::Panes,
        KeyCode::Char('1') => app.activate_pane(Pane::Mailboxes),
        KeyCode::Char('2') => app.activate_pane(Pane::Messages),
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
            app.activate_pane(if matches!(app.active_pane, Pane::Mailboxes) {
                Pane::Messages
            } else {
                Pane::Mailboxes
            });
        }
        KeyCode::Char('R') => app.reload()?,
        KeyCode::Char('u') if control => app.toggle_active_state(State::Unread)?,
        KeyCode::Char('r') if control => app.toggle_active_state(State::Read)?,
        KeyCode::Char('a') if control => app.toggle_active_state(State::Archived)?,
        _ => return Ok(false),
    }

    Ok(true)
}

/// Respond to keyboard presses while the mailbox picker is open
fn handle_picker_key(app: &mut App, key: KeyEvent) -> Result<()> {
    let Focus::Picker(picker) = &mut app.focus else {
        return Ok(());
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
    Ok(())
}

/// Respond to keyboard presses while the message search input is open
fn handle_search_key(app: &mut App, key: KeyEvent) -> Result<()> {
    let Focus::Search(search) = &mut app.focus else {
        return Ok(());
    };
    match key.code {
        KeyCode::Esc => {
            app.message_search = search.previous.take();
            app.focus = Focus::Panes;
            app.reload_messages()?;
        }
        KeyCode::Enter => app.focus = Focus::Panes,
        _ => {
            if handle_input_key(&mut search.input, key) {
                let text = search.input.value();
                app.message_search = (!text.is_empty()).then(|| text.to_owned());
                app.reload_messages()?;
            }
        }
    }
    Ok(())
}

/// Respond to keyboard presses for the message preview
fn handle_preview_key(app: &mut App, event: &InputEvent) {
    let Focus::Preview { scroll } = &mut app.focus else {
        return;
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
        _ => {}
    }
}

/// Respond to keyboard presses for the active pane
fn handle_pane_key(app: &mut App, event: &InputEvent) -> Result<()> {
    match app.active_pane {
        Pane::Mailboxes => handle_mailbox_key(app, event),
        Pane::Messages => handle_message_key(app, event),
    }
}

/// Respond to keyboard presses for the mailbox pane
fn handle_mailbox_key(app: &mut App, event: &InputEvent) -> Result<()> {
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
            return Ok(());
        }
        KeyCode::Char('a') => {
            if let Some(active_mailbox) = old_active_mailbox {
                app.set_mailbox_message_state(active_mailbox, State::Archived)?;
            }
            return Ok(());
        }
        KeyCode::Char('r') => {
            if let Some(active_mailbox) = old_active_mailbox {
                app.set_mailbox_message_state(active_mailbox, State::Read)?;
            }
            return Ok(());
        }
        KeyCode::Char('u') => {
            if let Some(active_mailbox) = old_active_mailbox {
                app.set_mailbox_message_state(active_mailbox, State::Unread)?;
            }
            return Ok(());
        }
        _ => return Ok(()),
    }

    let active_mailbox = app.mailboxes.get_cursor_item().map(|item| &item.mailbox);
    if active_mailbox != old_active_mailbox.as_ref() {
        // Reload the mailboxes too, in case messages were added since the last load
        app.reload()?;
    }

    Ok(())
}

/// Respond to keyboard presses for the messages pane
fn handle_message_key(app: &mut App, event: &InputEvent) -> Result<()> {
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
        _ => {}
    }

    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{Database, NewMessage};

    fn click(column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn make_app() -> Result<App> {
        let db = Database::open_in_memory()?;
        db.add_messages(
            ["a", "a/b", "c"]
                .into_iter()
                .map(|mailbox| {
                    Ok(NewMessage {
                        mailbox: mailbox.try_into()?,
                        content: "content".to_owned(),
                        state: None,
                    })
                })
                .collect::<Result<_>>()?,
        )?;
        App::new(db, None, vec![State::Unread], None)
    }

    #[test]
    fn test_click_mailbox_opens_it() -> Result<()> {
        let mut app = make_app()?;
        let area = Rect::new(0, 0, 80, 24);
        // Row 0 is the border, so row 2 is the second mailbox
        handle_mouse(&mut app, click(2, 2), area)?;
        assert_eq!(app.mailboxes.get_cursor(), Some(1));
        assert_eq!(app.active_pane, Pane::Mailboxes);
        assert_eq!(app.messages.get_items().len(), 1);
        Ok(())
    }

    #[test]
    fn test_click_below_mailboxes_focuses_pane() -> Result<()> {
        let mut app = make_app()?;
        handle_mouse(&mut app, click(2, 10), Rect::new(0, 0, 80, 24))?;
        assert_eq!(app.mailboxes.get_cursor(), None);
        assert_eq!(app.active_pane, Pane::Mailboxes);
        Ok(())
    }

    #[test]
    fn test_click_message_moves_cursor() -> Result<()> {
        let mut app = make_app()?;
        app.activate_pane(Pane::Mailboxes);
        handle_mouse(&mut app, click(30, 3), Rect::new(0, 0, 80, 24))?;
        assert_eq!(app.messages.get_cursor(), Some(2));
        assert_eq!(app.active_pane, Pane::Messages);
        Ok(())
    }

    #[test]
    fn test_tab_toggles_pane() -> Result<()> {
        let mut app = make_app()?;
        handle_key(&mut app, KeyEvent::from(KeyCode::Tab))?;
        assert_eq!(app.active_pane, Pane::Mailboxes);
        handle_key(&mut app, KeyEvent::from(KeyCode::Tab))?;
        assert_eq!(app.active_pane, Pane::Messages);
        Ok(())
    }
}
