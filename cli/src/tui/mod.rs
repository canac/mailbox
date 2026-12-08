mod app;
mod input_event;
mod mailbox_picker;
mod monotonic_counter;
mod multiselect_list;
mod navigable_list;
mod tree_list;
mod worker;

use self::app::{App, Pane, SearchEdit};
use self::input_event::InputEvent;
use self::mailbox_picker::MailboxPicker;
use self::multiselect_list::SelectionMode;
use self::navigable_list::NavigableList;
use crate::truncate::{expand_tabs, single_line};
use anyhow::Result;
use chrono::Utc;
use chrono_humanize::HumanTime;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use database::{Backend, Database, Mailbox, Message, State};
use linkify::{LinkFinder, LinkKind};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Margin, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Wrap,
    },
};
use std::io;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tui_input::backend::crossterm::EventHandler;
use tui_input::{Input, InputRequest};

struct AppLayout {
    mailboxes: Rect,
    messages: Rect,
    status: Rect,
    loading: Rect,
}

pub fn run<B: Backend + Send + Sync + 'static>(
    db: Database<B>,
    initial_mailbox: Option<Mailbox>,
    initial_states: Vec<State>,
    initial_search: Option<String>,
) -> Result<()> {
    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    execute!(stdout, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Create app and run it
    let tick_rate = Duration::from_millis(16);
    let app = App::new(db, initial_mailbox, initial_states, initial_search)?;
    let res = run_app(&mut terminal, app, tick_rate);

    // Restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    execute!(terminal.backend_mut(), DisableMouseCapture)?;
    terminal.show_cursor()?;

    res
}

fn run_app<B: ratatui::backend::Backend<Error: Send + Sync + 'static>>(
    terminal: &mut Terminal<B>,
    mut app: App,
    tick_rate: Duration,
) -> Result<()> {
    let mut first_render = true;
    let mut last_size = None;
    loop {
        let mut updated = first_render;
        let mut click_position = None;
        let mut first_event = true;
        // Wait for the first event, then keep reading events until none are left
        while event::poll(if first_event {
            tick_rate
        } else {
            Duration::ZERO
        })? {
            first_event = false;
            match event::read()? {
                Event::Key(key) => match handle_key(&mut app, key)? {
                    KeyOutcome::Quit => return Ok(()),
                    KeyOutcome::Handled(handled) => updated = handled || updated,
                },
                Event::Mouse(event) => {
                    updated = handle_mouse(&mut app, event, &mut click_position)? || updated;
                }
                Event::Resize(x, y) => {
                    let current_size = Some((x, y));
                    updated = last_size != current_size || updated;
                    last_size = current_size;
                }
                _ => {}
            }
        }

        updated = app.handle_worker_responses()? || updated;
        if updated {
            terminal.draw(|frame| {
                let layout = layout(frame);
                let input_open = app.mailbox_picker.is_some() || app.search_input.is_some();
                if let Some(click_position) = click_position.filter(|_| !input_open) {
                    // Activate the clicked pane if any
                    if layout.mailboxes.contains(click_position) {
                        app.activate_pane(Pane::Mailboxes);
                    } else if layout.messages.contains(click_position) {
                        app.activate_pane(Pane::Messages);
                    }
                }

                ui(frame, &mut app, &layout);
            })?;
        }

        first_render = false;
    }
}

