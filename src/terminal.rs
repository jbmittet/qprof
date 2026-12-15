//! Terminal lifecycle (raw mode, alternate screen, mouse-wheel escape
//! sequences, panic cleanup) and the TUI event/render loop.

use crate::app::App;
use crate::ui;
use anyhow::Result;
use crossterm::event::{self, Event};
use std::time::{Duration, Instant};

/// RAII guard that initializes ratatui, enables wheel-only mouse reporting,
/// and restores both on drop (and on panic).
struct TerminalSession {
    terminal: ratatui::DefaultTerminal,
}

impl TerminalSession {
    fn enter() -> Self {
        let terminal = ratatui::init();
        // Enable wheel events. The ratatui panic hook restores the screen; wrap
        // it so a panic also turns mouse reporting off before exiting.
        let _ = enable_mouse_wheel();
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_mouse_wheel();
            previous_hook(info);
        }));
        Self { terminal }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_mouse_wheel();
        ratatui::restore();
    }
}

/// Run the interactive TUI until the user quits or an I/O error occurs.
pub fn run(app: &mut App) -> Result<()> {
    let mut session = TerminalSession::enter();
    run_loop(&mut session.terminal, app)
}

/// Only wheel/button events are needed. crossterm's `EnableMouseCapture` also
/// enables `?1002h`/`?1003h` (drag and all motion), which floods the event
/// loop on trackpads and made scrolling burn CPU. On Unix we request normal
/// button tracking + SGR coordinates explicitly.
#[cfg(not(windows))]
fn enable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(
        std::io::stdout(),
        crossterm::style::Print("\x1b[?1000h\x1b[?1006h")
    )
}

#[cfg(not(windows))]
fn disable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(
        std::io::stdout(),
        crossterm::style::Print("\x1b[?1006l\x1b[?1000l")
    )
}

#[cfg(windows)]
fn enable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)
}

#[cfg(windows)]
fn disable_mouse_wheel() -> std::io::Result<()> {
    crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture)
}

fn run_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<()> {
    const FRAME: Duration = Duration::from_millis(16);
    const DB_POLL: Duration = Duration::from_millis(30);
    let mut view = ui::ViewState::default();
    let mut needs_draw = true;
    let mut last_draw = Instant::now() - FRAME;
    loop {
        if needs_draw && last_draw.elapsed() >= FRAME {
            let mut clamped = ui::Clamped::default();
            terminal.draw(|frame| clamped = ui::draw(frame, app, &mut view))?;
            app.apply_clamped(clamped);
            needs_draw = false;
            last_draw = Instant::now();
        }

        // If a redraw is pending but throttled, wake in time to draw it. While
        // database work is in flight, wake often enough to show results promptly.
        let timeout = if needs_draw {
            FRAME
                .saturating_sub(last_draw.elapsed())
                .max(Duration::from_millis(1))
        } else if app.has_pending() {
            DB_POLL
        } else {
            Duration::from_millis(250)
        };
        if event::poll(timeout)? {
            // Drain a burst of input (a trackpad can emit many wheel events per
            // frame) and redraw once at the end. The cap prevents starvation if
            // the terminal never stops producing events.
            let mut processed = 0usize;
            loop {
                match event::read()? {
                    Event::Key(key) => {
                        app.handle_key(key);
                        needs_draw = true;
                    }
                    Event::Mouse(mouse) => {
                        needs_draw |= app.handle_mouse(mouse);
                    }
                    Event::Resize(_, _) => needs_draw = true,
                    _ => {}
                }
                processed += 1;
                if processed >= 128 || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }

        needs_draw |= app.poll_db();
        if app.tick() {
            needs_draw = true;
        }
        if app.quit {
            break;
        }
    }
    Ok(())
}
