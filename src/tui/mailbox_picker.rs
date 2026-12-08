use super::app::Mailbox;
use std::ops::Range;
use tui_input::Input;

#[derive(Default)]
pub struct MailboxPicker {
    pub input: Input,
    /// Stored by name so it survives mailbox list refreshes
    cursor: Option<crate::database::Mailbox>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct PickerRow {
    /// Index into the mailbox list
    pub index: usize,
    /// False for dimmed parents shown only as context
    pub pickable: bool,
    /// Byte range within the leaf name
    pub highlight: Option<Range<usize>>,
}

impl MailboxPicker {
    pub fn new(cursor: Option<crate::database::Mailbox>) -> Self {
        Self {
            input: Input::default(),
            cursor,
        }
    }

    pub fn query(&self) -> &str {
        self.input.value()
    }

    pub fn rows(&self, mailboxes: &[Mailbox]) -> Vec<PickerRow> {
        let query = self.query().to_ascii_lowercase();
        let matches = mailboxes
            .iter()
            .map(|mailbox| find_match(mailbox.mailbox.as_ref(), &query))
            .collect::<Vec<_>>();
        let mut rows = Vec::new();
        for (index, mailbox) in mailboxes.iter().enumerate() {
            let pickable = matches[index].is_some();
            let matching_descendants = mailboxes
                .iter()
                .enumerate()
                .filter(|(other, descendant)| {
                    matches[*other].is_some() && mailbox.mailbox.is_ancestor_of(&descendant.mailbox)
                })
                .map(|(other, _)| other)
                .collect::<Vec<_>>();
            if !pickable && matching_descendants.is_empty() {
                continue;
            }
            let path = mailbox.mailbox.as_ref();
            let leaf_start = path.len() - mailbox.mailbox.get_leaf_name().len();
            let highlight = std::iter::once(index)
                .chain(matching_descendants)
                .filter_map(|source| matches[source].clone())
                .map(|range| range.start.max(leaf_start)..range.end.min(path.len()))
                .filter(|range| range.start < range.end)
                .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
                .map(|range| range.start - leaf_start..range.end - leaf_start);
            rows.push(PickerRow {
                index,
                pickable,
                highlight,
            });
        }
        rows
    }

    pub fn selected(&self, mailboxes: &[Mailbox]) -> Option<usize> {
        let rows = self.rows(mailboxes);
        let cursor = self.cursor.as_ref().and_then(|cursor| {
            rows.iter()
                .find(|row| row.pickable && &mailboxes[row.index].mailbox == cursor)
        });
        cursor
            .or_else(|| rows.iter().find(|row| row.pickable))
            .map(|row| row.index)
    }

    pub fn next(&mut self, mailboxes: &[Mailbox]) {
        self.step(mailboxes, true);
    }

    pub fn previous(&mut self, mailboxes: &[Mailbox]) {
        self.step(mailboxes, false);
    }

    pub fn on_query_changed(&mut self, mailboxes: &[Mailbox]) {
        self.cursor = self
            .rows(mailboxes)
            .iter()
            .find(|row| row.pickable)
            .map(|row| mailboxes[row.index].mailbox.clone());
    }

    fn step(&mut self, mailboxes: &[Mailbox], forward: bool) {
        let Some(current) = self.selected(mailboxes) else {
            return;
        };
        let mut pickable = self
            .rows(mailboxes)
            .into_iter()
            .filter(|row| row.pickable)
            .map(|row| row.index);
        let target = if forward {
            pickable.find(|&index| index > current)
        } else {
            pickable.take_while(|&index| index < current).last()
        };
        if let Some(index) = target {
            self.cursor = Some(mailboxes[index].mailbox.clone());
        }
    }
}

/// ASCII folding keeps byte offsets identical to the original path
fn find_match(path: &str, query: &str) -> Option<Range<usize>> {
    let start = path.to_ascii_lowercase().find(query)?;
    Some(start..start + query.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::MailboxInfo;
    use crate::tui::app::App;
    use tui_input::Input;

    fn list(extra: &[(&str, usize)]) -> Vec<Mailbox> {
        let mut infos = extra
            .iter()
            .map(|(name, count)| MailboxInfo {
                name: (*name).try_into().unwrap(),
                message_count: *count,
            })
            .collect::<Vec<_>>();
        for (name, count) in [
            ("a", 1),
            ("a/b", 1),
            ("a/cd", 2),
            ("a/cd/e", 2),
            ("b/cde", 1),
            ("b/f", 1),
        ] {
            infos.push(MailboxInfo {
                name: name.try_into().unwrap(),
                message_count: count,
            });
        }
        App::build_mailbox_list(infos)
    }

    fn picker(query: &str, mailboxes: &[Mailbox]) -> MailboxPicker {
        let mut picker = MailboxPicker::new(None);
        picker.input = Input::new(query.into());
        picker.on_query_changed(mailboxes);
        picker
    }

    fn names<'a>(mailboxes: &'a [Mailbox], rows: &[PickerRow]) -> Vec<&'a str> {
        rows.iter()
            .map(|row| mailboxes[row.index].mailbox.as_ref())
            .collect()
    }