/// Respond to mouse clicks and scrolling
/// Return true if an event was processed
fn handle_mouse(
    app: &mut App,
    event: MouseEvent,
    click_position: &mut Option<Position>,
) -> Result<bool> {
    let input_open = app.mailbox_picker.is_some() || app.search_input.is_some();
    if event.kind == MouseEventKind::Down(MouseButton::Left) {
        // Changing panes under an open input could move the mailbox cursor behind it
        if input_open {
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
    let Some(key) = (match event.kind {
        MouseEventKind::ScrollDown => Some(KeyCode::Down),
        MouseEventKind::ScrollUp => Some(KeyCode::Up),
        _ => None,
    }) else {
        return Ok(false);
    };
    if app.preview_scroll.is_none()
        && let Some(picker) = app.mailbox_picker.as_mut()
    {
        let mailboxes = app.mailboxes.get_items();
        if key == KeyCode::Down {
            picker.next(mailboxes);
        } else {
            picker.previous(mailboxes);
        }
        return Ok(true);
    }
    let input_event = InputEvent::from_key(key);
    Ok(if app.preview_scroll.is_some() {
        handle_preview_key(app, &input_event)
    } else {
        handle_pane_key(app, &input_event)?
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

enum KeyOutcome {
    Quit,
    Handled(bool),
}

/// Route a key press to the open input, the preview, or the panes
fn handle_key(app: &mut App, key: KeyEvent) -> Result<KeyOutcome> {
    if app.preview_scroll.is_none() && !app.show_help {
        if app.mailbox_picker.is_some() {
            return Ok(KeyOutcome::Handled(handle_picker_key(app, key)?));
        }
        if app.search_input.is_some() {
            return Ok(KeyOutcome::Handled(handle_search_key(app, key)?));
        }
    }

    let input_event = InputEvent::from_event(key);
    if input_event.key == KeyCode::Char('q') {
        return Ok(KeyOutcome::Quit);
    }

    Ok(KeyOutcome::Handled(
        if app.preview_scroll.is_some() && !app.show_help {
            handle_preview_key(app, &input_event)
        } else if handle_global_key(app, &input_event)? {
            true
        } else {
            handle_pane_key(app, &input_event)?
        },
    ))
}

/// Respond to keyboard presses for all panes
/// Return true if an event was processed
fn handle_global_key(app: &mut App, event: &InputEvent) -> Result<bool> {
    let control = event.control;
    match event.key {
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Esc if app.show_help => app.show_help = false,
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
    let Some(picker) = app.mailbox_picker.as_mut() else {
        return Ok(false);
    };
    let mailboxes = app.mailboxes.get_items();
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => app.mailbox_picker = None,
        KeyCode::Enter => {
            if let Some(index) = picker.selected(mailboxes) {
                app.mailbox_picker = None;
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
    let Some(search) = app.search_input.as_mut() else {
        return Ok(false);
    };
    match key.code {
        KeyCode::Esc => {
            app.message_search = search.previous.take();
            app.search_input = None;
            app.update_messages()?;
        }
        KeyCode::Enter => app.search_input = None,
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
    let Some(scroll) = app.preview_scroll else {
        return false;
    };
    let step = if event.control { 10 } else { 1 };
    // render_preview clamps this to the message height
    app.preview_scroll = match event.key {
        KeyCode::Esc | KeyCode::Char('p') => None,
        KeyCode::Char('?') => {
            app.show_help = true;
            Some(scroll)
        }
        KeyCode::Down | KeyCode::Char('j') => Some(scroll.saturating_add(step)),
        KeyCode::Up | KeyCode::Char('k') => Some(scroll.saturating_sub(step)),
        KeyCode::Char('J') => Some(u16::MAX),
        KeyCode::Char('K') => Some(0),
        _ => return false,
    };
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
            app.show_help = false;
            let start = app
                .mailboxes
                .get_cursor_item()
                .map(|mailbox| mailbox.mailbox.clone());
            app.mailbox_picker = Some(MailboxPicker::new(start));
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
                app.preview_scroll = Some(0);
            }
        }
        KeyCode::Char('p') if app.messages.get_cursor_item().is_some() => {
            app.preview_scroll = Some(0);
        }
        KeyCode::Char('/') => {
            app.show_help = false;
            app.search_input = Some(SearchEdit {
                input: Input::new(app.message_search.clone().unwrap_or_default()),
                previous: app.message_search.clone(),
            });
        }
        _ => return Ok(false),
    }

    Ok(true)
}

/// Calculate the positions of each of the areas in the frame
fn layout(frame: &Frame) -> AppLayout {
    // Create the content and footer chunks
    let frame_size = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Fill(1), Constraint::Length(1)].as_ref())
        .split(frame_size);

    // Create the mailbox and message chunks
    let content_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(25), Constraint::Percentage(75)].as_ref())
        .split(chunks[0]);

    // Create the status and loading chunks
    let footer_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Fill(1), Constraint::Length(10)].as_ref())
        .split(chunks[1]);

    AppLayout {
        mailboxes: content_chunks[0],
        messages: content_chunks[1],
        status: footer_chunks[0],
        loading: footer_chunks[1],
    }
}

