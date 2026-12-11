use std::cell::RefCell;

use globset::{Candidate, Glob, GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};

pub const FILES: &[&str] = &[".gitignore", ".ignore", ".fdignore"];

thread_local! {
    static MATCHES: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

struct Rule {
    glob: Glob,
    negate: bool,
    dir_only: bool,
}

enum Matcher {
    Set(GlobSet),
    Linear(Vec<GlobMatcher>),
}

pub struct Rules {
    rules: Vec<Rule>,
    matcher: Matcher,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            matcher: Matcher::Set(GlobSet::empty()),
        }
    }
}

impl Rules {
    pub fn add(&mut self, text: &str, base: &str) {
        let before = self.rules.len();
        for line in text.lines() {
            if let Some(rule) = parse_rule(line, base) {
                self.rules.push(rule);
            }
        }
        if self.rules.len() != before {
            self.rebuild();
        }
    }

    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        let candidate = Candidate::new(rel);
        match &self.matcher {
            Matcher::Set(set) => MATCHES.with(|matches| {
                let mut matches = matches.borrow_mut();
                set.matches_candidate_into(&candidate, &mut matches);
                matches
                    .iter()
                    .rev()
                    .find_map(|index| self.decides(*index, is_dir))
                    .unwrap_or(false)
            }),
            Matcher::Linear(matchers) => matchers
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, glob)| {
                    let rule = &self.rules[index];
                    ((!rule.dir_only || is_dir) && glob.is_match_candidate(&candidate))
                        .then_some(!rule.negate)
                })
                .unwrap_or(false),
        }
    }

    fn decides(&self, index: usize, is_dir: bool) -> Option<bool> {
        let rule = self.rules.get(index)?;
        (!rule.dir_only || is_dir).then_some(!rule.negate)
    }

    fn rebuild(&mut self) {
        let mut builder = GlobSetBuilder::new();
        for rule in &self.rules {
            builder.add(rule.glob.clone());
        }
        self.matcher = match builder.build() {
            Ok(set) => Matcher::Set(set),
            Err(_) => Matcher::Linear(
                self.rules
                    .iter()
                    .map(|rule| rule.glob.compile_matcher())
                    .collect(),
            ),
        };
    }
}

