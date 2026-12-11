use memchr::memchr_iter;
use std::str;

use crate::{Arguments, ReadFormat};
use saddle_limits as budgets;

struct Page {
    first: u64,
    want: u64,
    total: u64,
    selected: u64,
    last: u64,
    stopped: bool,
    truncated: bool,
    line_bytes: u64,
    line_last: Option<u8>,
    prefix: Vec<u8>,
    body: Vec<u8>,
}
impl Page {
    fn segment(&mut self, bytes: &[u8]) {
        self.line_bytes += bytes.len() as u64;
        if let Some(last) = bytes.last() {
            self.line_last = Some(*last);
        }
        if !self.stopped && self.total + 1 >= self.first {
            let room = ((budgets::read_page_bytes()) + 1).saturating_sub(self.prefix.len());
            self.prefix
                .extend_from_slice(&bytes[..bytes.len().min(room)]);
        }
    }
    fn end_line(&mut self, newline: bool) -> Result<(), String> {
        self.total += 1;
        let len = self.line_bytes - u64::from(newline && self.line_last == Some(b'\r'));
        if !self.stopped && self.total >= self.first {
            if self.selected >= self.want {
                self.stopped = true;
            } else if self.body.len() as u64 + len + 1 > (budgets::read_page_bytes()) as u64 {
                self.stopped = true;
                if self.selected == 0 {
                    self.prefix
                        .truncate((budgets::read_page_bytes()).min(len as usize));
                    let valid = match str::from_utf8(&self.prefix) {
                        Ok(_) => self.prefix.len(),
                        Err(error) if error.error_len().is_none() => error.valid_up_to(),
                        Err(_) => return Err("file is not UTF-8".into()),
                    };
                    self.body.extend_from_slice(&self.prefix[..valid]);
                    self.body.extend_from_slice(
                        format!(
                            "\n[line {} is {len} bytes; the first {valid} are shown]",
                            self.first
                        )
                        .as_bytes(),
                    );
                    self.last = self.total;
                    self.selected = 1;
                    self.truncated = true;
                }
            } else {
                if self.selected != 0 {
                    self.body.push(b'\n');
                }
                self.body.extend_from_slice(&self.prefix[..len as usize]);
                self.selected += 1;
                self.last = self.total;
            }
        }
        self.line_bytes = 0;
        self.line_last = None;
        self.prefix.clear();
        Ok(())
    }
}

pub fn read_with(
    arguments: &str,
    read: impl FnMut(&str, &str, u64, u32) -> Result<(Vec<u8>, bool), String>,
) -> Result<String, String> {
    let args: Arguments =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    if args.format != ReadFormat::Text {
        return Err("text pagination requires format=text".into());
    }
    read_text(&args, read)
}

#[derive(Default)]
struct Utf8Tail {
    bytes: [u8; 4],
    len: usize,
}

impl Utf8Tail {
    fn check(&mut self, mut bytes: &[u8]) -> Result<(), &'static str> {
        if self.len != 0 {
            let width = self.bytes[0].leading_ones() as usize;
            let take = (width - self.len).min(bytes.len());
            self.bytes[self.len..self.len + take].copy_from_slice(&bytes[..take]);
            self.len += take;
            match str::from_utf8(&self.bytes[..self.len]) {
                Ok(_) => self.len = 0,
                Err(error) if error.error_len().is_none() => return Ok(()),
                Err(_) => return Err("file is not UTF-8"),
            }
            bytes = &bytes[take..];
        }
        match str::from_utf8(bytes) {
            Ok(_) => Ok(()),
            Err(error) if error.error_len().is_none() => {
                let tail = &bytes[error.valid_up_to()..];
                self.bytes[..tail.len()].copy_from_slice(tail);
                self.len = tail.len();
                Ok(())
            }
            Err(_) => Err("file is not UTF-8"),
        }
    }
}

