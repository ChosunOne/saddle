pub mod ask;
pub mod bash;
pub mod config_help;
#[cfg(any(target_arch = "wasm32", test))]
pub mod decide;
mod diff;
pub mod fetch;
pub mod goal;
mod guest;
pub mod listing;
pub mod mutation;
mod pagination;
mod patch;
pub mod plugin_help;
mod reference;
#[cfg(target_arch = "wasm32")]
pub mod run_binary;
#[cfg(any(target_arch = "wasm32", test))]
pub mod saddle_check;
pub mod search;
pub mod tasks;
pub mod transcript;
#[cfg(any(target_arch = "wasm32", test))]
pub mod turn_status;
pub mod websearch;
pub use pagination::read_with;

use saddle_limits as budgets;
use saddle_sdk::ImageInfo;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::configure_limits;
#[cfg(target_arch = "wasm32")]
use saddle_sdk::failure_message;
use serde::Deserialize;

#[cfg(target_arch = "wasm32")]
use saddle_sdk::{Definition, FilePath, Output, Tool, emit_image, read_range, resolve_path};
#[cfg(target_arch = "wasm32")]
use serde_json::{Value, json};

const CHUNK_BYTES: u32 = 8192;

pub struct Read;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default = "workspace")]
    root: String,
    path: String,
    #[serde(default)]
    format: ReadFormat,
    #[serde(default = "first_line")]
    offset: u64,
    #[serde(default = "page_lines")]
    limit: u64,
}

#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ReadFormat {
    #[default]
    Text,
    Image,
}

fn workspace() -> String {
    "workspace".into()
}
fn first_line() -> u64 {
    1
}
fn page_lines() -> u64 {
    budgets::read_page_lines() as u64
}

#[cfg(target_arch = "wasm32")]
impl Tool for Read {
    fn describe() -> Definition {
        Definition {
            name: "read".into(),
            description: "read a file allowed by this plugin's runtime filesystem permissions in the explicitly selected format. Format defaults to text (UTF-8); use image for PNG/JPEG/GIF/WebP attachments. No automatic detection or fallback between modes. Path is workspace-relative, absolute or home-relative unless root is provided. Offset is a 1-based text line; text pages have at most the configured line and byte budgets with total/continuation notes. Text scan and image byte budgets are host-configurable.".into(),
            input_schema: json!({
                "type":"object", "properties": {
                    "root":{"type":"string"}, "path":{"type":"string"},
                    "format":{"type":"string","enum":["text","image"],"default":"text"},
                    "offset":{"type":"integer","minimum":1},
                    "limit":{"type":"integer","minimum":1}
                }, "required":["path"], "additionalProperties":false
            }).to_string(),
        }
    }