/// Render the frame into the pre-calulated layout
fn ui(frame: &mut Frame, app: &mut App, layout: &AppLayout) {
    render_mailboxes(frame, app, layout.mailboxes);
    render_messages(frame, app, layout.messages);
    render_status(frame, app, layout.status);
    render_loading(frame, app, layout.loading);
    if app.preview_scroll.is_some() {
        render_preview(frame, app);
    }
    if app.show_help {
        render_help(frame);
    }
}

/// Render the status section of the footer UI
fn render_status(frame: &mut Frame, app: &App, area: Rect) {
    const ACTIVE_STYLE: Style = Style::new().fg(Color::Black).bg(Color::Green);
    const INACTIVE_STYLE: Style = Style::new();
    const SELECTING_STYLE: Style = Style::new().fg(Color::LightBlue);
    let status = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            " unread ",
            if app.active_states.contains(&State::Unread) {
                ACTIVE_STYLE
            } else {
                INACTIVE_STYLE
            },
        ),
        Span::raw(" "),
        Span::styled(
            " read ",
            if app.active_states.contains(&State::Read) {
                ACTIVE_STYLE
            } else {
                INACTIVE_STYLE
            },
        ),
        Span::raw(" "),
        Span::styled(
            " archived ",
            if app.active_states.contains(&State::Archived) {
                ACTIVE_STYLE
            } else {
                INACTIVE_STYLE
            },
        ),
        Span::raw("   "),
        Span::styled(
            match app.messages.get_selection_mode() {
                SelectionMode::None => "",
                SelectionMode::Select => "selecting",
                SelectionMode::Deselect => "deselecting",
            },
            SELECTING_STYLE,
        ),
    ]);
    frame.render_widget(status, area);
}

/// Render the loading section of the footer UI
fn render_loading(frame: &mut Frame, app: &App, area: Rect) {
    const LOADING_STYLE: Style = Style::new().fg(Color::LightBlue);
    let loading = Line::from(vec![Span::styled(
        if app.pending_requests.load(Ordering::Relaxed) > 0 {
            "Loading..."
        } else {
            ""
        },
        LOADING_STYLE,
    )]);
    frame.render_widget(loading, area);
}

/// Render the mailboxes section of the UI
fn render_mailboxes(frame: &mut Frame, app: &mut App, area: Rect) {
    const MAILBOX_STYLE: Style = Style::new();
    const MAILBOX_BORDER_STYLE: Style = Style::new().fg(Color::LightBlue);
    const MESSAGE_BORDER_STYLE: Style = Style::new();
    const MAILBOX_HIGHLIGHT_STYLE: Style = Style::new()
        .bg(Color::LightBlue)
        .add_modifier(Modifier::BOLD);
    let border_style = match app.active_pane {
        Pane::Mailboxes => MAILBOX_BORDER_STYLE,
        Pane::Messages => MESSAGE_BORDER_STYLE,
    };
    if let Some(picker) = app.mailbox_picker.as_ref() {
        render_mailbox_picker(frame, picker, app.mailboxes.get_items(), area, border_style);
        return;
    }
    let mailboxes = app
        .mailboxes
        .get_items()
        .iter()
        .map(|mailbox| {
            ListItem::new(Span::styled(
                format!(
                    "{}{} ({})",
                    " ".repeat(mailbox.depth),
                    mailbox.mailbox.get_leaf_name(),
                    mailbox.message_count
                ),
                MAILBOX_STYLE,
            ))
        })
        .collect::<Vec<_>>();
    let mailboxes_list = List::new(mailboxes)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(format!(
                    "Mailboxes ({}{})",
                    app.mailboxes
                        .get_cursor()
                        .map_or_default(|index| format!("{}/", index + 1)),
                    app.mailboxes.get_items().len()
                )),
        )
        .highlight_style(MAILBOX_HIGHLIGHT_STYLE);
    let mailboxes_state = app.mailboxes.get_list_state();
    // Make the list scroll up as far as possible while still showing the selected item
    *mailboxes_state.offset_mut() = 0;
    frame.render_stateful_widget(mailboxes_list, area, mailboxes_state);
}

