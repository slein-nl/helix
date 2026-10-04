use std::ops::Range;

use anyhow::{bail, ensure, Result};
use helix_core::{Rope, Tendril};

#[derive(Debug)]
pub struct MergeSession {
    pub base: Option<Rope>,
    pub ours: Rope,
    pub theirs: Rope,
}

impl MergeSession {
    pub fn reference(&self, name: &str) -> Result<Rope> {
        match name {
            "ours" => Ok(self.ours.clone()),
            "theirs" => Ok(self.theirs.clone()),
            "base" => self.base.clone().ok_or_else(|| {
                anyhow::anyhow!("This conflict has no base version (for example, add/add)")
            }),
            _ => bail!("Expected ours, theirs, or base"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Conflict {
    pub range: Range<usize>,
    pub ours: Range<usize>,
    pub theirs: Range<usize>,
}

impl Conflict {
    pub fn replacement(&self, text: &Rope, choice: &str) -> Result<Tendril> {
        let mut replacement = Tendril::new();
        match choice {
            "ours" => replacement.extend(text.slice(self.ours.clone()).chunks()),
            "theirs" => replacement.extend(text.slice(self.theirs.clone()).chunks()),
            "both" => {
                replacement.extend(text.slice(self.ours.clone()).chunks());
                replacement.extend(text.slice(self.theirs.clone()).chunks());
            }
            _ => bail!("Expected ours, theirs, or both"),
        }
        Ok(replacement)
    }
}

fn marker(line: &str) -> Option<(u8, usize)> {
    let first = *line.as_bytes().first()?;
    if !matches!(first, b'<' | b'|' | b'=' | b'>') {
        return None;
    }
    let width = line.bytes().take_while(|byte| *byte == first).count();
    let suffix = &line[width..];
    if suffix.is_empty() || (first != b'=' && suffix.starts_with(' ')) {
        Some((first, width))
    } else {
        None
    }
}

struct PendingConflict {
    start: usize,
    width: usize,
    ours_start: usize,
    ours_end: Option<usize>,
    theirs_start: Option<usize>,
}

pub fn conflicts(text: &Rope) -> Result<Vec<Conflict>> {
    let mut result = Vec::new();
    let mut current: Option<PendingConflict> = None;
    let mut offset = 0;
    for line in text.lines() {
        let end = offset + line.len_chars();
        let line = line.to_string();
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some((kind, width)) = marker(line) {
            if let Some(mut pending) = current.take() {
                if width < pending.width && width < 7 {
                    current = Some(pending);
                    offset = end;
                    continue;
                }
                ensure!(width == pending.width, "Mismatched conflict marker sizes");
                match kind {
                    b'|' if pending.ours_end.is_none() && pending.theirs_start.is_none() => {
                        pending.ours_end = Some(offset);
                    }
                    b'=' if pending.theirs_start.is_none() => {
                        pending.ours_end.get_or_insert(offset);
                        pending.theirs_start = Some(end);
                    }
                    b'>' if pending.theirs_start.is_some() => {
                        result.push(Conflict {
                            range: pending.start..end,
                            ours: pending.ours_start..pending.ours_end.unwrap(),
                            theirs: pending.theirs_start.unwrap()..offset,
                        });
                        offset = end;
                        continue;
                    }
                    _ => bail!("Malformed or nested conflict markers; resolve them manually"),
                }
                current = Some(pending);
            } else if kind == b'<' {
                current = Some(PendingConflict {
                    start: offset,
                    width,
                    ours_start: end,
                    ours_end: None,
                    theirs_start: None,
                });
            } else if width >= 7 {
                bail!("Conflict marker without an opening marker; resolve it manually");
            }
        }
        offset = end;
    }
    ensure!(
        current.is_none(),
        "Unterminated conflict markers; resolve them manually"
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_unicode_and_line_endings() {
        for width in [3, 7, 12] {
            for ending in ["\n", "\r\n"] {
                for base in [false, true] {
                    let mut lines = vec![
                        "before".to_owned(),
                        format!("{} ours", "<".repeat(width)),
                        "å".to_owned(),
                    ];
                    if base {
                        lines.extend([format!("{} base", "|".repeat(width)), "old".to_owned()]);
                    }
                    lines.extend([
                        "=".repeat(width),
                        "彼".to_owned(),
                        format!("{} theirs", ">".repeat(width)),
                    ]);
                    let text = Rope::from(lines.join(ending));
                    let blocks = conflicts(&text).unwrap();
                    assert_eq!(blocks.len(), 1);
                    assert_eq!(blocks[0].range.end, text.len_chars());
                    assert_eq!(
                        blocks[0].replacement(&text, "ours").unwrap().as_str(),
                        format!("å{ending}")
                    );
                    assert_eq!(
                        blocks[0].replacement(&text, "theirs").unwrap().as_str(),
                        format!("彼{ending}")
                    );
                    assert_eq!(
                        blocks[0].replacement(&text, "both").unwrap().as_str(),
                        format!("å{ending}彼{ending}")
                    );
                }
            }
        }
    }

    #[test]
    fn rejects_malformed_markers() {
        for input in [
            "<<<<<<< ours\nmissing end\n",
            "=======\n",
            "<<<<<<< ours\n>>>>>>> theirs\n",
            "<<<<<<< ours\n||||||| base\n||||||| again\n=======\n>>>>>>> theirs\n",
            "<<<<<<< ours\n<<<<<<< nested\n=======\n>>>>>>> theirs\n",
            "<<<<<<< ours\n========\n>>>>>>> theirs\n",
        ] {
            assert!(conflicts(&Rope::from(input)).is_err(), "{input}");
        }
    }

    #[test]
    fn empty_sides_and_multiple_conflicts() {
        let text = Rope::from("<<<<<<< ours\n=======\n>>>>>>> theirs\ncontext\n<<<<<<< ours\nleft\n=======\n>>>>>>> theirs\n");
        let blocks = conflicts(&text).unwrap();
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].replacement(&text, "both").unwrap().is_empty());
        assert_eq!(
            blocks[1].replacement(&text, "both").unwrap().as_str(),
            "left\n"
        );
        assert!(conflicts(&Rope::from("resolved\n")).unwrap().is_empty());
    }

    #[test]
    fn short_operators_inside_conflicts_are_content() {
        let text = Rope::from("<<<<<<< ours\n<\n|\n=\n>\n=======\nother\n>>>>>>> theirs\n");
        let blocks = conflicts(&text).unwrap();
        assert_eq!(
            blocks[0].replacement(&text, "ours").unwrap().as_str(),
            "<\n|\n=\n>\n"
        );
    }
}
