//! Compares two texts line by line.

use crate::model::Diff;

/// Lines around a change that are shown too.
const CONTEXT: usize = 3;

/// The most changes to look for. More are shown as one large change, which is
/// right too, only longer.
const MOST_CHANGES: usize = 500;

/// What a line of a diff is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Same,
    Old,
    New,
    /// Says something about the diff.
    Note,
}

/// A line of a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub mark: Mark,
    /// Its number, in the old text for old lines and in the new text for others.
    pub number: Option<usize>,
    /// With the sign in front.
    pub text: String,
}

/// The changes with some lines around them. First is the number of the first line.
pub fn lines(diff: &Diff, first: usize) -> Vec<DiffLine> {
    let old_text = diff.old.as_deref().unwrap_or_default();
    let old: Vec<&str> = old_text.lines().collect();
    let new: Vec<&str> = diff.new.lines().collect();
    let all = compare(&old, &new);
    let note = |text: String| DiffLine {
        mark: Mark::Note,
        number: None,
        text,
    };
    if all.iter().all(|(mark, _)| *mark == Mark::Same) {
        let text = if old_text == diff.new {
            "no changes"
        } else {
            "only line ends change"
        };
        return vec![note(text.into())];
    }

    let ends_change = ends_change(diff, &all);

    // How far each line is from a change.
    let mut near = vec![false; all.len()];
    for (at, _) in all.iter().enumerate().filter(|(_, l)| l.0 != Mark::Same) {
        let end = (at + CONTEXT + 1).min(all.len());
        if let Some(around) = near.get_mut(at.saturating_sub(CONTEXT)..end) {
            around.fill(true);
        }
    }
    let mut out = Vec::new();
    let mut hidden = 0;
    let say_hidden = |out: &mut Vec<DiffLine>, hidden: usize| {
        if hidden > 0 {
            let lines = if hidden == 1 { "line" } else { "lines" };
            out.push(note(format!("  ({hidden} {lines} without changes)")));
        }
    };
    for ((mark, index), near) in all.into_iter().zip(near) {
        if !near {
            hidden += 1;
            continue;
        }
        say_hidden(&mut out, std::mem::take(&mut hidden));
        let (sign, side) = match mark {
            Mark::Old => ('-', &old),
            Mark::New => ('+', &new),
            Mark::Same | Mark::Note => (' ', &new),
        };
        let text = side.get(index).copied().unwrap_or_default();
        out.push(DiffLine {
            mark,
            number: (!diff.is_part).then_some(first + index),
            text: format!("{sign} {text}"),
        });
    }
    say_hidden(&mut out, hidden);
    if ends_change {
        out.push(note("  (ends of lines change too)".into()));
    }
    out
}

/// Whether lines that look the same end in another way.
fn ends_change(diff: &Diff, all: &[(Mark, usize)]) -> bool {
    let whole = |text: &str| -> Vec<Option<bool>> {
        let ends = text.split_inclusive('\n');
        // The last one can have none.
        ends.map(|line| line.ends_with('\n').then(|| line.ends_with("\r\n")))
            .collect()
    };
    let old = whole(diff.old.as_deref().unwrap_or_default());
    let new = whole(&diff.new);
    let mut before = 0;
    for (mark, at) in all {
        if *mark == Mark::Same
            && let (Some(&was), Some(&is)) = (old.get(before), new.get(*at))
        {
            // Without an end more can follow, or the text is only a part.
            let is_last = before + 1 == old.len() && at + 1 == new.len() && !diff.is_part;
            if was != is && (is_last || (was.is_some() && is.is_some())) {
                return true;
            }
        }
        before += usize::from(matches!(mark, Mark::Same | Mark::Old));
    }
    false
}