/// Render the mailbox picker in place of the mailbox list
fn render_mailbox_picker(
    frame: &mut Frame,
    picker: &MailboxPicker,
    mailboxes: &[app::Mailbox],
    area: Rect,
    border_style: Style,
) {
    const DIM_STYLE: Style = Style::new().fg(Color::DarkGray);
    const MATCH_STYLE: Style = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);
    const HIGHLIGHT_STYLE: Style = Style::new()
        .bg(Color::LightBlue)
        .add_modifier(Modifier::BOLD);
    const TITLE_PREFIX: &str = "Mailboxes /";
    let rows = picker.rows(mailboxes);
    let selected = picker.selected(mailboxes);
    let items = rows
        .iter()
        .map(|row| {
            let mailbox = &mailboxes[row.index];
            let leaf = mailbox.mailbox.get_leaf_name();
            let style = if row.pickable {
                Style::new()
            } else {
                DIM_STYLE
            };
            let mut spans = vec![Span::raw(" ".repeat(mailbox.depth))];
            match row.highlight.clone() {
                Some(range) => {
                    spans.push(Span::styled(&leaf[..range.start], style));
                    spans.push(Span::styled(&leaf[range.clone()], style.patch(MATCH_STYLE)));
                    spans.push(Span::styled(&leaf[range.end..], style));
                }
                None => spans.push(Span::styled(leaf, style)),
            }
            if row.pickable {
                spans.push(Span::styled(format!(" ({})", mailbox.message_count), style));
            }
            ListItem::new(Line::from(spans))
        })
        .collect::<Vec<_>>();
    let pickable = rows.iter().filter(|row| row.pickable);
    let match_count = pickable.clone().count();
    let position = selected
        .and_then(|index| pickable.clone().position(|row| row.index == index))
        .map_or_default(|position| format!("{}/", position + 1));
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(format!(
                    "{TITLE_PREFIX}{} ({position}{match_count})",
                    picker.query()
                )),
        )
        .highlight_style(HIGHLIGHT_STYLE);
    let mut state = ListState::default()
        .with_selected(selected.and_then(|index| rows.iter().position(|row| row.index == index)));
    frame.render_stateful_widget(list, area, &mut state);
    set_title_cursor(frame, area, TITLE_PREFIX, &picker.input);
}

/// Place the terminal cursor inside an input shown in a block title after the prefix
fn set_title_cursor(frame: &mut Frame, area: Rect, prefix: &str, input: &Input) {
    let offset = u16::try_from(prefix.len() + input.visual_cursor()).unwrap_or(u16::MAX);
    // Skip the top-left border corner, and stay left of the top-right one
    let x = area
        .x
        .saturating_add(1)
        .saturating_add(offset)
        .min(area.right().saturating_sub(2));
    frame.set_cursor_position(Position { x, y: area.y });
}

