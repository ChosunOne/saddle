#[derive(Debug)]
pub enum Op<'a> {
    Add {
        path: String,
        text: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        destination: Option<String>,
        hunks: Vec<Hunk<'a>>,
    },
}
#[derive(Debug, Default)]
pub struct Hunk<'a> {
    at: &'a str,
    old: Vec<&'a str>,
    new: Vec<&'a str>,
}

pub fn parse(text: &str) -> Result<Vec<Op<'_>>, String> {
    let mut lines = text.lines().peekable();
    let mut ops = Vec::new();
    while let Some(line) = lines.next() {
        let line = line.trim_end();
        if line == "*** Begin Patch" || line.trim().is_empty() {
            continue;
        }
        if line == "*** End Patch" {
            break;
        }
        if let Some(path) = line.strip_prefix("*** Add File:") {
            let mut text = String::new();
            while let Some(line) = lines.peek() {
                if line.starts_with("*** ") {
                    break;
                }
                let line = lines.next().unwrap_or_default();
                text.push_str(line.strip_prefix('+').unwrap_or(line));
                text.push('\n');
            }
            ops.push(Op::Add {
                path: path.trim().into(),
                text,
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File:") {
            ops.push(Op::Delete {
                path: path.trim().into(),
            });
        } else if let Some(path) = line.strip_prefix("*** Update File:") {
            let mut destination = None;
            let mut hunks: Vec<Hunk<'_>> = Vec::new();
            while let Some(line) = lines.peek() {
                let line = line.trim_end();
                if line.starts_with("*** ") && !line.starts_with("*** Move to:") {
                    break;
                }
                let line = lines.next().unwrap_or_default();
                if let Some(to) = line.strip_prefix("*** Move to:") {
                    if destination.is_some() {
                        return Err("duplicate move destination".into());
                    }
                    destination = Some(to.trim().into());
                } else if line.starts_with("@@") {
                    hunks.push(Hunk {
                        at: line,
                        ..Hunk::default()
                    });
                } else {
                    if hunks.is_empty() {
                        if line.is_empty() {
                            continue;
                        }
                        if !line.starts_with(['+', '-', ' ']) {
                            return Err("a change line has no hunk marker".into());
                        }
                        hunks.push(Hunk::default());
                    }
                    let hunk = hunks.last_mut().ok_or("missing patch hunk")?;
                    if let Some(line) = line.strip_prefix('+') {
                        hunk.new.push(line);
                    } else if let Some(line) = line.strip_prefix('-') {
                        hunk.old.push(line);
                    } else {
                        let line = line.strip_prefix(' ').unwrap_or(line);
                        hunk.old.push(line);
                        hunk.new.push(line);
                    }
                }
            }
            if hunks.iter().any(|hunk| hunk.old.is_empty()) {
                return Err("a hunk removes nothing, so there is nothing to match".into());
            }
            if hunks.is_empty() && destination.is_none() {
                return Err("an update with no hunks and no move".into());
            }
            ops.push(Op::Update {
                path: path.trim().into(),
                destination,
                hunks,
            });
        } else {
            return Err(format!("unexpected patch section: {line}"));
        }
    }
    if ops.is_empty() {
        return Err("the patch has no file sections".into());
    }
    if ops.len() > 32 {
        return Err("patch exceeds 32 file sections".into());
    }
    Ok(ops)
}

fn occurrences(lines: &[&str], pattern: &[&str]) -> (usize, usize) {
    if pattern.is_empty() || pattern.len() > lines.len() {
        return (0, 0);
    }
    let mut count = 0;
    let mut at = 0;
    if let [only] = pattern {
        for (i, line) in lines.iter().enumerate() {
            if line == only {
                count += 1;
                at = i;
            }
        }
        return (count, at);
    }

    let mut fallback = vec![0; pattern.len()];
    let mut matched = 0;
    for i in 1..pattern.len() {
        while matched != 0 && pattern[matched] != pattern[i] {
            matched = fallback[matched - 1];
        }
        matched += usize::from(pattern[matched] == pattern[i]);
        fallback[i] = matched;
    }
    matched = 0;
    for (i, line) in lines.iter().enumerate() {
        while matched != 0 && pattern[matched] != *line {
            matched = fallback[matched - 1];
        }
        matched += usize::from(pattern[matched] == *line);
        if matched == pattern.len() {
            count += 1;
            at = i + 1 - matched;
            matched = fallback[matched - 1];
        }
    }
    (count, at)
}

pub fn apply(text: &str, hunks: &[Hunk<'_>]) -> Result<String, String> {
    if hunks.is_empty() {
        return Ok(text.into());
    }
    let mut lines: Vec<&str> = text.lines().collect();
    let trailing = text.ends_with('\n') || text.is_empty();
    for hunk in hunks {
        let (count, at) = occurrences(&lines, &hunk.old);
        if count != 1 {
            return Err(format!(
                "hunk `{}` matches {count} places; include unique surrounding context",
                hunk.at,
            ));
        }
        lines.splice(at..at + hunk.old.len(), hunk.new.iter().copied());
    }
    let mut out = lines.join("\n");
    if trailing && !lines.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::string::string_regex;

    #[test]
    fn sections_context_and_moves_are_guest_owned() {
        let ops = parse("*** Begin Patch\n*** Add File: new\n+new\n*** Update File: old\n*** Move to: moved\n@@\n-old\n+updated\n keep\n*** Delete File: gone\n*** End Patch").unwrap();
        assert_eq!(ops.len(), 3);
        let Op::Update {
            destination, hunks, ..
        } = &ops[1]
        else {
            panic!("expected update");
        };
        assert_eq!(destination.as_deref(), Some("moved"));
        assert_eq!(apply("old\nkeep\n", hunks).unwrap(), "updated\nkeep\n");
        assert!(
            apply("old\nkeep\nold\nkeep\n", hunks)
                .unwrap_err()
                .contains("2 places")
        );
        assert!(apply("absent\n", hunks).unwrap_err().contains("0 places"));
    }

    #[test]
    fn hunk_text_keeps_significant_trailing_whitespace() {
        let ops = parse("*** Update File: file\n@@\n-old \t\n+new \t\n   \n").unwrap();
        let Op::Update { hunks, .. } = &ops[0] else {
            panic!("expected update");
        };
        assert_eq!(apply("old \t\n  \n", hunks).unwrap(), "new \t\n  \n");
        assert!(apply("old\n  \n", hunks).is_err());
    }

    #[test]
    fn malformed_or_unanchored_changes_are_not_guessed() {
        for text in [
            "",
            "*** Begin Patch\n*** End Patch",
            "*** Wat File: x",
            "*** Update File: x",
            "*** Update File: x\n@@\n+only",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
        assert_eq!(apply("a\r\nb", &[]).unwrap(), "a\r\nb");
    }

    #[test]
    fn generated_repetitive_context_counts_overlapping_windows() {
        fn sequence(bits: usize, len: usize) -> Vec<&'static str> {
            (0..len).map(|i| ["", "é"][bits >> i & 1]).collect()
        }
        for len in 0..=7 {
            for bits in 0..1 << len {
                let lines = sequence(bits, len);
                for n in 1..=5 {
                    for pattern_bits in 0..1 << n {
                        let pattern = sequence(pattern_bits, n);
                        let reference: Vec<_> = lines
                            .windows(n)
                            .enumerate()
                            .filter_map(|(i, lines)| (lines == pattern).then_some(i))
                            .collect();
                        let (count, at) = occurrences(&lines, &pattern);
                        assert_eq!(count, reference.len());
                        if let Some(last) = reference.last() {
                            assert_eq!(at, *last);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn later_hunks_match_the_result_of_earlier_hunks() {
        for end in ["", "\n", "\r\n"] {
            let text = format!("old\r\nkeep{end}");
            let ops =
                parse("*** Update File: file\n@@\n-old\n+stage\n@@\n-stage\n keep\n+new").unwrap();
            let Op::Update { hunks, .. } = &ops[0] else {
                panic!("expected update");
            };
            assert_eq!(
                apply(&text, hunks).unwrap(),
                format!("keep\nnew{}", if end.is_empty() { "" } else { "\n" })
            );
        }
    }

    proptest! {
        #[test]
        fn whole_file_hunks_match_a_line_model(
            lines in vec(string_regex("[a-z ]{0,8}").unwrap(), 0..12),
            replacement in vec(string_regex("[a-z ]{0,8}").unwrap(), 0..12),
            trailing in any::<bool>(),
        ) {
            let mut text = lines.join("\n");
            if trailing && !lines.is_empty() {
                text.push('\n');
            }
            let old: Vec<&str> = text.lines().collect();
            prop_assume!(!old.is_empty());
            let new: Vec<&str> = replacement.iter().map(String::as_str).collect();
            let hunk = Hunk { at: "@@", old, new };
            let mut expected = replacement.join("\n");
            if (text.ends_with('\n') || text.is_empty()) && !replacement.is_empty() {
                expected.push('\n');
            }
            prop_assert_eq!(apply(&text, &[hunk]).unwrap(), expected);
        }
    }
}