fn parse_rule(line: &str, base: &str) -> Option<Rule> {
    let line = trim_unescaped_spaces(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (negate, line) = if let Some(rest) = line.strip_prefix('!') {
        (true, rest)
    } else if line.starts_with("\\!") || line.starts_with("\\#") {
        (false, &line[1..])
    } else {
        (false, line)
    };
    let (dir_only, line) = match line.strip_suffix('/') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let anchored = line.contains('/');
    let line = line.trim_start_matches('/');
    if line.is_empty() {
        return None;
    }
    let mut pattern = String::new();
    if !base.is_empty() {
        pattern.push_str(&globset::escape(&base.replace('\\', "\\\\")));
        pattern.push('/');
    }
    if !anchored {
        pattern.push_str("**/");
    }
    pattern.push_str(line);
    let glob = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .ok()?;
    Some(Rule {
        glob,
        negate,
        dir_only,
    })
}

fn trim_unescaped_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0;
        let mut index = end - 1;
        while index > 0 && bytes[index - 1] == b'\\' {
            backslashes += 1;
            index -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::strategy::Strategy;
    use std::time::Instant;

    #[test]
    fn anchoring_negation_depth_and_directory_only() {
        let mut r = Rules::default();
        r.add("*.log\n/root.txt\n!keep.log\nbuild/\nsub/*.txt\n", "");

        assert!(r.ignored("src/deep/x.log", false));
        assert!(!r.ignored("keep.log", false), "a later ! wins");
        assert!(r.ignored("root.txt", false));
        assert!(!r.ignored("src/root.txt", false));
        assert!(r.ignored("a/build", true));
        assert!(!r.ignored("a/build", false));
        assert!(r.ignored("sub/x.txt", false));
        assert!(!r.ignored("other/sub/x.txt", false));
    }

    #[test]
    fn a_rule_from_a_subdirectory_is_prefixed() {
        let mut r = Rules::default();
        r.add("*.tmp\n", "");
        r.add("!keep.tmp\n", "crates");
        assert!(r.ignored("crates/x.tmp", false));
        assert!(r.ignored("x.tmp", false));
        assert!(!r.ignored("crates/deep/keep.tmp", false));
        assert!(r.ignored("other/keep.tmp", false));
        assert!(!r.ignored("other/x.rs", false));
    }

    #[test]
    fn comments_blank_lines_and_escapes() {
        let mut r = Rules::default();
        r.add("# a comment\n\n   \n", "");
        assert!(r.rules.is_empty(), "no rules from comments or blanks");
        let mut r = Rules::default();
        r.add("\\#literal\n\\!bang\n", "");
        assert!(r.ignored("#literal", false));
        assert!(
            r.ignored("!bang", false),
            "an escaped ! is a literal pattern"
        );
    }

    #[test]
    fn spaces_follow_gitignore_rules() {
        let mut r = Rules::default();
        r.add(" foo\nbar\\ \nbaz \nqux\\  \n #hash\n", "");
        assert!(r.ignored(" foo", false));
        assert!(!r.ignored("foo", false));
        assert!(r.ignored("bar ", false));
        assert!(!r.ignored("bar", false));
        assert!(r.ignored("baz", false));
        assert!(!r.ignored("baz ", false));
        assert!(r.ignored("qux ", false));
        assert!(!r.ignored("qux  ", false));
        assert!(r.ignored(" #hash", false));
        assert!(!r.ignored("#hash", false));
    }

    #[test]
    fn metacharacters_in_a_base_directory_are_literal() {
        let mut r = Rules::default();
        r.add("*.tmp\n", "odd[*]?");
        assert!(r.ignored("odd[*]?/file.tmp", false));
        assert!(!r.ignored("oddX/file.tmp", false));
        assert!(!r.ignored("odd*/file.tmp", false));

        let mut r = Rules::default();
        r.add("*.tmp\n", "back\\slash");
        assert!(r.ignored("back\\slash/file.tmp", false));
        assert!(!r.ignored("back/slash/file.tmp", false));
    }

    fn reference_trim(line: &str) -> &str {
        let mut chars: Vec<char> = line.chars().collect();
        while chars.last() == Some(&' ') {
            let backslashes = chars[..chars.len() - 1]
                .iter()
                .rev()
                .take_while(|ch| **ch == '\\')
                .count();
            if backslashes % 2 == 1 {
                break;
            }
            chars.pop();
        }
        let bytes: usize = chars.iter().map(|ch| ch.len_utf8()).sum();
        &line[..bytes]
    }

    fn naive(rules: &Rules, rel: &str, is_dir: bool) -> bool {
        let candidate = Candidate::new(rel);
        rules
            .rules
            .iter()
            .rev()
            .find(|rule| {
                (!rule.dir_only || is_dir)
                    && rule.glob.compile_matcher().is_match_candidate(&candidate)
            })
            .is_some_and(|rule| !rule.negate)
    }

    fn text() -> impl Strategy<Value = String> {
        vec(
            prop::sample::select(vec![
                ' ', '\\', 'a', 'b', '#', '!', '/', '*', '[', ']', '{', '}', '?', '\t', 'é', '🙂',
            ]),
            0..32,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    fn path() -> impl Strategy<Value = String> {
        vec(
            prop::sample::select(vec![
                'a', 'b', ' ', '\\', '#', '!', '/', '*', '[', ']', '{', '}', '?', '.', 'é',
            ]),
            0..24,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn many_rules_benchmark() {
        let text: String = (0..500)
            .map(|index| format!("dir{index}/**/*.tmp\n!keep{index}.tmp\n"))
            .collect();
        let paths: Vec<String> = (0..20_000)
            .map(|index| format!("dir{}/file{index}.tmp", index % 500))
            .collect();
        let mut rules = Rules::default();
        rules.add(&text, "");
        let linear: Vec<_> = rules
            .rules
            .iter()
            .map(|rule| (rule.glob.compile_matcher(), rule.negate, rule.dir_only))
            .collect();
        let started = Instant::now();
        let mut expected = 0;
        for path in &paths {
            let candidate = Candidate::new(path);
            expected += usize::from(
                linear
                    .iter()
                    .rev()
                    .find(|(glob, _, dir_only)| {
                        (!dir_only || false) && glob.is_match_candidate(&candidate)
                    })
                    .is_some_and(|(_, negate, _)| !negate),
            );
        }
        let linear_time = started.elapsed();
        let started = Instant::now();
        let mut actual = 0;
        for path in &paths {
            actual += usize::from(rules.ignored(path, false));
        }
        let combined_time = started.elapsed();
        assert_eq!(actual, expected);
        eprintln!(
            "{} paths x {} rules: linear {linear_time:?}, combined {combined_time:?}",
            paths.len(),
            rules.rules.len()
        );
    }

    proptest! {
        #[test]
        fn trailing_space_handling_matches_a_character_reference(line in text()) {
            let actual = trim_unescaped_spaces(&line);
            prop_assert_eq!(actual, reference_trim(&line));
            prop_assert!(line.starts_with(actual));
            prop_assert_eq!(trim_unescaped_spaces(actual), actual);
        }

        #[test]
        fn combined_matching_agrees_with_the_linear_reference(
            lines in vec(text(), 0..20),
            base in path(),
            paths in vec(path(), 0..30),
            is_dir in any::<bool>(),
        ) {
            let mut rules = Rules::default();
            rules.add(&lines.join("\n"), &base);
            for path in paths {
                prop_assert_eq!(rules.ignored(&path, is_dir), naive(&rules, &path, is_dir));
            }
        }
    }
}