/// Render the messages section of the UI
fn render_messages(frame: &mut Frame, app: &mut App, area: Rect) {
    const HIGHLIGHT_COLOR: Color = Color::LightBlue;
    const BULLET_STYLE: Style = Style::new()
        .fg(HIGHLIGHT_COLOR)
        .add_modifier(Modifier::BOLD);
    const UNREAD_STYLE: Style = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
    const TIMESTAMP_STYLE: Style = Style::new().fg(Color::Yellow);
    const MESSAGE_BORDER_STYLE: Style = Style::new().fg(HIGHLIGHT_COLOR);
    const MAILBOX_BORDER_STYLE: Style = Style::new();
    const HIGHLIGHT_STYLE: Style = Style::new()
        .bg(HIGHLIGHT_COLOR)
        .add_modifier(Modifier::BOLD);
    const NO_MATCH_STYLE: Style = Style::new().fg(Color::DarkGray);
    const SEARCH_PREFIX: &str = "Messages /";
    let messages = app
        .messages
        .iter_items_with_selected()
        .map(|(message, selected)| {
            let active_marker = if selected {
                Span::styled("• ", BULLET_STYLE)
            } else {
                Span::raw("  ")
            };
            let state_marker = match message.state {
                State::Unread => Span::styled("* ", UNREAD_STYLE),
                State::Read => Span::raw("  "),
                State::Archived => Span::raw("- "),
            };
            let timestamp = HumanTime::from(
                message
                    .timestamp
                    .signed_duration_since(Utc::now().naive_utc()),
            )
            .to_string();
            ListItem::new(Line::from(vec![
                active_marker,
                state_marker,
                Span::raw(single_line(&message.content)),
                Span::styled(format!(" @ {timestamp}"), TIMESTAMP_STYLE),
            ]))
        })
        .collect::<Vec<_>>();
    let border_style = match app.active_pane {
        Pane::Messages => MESSAGE_BORDER_STYLE,
        Pane::Mailboxes => MAILBOX_BORDER_STYLE,
    };
    let count = format!(
        "({}{})",
        app.messages
            .get_cursor()
            .map_or_default(|index| format!("{}/", index + 1)),
        app.messages.get_items().len()
    );
    let query = app
        .search_input
        .as_ref()
        .map(|search| search.input.value())
        .or(app.message_search.as_deref());
    let title = query.map_or_else(
        || format!("Messages {count}"),
        |query| format!("{SEARCH_PREFIX}{query} {count}"),
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    let messages_list = List::new(messages)
        .block(block)
        .highlight_style(HIGHLIGHT_STYLE);
    let messages_state = app.messages.get_list_state();
    // Make the list scroll up as far as possible while still showing the selected item
    *messages_state.offset_mut() = 0;
    frame.render_stateful_widget(messages_list, area, messages_state);

    if let Some(search) = app.message_search.as_ref()
        && app.messages.get_items().is_empty()
    {
        frame.render_widget(
            Line::styled(format!("No messages match \"{search}\""), NO_MATCH_STYLE),
            inner,
        );
    }
    if let Some(search) = app.search_input.as_ref() {
        set_title_cursor(frame, area, SEARCH_PREFIX, &search.input);
    }
}

fn close_hint() -> Line<'static> {
    Line::styled(" Press Esc to close ", Style::new().fg(Color::DarkGray)).right_aligned()
}

/// Render the full content of the message under the cursor in a scrollable popup
fn render_preview(frame: &mut Frame, app: &mut App) {
    const BORDER_STYLE: Style = Style::new().fg(Color::LightGreen);
    const TIMESTAMP_STYLE: Style = Style::new().fg(Color::Yellow);
    let Some(message) = app.messages.get_cursor_item() else {
        app.preview_scroll = None;
        return;
    };

    let area = frame.area();
    let width = (area.width - area.width / 5).max(area.width.min(40));
    let height = (area.height - area.height / 5).max(area.height.min(10));
    let popup = Rect {
        x: (area.width - width) / 2,
        y: (area.height - height) / 2,
        width,
        height,
    };

    let timestamp = HumanTime::from(
        message
            .timestamp
            .signed_duration_since(Utc::now().naive_utc()),
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(BORDER_STYLE)
        .title(format!(" {} ", message.mailbox))
        .title(Line::styled(format!(" {timestamp} "), TIMESTAMP_STYLE).right_aligned());
    let inner = block.inner(popup).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });

    let paragraph = Paragraph::new(expand_tabs(&message.content)).wrap(Wrap { trim: false });
    let line_count = u16::try_from(paragraph.line_count(inner.width)).unwrap_or(u16::MAX);
    let max_scroll = line_count.saturating_sub(inner.height);
    let scroll = app.preview_scroll.unwrap_or_default().min(max_scroll);
    app.preview_scroll = Some(scroll);

    let scrollable = max_scroll > 0 && inner.height > 0;
    let block = block.title_bottom(close_hint());

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    frame.render_widget(paragraph.scroll((scroll, 0)), inner);
    if scrollable {
        let mut state = ScrollbarState::new(usize::from(max_scroll) + 1)
            .position(usize::from(scroll))
            .viewport_content_length(usize::from(inner.height));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(BORDER_STYLE)
            .thumb_style(BORDER_STYLE);
        let track = popup.inner(Margin {
            horizontal: 0,
            vertical: 1,
        });
        frame.render_stateful_widget(scrollbar, track, &mut state);
    }
}

