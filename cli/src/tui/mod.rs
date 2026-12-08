mod app;
mod input;
mod input_event;
mod mailbox_picker;
mod monotonic_counter;
mod multiselect_list;
mod navigable_list;
mod render;
mod tree_list;
mod worker;

use self::app::{App, Pane};
use self::input::{KeyOutcome, handle_key, handle_mouse};
use self::render::{layout, ui};
use anyhow::Result;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use database::{Backend, Database, Mailbox, State};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::io;
use std::time::Duration;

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
                if let Some(click_position) = click_position.filter(|_| !app.focus.is_input()) {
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
