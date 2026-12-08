use super::app::{self, App, Focus, Pane};
use super::mailbox_picker::MailboxPicker;
use super::multiselect_list::SelectionMode;
use super::navigable_list::NavigableList;
use crate::truncate::{expand_tabs, single_line};
use chrono::Utc;
use chrono_humanize::HumanTime;
use database::State;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Margin, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Wrap,
    },
};
use std::sync::atomic::Ordering;
use tui_input::Input;

pub struct AppLayout {
    pub mailboxes: Rect,
    pub messages: Rect,
    status: Rect,
    loading: Rect,
}

/// Calculate the positions of each of the areas in the frame
pub fn layout(frame: &Frame) -> AppLayout {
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
pub fn ui(frame: &mut Frame, app: &mut App, layout: &AppLayout) {
    render_mailboxes(frame, app, layout.mailboxes);
    render_messages(frame, app, layout.messages);
    render_status(frame, app, layout.status);
    render_loading(frame, app, layout.loading);
    match app.focus {
        Focus::Preview { .. } => render_preview(frame, app),
        Focus::Help => render_help(frame),
        Focus::Panes | Focus::Picker(_) | Focus::Search(_) => {}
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
    if let Focus::Picker(picker) = &app.focus {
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
    let search_input = match &app.focus {
        Focus::Search(search) => Some(&search.input),
        _ => None,
    };
    let query = search_input
        .map(Input::value)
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
    if let Some(input) = search_input {
        set_title_cursor(frame, area, SEARCH_PREFIX, input);
    }
}

fn close_hint() -> Line<'static> {
    Line::styled(" Press Esc to close ", Style::new().fg(Color::DarkGray)).right_aligned()
}

/// Clear a centered area of the given size and return it
fn popup_area(frame: &mut Frame, width: u16, height: u16) -> Rect {
    let area = frame
        .area()
        .centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, area);
    area
}

/// Render the full content of the message under the cursor in a scrollable popup
fn render_preview(frame: &mut Frame, app: &mut App) {
    const BORDER_STYLE: Style = Style::new().fg(Color::LightGreen);
    const TIMESTAMP_STYLE: Style = Style::new().fg(Color::Yellow);
    let Focus::Preview { scroll } = &mut app.focus else {
        return;
    };
    let Some(message) = app.messages.get_cursor_item() else {
        app.focus = Focus::Panes;
        return;
    };

    let area = frame.area();
    let popup = popup_area(
        frame,
        (area.width - area.width / 5).max(area.width.min(40)),
        (area.height - area.height / 5).max(area.height.min(10)),
    );
    let timestamp = HumanTime::from(
        message
            .timestamp
            .signed_duration_since(Utc::now().naive_utc()),
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(BORDER_STYLE)
        .title(format!(" {} ", message.mailbox))
        .title(Line::styled(format!(" {timestamp} "), TIMESTAMP_STYLE).right_aligned())
        .title_bottom(close_hint());
    let inner = block.inner(popup).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });

    let paragraph = Paragraph::new(expand_tabs(&message.content)).wrap(Wrap { trim: false });
    let line_count = u16::try_from(paragraph.line_count(inner.width)).unwrap_or(u16::MAX);
    let max_scroll = line_count.saturating_sub(inner.height);
    *scroll = (*scroll).min(max_scroll);

    frame.render_widget(block, popup);
    frame.render_widget(paragraph.scroll((*scroll, 0)), inner);
    if max_scroll > 0 && inner.height > 0 {
        let mut state = ScrollbarState::new(usize::from(max_scroll) + 1)
            .position(usize::from(*scroll))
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
    // 3 columns + 2 separators + 2 borders
    let popup = popup_area(frame, col_width * 3 + 4, col_height + 2);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(Color::LightGreen))
        .title("Keyboard Shortcuts")
        .title_bottom(close_hint());
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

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
