//! Terminal user interface.

use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode},
    widgets::{Block, Paragraph},
};

/// Launch the TUI and block until the user quits.
pub fn run() -> std::io::Result<()> {
    ratatui::run(app)
}

fn app(terminal: &mut DefaultTerminal) -> std::io::Result<()> {
    loop {
        terminal.draw(render)?;
        if let Event::Key(key) = event::read()?
            && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
        {
            return Ok(());
        }
    }
}

fn render(frame: &mut Frame) {
    let block = Block::bordered().title(" gg — gitlab groups ");
    let text = Paragraph::new("Hello from ratatui! Press 'q' to quit.").block(block);
    frame.render_widget(text, frame.area());
}
