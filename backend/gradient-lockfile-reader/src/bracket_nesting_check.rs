/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

const MAX_NESTED_BRACKETS: usize = 1_000;
const MAX_BRACKETS_IN_LINE: usize = 100;

/// The YAML library can take time proportional to the length of the text
/// multiplied by the number of open brackets. So checks run on the text before
/// parsing.
pub fn brackets_may_exceed_limit(text: &str) -> bool {
    let mut open_brackets = 0;
    text.lines().any(|line| {
        let opening = line.matches(['[', '{']).count();
        if opening > MAX_BRACKETS_IN_LINE || (opening > 0 && !all_brackets_close_on_line(line)) {
            open_brackets += opening;
        }
        open_brackets > MAX_NESTED_BRACKETS
    })
}

fn all_brackets_close_on_line(line: &str) -> bool {
    if line.contains(['"', '#']) {
        return false;
    }
    let part_count = line.split('\'').count();
    let mut depth = 0_usize;
    for (position, part) in line.split('\'').enumerate() {
        if position % 2 == 1 {
            if part.contains(['[', ']', '{', '}']) {
                return false;
            }
            continue;
        }
        for character in part.chars() {
            depth = match character {
                '[' | '{' => depth + 1,
                ']' | '}' if depth == 0 => return false,
                ']' | '}' => depth - 1,
                _ => depth,
            };
        }
        let is_last = position + 1 == part_count;
        let before_quote = part.trim_end_matches(' ');
        let may_start_quoted_text = before_quote.is_empty() && position == 0
            || before_quote.ends_with([',', '[', '{'])
            || part.ends_with(": ");
        if !is_last && !may_start_quoted_text {
            return false;
        }
    }
    depth == 0 && part_count % 2 == 1
}
