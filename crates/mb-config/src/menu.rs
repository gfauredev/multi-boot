//! The boot menu's state, shared by the UEFI and BIOS loaders (they read
//! the keys and draw): the selected image, and the fuzzy search by file
//! name that typing starts.
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

/// More typed characters are ignored: file names have at most 255.
const MAX_QUERY: usize = 64;

/// A key press, as the firmware reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Enter,
    /// Backspace or Delete.
    Erase,
    Escape,
    Char(char),
}

/// What the loader does after a key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Show the menu again.
    Draw,
    /// Boot this image (its index in the paths given to [`Menu::new`]).
    Boot(usize),
    /// Escape, without a search to clear.
    Leave,
}

#[derive(Debug, Clone)]
pub struct Menu<'a> {
    names: Vec<&'a str>,
    query: String,
    /// The images listed, best match first: indexes in `names`.
    shown: Vec<usize>,
    /// The selected one: an index in `shown`.
    cursor: usize,
}

impl<'a> Menu<'a> {
    /// A menu of the images `paths`, starting on `selected`.
    pub fn new(paths: impl IntoIterator<Item = &'a str>, selected: usize) -> Self {
        let names: Vec<&str> = paths
            .into_iter()
            .map(|p| p.rsplit('/').next().unwrap_or(p))
            .collect();
        Self {
            shown: (0..names.len()).collect(),
            names,
            query: String::new(),
            cursor: selected,
        }
    }

    /// What was typed.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The selected image; `None` when the search matches none.
    pub fn selected(&self) -> Option<usize> {
        self.shown.get(self.cursor).copied()
    }

    /// How many images are listed.
    pub fn matches(&self) -> usize {
        self.shown.len()
    }

    /// The images to show on `rows` lines, around the selected one.
    pub fn visible(&self, rows: usize) -> &[usize] {
        &self.shown[window(self.shown.len(), self.cursor, rows.max(1))]
    }

    pub fn press(&mut self, key: Key) -> Action {
        let last = self.shown.len().saturating_sub(1);
        match key {
            Key::Up => self.cursor = self.cursor.checked_sub(1).unwrap_or(last),
            Key::Down if self.cursor >= last => self.cursor = 0,
            Key::Down => self.cursor += 1,
            Key::Enter => {
                if let Some(i) = self.selected() {
                    return Action::Boot(i);
                }
            }
            Key::Escape if self.query.is_empty() => return Action::Leave,
            Key::Escape => {
                self.query.clear();
                self.search();
            }
            Key::Erase => {
                if self.query.pop().is_some() {
                    self.search();
                }
            }
            Key::Char(c) => {
                let blank = c == ' ' && self.query.is_empty();
                if !c.is_control() && !blank && self.query.chars().count() < MAX_QUERY {
                    self.query.push(c);
                    self.search();
                }
            }
        }
        Action::Draw
    }

    /// Lists what matches the query and selects the best match; without a
    /// query, lists everything and keeps the selected image.
    fn search(&mut self) {
        if self.query.is_empty() {
            self.cursor = self.selected().unwrap_or(0);
            self.shown = (0..self.names.len()).collect();
            return;
        }
        let mut found: Vec<(i32, usize, usize)> = self
            .names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| Some((-score(&self.query, n)?, n.len(), i)))
            .collect();
        // Among equals, the shortest name is the closest to what was typed.
        found.sort_unstable();
        self.shown = found.into_iter().map(|(_, _, i)| i).collect();
        self.cursor = 0;
    }
}

/// `rows` consecutive lines out of `len`, with `cursor` among them.
fn window(len: usize, cursor: usize, rows: usize) -> Range<usize> {
    let start = cursor
        .saturating_sub(rows / 2)
        .min(len.saturating_sub(rows));
    start..len.min(start + rows)
}

/// How well `name` matches `query`, higher being better; `None` when it
/// does not: the letters of each word typed must come in this order in the
/// name, others may come between them. Case does not matter.
pub fn score(query: &str, name: &str) -> Option<i32> {
    let name: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    query.split_whitespace().try_fold(0i32, |sum, word| {
        Some(sum.saturating_add(word_score(word, &name)?))
    })
}

/// A letter found.
const LETTER: i32 = 16;
/// It starts a word or a number of the name.
const START: i32 = 8;
/// It follows the previous letter found.
const ADJACENT: i32 = 8;
/// Letters are skipped before it: for the first, for each other.
const GAP: i32 = 3;
const SKIP: i32 = 1;
/// No match.
const NONE: i32 = i32::MIN / 2;

