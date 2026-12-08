mod app;
mod input;
mod input_event;
mod mailbox_picker;
mod multiselect_list;
mod navigable_list;
mod render;
mod tree_list;

use self::app::App;
use self::input::{KeyOutcome, handle_key, handle_mouse};
use self::render::ui;
use crate::database::{Database, Mailbox, State};
use anyhow::Result;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Position, Rect},
};
use std::io;
use std::time::Duration;

pub fn run(
    db: Database,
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
    let app = App::new(db, initial_mailbox, initial_states, initial_search)?;
    let res = run_app(&mut terminal, app);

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
) -> Result<()> {
    loop {
        terminal.draw(|frame| ui(frame, &mut app))?;

        // Wait for the first event, then keep reading events until none are left
        loop {
            match event::read()? {
                Event::Key(key) => {
                    if matches!(handle_key(&mut app, key)?, KeyOutcome::Quit) {
                        return Ok(());
                    }
                }
                Event::Mouse(event) => {
                    let area = Rect::from((Position::ORIGIN, terminal.size()?));
                    handle_mouse(&mut app, event, area)?;
                }
                _ => {}
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}
