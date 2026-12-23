//! A list to choose from. It takes the place of the editor.

use super::line::{Color, Line, Look, Style};
use super::sanitize::SafeText;

/// Something to choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    /// Says more about it, may be empty.
    pub detail: String,
}

#[derive(Debug)]
pub struct Picker {
    title: String,
    items: Vec<Item>,
    /// Only items with this text are shown.
    filter: String,
    /// The indexes of those items.
    shown: Vec<usize>,
    /// The chosen one, an index of shown.
    chosen: usize,
    /// The first row, an index of shown.
    top: usize,
    /// Rows for items when it was drawn.
    room: usize,
}

impl Picker {
    /// Start with the item chosen, the first one if there is no such item.
    pub fn new(title: &str, items: Vec<Item>, chosen: usize) -> Self {
        let mut picker = Self {
            title: title.into(),
            items,
            filter: String::new(),
            shown: Vec::new(),
            chosen: 0,
            top: 0,
            room: 1,
        };
        picker.find();
        if chosen < picker.shown.len() {
            picker.chosen = chosen;
        }
        picker
    }

    /// Show what fits the filter.
    fn find(&mut self) {
        let words = self.filter.to_lowercase();
        let fits = |item: &Item| {
            let text = format!("{} {}", item.name, item.detail).to_lowercase();
            words.split_whitespace().all(|word| text.contains(word))
        };
        let all = self.items.iter().enumerate();
        self.shown = all.filter(|(_, i)| fits(i)).map(|(at, _)| at).collect();
        self.chosen = 0;
        self.top = 0;
    }

    pub fn typed(&mut self, c: char) {
        self.filter.push(c);
        self.find();
    }

    pub fn delete(&mut self) {
        if self.filter.pop().is_some() {
            self.find();
        }
    }

    /// Choose another one, down if positive.
    pub fn move_by(&mut self, rows: isize) {
        let last = self.shown.len().saturating_sub(1);
        self.chosen = self.chosen.saturating_add_signed(rows).min(last);
    }

    /// As many rows as are shown.
    pub fn page(&self) -> isize {
        isize::try_from(self.room).unwrap_or(1)
    }

    /// The index of the chosen item.
    pub fn choice(&self) -> Option<usize> {
        self.shown.get(self.chosen).copied()
    }

    /// The index of the item in a row of the drawing.
    pub fn item_at(&self, row: usize) -> Option<usize> {
        let row = row.checked_sub(1).filter(|row| *row < self.room)?;
        self.shown.get(self.top + row).copied()
    }

    /// The rows, at most this many.
    pub fn draw(&mut self, (width, height): (usize, usize), look: Look) -> Vec<String> {
        // The place for the items stays when the filter hides some.
        self.room = self.items.len().clamp(1, height.saturating_sub(1).max(1));
        if self.chosen < self.top {
            self.top = self.chosen;
        }
        self.top = self.top.max((self.chosen + 1).saturating_sub(self.room));

        let mut line = Line::new(width, look);
        let title = Style {
            bold: true,
            ..Style::color(Color::Yellow)
        };
        line.text(SafeText::one_line(&self.title).as_str(), title);
        if self.shown.len() > self.room {
            let count = format!(" ({} of {})", self.chosen + 1, self.shown.len());
            line.text(&count, Style::DIM);
        }
        let filter = if self.filter.is_empty() {
            "  type to search".to_string()
        } else {
            format!("  search: {}", self.filter)
        };
        line.text(&filter, Style::DIM);
        let mut rows = vec![line.finish()];

        for row in 0..self.room {
            let mut line = Line::new(width, look);
            let at = self.top + row;
            if let Some(item) = self.shown.get(at).and_then(|i| self.items.get(*i)) {
                let is_chosen = at == self.chosen;
                let (mark, style) = if is_chosen {
                    ("> ", Style::BOLD)
                } else {
                    ("  ", Style::PLAIN)
                };
                line.text(mark, style);
                line.text(SafeText::one_line(&item.name).as_str(), style);
                if !item.detail.is_empty() {
                    let detail = SafeText::one_line(&item.detail);
                    line.text(&format!("  {detail}"), Style::DIM);
                }
            } else if row == 0 {
                line.text("  nothing here", Style::DIM);
            }
            rows.push(line.finish());
        }
        rows.truncate(height.max(1));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOK: Look = Look {
        color: false,
        unicode: true,
    };

    fn picker(count: usize, chosen: usize) -> Picker {
        let item = |n| Item {
            name: format!("item {n}"),
            detail: if n % 2 == 0 { "Even" } else { "odd" }.into(),
        };
        Picker::new("Pick", (0..count).map(item).collect(), chosen)
    }

    #[test]
    fn moving_and_scrolling() {
        let mut picker = picker(20, 7);
        let rows = picker.draw((60, 6), LOOK);
        assert_eq!(rows.len(), 6);
        assert!(rows[0].contains("(8 of 20)"), "{rows:?}");
        assert!(rows[5].contains("item 7"), "{rows:?}");
        // Rows of the drawing and items belong together.
        assert_eq!((picker.item_at(0), picker.item_at(5)), (None, Some(7)));
        assert_eq!(picker.item_at(6), None);
        picker.move_by(-100);
        assert!(picker.draw((60, 6), LOOK)[1].contains("item 0"));
        picker.move_by(100);
        assert_eq!(picker.choice(), Some(19));
        assert!(picker.draw((60, 6), LOOK)[5].contains("item 19"));
    }

    #[test]
    fn searching() {
        let mut picker = picker(20, 3);
        "even 1".chars().for_each(|c| picker.typed(c));
        assert_eq!(picker.choice(), Some(10));
        picker.typed('x');
        assert_eq!(picker.choice(), None);
        assert!(picker.draw((60, 6), LOOK)[1].contains("nothing here"));
        picker.delete();
        assert_eq!(picker.choice(), Some(10));
    }

    #[test]
    fn empty_and_tiny() {
        let mut picker = picker(0, 0);
        assert_eq!(picker.choice(), None);
        picker.move_by(1);
        for size in [(20, 1), (1, 1), (60, 3)] {
            assert!(picker.draw(size, LOOK).len() <= size.1);
        }
    }
}