fn word_score(word: &str, name: &[char]) -> Option<i32> {
    let starts = |j: usize| {
        j == 0
            || !name[j - 1].is_alphanumeric()
            || name[j - 1].is_ascii_digit() != name[j].is_ascii_digit()
    };
    // `best[j]`: the best score of the letters so far, the last one being
    // found at `name[j]`.
    let mut best: Vec<i32> = vec![];
    for c in word.chars().flat_map(char::to_lowercase) {
        let mut next = vec![NONE; name.len()];
        // The best score of the previous letters, some being skipped since.
        let mut skipped = NONE;
        for j in 0..name.len() {
            if j >= 2 && !best.is_empty() {
                skipped = (skipped - SKIP).max(best[j - 2] - GAP);
            }
            if name[j] != c {
                continue;
            }
            let before = if best.is_empty() {
                0
            } else if j == 0 {
                NONE
            } else {
                skipped.max(best[j - 1] + ADJACENT)
            };
            if before > NONE / 2 {
                next[j] = before + LETTER + if starts(j) { START } else { 0 };
            }
        }
        best = next;
    }
    best.into_iter().max().filter(|&s| s > NONE / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATHS: [&str; 7] = [
        "/isos/archlinux-2026.12.01-x86_64.iso",
        "/isos/debian-13.2.0-amd64-netinst.iso",
        "/isos/Fedora-Workstation-Live-43-1.6.x86_64.iso",
        "/isos/linux/nixos-minimal-26.05-x86_64-linux.iso",
        "/isos/ubuntu-24.04.3-desktop-amd64.iso",
        "/isos/ubuntu-24.04.3-live-server-amd64.iso",
        "/isos/Win11_25H2_English_x64.iso",
    ];

    fn typed(query: &str) -> Menu<'static> {
        let mut m = Menu::new(PATHS, 0);
        for c in query.chars() {
            assert_eq!(m.press(Key::Char(c)), Action::Draw);
        }
        m
    }

    fn found(query: &str) -> Vec<usize> {
        typed(query).visible(100).to_vec()
    }

    #[test]
    fn letters_in_order() {
        assert_eq!(found("ubsrv"), [5]);
        assert_eq!(found("win"), [6, 2], "Win11, then WorkstatIoN");
        assert_eq!(found("FEDORA"), [2]);
        assert_eq!(found("abude"), [0usize; 0]);
        assert_eq!(found("ubuntu25"), [0usize; 0]);
    }

    #[test]
    fn words_in_any_order() {
        assert_eq!(found("server ubuntu"), [5]);
        assert_eq!(found("ubuntu  24 "), [4, 5]);
        assert_eq!(found("ubuntu fedora"), [0usize; 0]);
    }

    /// The directory is not searched.
    #[test]
    fn file_names_only() {
        assert_eq!(found("isos/"), [0usize; 0]);
        assert_eq!(found("linuxnixos"), [0usize; 0]);
    }

    #[test]
    fn best_first() {
        let better = |q: &str, a: &str, b: &str| {
            assert!(score(q, a) > score(q, b), "{q}: {a} before {b}");
        };
        // In one piece rather than scattered, even over word starts.
        better("arch", "archlinux.iso", "a-r-c-h.iso");
        better("arch", "archlinux.iso", "a-large-rescue-cache.iso");
        // At the start of a word rather than inside one.
        better("mint", "linux-mint.iso", "peppermint.iso");
        better("13", "debian-13.iso", "debian-113.iso");
        // The best way to match counts, not the first one.
        assert_eq!(score("live", "l-i-live.iso"), score("live", "x-y-live.iso"));
        // Initials rather than letters inside words.
        better("ults", "ubuntu-lts.iso", "consult-sets.iso");
        // Equal scores: the shortest, then the menu's order.
        let mut m = Menu::new(["/deb-long.iso", "/deb-b.iso", "/deb-a.iso"], 0);
        m.press(Key::Char('d'));
        assert_eq!(m.visible(9), [1, 2, 0]);
    }

    #[test]
    fn other_alphabets() {
        assert!(score("ÉLÉ", "système-élémentaire.iso").is_some());
        assert!(score("линукс", "Альт-Линукс.iso").is_some());
        assert_eq!(score("a", ""), None);
        assert_eq!(score("", ""), Some(0));
    }

    #[test]
    fn selection_wraps() {
        let mut m = Menu::new(PATHS, 6);
        m.press(Key::Down);
        assert_eq!(m.selected(), Some(0));
        m.press(Key::Up);
        assert_eq!(m.press(Key::Enter), Action::Boot(6));
        let mut m = typed("ubuntu");
        assert_eq!(m.selected(), Some(4));
        m.press(Key::Down);
        assert_eq!(m.press(Key::Enter), Action::Boot(5));
        m.press(Key::Down);
        assert_eq!(m.press(Key::Enter), Action::Boot(4));
    }

    #[test]
    fn erase_and_escape() {
        let mut m = typed("ubuntuz");
        assert_eq!((m.matches(), m.selected()), (0, None));
        // Nothing to boot, nowhere to go.
        for k in [Key::Enter, Key::Up, Key::Down] {
            assert_eq!(m.press(k), Action::Draw);
            assert_eq!(m.selected(), None);
        }
        m.press(Key::Erase);
        assert_eq!((m.query(), m.matches()), ("ubuntu", 2));
        // The first Escape clears the search, keeping the selected image.
        m.press(Key::Down);
        assert_eq!(m.press(Key::Escape), Action::Draw);
        assert_eq!((m.query(), m.matches()), ("", PATHS.len()));
        assert_eq!(m.selected(), Some(5));
        assert_eq!(m.press(Key::Erase), Action::Draw);
        assert_eq!(m.selected(), Some(5));
        assert_eq!(m.press(Key::Escape), Action::Leave);
    }

    #[test]
    fn odd_keys() {
        let m = typed(" \0\u{7f}\t");
        assert_eq!((m.query(), m.matches()), ("", PATHS.len()));
        let long = "u".repeat(1000);
        assert_eq!(typed(&long).query().len(), MAX_QUERY);
        // Longest name and query: no overflow.
        assert!(score(&"é".repeat(64), &"É".repeat(255)).is_some());
    }

    #[test]
    fn windows_around_the_selection() {
        assert_eq!(window(3, 2, 10), 0..3);
        assert_eq!(window(100, 0, 10), 0..10);
        assert_eq!(window(100, 50, 10), 45..55);
        assert_eq!(window(100, 99, 10), 90..100);
        assert_eq!(window(0, 0, 10), 0..0);
        for cursor in 0..20 {
            for rows in 1..25 {
                let w = window(20, cursor, rows);
                assert!(w.contains(&cursor) && w.len() == rows.min(20));
            }
        }
    }
}
