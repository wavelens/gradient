/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::tui::View;
use crate::tui::watch::ansi_to_line;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;
use tokio::sync::mpsc::UnboundedReceiver;

pub struct LogView {
    lines: Vec<Line<'static>>,
    offset: usize,
    viewport: usize,
    follow: bool,
    rx: Option<UnboundedReceiver<String>>,
    searching: bool,
    query: String,
    match_line: Option<usize>,
}

impl Default for LogView {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            offset: 0,
            viewport: 1,
            follow: true,
            rx: None,
            searching: false,
            query: String::new(),
            match_line: None,
        }
    }
}

impl LogView {
    pub fn streaming(rx: UnboundedReceiver<String>) -> Self {
        Self {
            rx: Some(rx),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn set_viewport(&mut self, n: usize) {
        self.viewport = n.max(1);
        self.clamp();
    }

    pub fn push_line(&mut self, line: String) {
        self.lines.push(ansi_to_line(&line));
        if self.follow {
            self.scroll_to_bottom();
        }
    }

    fn scroll_to_bottom(&mut self) {
        self.offset = self.lines.len().saturating_sub(self.viewport);
    }

    fn clamp(&mut self) {
        let max = self.lines.len().saturating_sub(self.viewport);
        if self.offset > max {
            self.offset = max;
        }
    }

    #[cfg(test)]
    pub fn offset(&self) -> usize {
        self.offset
    }
    #[cfg(test)]
    pub fn follow(&self) -> bool {
        self.follow
    }

    pub fn scroll_down(&mut self) {
        let max = self.lines.len().saturating_sub(self.viewport);
        if self.offset < max {
            self.offset += 1;
        }
        if self.offset >= max {
            self.follow = true;
        }
    }

    pub fn scroll_up(&mut self) {
        self.offset = self.offset.saturating_sub(1);
        self.follow = false;
    }

    pub fn scroll_to_next_match(&mut self) {
        if self.query.is_empty() {
            return;
        }
        let count = self.lines.len();
        let start = self.match_line.map_or(0, |line| line + 1);
        let found = (start..start + count)
            .map(|line| line % count)
            .find(|line| self.lines[*line].to_string().contains(&self.query));
        if let Some(line) = found {
            self.match_line = Some(line);
            self.offset = line;
            self.follow = false;
        }
    }
}

impl View for LogView {
    fn render(&mut self, frame: &mut ratatui::Frame) {
        use ratatui::text::Text;
        use ratatui::widgets::{Block, Borders, Paragraph};
        let area = frame.area();
        self.viewport = (area.height.saturating_sub(2)).max(1) as usize;
        self.clamp();
        if self.follow {
            self.scroll_to_bottom();
        }
        let end = (self.offset + self.viewport).min(self.lines.len());
        let slice = self.lines.get(self.offset..end).unwrap_or(&[]);
        let search_indicator = if self.searching {
            format!(" /{}", self.query)
        } else {
            String::new()
        };
        let title = format!(
            "Log ({} lines){}{}  [f follow, / search, n next, Esc quit]",
            self.lines.len(),
            if self.follow { " FOLLOW" } else { "" },
            search_indicator,
        );
        let p = Paragraph::new(Text::from(slice.to_vec()))
            .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(p, area);
    }

    fn on_key(&mut self, key: KeyEvent) -> bool {
        if self.searching {
            match key.code {
                KeyCode::Enter => {
                    self.scroll_to_next_match();
                    self.searching = false;
                }
                KeyCode::Esc => {
                    self.searching = false;
                    self.query.clear();
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c) => self.query.push(c),
                _ => {}
            }
            return false;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Down => self.scroll_down(),
            KeyCode::Up => self.scroll_up(),
            KeyCode::Char('f') => self.follow = !self.follow,
            KeyCode::Char('n') => self.scroll_to_next_match(),
            KeyCode::Char('/') => {
                self.searching = true;
                self.query.clear();
                self.match_line = None;
            }
            _ => {}
        }
        false
    }

    fn on_tick(&mut self) {
        let mut drained = Vec::new();
        if let Some(rx) = self.rx.as_mut() {
            while let Ok(line) = rx.try_recv() {
                drained.push(line);
            }
        }
        for line in drained {
            self.push_line(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lv(n: usize) -> LogView {
        let mut v = LogView::new();
        v.set_viewport(5);
        for i in 0..n {
            v.push_line(format!("line {i}"));
        }
        v
    }

    #[test]
    fn follow_keeps_bottom() {
        let v = lv(20);
        assert_eq!(v.offset(), 15);
    }

    #[test]
    fn scroll_up_disables_follow() {
        let mut v = lv(20);
        v.scroll_up();
        assert!(!v.follow());
        assert_eq!(v.offset(), 14);
    }

    #[test]
    fn search_repeats_wrap_and_empty_keeps_position() {
        let mut v = lv(20);
        v.scroll_to_next_match();
        assert_eq!((v.offset(), v.follow()), (15, true));

        v.query = "line 1".to_owned();
        let offsets: Vec<usize> = (0..12)
            .map(|_| {
                v.scroll_to_next_match();
                v.offset()
            })
            .collect();
        assert_eq!(offsets, [1, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 1]);
    }

    #[test]
    fn draws_styles_and_searches_color_split_text() {
        use ratatui::style::Color;
        let mut v = lv(1);
        v.push_line("\u{1b}[31mer\u{1b}[0mror".to_owned());
        v.query = "error".to_owned();
        v.scroll_to_next_match();
        assert_eq!(v.match_line, Some(1));

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 4)).expect("terminal");
        terminal.draw(|frame| v.render(frame)).expect("a frame");
        let buffer = terminal.backend().buffer();
        let row: String = (1..19).map(|x| buffer[(x, 2)].symbol()).collect();
        assert_eq!(row.trim_end(), "error");
        assert_eq!(buffer[(1, 2)].fg, Color::Red);
        assert_eq!(buffer[(3, 2)].fg, Color::Reset);
    }

    #[test]
    fn typing_search_then_enter_jumps() {
        use ratatui::crossterm::event::KeyModifiers;
        let mut v = lv(20);
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        v.on_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for c in "line 7".chars() {
            v.on_key(key(c));
        }
        v.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(v.offset(), 7);
    }
}
