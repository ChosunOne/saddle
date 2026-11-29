use std::fmt::Write as _;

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

pub fn sections(text: &'static str) -> Vec<Section<'static>> {
    let mut headings: Vec<(usize, &'static str, usize)> = Vec::new();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if let Some(title) = line.strip_prefix("## ") {
            headings.push((at, title.trim(), at + line.len()));
        }
        at += line.len();
    }
    let mut out = Vec::new();
    for index in 0..headings.len() {
        let (_, title, body_at) = headings[index];
        let end = headings.get(index + 1).map_or(text.len(), |next| next.0);
        out.push(Section {
            name: name_of(title),
            title,
            body: &text[body_at..end],
        });
    }
    out
}

pub fn answer(
    reference: &'static str,
    introduction: &str,
    asked: Option<&str>,
    mut annotate: impl FnMut(&str, &mut String),
) -> Result<String, String> {
    let asked = asked.unwrap_or_default().trim();
    let all = sections(reference);
    let names: Vec<&str> = all.iter().map(|part| part.name.as_str()).collect();
    let wanted: Vec<&Section> = if asked.is_empty() {
        all.iter().collect()
    } else {
        match all
            .iter()
            .find(|part| part.name.eq_ignore_ascii_case(asked))
        {
            Some(part) => vec![part],
            None => {
                return Err(format!(
                    "no section `{asked}`; the sections are: {}. Ask for one by name, or leave `section` out for all of them.",
                    names.join(", ")
                ));
            }
        }
    };
    let mut parts: Vec<String> = Vec::new();
    for part in wanted {
        let mut text = format!("## {}\n{}", part.title, part.body.trim_end());
        annotate(&part.name, &mut text);
        parts.push(text.trim_end().to_owned());
    }
    let mut out = String::new();
    if asked.is_empty() {
        let _ = write!(
            out,
            "{introduction}, in these sections: {}.\nAsk for one by name to get just that one.\n\n",
            names.join(", ")
        );
    }
    out.push_str(&parts.join("\n\n"));
    Ok(out.trim_end().to_owned())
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