pub(crate) fn read_text(
    args: &Arguments,
    mut read: impl FnMut(&str, &str, u64, u32) -> Result<(Vec<u8>, bool), String>,
) -> Result<String, String> {
    if args.offset == 0 || args.limit == 0 {
        return Err("offset and limit must be positive integers".into());
    }
    let mut page = Page {
        first: args.offset,
        want: args.limit.min(budgets::read_page_lines() as u64),
        total: 0,
        selected: 0,
        last: args.offset - 1,
        stopped: false,
        truncated: false,
        line_bytes: 0,
        line_last: None,
        prefix: Vec::new(),
        body: Vec::new(),
    };
    let mut offset = 0;
    let mut original = (args.offset == 1).then(Vec::new);
    let mut pending = Utf8Tail::default();
    let mut ended_newline = false;
    loop {
        if offset >= (budgets::read_scan_bytes() as u64) {
            return Err(
                "read exceeds configured scan limit; use a narrower file or byte-range reader"
                    .into(),
            );
        }
        let want = (budgets::range_bytes() as u32)
            .min(((budgets::read_scan_bytes() as u64) - offset) as u32);
        let (bytes, eof) = read(&args.root, &args.path, offset, want)?;
        if bytes.len() > want as usize || (bytes.is_empty() && !eof) {
            return Err("invalid reply from range service".into());
        }
        offset += bytes.len() as u64;
        if bytes.contains(&0) {
            return Err("file contains NUL bytes; this tool reads text only".into());
        }
        pending.check(&bytes)?;
        if offset > budgets::read_page_bytes() as u64 {
            original = None;
        } else if let Some(original) = &mut original {
            original.extend_from_slice(&bytes);
        }
        let mut start = 0;
        let mut newlines = memchr_iter(b'\n', &bytes);
        while !page.stopped {
            let Some(newline) = newlines.next() else {
                break;
            };
            page.segment(&bytes[start..newline]);
            page.end_line(true)?;
            start = newline + 1;
        }
        if page.stopped {
            original = None;
            let remaining = newlines.count() as u64;
            page.total += remaining;
            if remaining > 0 || !bytes[start..].is_empty() {
                page.line_bytes = u64::from(bytes.last() != Some(&b'\n'));
            }
        } else {
            page.segment(&bytes[start..]);
        }
        if let Some(last) = bytes.last() {
            ended_newline = *last == b'\n';
        }
        if eof {
            break;
        }
    }
    if pending.len != 0 {
        return Err("file is not UTF-8".into());
    }
    if page.line_bytes != 0 {
        page.end_line(false)?;
    }
    if page.total == 0 {
        return Ok("\n\nthe file is empty".into());
    }
    if page.first > page.total {
        return Ok(format!(
            "\n\noffset {} is past the end of the file, which has {} lines",
            page.first, page.total
        ));
    }
    let more = page.last < page.total;
    if !more
        && !page.truncated
        && let Some(original) = original
    {
        return String::from_utf8(original).map_err(|_| "file is not UTF-8".into());
    }
    if !more && ended_newline {
        page.body.push(b'\n');
    }
    let mut body = String::from_utf8(page.body).map_err(|_| "file page is not UTF-8".to_owned())?;
    if more {
        body.push_str(&format!(
            "\n\n[showing lines {}-{} of {}; call read again with offset={} for more]",
            page.first,
            page.last,
            page.total,
            page.last + 1
        ));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::sample::select;
    use serde_json::json;

    use super::{budgets, read_with};

    fn generated_text() -> impl Strategy<Value = String> {
        let alphabet = prop_oneof![
            8 => select(vec![
                'a', 'b', 'c', '0', '1', ' ', '\t', '\r', '\n', 'é', 'ø', '🙂', '𐍈', '終',
            ]),
            1 => any::<char>().prop_filter("NUL bytes are rejected by the reader", |c| *c != '\0'),
        ];
        vec(alphabet, 0..180).prop_map(|chars| chars.into_iter().collect())
    }

    fn expected(text: &str, first: usize, want: usize, cap: usize) -> String {
        let lines: Vec<_> = text.lines().collect();
        if lines.is_empty() {
            return "\n\nthe file is empty".into();
        }
        if first > lines.len() {
            return format!(
                "\n\noffset {first} is past the end of the file, which has {} lines",
                lines.len()
            );
        }
        let mut body = String::new();
        let mut last = first - 1;
        let mut truncated = false;
        for line in lines.iter().skip(first - 1).take(want) {
            if body.len() + line.len() + 1 > cap {
                if last < first {
                    let valid = line.floor_char_boundary(cap.min(line.len()));
                    body = format!(
                        "{}\n[line {first} is {} bytes; the first {valid} are shown]",
                        &line[..valid],
                        line.len()
                    );
                    last += 1;
                    truncated = true;
                }
                break;
            }
            if last >= first {
                body.push('\n');
            }
            body.push_str(line);
            last += 1;
        }
        if last < lines.len() {
            body.push_str(&format!(
                "\n\n[showing lines {first}-{last} of {}; call read again with offset={} for more]",
                lines.len(),
                last + 1
            ));
        } else if first == 1 && !truncated && text.len() <= cap {
            return text.into();
        } else if text.ends_with('\n') {
            body.push('\n');
        }
        body
    }

    #[test]
    fn generated_range_splits_preserve_page_boundaries_and_exact_text() {
        let segments = ["\r\n", "\n", "🙂\n", "éøl\r\n", "\tlong line\n", "a\rb\n"];
        for seed in 0..48 {
            let mut text = String::new();
            for i in 0..seed % 13 {
                text.push_str(segments[(seed + i * 11 + i * i) % segments.len()]);
            }
            if seed % 2 == 0 {
                text.push_str("lasté🙂\r");
            }
            for range_bytes in [1, 2, 3, 7, 13, 64] {
                for read_page_bytes in [1, 5, 13, 128] {
                    let limits = budgets::Budgets {
                        range_bytes,
                        read_page_bytes,
                        ..budgets::Budgets::default()
                    };
                    budgets::using(&limits, || {
                        for first in [1, 2, 5, 14] {
                            for want in [1, 2, 16] {
                                let args = json!({"path":"file", "offset":first, "limit":want})
                                    .to_string();
                                let actual = read_with(&args, |_, _, offset, limit| {
                                    let start = offset as usize;
                                    let end = (start + limit as usize).min(text.len());
                                    Ok((text.as_bytes()[start..end].to_vec(), end == text.len()))
                                })
                                .unwrap();
                                assert_eq!(
                                    actual,
                                    expected(&text, first, want, read_page_bytes),
                                    "seed {seed}, range {range_bytes}, cap {read_page_bytes}, first {first}, want {want}"
                                );
                            }
                        }
                    });
                }
            }
        }
    }

    #[test]
    fn generated_utf8_splits_validate_even_after_the_displayed_page() {
        for invalid in [
            &[0xf0, 0x9f, 0x92][..],
            &[0xf0, 0x9f, b'!'],
            &[0xed, 0xa0, 0x80],
            &[0xc0, 0x80],
            &[0x80],
        ] {
            for padding in 0..4 {
                let mut text = b"first\nsecond\n".to_vec();
                text.resize(text.len() + padding, b'z');
                text.extend(invalid);
                for range_bytes in 1..=8 {
                    let limits = budgets::Budgets {
                        range_bytes,
                        ..budgets::Budgets::default()
                    };
                    budgets::using(&limits, || {
                        let error =
                            read_with(r#"{"path":"file","limit":1}"#, |_, _, offset, limit| {
                                let start = offset as usize;
                                let end = (start + limit as usize).min(text.len());
                                Ok((text[start..end].to_vec(), end == text.len()))
                            })
                            .unwrap_err();
                        assert_eq!(error, "file is not UTF-8");
                    });
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]
        #[test]
        fn generated_pages_match_the_independent_model(
            text in generated_text(),
            range_bytes in 1usize..=24,
            read_page_bytes in 1usize..=96,
            read_page_lines in 1usize..=16,
            first in 1usize..=30,
            want in 1usize..=20,
        ) {
            let limits = budgets::Budgets {
                range_bytes,
                read_page_bytes,
                read_page_lines,
                ..budgets::Budgets::default()
            };
            let args = json!({
                "path": "file",
                "offset": first,
                "limit": want,
            })
            .to_string();
            let actual = budgets::using(&limits, || {
                read_with(&args, |_, _, offset, limit| {
                    let start = offset as usize;
                    let end = (start + limit as usize).min(text.len());
                    Ok((text.as_bytes()[start..end].to_vec(), end == text.len()))
                })
            })
            .unwrap();
            let expected = expected(&text, first, want.min(read_page_lines), read_page_bytes);
            prop_assert_eq!(
                actual,
                expected,
                "range_bytes={}, read_page_bytes={}, read_page_lines={}, first={}, want={}, \
                 text={:?}",
                range_bytes,
                read_page_bytes,
                read_page_lines,
                first,
                want,
                text
            );
        }
    }
}