/// All lines in order. The index is in the old text for old lines, in the new one
/// for others.
fn compare(old: &[&str], new: &[&str]) -> Vec<(Mark, usize)> {
    let same = |(a, b): &(&&str, &&str)| a == b;
    let start = old.iter().zip(new).take_while(same).count();
    let (old_rest, new_rest) = (&old[start..], &new[start..]);
    let backwards = old_rest.iter().rev().zip(new_rest.iter().rev());
    let end = backwards.take_while(same).count();
    let old_middle = &old_rest[..old_rest.len() - end];
    let new_middle = &new_rest[..new_rest.len() - end];

    let mut out: Vec<_> = (0..start).map(|at| (Mark::Same, at)).collect();
    out.extend(
        shortest(old_middle, new_middle)
            .into_iter()
            .map(|(mark, at)| (mark, start + at)),
    );
    out.extend((new.len() - end..new.len()).map(|at| (Mark::Same, at)));
    out
}

/// The fewest changes, by Myers' algorithm ("An O(ND) Difference Algorithm and Its
/// Variations", 1986).
fn shortest(old: &[&str], new: &[&str]) -> Vec<(Mark, usize)> {
    let (n, m) = (old.len(), new.len());
    let all_new = |out: &mut Vec<_>| out.extend((0..m).map(|at| (Mark::New, at)));
    let mut out: Vec<(Mark, usize)> = Vec::new();
    let most = (n + m).min(MOST_CHANGES);
    // Diagonal k is x - y, kept at k + middle.
    let middle = most + 1;
    // The furthest x on each diagonal, and all of them after each step.
    let mut furthest = vec![0_usize; 2 * most + 3];
    let mut steps: Vec<Vec<usize>> = Vec::new();
    let mut found = false;
    'search: for d in 0..=most {
        // Only what this step reads: 2d + 3 diagonals.
        steps.push(furthest[middle - d - 1..=middle + d + 1].to_vec());
        for k in (middle - d..=middle + d).step_by(2) {
            let down = k == middle - d || (k != middle + d && furthest[k - 1] < furthest[k + 1]);
            let mut x = if down {
                furthest[k + 1]
            } else {
                furthest[k - 1] + 1
            };
            // y = x - k. Outside of the text there is nothing to find.
            let Some(mut y) = (x + middle).checked_sub(k) else {
                continue;
            };
            while x < n && y < m && old[x] == new[y] {
                x += 1;
                y += 1;
            }
            furthest[k] = x;
            if x >= n && y >= m {
                found = true;
                break 'search;
            }
        }
    }
    if !found {
        out.extend((0..n).map(|at| (Mark::Old, at)));
        all_new(&mut out);
        return out;
    }

    // Back from the end.
    let (mut x, mut y) = (n, m);
    for (d, before) in steps.iter().enumerate().rev() {
        // Diagonal k of this step is at k + d + 1.
        let k = x + d + 1 - y;
        let down = k == 1 || (k != 2 * d + 1 && before[k - 1] < before[k + 1]);
        let from_x = if d == 0 {
            0
        } else if down {
            before[k + 1]
        } else {
            before[k - 1]
        };
        // Where the step ended, before the lines that are the same.
        let after_x = if d == 0 || down { from_x } else { from_x + 1 };
        while x > after_x {
            x -= 1;
            y -= 1;
            out.push((Mark::Same, y));
        }
        if d == 0 {
            break;
        }
        if down {
            y -= 1;
            out.push((Mark::New, y));
        } else {
            x -= 1;
            out.push((Mark::Old, x));
        }
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(old: Option<&str>, new: &str) -> Diff {
        Diff {
            path: "p".into(),
            old: old.map(str::to_string),
            new: new.into(),
            is_part: false,
        }
    }

    fn shown(old: &str, new: &str, first: usize) -> Vec<String> {
        let line = |l: DiffLine| match l.number {
            Some(number) => format!("{number} {}", l.text),
            None => l.text,
        };
        let lines = lines(&diff(Some(old), new), first);
        lines.into_iter().map(line).collect()
    }

    #[test]
    fn changes_with_numbers_and_context() {
        let old: String = (1..=12).map(|n| format!("{n}\n")).collect();
        let new = old.replace("6\n", "six\nmore\n");
        assert_eq!(
            shown(&old, &new, 1),
            [
                "  (2 lines without changes)",
                "3   3",
                "4   4",
                "5   5",
                "6 - 6",
                "6 + six",
                "7 + more",
                "8   7",
                "9   8",
                "10   9",
                "  (3 lines without changes)",
            ]
        );
        assert_eq!(shown("a\n", "b\n", 41), ["41 - a", "41 + b"]);
        assert_eq!(shown("a", "a", 1), ["no changes"]);
        assert_eq!(shown("a\r\n", "a\n", 1), ["only line ends change"]);
        assert_eq!(shown("a", "", 1), ["1 - a"]);
    }

    #[test]
    fn new_files_and_parts() {
        let new = lines(&diff(None, "a\nb"), 1);
        assert!(new.iter().all(|l| l.mark == Mark::New));
        assert_eq!(new.len(), 2);
        let part = Diff {
            is_part: true,
            ..diff(Some("a"), "b")
        };
        assert!(lines(&part, 1).iter().all(|l| l.number.is_none()));
    }

    /// Lines that were kept or added make the new text, those kept or taken away
    /// the old one, and nothing shorter does.
    #[test]
    fn both_texts_can_be_made_from_it() {
        // xorshift, always the same numbers.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut below = |limit: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % limit
        };
        for _ in 0..3000 {
            let mut text = || -> Vec<&str> {
                let len = below(12);
                (0..len)
                    .map(|_| ["a", "b", "c"][below(3) as usize])
                    .collect()
            };
            let (old, new) = (text(), text());
            let all = compare(&old, &new);
            let of = |mark| all.iter().filter(move |l| l.0 == mark);
            let made_new: Vec<_> = all.iter().filter(|l| l.0 != Mark::Old).collect();
            assert!(made_new.iter().map(|l| l.1).eq(0..new.len()));
            assert!(of(Mark::Old).map(|l| l.1).is_sorted());
            // Each line that stayed is the next old one that was not taken away.
            let taken: Vec<_> = of(Mark::Old).map(|l| l.1).collect();
            let stayed = (0..old.len()).filter(|at| !taken.contains(at));
            assert!(
                stayed
                    .map(|at| old[at])
                    .eq(of(Mark::Same).map(|l| new[l.1]))
            );
            assert_eq!(of(Mark::Same).count(), longest_common(&old, &new));
        }
    }

    fn longest_common(a: &[&str], b: &[&str]) -> usize {
        match (a.split_first(), b.split_first()) {
            (Some((x, a_rest)), Some((y, b_rest))) if x == y => 1 + longest_common(a_rest, b_rest),
            (Some((_, a_rest)), Some((_, b_rest))) => {
                longest_common(a_rest, b).max(longest_common(a, b_rest))
            }
            _ => 0,
        }
    }

    #[test]
    fn texts_with_nothing_in_common_are_fast() {
        let text = |c: char| (0..50_000).map(|n| format!("{c}{n}\n")).collect::<String>();
        let start = std::time::Instant::now();
        let all = lines(&diff(Some(&text('a')), &text('b')), 1);
        assert_eq!(all.len(), 100_000);
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }

    /// The user allows the whole change, also what cannot be seen.
    #[test]
    fn ends_of_lines_that_change_too() {
        for (old, new, is_part, says) in [
            ("a\r\nb\r\nc\r\n", "a\nB\nc\n", false, true),
            ("a\nb\nc", "a\nB\nc\n", false, true),
            // Only a part, so nobody knows what follows.
            ("a\nb", "a\nb\nc", true, false),
            ("a\nb", "A\nb\n", true, false),
            ("a\r\nb\r\n", "a\r\nB\r\n", false, false),
            ("a\nb\n", "a\nb\nc\n", false, false),
        ] {
            let mut diff = diff(Some(old), new);
            diff.is_part = is_part;
            let shown = lines(&diff, 1);
            let note = shown.iter().any(|line| line.text.contains("ends of lines"));
            assert_eq!(note, says, "{old:?} {new:?}");
        }
    }
}