    fn invoke(arguments: String) -> Output {
        if let Err(text) = configure_limits() {
            return Output {
                text,
                is_error: true,
            };
        }
        let arguments = match normalize_path(&arguments, None) {
            Ok(arguments) => arguments,
            Err(text) => {
                return Output {
                    text,
                    is_error: true,
                };
            }
        };
        let result = read_with_media(
            &arguments,
            |root, path, offset, limit| {
                read_range(
                    &FilePath {
                        root: root.into(),
                        relative: path.into(),
                    },
                    offset,
                    limit,
                )
                .map(|chunk| (chunk.bytes, chunk.eof))
                .map_err(failure_message)
            },
            |name, bytes| emit_image(name, bytes),
        );
        match result {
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

#[cfg(target_arch = "wasm32")]
fn normalize_path(arguments: &str, default: Option<&str>) -> Result<String, String> {
    normalize_path_value(arguments, default).map(|arguments| arguments.to_string())
}

#[cfg(target_arch = "wasm32")]
fn normalize_path_value(arguments: &str, default: Option<&str>) -> Result<Value, String> {
    let mut arguments: Value =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    let object = arguments
        .as_object_mut()
        .ok_or("arguments must be an object")?;
    if !object.contains_key("root") {
        let path = object
            .get("path")
            .and_then(Value::as_str)
            .or(default)
            .ok_or("missing string field `path`")?;
        let path = resolve_path(path).map_err(failure_message)?;
        object.insert("root".into(), json!(path.root));
        object.insert("path".into(), json!(path.relative));
    }
    Ok(arguments)
}

pub fn read_with_media(
    arguments: &str,
    mut read: impl FnMut(&str, &str, u64, u32) -> Result<(Vec<u8>, bool), String>,
    mut emit: impl FnMut(&str, &[u8]) -> Result<ImageInfo, String>,
) -> Result<String, String> {
    let args: Arguments =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    if args.format == ReadFormat::Text {
        return pagination::read_text(&args, read);
    }
    if args.offset == 0 || args.limit == 0 {
        return Err("offset and limit must be positive integers".into());
    }
    let head_bytes = (CHUNK_BYTES as usize)
        .min(budgets::range_bytes())
        .min(budgets::image_bytes());
    let (mut bytes, mut eof) = read(&args.root, &args.path, 0, head_bytes as u32)?;
    if bytes.len() > head_bytes || (bytes.is_empty() && !eof) {
        return Err("invalid reply from range service".into());
    }
    while !eof {
        let want = budgets::image_bytes()
            .saturating_sub(bytes.len())
            .min(budgets::range_bytes()) as u32;
        if want == 0 {
            return Err("image is over the 5120 KiB limit".into());
        }
        let (chunk, end) = read(&args.root, &args.path, bytes.len() as u64, want)?;
        if chunk.len() > want as usize || (chunk.is_empty() && !end) {
            return Err("invalid reply from range service".into());
        }
        bytes.extend_from_slice(&chunk);
        eof = end;
    }
    let name = args.path.rsplit('/').next().unwrap_or("image");
    let info = emit(name, &bytes)?;
    Ok(format!(
        "{} is an image: {}×{}, {}",
        args.path, info.width, info.height, info.media_type
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(bytes: &[u8], arguments: &str) -> Result<String, String> {
        read_with(arguments, |root, path, offset, limit| {
            assert_eq!(root, "workspace");
            assert_eq!(path, "file");
            let start = (offset as usize).min(bytes.len());
            let end = (start + limit as usize).min(bytes.len());
            Ok((bytes[start..end].to_vec(), end == bytes.len()))
        })
    }

    #[test]
    fn paging_scan_and_range_budgets_are_runtime_inputs_not_compiled_ceilings() {
        let original = budgets::current();
        let one = budgets::Budgets {
            read_page_lines: 1,
            range_bytes: 2,
            ..original.clone()
        };
        budgets::using(&one, || {
            let text = page(b"one\ntwo\n", r#"{"path":"file"}"#).unwrap();
            assert!(text.starts_with("one\n"), "{text}");
            assert!(text.contains("offset=2"));
        });
        let two = budgets::Budgets {
            read_page_lines: 2,
            range_bytes: 2,
            ..original.clone()
        };
        budgets::using(&two, || {
            assert_eq!(
                page(b"one\ntwo\n", r#"{"path":"file"}"#).unwrap(),
                "one\ntwo\n"
            )
        });
        let small_scan = budgets::Budgets {
            read_scan_bytes: 5,
            ..original.clone()
        };
        budgets::using(&small_scan, || {
            assert!(
                page(b"one\ntwo\n", r#"{"path":"file"}"#)
                    .unwrap_err()
                    .contains("configured scan limit")
            )
        });
        assert_eq!(budgets::current(), original);
    }

    #[test]
    fn whole_text_and_trailing_newlines_are_preserved() {
        for text in ["a\nb\n", "a\nb", "αβ\r\nlast\n"] {
            assert_eq!(page(text.as_bytes(), r#"{"path":"file"}"#).unwrap(), text);
        }
    }

    #[test]
    fn line_selection_and_continuation_are_guest_owned() {
        let text = page(
            b"one\ntwo\nthree\nfour\n",
            r#"{"path":"file","offset":2,"limit":2}"#,
        )
        .unwrap();
        assert!(text.starts_with("two\nthree\n"));
        assert!(text.contains("offset=4"));
        assert_eq!(
            page(b"one\ntwo", r#"{"path":"file","offset":2}"#).unwrap(),
            "two"
        );
    }

    #[test]
    fn pages_cross_host_chunks_without_losing_partial_lines_or_utf8() {
        let text = format!("{}é\nlast\n", "x".repeat(CHUNK_BYTES as usize - 1));
        assert_eq!(page(text.as_bytes(), r#"{"path":"file"}"#).unwrap(), text);
        let large = "hello\n".repeat(20_000);
        assert!(
            page(
                large.as_bytes(),
                r#"{"path":"file","offset":15000,"limit":1}"#
            )
            .unwrap()
            .starts_with("hello\n\n[showing")
        );
    }

    #[test]
    fn bounds_binary_errors_empty_files_and_invalid_arguments() {
        let text = page(
            "é".repeat(budgets::read_page_bytes()).as_bytes(),
            r#"{"path":"file"}"#,
        )
        .unwrap();
        assert!(text.len() < 64 * 1024);
        assert!(text.contains("bytes; the first"));
        assert!(page(b"\xff", r#"{"path":"file"}"#).is_err());
        assert!(page(b"a\0b", r#"{"path":"file"}"#).is_err());
        assert_eq!(
            page(b"", r#"{"path":"file"}"#).unwrap(),
            "\n\nthe file is empty"
        );
        for args in [
            r#"{"path":"file","limit":0}"#,
            r#"{"path":"file","offset":-1}"#,
            r#"{"path":"file","offset":0}"#,
            r#"{"path":"file","extra":true}"#,
        ] {
            assert!(page(b"text", args).is_err());
        }
    }

    #[test]
    fn exact_byte_and_line_caps_do_not_skip_the_next_line() {
        let text = format!("{}\ntail\n", "a".repeat(budgets::read_page_bytes() - 1));
        let out = page(text.as_bytes(), r#"{"path":"file"}"#).unwrap();
        assert!(out.contains("offset=2"));
        assert!(!out.contains("truncated"));
        let out = page(
            "a\n".repeat(4000).as_bytes(),
            r#"{"path":"file","limit":9999}"#,
        )
        .unwrap();
        assert!(out.contains("offset=2001"));
    }

    #[test]
    fn scanning_and_host_replies_are_bounded_and_failures_are_preserved() {
        let out = page(
            &vec![b'x'; budgets::read_scan_bytes() as usize + 1],
            r#"{"path":"file","offset":2}"#,
        );
        assert!(out.unwrap_err().contains("configured scan limit"));
        assert!(read_with(r#"{"path":"file"}"#, |_, _, _, _| Ok((Vec::new(), false))).is_err());
        assert!(
            read_with(r#"{"path":"file"}"#, |_, _, _, _| Ok((
                vec![b'x'; 65537],
                true
            )))
            .is_err()
        );
        let out = read_with(r#"{"root":"scratch","path":"file"}"#, |root, _, _, _| {
            assert_eq!(root, "scratch");
            Err("denied by host".into())
        });
        assert_eq!(out.unwrap_err(), "denied by host");
    }

    #[test]
    fn format_is_explicit_defaults_to_text_and_never_falls_back() {
        for arguments in [
            r#"{"path":"notes.png"}"#,
            r#"{"path":"notes.png","format":"text"}"#,
        ] {
            let text = read_with_media(
                arguments,
                |_, _, _, _| Ok((b"GIF89a is also a valid text prefix\n".to_vec(), true)),
                |_, _| panic!("text mode must never emit an image"),
            )
            .unwrap();
            assert_eq!(text, "GIF89a is also a valid text prefix\n");
        }
        let error = read_with_media(
            r#"{"path":"picture.png"}"#,
            |_, _, _, _| Ok((b"\x89PNG\r\n\x1a\n".to_vec(), true)),
            |_, _| panic!("invalid text must not switch to image mode"),
        )
        .unwrap_err();
        assert!(error.contains("UTF-8"));
        let error = read_with_media(
            r#"{"path":"notes.png","format":"image"}"#,
            |_, _, _, _| Ok((b"plain text".to_vec(), true)),
            |_, bytes| {
                assert_eq!(bytes, b"plain text");
                Err("invalid image from host".into())
            },
        )
        .unwrap_err();
        assert_eq!(error, "invalid image from host");
        for arguments in [
            r#"{"path":"file","format":"auto"}"#,
            r#"{"path":"file","format":null}"#,
        ] {
            assert!(
                read_with_media(
                    arguments,
                    |_, _, _, _| panic!("invalid format must fail before reading"),
                    |_, _| panic!("invalid format must not emit an image"),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn a_small_image_budget_is_enforced_without_underflow() {
        let limits = budgets::Budgets {
            image_bytes: 1024,
            range_bytes: 65536,
            ..budgets::Budgets::default()
        };
        budgets::using(&limits, || {
            let data = vec![0; 20_000];
            let error = read_with_media(
                r#"{"path":"file","format":"image"}"#,
                |_, _, offset, limit| {
                    let start = offset as usize;
                    let end = (start + limit as usize).min(data.len());
                    Ok((data[start..end].to_vec(), end == data.len()))
                },
                |_, _| panic!("an oversized image must not be emitted"),
            )
            .unwrap_err();
            assert!(error.contains("5120 KiB"), "{error}");
        });
    }

    #[test]
    fn explicit_images_are_assembled_through_bounded_ranges() {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.resize(100_000, 0);
        let mut emitted = 0;
        let text = read_with_media(
            r#"{"path":"misnamed.txt","format":"image"}"#,
            |_, _, offset, limit| {
                let start = offset as usize;
                let end = (start + limit as usize).min(data.len());
                Ok((data[start..end].to_vec(), end == data.len()))
            },
            |name, bytes| {
                assert_eq!(name, "misnamed.txt");
                assert_eq!(bytes, data);
                emitted += 1;
                Ok(ImageInfo {
                    media_type: "image/png".into(),
                    width: 1,
                    height: 2,
                })
            },
        )
        .unwrap();
        assert_eq!(emitted, 1);
        assert!(text.contains("1×2, image/png"));
        assert!(
            read_with_media(
                r#"{"path":"file","format":"image"}"#,
                |_, _, offset, limit| {
                    let mut bytes = vec![0; limit as usize];
                    if offset == 0 {
                        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
                    }
                    Ok((bytes, false))
                },
                |_, _| panic!("oversized images must not be emitted")
            )
            .unwrap_err()
            .contains("5120 KiB")
        );
    }
}

#[cfg(target_arch = "wasm32")]
pub mod team;