/// Build a help column
fn help_section(title: &str, shortcuts: &[(&str, &str)]) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(Span::styled(
        title.to_owned(),
        Style::new().add_modifier(Modifier::BOLD),
    ))];
    for (key, description) in shortcuts {
        lines.push(Line::from(format!("{key:<10}{description}")));
    }
    lines
}

/// Render the keyboard shortcuts help popup
#[allow(clippy::too_many_lines)]
fn render_help(frame: &mut Frame) {
    let mut global_text = help_section(
        "Global",
        &[
            ("?", "Show this help"),
            ("q", "Quit"),
            ("1", "Mailboxes pane"),
            ("2", "Messages pane"),
            ("Left/Right", "Toggle pane"),
            ("R", "Refresh"),
            ("Ctrl+u", "Toggle unread"),
            ("Ctrl+r", "Toggle read"),
            ("Ctrl+a", "Toggle archived"),
        ],
    );
    global_text.push(Line::default());
    global_text.extend(help_section(
        "Preview",
        &[
            ("j/Down", "Scroll down"),
            ("k/Up", "Scroll up"),
            ("Ctrl+j", "Down by 10"),
            ("Ctrl+k", "Up by 10"),
            ("J", "Bottom"),
            ("K", "Top"),
            ("p/Esc", "Close"),
        ],
    ));

    let mailbox_text = help_section(
        "Mailboxes",
        &[
            ("j/Down", "Move down"),
            ("k/Up", "Move up"),
            ("Ctrl+j", "Next sibling"),
            ("Ctrl+k", "Prev sibling"),
            ("K", "Parent"),
            ("/", "Pick mailbox"),
            ("u", "Mark unread"),
            ("r", "Mark read"),
            ("a", "Mark archived"),
            ("Esc", "Remove cursor"),
        ],
    );

    let message_text = help_section(
        "Messages",
        &[
            ("j/Down", "Move down"),
            ("k/Up", "Move up"),
            ("Ctrl+j", "Down by 10"),
            ("Ctrl+k", "Up by 10"),
            ("J", "Last"),
            ("K", "First"),
            ("Space", "Toggle select"),
            ("Ctrl+s", "Select mode"),
            ("Ctrl+d", "Deselect mode"),
            ("g", "Select all"),
            ("G", "Deselect all"),
            ("u", "Mark unread"),
            ("r", "Mark read"),
            ("a", "Mark archived"),
            ("Ctrl+x", "Delete"),
            ("Enter", "Open URL/preview"),
            ("p", "Preview"),
            ("/", "Search content"),
            ("Esc", "Remove cursor"),
        ],
    );

    let col_width = 26u16;
    let col_height = u16::try_from(
        global_text
            .len()
            .max(mailbox_text.len())
            .max(message_text.len()),
    )
    .unwrap_or(u16::MAX);
    let width = col_width * 3 + 4; // 3 columns + separators + border
    let height = col_height + 2; // +2 border
    let area = frame.area();
    let popup = Rect {
        x: area.width.saturating_sub(width) / 2,
        y: area.height.saturating_sub(height) / 2,
        width: width.min(area.width),
        height: height.min(area.height),
    };

    frame.render_widget(Clear, popup);
    let outer_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(Color::LightGreen))
        .title("Keyboard Shortcuts")
        .title_bottom(close_hint());
    let inner = outer_block.inner(popup);
    frame.render_widget(outer_block, popup);

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(col_width),
            Constraint::Length(1),
            Constraint::Length(col_width),
            Constraint::Length(1),
            Constraint::Length(col_width),
        ])
        .split(inner);

    let col_margin = Margin {
        horizontal: 1,
        ..Default::default()
    };
    let separator = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::new().fg(Color::DarkGray));
    frame.render_widget(Paragraph::new(global_text), columns[0].inner(col_margin));
    frame.render_widget(separator.clone(), columns[1]);
    frame.render_widget(Paragraph::new(mailbox_text), columns[2].inner(col_margin));
    frame.render_widget(separator, columns[3]);
    frame.render_widget(Paragraph::new(message_text), columns[4].inner(col_margin));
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
