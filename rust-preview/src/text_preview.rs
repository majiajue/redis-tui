use std::{cell::RefCell, ops::Range};

use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    style::Stylize,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub struct TextPreview {
    text: String,
    wrapped: RefCell<Wrapped>,
    anchor: usize,
    query: String,
    matches: Vec<Range<usize>>,
    active: usize,
}

#[derive(Default)]
struct Wrapped {
    width: u16,
    rows: Vec<Range<usize>>,
}

impl Wrapped {
    fn update(&mut self, text: &str, width: u16) {
        if self.width == width {
            return;
        }
        self.width = width;
        self.rows.clear();
        if width == 0 {
            return;
        }
        let width = usize::from(width);
        let mut offset = 0;
        for line in text.split('\n') {
            let mut start = 0;
            let mut cells = 0;
            for (index, cluster) in line.grapheme_indices(true) {
                let size = cluster.width();
                if index > start && cells + size > width {
                    self.rows.push(offset + start..offset + index);
                    start = index;
                    cells = 0;
                }
                cells += size;
            }
            self.rows.push(offset + start..offset + line.len());
            offset += line.len() + 1;
        }
    }

    fn top(&self, anchor: usize, height: usize) -> usize {
        self.rows
            .partition_point(|range| range.start <= anchor)
            .saturating_sub(1)
            .min(self.rows.len().saturating_sub(height))
    }
}

impl TextPreview {
    pub fn new(text: String) -> Self {
        Self {
            text,
            wrapped: RefCell::default(),
            anchor: 0,
            query: String::new(),
            matches: Vec::new(),
            active: 0,
        }
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn find(&mut self, query: String) {
        self.matches.clear();
        self.active = 0;
        if !query.is_empty() {
            self.matches.extend(
                self.text
                    .match_indices(&query)
                    .map(|(index, matched)| index..index + matched.len()),
            );
            self.active = self.matches.partition_point(|hit| hit.end <= self.anchor)
                % self.matches.len().max(1);
            if let Some(hit) = self.matches.get(self.active) {
                self.anchor = hit.start;
            }
        }
        self.query = query;
    }

    pub fn status(&self) -> Option<String> {
        if self.query.is_empty() {
            None
        } else if self.matches.is_empty() {
            Some("未找到匹配".into())
        } else {
            Some(format!("匹配 {}/{}", self.active + 1, self.matches.len()))
        }
    }

    pub fn navigate(&mut self, key: KeyCode, area: Rect) -> bool {
        use KeyCode as K;
        if matches!(key, K::Char('n' | 'N')) {
            let count = self.matches.len();
            if count != 0 {
                let step = if key == K::Char('n') { 1 } else { count - 1 };
                self.active = (self.active + step) % count;
                self.anchor = self.matches[self.active].start;
            }
            return true;
        }
        if !matches!(
            key,
            K::Up | K::Down | K::PageUp | K::PageDown | K::Home | K::End
        ) {
            return false;
        }
        let height = usize::from(area.height);
        if area.width == 0 || height == 0 {
            return true;
        }
        let wrapped = self.wrapped.get_mut();
        wrapped.update(&self.text, area.width);
        let top = wrapped.top(self.anchor, height);
        let bottom = wrapped.rows.len().saturating_sub(height);
        let page = height.saturating_sub(1).max(1);
        let next = match key {
            K::Up => top.saturating_sub(1),
            K::Down => (top + 1).min(bottom),
            K::PageUp => top.saturating_sub(page),
            K::PageDown => (top + page).min(bottom),
            K::Home => 0,
            K::End => bottom,
            _ => unreachable!(),
        };
        self.anchor = wrapped.rows[next].start;
        true
    }

    pub fn visible(&self, area: Rect) -> Vec<Line<'_>> {
        let mut wrapped = self.wrapped.borrow_mut();
        wrapped.update(&self.text, area.width);
        let height = usize::from(area.height);
        let top = wrapped.top(self.anchor, height);
        wrapped
            .rows
            .iter()
            .skip(top)
            .take(height)
            .map(|row| {
                let text = &self.text[row.clone()];
                let Some(hit) = self
                    .matches
                    .get(self.active)
                    .filter(|hit| hit.start < row.end && hit.end > row.start)
                else {
                    return Line::raw(text);
                };
                // Highlight whole graphemes even when a literal match starts within one.
                let (mut start, mut end) = (0, text.len());
                for (offset, _) in text.grapheme_indices(true) {
                    if row.start + offset <= hit.start {
                        start = offset;
                    }
                    if row.start + offset >= hit.end {
                        end = offset;
                        break;
                    }
                }
                Line::from(vec![
                    Span::raw(&text[..start]),
                    text[start..end].black().on_yellow().bold(),
                    Span::raw(&text[end..]),
                ])
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(preview: &TextPreview, area: Rect) -> Vec<String> {
        preview
            .visible(area)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn scroll_reaches_end_and_reflows_without_splitting_clusters() {
        let mut preview = TextPreview::new("一二三四五\n\nCafe\u{301}\nFIN".into());
        let narrow = Rect::new(0, 0, 4, 2);
        assert_eq!(shown(&preview, narrow), ["一二", "三四"]);
        preview.navigate(KeyCode::PageDown, narrow);
        assert_eq!(shown(&preview, narrow), ["三四", "五"]);
        preview.navigate(KeyCode::End, narrow);
        preview.navigate(KeyCode::Down, narrow);
        assert_eq!(shown(&preview, narrow), ["Cafe\u{301}", "FIN"]);
        let wide = Rect::new(0, 0, 10, 3);
        assert_eq!(shown(&preview, wide), ["", "Cafe\u{301}", "FIN"]);
        preview.navigate(KeyCode::Home, wide);
        assert_eq!(shown(&preview, wide), ["一二三四五", "", "Cafe\u{301}"]);
    }

    #[test]
    fn finds_literal_text_across_wraps_and_cycles_matches() {
        let mut preview = TextPreview::new("first\nA[1]\nsecond\nB[1]–tail".into());
        let area = Rect::new(0, 0, 3, 2);
        preview.find("[1]".into());
        assert_eq!(preview.status().as_deref(), Some("匹配 1/2"));
        let first = preview.visible(area);
        assert_eq!(first[0].spans[1].content, "[1");
        assert_eq!(first[1].spans[1].content, "]");
        preview.navigate(KeyCode::Char('N'), area);
        assert_eq!(preview.status().as_deref(), Some("匹配 2/2"));
        assert_eq!(shown(&preview, area), ["B[1", "]–t"]);
        preview.navigate(KeyCode::Char('n'), area);
        assert_eq!(preview.status().as_deref(), Some("匹配 1/2"));
        preview.find("[2]".into());
        assert_eq!(preview.status().as_deref(), Some("未找到匹配"));
        preview.find(String::new());
        assert!(preview.status().is_none());
    }
}