    fn row_for<'a>(mailboxes: &[Mailbox], rows: &'a [PickerRow], name: &str) -> &'a PickerRow {
        rows.iter()
            .find(|row| mailboxes[row.index].mailbox.as_ref() == name)
            .unwrap()
    }

    #[test]
    fn test_rows_substring_with_parents() {
        let mailboxes = list(&[]);
        let rows = picker("cd", &mailboxes).rows(&mailboxes);
        assert_eq!(
            names(&mailboxes, &rows),
            ["a", "a/cd", "a/cd/e", "b", "b/cde"]
        );
        let dim = rows
            .iter()
            .filter(|row| !row.pickable)
            .map(|row| mailboxes[row.index].mailbox.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(dim, ["a", "b"]);
    }

    #[test]
    fn test_rows_case_insensitive() {
        let mailboxes = list(&[]);
        let lower = picker("cd", &mailboxes).rows(&mailboxes);
        let upper = picker("CD", &mailboxes).rows(&mailboxes);
        assert_eq!(lower, upper);
    }

    #[test]
    fn test_rows_empty_query() {
        let mailboxes = list(&[]);
        let rows = picker("", &mailboxes).rows(&mailboxes);
        assert_eq!(rows.len(), mailboxes.len());
        assert!(
            rows.iter()
                .all(|row| row.pickable && row.highlight.is_none())
        );
    }

    #[test]
    fn test_highlight_in_leaf_and_parent() {
        let mailboxes = list(&[]);
        let rows = picker("cd", &mailboxes).rows(&mailboxes);
        let highlight = |name| row_for(&mailboxes, &rows, name).highlight.clone();
        assert_eq!(highlight("a/cd"), Some(0..2));
        assert_eq!(highlight("b/cde"), Some(0..2));
        assert_eq!(highlight("a"), None);
        assert_eq!(highlight("b"), None);
        assert_eq!(highlight("a/cd/e"), None);
    }

    #[test]
    fn test_highlight_across_separator() {
        let mailboxes = list(&[]);
        let rows = picker("cd/e", &mailboxes).rows(&mailboxes);
        let highlight = |name| row_for(&mailboxes, &rows, name).highlight.clone();
        assert_eq!(highlight("a/cd"), Some(0..2));
        assert_eq!(highlight("a/cd/e"), Some(0..1));
    }

    #[test]
    fn test_highlight_in_dim_parent() {
        let mailboxes = list(&[]);
        let rows = picker("a", &mailboxes).rows(&mailboxes);
        let row = row_for(&mailboxes, &rows, "a");
        assert!(row.pickable);
        assert_eq!(row.highlight, Some(0..1));
    }

    #[test]
    fn test_navigation_skips_dim_parents() {
        let mailboxes = list(&[]);
        let mut picker = picker("cd", &mailboxes);
        let name = |picker: &MailboxPicker| {
            mailboxes[picker.selected(&mailboxes).unwrap()]
                .mailbox
                .as_ref()
                .to_owned()
        };
        assert_eq!(name(&picker), "a/cd");
        picker.next(&mailboxes);
        assert_eq!(name(&picker), "a/cd/e");
        picker.next(&mailboxes);
        assert_eq!(name(&picker), "b/cde");
        picker.next(&mailboxes);
        assert_eq!(name(&picker), "b/cde");
        for _ in 0..3 {
            picker.previous(&mailboxes);
        }
        assert_eq!(name(&picker), "a/cd");
    }

    #[test]
    fn test_no_match() {
        let mailboxes = list(&[]);
        let picker = picker("zz", &mailboxes);
        assert_eq!(picker.rows(&mailboxes).len(), 0);
        assert_eq!(picker.selected(&mailboxes), None);
    }

    #[test]
    fn test_new_starts_on_given_mailbox() {
        let mailboxes = list(&[]);
        let name = "a/cd";
        let start = mailboxes
            .iter()
            .find(|mailbox| mailbox.mailbox.as_ref() == name)
            .map(|mailbox| mailbox.mailbox.clone());
        let picker = MailboxPicker::new(start);
        let selected = picker.selected(&mailboxes).unwrap();
        assert_eq!(mailboxes[selected].mailbox.as_ref(), name);
        assert_eq!(MailboxPicker::new(None).selected(&mailboxes), Some(0));
    }

    #[test]
    fn test_cursor_survives_refresh() {
        let mailboxes = list(&[]);
        let mut picker = picker("cd", &mailboxes);
        picker.next(&mailboxes);
        let refreshed = list(&[("a/a/cd", 1)]);
        let expected = refreshed
            .iter()
            .position(|mailbox| mailbox.mailbox.as_ref() == "a/cd/e")
            .unwrap();
        assert_eq!(picker.selected(&refreshed), Some(expected));
    }
}
