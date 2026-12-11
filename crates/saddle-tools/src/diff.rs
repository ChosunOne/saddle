use saddle_limits as budgets;
use similar::{ChangeTag, TextDiff};
use std::fmt::{self, Write as _};

struct Bounded {
    text: String,
    limit: usize,
}

impl fmt::Write for Bounded {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = self.limit - self.text.len();
        if text.len() <= room {
            self.text.push_str(text);
            return Ok(());
        }
        self.text.push_str(&text[..text.floor_char_boundary(room)]);
        Err(fmt::Error)
    }
}

pub fn lines(path: &str, old: &str, new: &str) -> String {
    if old == new {
        return String::new();
    }
    let diff = TextDiff::from_lines(old, new);
    let groups = diff.grouped_ops(3);
    if groups.is_empty() {
        return String::new();
    }
    let mut out = Bounded {
        text: String::new(),
        limit: budgets::diff_present_bytes(),
    };
    let rendered = (|| {
        writeln!(out, " 0 {path}")?;
        for (index, group) in groups.iter().enumerate() {
            if index > 0 {
                out.write_str("~\n")?;
            }
            for op in group {
                for change in diff.iter_changes(op) {
                    let (tag, number) = match change.tag() {
                        ChangeTag::Delete => ('-', change.old_index()),
                        ChangeTag::Insert => ('+', change.new_index()),
                        ChangeTag::Equal => (' ', change.new_index()),
                    };
                    let text = change.value().trim_end_matches(['\n', '\r']);
                    writeln!(out, "{tag}{} {text}", number.map_or(0, |n| n + 1))?;
                }
            }
        }
        Ok::<_, fmt::Error>(())
    })();
    if rendered.is_err() {
        let end = out.limit.saturating_sub(2).min(out.text.len());
        out.text.truncate(out.text.floor_char_boundary(end));
        out.text.push_str(if out.limit >= 2 { "~\n" } else { "~" });
    }
    out.text
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::sample::select;

    fn unicode_line() -> impl Strategy<Value = String> {
        let alphabet = prop_oneof![
            8 => select(vec![
                'a', 'b', 'c', '0', '1', ' ', '\t', '\r', '-', '+', 'é', 'ø', '🙂', '𐍈', '終',
            ]),
            1 => any::<char>().prop_filter("line breaks are added separately", |c| *c != '\n'),
        ];
        vec(alphabet, 0..24).prop_map(|chars| chars.into_iter().collect())
    }

    fn text_pair() -> impl Strategy<Value = (String, String)> {
        (
            vec(unicode_line(), 0..10),
            vec(unicode_line(), 0..4),
            any::<bool>(),
            any::<bool>(),
            0usize..10,
            0usize..4,
        )
            .prop_map(
                |(old_lines, replacement, old_trailing, new_trailing, at, delete)| {
                    let at = at.min(old_lines.len());
                    let delete = delete.min(old_lines.len() - at);
                    let mut new_lines = old_lines.clone();
                    new_lines.splice(at..at + delete, replacement);
                    let mut old = old_lines.join("\n");
                    if old_trailing && !old_lines.is_empty() {
                        old.push('\n');
                    }
                    let mut new = new_lines.join("\n");
                    if new_trailing && !new_lines.is_empty() {
                        new.push('\n');
                    }
                    (old, new)
                },
            )
    }

    fn unicode_path() -> impl Strategy<Value = String> {
        vec(select(vec!['a', 'b', '/', '_', '.', 'é', '🙂', '𐍈']), 1..20)
            .prop_map(|chars| chars.into_iter().collect())
    }

    #[test]
    fn even_a_tiny_configured_diff_budget_is_respected() {
        let limits = budgets::Budgets {
            diff_present_bytes: 1,
            ..budgets::Budgets::default()
        };
        budgets::using(&limits, || assert_eq!(lines("file", "", "changed"), "~"));
    }

    #[test]
    fn distant_edits_have_native_minimal_hunks_not_one_large_replacement() {
        let old: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let new = old
            .replace("line 5\n", "line five\n")
            .replace("line 18\n", "");
        assert_eq!(
            lines("file", &old, &new),
            " 0 file\n 2 line 2\n 3 line 3\n 4 line 4\n-5 line 5\n+5 line five\n 6 line 6\n 7 line 7\n 8 line 8\n~\n 15 line 15\n 16 line 16\n 17 line 17\n-18 line 18\n 18 line 19\n 19 line 20\n"
        );
        assert_eq!(lines("file", "same\n", "same\n"), "");
        assert_eq!(
            lines("file", "", "new\nfile\n"),
            " 0 file\n+1 new\n+2 file\n"
        );
    }

    #[test]
    fn generated_bounds_match_the_unbounded_render_then_cut() {
        let uncapped = budgets::Budgets {
            diff_present_bytes: 4096,
            ..budgets::Budgets::default()
        };
        for seed in 0..9 {
            let from: String = (0..25).map(|i| format!("{i} début🙂\r\n")).collect();
            let to = from
                .replace(&format!("{seed} début🙂\r\n"), "préfixe𐍈 é\n")
                .replace(&format!("{} début🙂\r\n", seed + 12), "終");
            let path = "🙂/élève𐍈.rs";
            let full = budgets::using(&uncapped, || lines(path, &from, &to));
            for cap in 1..=full.len() + 1 {
                let limits = budgets::Budgets {
                    diff_present_bytes: cap,
                    ..uncapped.clone()
                };
                let expect = if cap >= full.len() {
                    full.clone()
                } else if cap == 1 {
                    "~".into()
                } else {
                    format!("{}~\n", &full[..full.floor_char_boundary(cap - 2)])
                };
                assert_eq!(budgets::using(&limits, || lines(path, &from, &to)), expect);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]
        #[test]
        fn generated_diffs_stay_within_budget_and_match_the_unbounded_cut(
            (old, new) in text_pair(),
            path in unicode_path(),
            cap_seed in 0usize..=4096,
        ) {
            let uncapped = budgets::Budgets {
                diff_present_bytes: 1 << 20,
                ..budgets::Budgets::default()
            };
            let full = budgets::using(&uncapped, || lines(&path, &old, &new));
            let cap = 1 + cap_seed % (full.len() + 2);
            let limits = budgets::Budgets {
                diff_present_bytes: cap,
                ..budgets::Budgets::default()
            };
            let actual = budgets::using(&limits, || lines(&path, &old, &new));
            let expected = if cap >= full.len() {
                full.clone()
            } else if cap == 1 {
                "~".into()
            } else {
                format!("{}~\n", &full[..full.floor_char_boundary(cap - 2)])
            };
            prop_assert!(
                actual.len() <= cap,
                "output of {} bytes exceeds budget {}",
                actual.len(),
                cap
            );
            prop_assert_eq!(
                actual,
                expected,
                "path={:?}, old={:?}, new={:?}, cap={}",
                path,
                old,
                new,
                cap
            );
        }
    }
}
