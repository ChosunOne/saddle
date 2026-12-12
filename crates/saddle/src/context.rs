use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use saddle_cap::Principal;
use saddle_policy::Kind;
use saddle_policy::audit::sha256_hex;
use serde_json::json;

use crate::config::ContextConfig;
use crate::file_read::read_text;
use crate::paths::Paths;
use crate::session::Session;

pub const MAX_FILE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    pub label: String,
    pub text: String,
}

fn escaped_attribute(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn render(file: &ContextFile, cfg: &ContextConfig) -> String {
    let body = file.text.trim_end();
    match cfg.model_file_name(&file.label) {
        Some(name) => format!(
            "<instructions file=\"{}\">\n{body}\n</instructions>",
            escaped_attribute(name)
        ),
        None => format!("<instructions>\n{body}\n</instructions>"),
    }
}

pub(crate) fn home() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), home()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

pub(crate) fn label_of(path: &Path) -> String {
    match home().and_then(|h| path.strip_prefix(h).ok().map(Path::to_owned)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

pub(crate) fn cap(mut text: String) -> String {
    if text.len() > MAX_FILE_BYTES {
        let mut cut = MAX_FILE_BYTES;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let total = text.len();
        text.truncate(cut);
        text.push_str(&format!("\n[cut at {cut} of {total} bytes]"));
    }
    text
}

pub fn global_file(cfg: &ContextConfig, paths: &Paths) -> Option<PathBuf> {
    let agents = match cfg.global.as_deref() {
        Some("") => return None,
        Some(p) => expand(p),
        None => paths.config.join("AGENTS.md"),
    };
    if agents.is_file() {
        return Some(agents);
    }
    let claude = home()?.join(".claude/CLAUDE.md");
    (cfg.claude_fallback.unwrap_or(true) && claude.is_file()).then_some(claude)
}

pub(crate) fn directories(workspace: &Path, start: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::new()];
    if let Ok(rel) = start.strip_prefix(workspace) {
        let mut at = PathBuf::new();
        for part in rel.components() {
            at.push(part);
            dirs.push(at.clone());
        }
    }
    dirs
}

pub fn load(
    session: &mut Session,
    cfg: &ContextConfig,
    paths: &Paths,
) -> Result<(Vec<ContextFile>, Vec<String>)> {
    let mut files = Vec::new();
    let mut notes = Vec::new();
    if let Some(path) = global_file(cfg, paths) {
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        files.push(ContextFile {
            label: label_of(&path),
            text: cap(text),
        });
    }
    let workspace = session.setup.workspace.clone();
    let fallback = cfg.claude_fallback.unwrap_or(true);
    for dir in directories(&workspace, &session.setup.start) {
        let exists = |name: &str| workspace.join(&dir).join(name).symlink_metadata().is_ok();
        let main = if exists("AGENTS.md") {
            Some("AGENTS.md")
        } else if fallback && exists("CLAUDE.md") {
            Some("CLAUDE.md")
        } else {
            None
        };
        let local = exists("AGENTS.local.md").then_some("AGENTS.local.md");
        for name in main.into_iter().chain(local) {
            let rel = dir.join(name);
            let raw = workspace.join(&rel).display().to_string();
            let label = rel.display().to_string();
            match read_text(session, &raw)? {
                Ok(text) => files.push(ContextFile {
                    label,
                    text: cap(text),
                }),
                Err(out) => notes.push(format!("{label} was not loaded: {}", out.content)),
            }
        }
    }
    let record: Vec<_> = files
        .iter()
        .map(|f| json!({ "file": f.label, "bytes": f.text.len(), "sha256": sha256_hex(f.text.as_bytes()) }))
        .collect();
    session
        .audit
        .event(
            Kind::Context,
            Some(&Principal::Agent),
            None,
            None,
            json!({ "files": record }),
            format!(
                "{} instruction files added to the system prompt",
                files.len()
            ),
        )
        .context("writing the audit log")?;
    Ok((files, notes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ContextFileName;
    use std::fs;

    #[test]
    fn directories_run_from_the_root_down_to_the_start() {
        let dirs = directories(Path::new("/ws"), Path::new("/ws/crates/saddle"));
        assert_eq!(
            dirs,
            [
                PathBuf::new(),
                PathBuf::from("crates"),
                PathBuf::from("crates/saddle")
            ]
        );
        assert_eq!(
            directories(Path::new("/ws"), Path::new("/ws")),
            [PathBuf::new()]
        );
    }

    #[test]
    fn instruction_tags_can_rename_or_hide_the_file() {
        let file = ContextFile {
            label: "crates/AGENTS.md".into(),
            text: "be terse\n".into(),
        };
        assert_eq!(
            render(&file, &ContextConfig::default()),
            "<instructions file=\"crates/AGENTS.md\">\nbe terse\n</instructions>"
        );
        let named = ContextConfig {
            file_name: Some(ContextFileName::Name("Project \"rules\"".into())),
            ..ContextConfig::default()
        };
        assert_eq!(
            render(&file, &named),
            "<instructions file=\"Project &quot;rules&quot;\">\nbe terse\n</instructions>"
        );
        let hidden = ContextConfig {
            file_name: Some(ContextFileName::Shown(false)),
            ..ContextConfig::default()
        };
        assert_eq!(
            render(&file, &hidden),
            "<instructions>\nbe terse\n</instructions>"
        );
    }

    #[test]
    fn long_files_are_cut_with_a_note() {
        let text = cap("é".repeat(MAX_FILE_BYTES));
        assert!(text.ends_with(&format!("of {} bytes]", 2 * MAX_FILE_BYTES)));
    }

    #[test]
    fn the_global_file_and_its_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            state: dir.path().join("state"),
            config: dir.path().join("config"),
        };
        fs::create_dir_all(&paths.config).unwrap();
        let off = ContextConfig {
            global: Some(String::new()),
            claude_fallback: None,
            ..ContextConfig::default()
        };
        assert_eq!(global_file(&off, &paths), None);
        fs::write(paths.config.join("AGENTS.md"), "be terse").unwrap();
        let default = ContextConfig::default();
        assert_eq!(
            global_file(&default, &paths),
            Some(paths.config.join("AGENTS.md"))
        );
        let elsewhere = dir.path().join("mine.md");
        fs::write(&elsewhere, "x").unwrap();
        let custom = ContextConfig {
            global: Some(elsewhere.display().to_string()),
            claude_fallback: Some(false),
            ..ContextConfig::default()
        };
        assert_eq!(global_file(&custom, &paths), Some(elsewhere));
    }
}
