use serde::Deserialize;
use std::fmt::Write as _;

use crate::guest::arguments as parse_arguments;

pub struct Section<'a> {
    pub name: String,
    pub title: &'a str,
    pub body: &'a str,
}

fn name_of(title: &str) -> String {
    let base = match title.strip_suffix(')') {
        Some(rest) => match rest.rfind(" (") {
            Some(at) => rest[..at].trim_end(),
            None => title,
        },
        None => title,
    };
    base.to_lowercase()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    section: Option<String>,
}

pub fn section_argument(arguments: &str) -> Result<Option<String>, String> {
    let args: Arguments = parse_arguments(arguments)?;
    Ok(args.section)
}

pub fn sections(text: &str) -> Vec<Section<'_>> {
    let mut offset = 0;
    let mut headings = text
        .split_inclusive('\n')
        .filter_map(move |line| {
            let at = offset;
            offset += line.len();
            line.strip_prefix("## ")
                .map(|title| (at, title.trim(), offset))
        })
        .peekable();
    let mut sections = Vec::new();
    while let Some((_, title, start)) = headings.next() {
        let end = headings.peek().map_or(text.len(), |next| next.0);
        sections.push(Section {
            name: name_of(title),
            title,
            body: &text[start..end],
        });
    }
    sections
}

fn append_section(
    out: &mut String,
    section: &Section<'_>,
    append_annotation: &mut impl FnMut(&str, &mut String),
) {
    let _ = write!(out, "## {}\n{}", section.title, section.body.trim_end());
    append_annotation(&section.name, out);
    out.truncate(out.trim_end().len());
}

pub fn answer(
    reference: &'static str,
    introduction: &str,
    asked: Option<&str>,
    mut append_annotation: impl FnMut(&str, &mut String),
) -> Result<String, String> {
    let asked = asked.unwrap_or_default().trim();
    let all = sections(reference);
    let names = || {
        all.iter()
            .map(|part| part.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = String::new();
    if asked.is_empty() {
        let _ = write!(
            out,
            "{introduction}, in these sections: {}.\nAsk for one by name to get just that one.",
            names()
        );
        for section in &all {
            out.push_str("\n\n");
            append_section(&mut out, section, &mut append_annotation);
        }
    } else if let Some(section) = all
        .iter()
        .find(|part| part.name.eq_ignore_ascii_case(asked))
    {
        append_section(&mut out, section, &mut append_annotation);
    } else {
        return Err(format!(
            "no section `{asked}`; the sections are: {}. Ask for one by name, or leave `section` out for all of them.",
            names()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decision_reference_in_a_heading_is_a_note_and_not_part_of_the_name() {
        let parts = sections("## Named launches (D184, D186)\nbody\n## Live teams\nmore\n");
        assert_eq!(parts[0].name, "named launches");
        assert_eq!(parts[0].title, "Named launches (D184, D186)");
        assert_eq!(parts[0].body, "body\n");
        assert_eq!(parts[1].name, "live teams");
        assert_eq!(parts[1].body, "more\n");
    }

    #[test]
    fn a_section_is_matched_by_its_name_however_it_is_typed() {
        let text = "## Runtime resource budgets (D145)\nrows\n";
        let alone = answer(
            text,
            "the guide",
            Some("RUNTIME RESOURCE BUDGETS"),
            |_, _| {},
        )
        .unwrap();
        assert!(
            alone.starts_with("## Runtime resource budgets (D145)\n"),
            "{alone}"
        );
        let all = answer(text, "the guide", None, |_, _| {}).unwrap();
        assert!(
            all.starts_with("the guide, in these sections: runtime resource budgets."),
            "{all}"
        );
        let unknown = answer(text, "the guide", Some("nope"), |_, _| {}).unwrap_err();
        assert!(
            unknown.contains("the sections are: runtime resource budgets."),
            "{unknown}"
        );
    }

    #[test]
    fn an_annotation_lands_inside_the_section_it_names() {
        let text = "## one\nfirst\n\n## two\nsecond\n";
        let out = answer(text, "the guide", Some("two"), |name, body| {
            if name == "two" {
                body.push_str("\nannotated");
            }
        })
        .unwrap();
        assert_eq!(out, "## two\nsecond\nannotated");
    }
}
