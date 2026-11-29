use serde::Deserialize;

#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, Output, Tool};
#[cfg(target_arch = "wasm32")]
use serde_json::json;

use crate::reference;

const GUIDE: &str = include_str!("../../../docs/plugins.md");

#[cfg(any(target_arch = "wasm32", test))]
const SECTIONS: &[&str] = &[
    "using the shipped tools",
    "command filesystem defaults",
    "named launches",
    "background shell work",
    "per-call timeouts",
    "build and delivery",
    "mutation behavior and diffs",
    "other tool contracts",
    "result provenance and presentation",
    "explicit third-party plugins",
    "harness hooks and custom events",
    "typed extension capabilities",
    "workspace overrides",
    "runtime resource budgets",
    "validation and remaining boundaries",
    "live teams",
];

pub struct PluginHelp;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    section: Option<String>,
}

pub fn answer_arguments(arguments: &str) -> Result<String, String> {
    let args: Arguments =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    answer(args.section.as_deref())
}

pub fn answer(section: Option<&str>) -> Result<String, String> {
    reference::answer(
        GUIDE,
        "saddle's guide to building a plugin or a shipped tool",
        section,
        |_, _| {},
    )
}

#[cfg(target_arch = "wasm32")]
impl Tool for PluginHelp {
    fn describe() -> Definition {
        Definition {
            name: "plugin_help".into(),
            description: "Read saddle's own guide to building a plugin or a shipped tool: the \
                          component and manifest contract, the SDK and WIT to build against, how a \
                          component is componentized and installed, the scopes and grants it may \
                          ask for, the mutation, diff and presentation contracts, hooks and the \
                          typed extension capabilities, and the budgets it runs under. Use it \
                          before writing or changing a guest, and answer with the interface, \
                          manifest key or command it names rather than a guess. It reads no file \
                          of yours: the guide is compiled into this guest, which holds no \
                          authority."
                .into(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "section":{"type":"string","enum":SECTIONS,"description":"one section by name, from the enum; omitted returns all of them"}
                },
                "additionalProperties":false
            })
            .to_string(),
        }
    }

    fn invoke(arguments: String) -> Output {
        match answer_arguments(&arguments) {
            Ok(text) => Output {
                text,
                is_error: false,
            },
            Err(text) => Output {
                text,
                is_error: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn the_guide_has_exactly_the_sections_the_schema_names() {
        let sections = reference::sections(GUIDE);
        let found: BTreeSet<&str> = sections
            .iter()
            .map(|section| section.name.as_str())
            .collect();
        let expected: BTreeSet<&str> = SECTIONS.iter().copied().collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn a_section_is_answered_alone_and_an_unknown_one_lists_the_rest() {
        let all = answer(None).unwrap();
        assert!(
            all.starts_with("saddle's guide to building a plugin"),
            "{all}"
        );
        let lower = all.to_lowercase();
        for name in SECTIONS {
            assert!(lower.contains(&format!("## {name}")), "{name} is missing");
        }
        let install = answer(Some("explicit third-party plugins")).unwrap();
        assert!(install.starts_with("## Explicit third-party plugins\n"));
        assert!(install.contains("saddle plugin install"));
        assert!(
            !install.contains("## Live teams"),
            "a later section does not leak in"
        );
        let unknown = answer(Some("nonsense")).unwrap_err();
        assert!(unknown.contains("the sections are:"), "{unknown}");
    }

    #[test]
    fn a_heading_carries_its_decision_numbers_but_is_asked_for_without_them() {
        let budget = answer(Some("runtime resource budgets")).unwrap();
        assert!(
            budget.starts_with("## Runtime resource budgets (D145)\n"),
            "{budget}"
        );
    }

    #[test]
    fn invalid_arguments_are_refused_before_anything_is_answered() {
        assert!(answer_arguments("{}").is_ok());
        for arguments in [r#"{"section":1}"#, r#"{"other":"agent"}"#] {
            assert!(answer_arguments(arguments).is_err(), "{arguments}");
        }
    }
}
