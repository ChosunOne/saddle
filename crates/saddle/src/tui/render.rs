use crate::plugins::services::panel::{PanelView, Row as PanelRow, Tone};
use crate::provider;
use crate::provider::Image;
use crate::tasks::elapsed_text as tasks_elapsed_text;
use crate::tasks::{State as TaskState, View as TaskView};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::iter;
use std::mem;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{
    Activity, App, COPY_NOTE, CompactState, CompactionView, Confirm, CopyLines, Entry, Link,
    NoteKind, Placed, Seen, Selection, Source, Spent, TaskPicker,
};
use super::ask::{AskDialog, Stage as AskStage, Surface as AskSurface};
use super::login::{Login, MODEL_ROWS, Purpose, Stage, matching};
use super::permissions::{ADD_HELP, Draft, Kind, Permissions};
use super::sessions::{ROWS as SESSION_ROWS, SessionPicker, age};
use super::settings::{ROWS, SettingsDialog};
use super::themes::{ROWS as THEME_ROWS, ThemePicker};
use super::tree::Tree;
use crate::team::Beat;
use crate::team::QueueState;
use crate::team::Render;
use crate::term::clean;
use crate::tui::browser;
use crate::tui::image;
use crate::tui::math;
use crate::tui::math::Formula;
#[cfg(test)]
use crate::tui::plan_images;
use crate::tui::status::{Field, StatusData, Workers};
use crate::tui::syntax::{self, Language, State};
use crate::tui::theme::Appearance;
use crate::tui::theme::Theme;

#[cfg(test)]
use super::login::{Choice, Listed, Outcome, Pick};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const PREVIEW_LINES: usize = 5;
const MAX_EDITOR_ROWS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowLink {
    pub bytes: Range<usize>,
    pub url: Arc<str>,
}

#[derive(Debug, Clone, Default)]
pub struct Row {
    pub first: Vec<Span<'static>>,
    pub rest: Vec<Span<'static>>,
    pub spans: Vec<Span<'static>>,
    pub links: Vec<RowLink>,
}

impl Row {
    fn plain(spans: Vec<Span<'static>>) -> Self {
        Self {
            spans,
            ..Self::default()
        }
    }
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

#[cfg(test)]
pub fn wrap(row: &Row, width: usize) -> Vec<Line<'static>> {
    wrap_with_links(row, width).0
}

fn wrap_with_links(row: &Row, width: usize) -> (Vec<Line<'static>>, Vec<Link>) {
    let row_links = collect_row_links(row);
    let mut lines = Vec::new();
    let mut links = Vec::new();
    let mut current: Vec<Span<'static>> = row.first.clone();
    let mut prefix_w = spans_width(&row.first);
    let rest_w = spans_width(&row.rest);
    let mut limit = width.saturating_sub(prefix_w).max(1);
    let mut used = 0;
    let mut wrapped = false;
    let mut byte_pos = 0usize;

    let push = |current: &mut Vec<Span<'static>>, text: &str, style: Style| {
        if let Some(last) = current.last_mut()
            && last.style == style
        {
            last.content.to_mut().push_str(text);
            return;
        }
        current.push(Span::styled(text.to_owned(), style));
    };

    for span in &row.spans {
        let style = span.style;
        for piece in pieces(&span.content) {
            let piece_start = byte_pos;
            let piece_end = piece_start + piece.len();
            byte_pos = piece_end;
            let w = piece.width();
            let space = piece.starts_with(char::is_whitespace);
            if space {
                if used == 0 && wrapped {
                    continue;
                }
                if used + w > limit {
                    lines.push(Line::from(mem::replace(&mut current, row.rest.clone())));
                    prefix_w = rest_w;
                    limit = width.saturating_sub(rest_w).max(1);
                    used = 0;
                    wrapped = true;
                    continue;
                }
                record_links(
                    &mut links,
                    &row_links,
                    lines.len(),
                    prefix_w + used,
                    piece,
                    piece_start..piece_end,
                );
                push(&mut current, piece, style);
                used += w;
                continue;
            }
            if used + w > limit && used > 0 {
                lines.push(Line::from(mem::replace(&mut current, row.rest.clone())));
                prefix_w = rest_w;
                limit = width.saturating_sub(rest_w).max(1);
                used = 0;
                wrapped = true;
            }
            if w <= limit {
                record_links(
                    &mut links,
                    &row_links,
                    lines.len(),
                    prefix_w + used,
                    piece,
                    piece_start..piece_end,
                );
                push(&mut current, piece, style);
                used += w;
                continue;
            }
            let mut char_byte = piece_start;
            for c in piece.chars() {
                let clen = c.len_utf8();
                let cw = c.width().unwrap_or(0);
                if used + cw > limit && used > 0 {
                    lines.push(Line::from(mem::replace(&mut current, row.rest.clone())));
                    prefix_w = rest_w;
                    limit = width.saturating_sub(rest_w).max(1);
                    used = 0;
                    wrapped = true;
                }
                let mut buf = [0; 4];
                let s = c.encode_utf8(&mut buf);
                record_links(
                    &mut links,
                    &row_links,
                    lines.len(),
                    prefix_w + used,
                    s,
                    char_byte..char_byte + clen,
                );
                push(&mut current, s, style);
                used += cw;
                char_byte += clen;
            }
        }
    }
    lines.push(Line::from(current));
    (lines, links)
}

fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn collect_row_links(row: &Row) -> Vec<RowLink> {
    let mut links = row.links.clone();
    if row.spans.iter().any(|span| span.content.contains('/')) {
        let full: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
        for range in bare_urls(&full) {
            if !links
                .iter()
                .any(|existing| ranges_overlap(&existing.bytes, &range))
            {
                links.push(RowLink {
                    url: Arc::from(&full[range.clone()]),
                    bytes: range,
                });
            }
        }
    }
    links.sort_by_key(|link| link.bytes.start);
    links
}

fn record_links(
    out: &mut Vec<Link>,
    row_links: &[RowLink],
    line: usize,
    col_start: usize,
    piece: &str,
    piece_bytes: Range<usize>,
) {
    if row_links.is_empty() || piece.is_empty() {
        return;
    }
    for link in row_links {
        if link.bytes.end <= piece_bytes.start {
            continue;
        }
        if link.bytes.start >= piece_bytes.end {
            break;
        }
        let overlap_start = link.bytes.start.max(piece_bytes.start);
        let overlap_end = link.bytes.end.min(piece_bytes.end);
        let before_w = piece[..(overlap_start - piece_bytes.start)].width();
        let hit_w =
            piece[(overlap_start - piece_bytes.start)..(overlap_end - piece_bytes.start)].width();
        if hit_w > 0 {
            let start = (col_start + before_w).min(u16::MAX as usize) as u16;
            let end = (col_start + before_w + hit_w).min(u16::MAX as usize) as u16;
            if end > start {
                add_link(out, line, start, end, &link.url);
            }
        }
    }
}

fn add_link(out: &mut Vec<Link>, line: usize, start: u16, end: u16, url: &Arc<str>) {
    if let Some(last) = out.last_mut()
        && last.line == line
        && last.end == start
        && last.url == *url
    {
        last.end = end;
        return;
    }
    out.push(Link {
        line,
        start,
        end,
        url: Arc::clone(url),
    });
}

fn bare_urls(text: &str) -> Vec<Range<usize>> {
    if !text.contains("://") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find("://") {
        let sep = cursor + rel;
        let start = if sep >= 5 && text[sep - 5..sep].eq_ignore_ascii_case("https") {
            sep - 5
        } else if sep >= 4 && text[sep - 4..sep].eq_ignore_ascii_case("http") {
            sep - 4
        } else {
            cursor = sep + 3;
            continue;
        };
        if start > 0
            && text[..start]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric())
        {
            cursor = sep + 3;
            continue;
        }
        let body_start = sep + 3;
        let mut end = body_start;
        for (offset, ch) in text[body_start..].char_indices() {
            if is_url_stop(ch) {
                break;
            }
            end = body_start + offset + ch.len_utf8();
        }
        let trimmed = trim_url_end(&text[start..end]);
        let trimmed_end = start + trimmed.len();
        if trimmed_end > body_start
            && has_url_host(&text[body_start..trimmed_end])
            && browser::is_link(&text[start..trimmed_end])
        {
            out.push(start..trimmed_end);
        }
        cursor = end.max(body_start);
    }
    out
}

fn is_url_stop(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '<' | '>'
                | '"'
                | '\''
                | '`'
                | '{'
                | '}'
                | '|'
                | '\\'
                | '^'
                | '，'
                | '。'
                | '；'
                | '：'
                | '！'
                | '？'
                | '、'
                | '（'
                | '）'
                | '【'
                | '】'
                | '「'
                | '」'
                | '《'
                | '》'
        )
}

fn trim_url_end(mut url: &str) -> &str {
    loop {
        let before = url;
        url = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if let Some(stripped) = url.strip_suffix(')') {
            let opens = stripped.bytes().filter(|&b| b == b'(').count();
            let closes = stripped.bytes().filter(|&b| b == b')').count();
            if closes >= opens {
                url = stripped;
            }
        }
        if let Some(stripped) = url.strip_suffix(']') {
            let opens = stripped.bytes().filter(|&b| b == b'[').count();
            let closes = stripped.bytes().filter(|&b| b == b']').count();
            if closes >= opens {
                url = stripped;
            }
        }
        if url.len() == before.len() {
            return url;
        }
    }
}

fn has_url_host(body: &str) -> bool {
    let authority = body.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty() && authority.chars().any(|ch| ch.is_ascii_alphanumeric())
}

fn line_bare_links(line: usize, text: &str) -> Vec<Link> {
    let mut links = Vec::new();
    for range in bare_urls(text) {
        let start = text[..range.start].width().min(u16::MAX as usize) as u16;
        let end = text[..range.end].width().min(u16::MAX as usize) as u16;
        if end > start {
            links.push(Link {
                line,
                start,
                end,
                url: Arc::from(&text[range]),
            });
        }
    }
    links
}

fn style_bare_urls(
    spans: &mut Vec<Span<'static>>,
    links: &mut Vec<RowLink>,
    code: &[Range<usize>],
    link_style: Style,
) {
    if !spans.iter().any(|span| span.content.contains('/')) {
        return;
    }
    let full: String = spans.iter().map(|span| span.content.as_ref()).collect();
    let extra: Vec<Range<usize>> = bare_urls(&full)
        .into_iter()
        .filter(|range| {
            !links
                .iter()
                .any(|existing| ranges_overlap(&existing.bytes, range))
                && !code.iter().any(|item| ranges_overlap(item, range))
        })
        .collect();
    if extra.is_empty() {
        return;
    }
    for range in &extra {
        links.push(RowLink {
            bytes: range.clone(),
            url: Arc::from(&full[range.clone()]),
        });
    }
    let mut styled = Vec::with_capacity(spans.len() + extra.len() * 2);
    let mut offset = 0usize;
    for span in spans.drain(..) {
        let len = span.content.len();
        let end = offset + len;
        let mut local = 0usize;
        for range in &extra {
            if range.end <= offset {
                continue;
            }
            if range.start >= end {
                break;
            }
            let a = range.start.max(offset) - offset;
            let b = range.end.min(end) - offset;
            if a > local {
                styled.push(Span::styled(span.content[local..a].to_owned(), span.style));
            }
            if b > a {
                styled.push(Span::styled(
                    span.content[a..b].to_owned(),
                    span.style.patch(link_style),
                ));
            }
            local = b;
        }
        if local < len {
            styled.push(Span::styled(span.content[local..].to_owned(), span.style));
        }
        offset = end;
    }
    *spans = styled;
}

fn pieces(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_space = None;
    for (i, c) in s.char_indices() {
        let space = c.is_whitespace();
        if in_space.is_some_and(|prev| prev != space) {
            out.push(&s[start..i]);
            start = i;
        }
        in_space = Some(space);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn code_style(theme: &Theme) -> Style {
    Style::new().fg(theme.md_code)
}

fn block_style(theme: &Theme) -> Style {
    Style::new().fg(theme.md_code_block)
}

const FORMULA: char = '\u{E000}';

const GUTTER: char = '\u{E001}';

const MAX_MATH_ROWS: u16 = 16;

fn delimiters(text: &str) -> Cow<'_, str> {
    if !text.contains('$') && !text.contains("\\(") && !text.contains("\\[") {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = None;
    let mut copied = 0;
    let mut fence = None;
    let mut backticks = BacktickRuns::default();
    let mut paren_close = 0;
    let mut square_close = 0;
    let mut dollar_stop = 0;
    let mut i = 0;
    while i < bytes.len() {
        if (i == 0 || bytes[i - 1] == b'\n')
            && let Some(marker) = fence_marker(&bytes[i..])
        {
            match fence {
                Some((open, count)) if open == marker.0 && marker.1 >= count => fence = None,
                None => fence = Some(marker),
                _ => {}
            }
            i = bytes[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(bytes.len(), |at| i + at);
            continue;
        }
        if fence.is_some() {
            i += 1;
            continue;
        }
        let rewrite = match bytes[i] {
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                i = backticks.close(bytes, i + run, run).unwrap_or(i + run);
                continue;
            }
            b'\\' if matches!(bytes.get(i + 1), Some(b'(' | b'[')) => {
                let (close, mark, cached) = match bytes[i + 1] {
                    b'(' => (b')', "$", &mut paren_close),
                    _ => (b']', "$$", &mut square_close),
                };
                let start = i + 2;
                if *cached < start {
                    *cached = bytes[start..]
                        .windows(2)
                        .position(|pair| pair == [b'\\', close])
                        .map_or(bytes.len(), |at| start + at);
                }
                (*cached > start && *cached < bytes.len())
                    .then(|| (mark, text[start..*cached].trim(), *cached + 2))
            }
            b'$' if bytes.get(i + 1) != Some(&b'$') => {
                if let Some(end) = dollar_close(bytes, i + 1, &mut dollar_stop) {
                    let body = &text[i + 1..end];
                    let trimmed = body.trim();
                    if maths_like(trimmed) {
                        if trimmed.len() == body.len() {
                            i = end + 1;
                            continue;
                        }
                        Some(("$", trimmed, end + 1))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((mark, body, end)) = rewrite {
            let out = out.get_or_insert_with(|| String::with_capacity(text.len() + 8));
            out.push_str(&text[copied..i]);
            out.push_str(mark);
            out.push_str(body);
            out.push_str(mark);
            copied = end;
            i = end;
        } else {
            i += 1;
        }
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[copied..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(text),
    }
}

#[derive(Default)]
struct BacktickRuns {
    scanned: usize,
    single: VecDeque<usize>,
    skipped: HashMap<usize, VecDeque<usize>>,
}

impl BacktickRuns {
    fn close(&mut self, bytes: &[u8], from: usize, run: usize) -> Option<usize> {
        let positions = if run == 1 {
            Some(&mut self.single)
        } else {
            self.skipped.get_mut(&run)
        };
        if let Some(positions) = positions {
            while positions.front().is_some_and(|&start| start < from) {
                positions.pop_front();
            }
            if let Some(start) = positions.pop_front() {
                return Some(start + run);
            }
        }
        self.scanned = self.scanned.max(from);
        while let Some(offset) = bytes[self.scanned..].iter().position(|&c| c == b'`') {
            let start = self.scanned + offset;
            let len = bytes[start..].iter().take_while(|&&c| c == b'`').count();
            self.scanned = start + len;
            if len == run {
                return Some(self.scanned);
            }
            if len == 1 {
                self.single.push_back(start);
            } else {
                self.skipped.entry(len).or_default().push_back(start);
            }
        }
        self.scanned = bytes.len();
        None
    }
}

fn dollar_close(bytes: &[u8], from: usize, stop: &mut usize) -> Option<usize> {
    if *stop < from {
        let mut j = from;
        while j < bytes.len() {
            match bytes[j] {
                b'\n' | b'$' => break,
                b'\\' => j += 2,
                _ => j += 1,
            }
        }
        *stop = j.min(bytes.len());
    }
    (bytes.get(*stop) == Some(&b'$')).then_some(*stop)
}

fn fence_marker(line: &[u8]) -> Option<(u8, usize)> {
    let indent = line.iter().take_while(|&&c| c == b' ').take(4).count();
    if indent > 3 {
        return None;
    }
    let marker = *line.get(indent)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let count = line[indent..].iter().take_while(|&&c| c == marker).count();
    (count >= 3).then_some((marker, count))
}

fn maths_like(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains(['\\', '^', '_', '{', '}', '=', '+', '<', '>', '|']) {
        return true;
    }
    !trimmed.contains([' ', '\t', ',']) && !trimmed.chars().any(|c| c.is_ascii_digit())
}

pub fn markdown(text: &str, theme: &Theme, room: usize) -> Vec<Row> {
    markdown_over(text, theme, Style::new(), room, false, 1.0, &mut Vec::new())
}

fn markdown_over(
    text: &str,
    theme: &Theme,
    base: Style,
    room: usize,
    pictures: bool,
    scale: f32,
    images: &mut Vec<Formula>,
) -> Vec<Row> {
    let mut md = Markdown {
        theme: theme.clone(),
        base,
        room,
        pictures,
        scale,
        ..Markdown::default()
    };
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    for event in Parser::new_ext(&delimiters(text), options) {
        md.event(event);
    }
    md.flush();
    images.append(&mut md.images);
    md.rows
}

struct Markdown {
    room: usize,
    theme: Theme,
    rows: Vec<Row>,
    line: Vec<Span<'static>>,
    line_links: Vec<RowLink>,
    line_code: Vec<Range<usize>>,
    styles: Vec<Style>,
    lists: Vec<Option<u64>>,
    bullet: Option<String>,
    quote: usize,
    code: bool,
    lang: Language,
    code_state: State,
    blank_before_next_block: bool,
    link: Option<OpenLink>,
    table: Option<Table>,
    base: Style,
    pictures: bool,
    images: Vec<Formula>,
    math_block: Option<String>,
    scale: f32,
    block_blank: bool,
}

struct OpenLink {
    url: String,
    start: usize,
}

impl Default for Markdown {
    fn default() -> Self {
        Self {
            room: 0,
            theme: Theme::default(),
            rows: Vec::new(),
            line: Vec::new(),
            line_links: Vec::new(),
            line_code: Vec::new(),
            styles: Vec::new(),
            lists: Vec::new(),
            bullet: None,
            quote: 0,
            code: false,
            lang: Language::default(),
            code_state: State::default(),
            blank_before_next_block: false,
            link: None,
            table: None,
            base: Style::default(),
            pictures: false,
            images: Vec::new(),
            math_block: None,
            scale: 1.0,
            block_blank: false,
        }
    }
}

#[derive(Default)]
struct TableCell {
    spans: Vec<Span<'static>>,
    links: Vec<RowLink>,
    code: Vec<Range<usize>>,
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<TableCell>>,
    head_rows: usize,
}

impl Markdown {
    fn code_style(&self) -> Style {
        self.base.patch(code_style(&self.theme))
    }

    fn block_style(&self) -> Style {
        block_style(&self.theme)
    }

    fn style(&self) -> Style {
        self.styles.iter().fold(self.base, |acc, s| acc.patch(*s))
    }

    fn indent(&self) -> String {
        "  ".repeat(self.lists.len())
    }

    fn prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let quote = "│ ".repeat(self.quote);
        let quote_style = Style::new().fg(self.theme.md_quote_border);
        let indent = self.indent();
        let first = match self.bullet.take() {
            Some(bullet) => {
                let depth = self.lists.len().saturating_sub(1);
                let lead = format!("{}{bullet}", "  ".repeat(depth));
                let pad = lead.width().max(indent.width());
                let rest = " ".repeat(pad);
                return (
                    vec![
                        Span::styled(quote.clone(), quote_style),
                        Span::styled(lead, Style::new().fg(self.theme.md_list_bullet)),
                    ],
                    vec![Span::styled(quote, quote_style), Span::raw(rest)],
                );
            }
            None => indent.clone(),
        };
        (
            vec![Span::styled(quote.clone(), quote_style), Span::raw(first)],
            vec![Span::styled(quote, quote_style), Span::raw(indent)],
        )
    }

    fn flush(&mut self) {
        if self.line.is_empty() {
            self.line_links.clear();
            self.line_code.clear();
            return;
        }
        let line_len: usize = self.line.iter().map(|s| s.content.len()).sum();
        if self.table.is_none()
            && let Some(link) = &mut self.link
        {
            if line_len > link.start && browser::is_link(&link.url) {
                self.line_links.push(RowLink {
                    bytes: link.start..line_len,
                    url: Arc::from(link.url.as_str()),
                });
            }
            link.start = 0;
        }
        self.block_blank = false;
        let (first, rest) = self.prefixes();
        let mut spans = mem::take(&mut self.line);
        let mut links = mem::take(&mut self.line_links);
        let code = mem::take(&mut self.line_code);
        if !self.code {
            let link_style = Style::new()
                .add_modifier(Modifier::UNDERLINED)
                .fg(self.theme.md_link);
            style_bare_urls(&mut spans, &mut links, &code, link_style);
        }
        self.rows.push(Row {
            first,
            rest,
            spans,
            links,
        });
    }

    fn start_block(&mut self) {
        self.flush();
        let blank = self.blank_before_next_block && !self.rows.is_empty() && self.lists.is_empty();
        if blank {
            self.rows.push(Row::default());
        }
        self.block_blank = blank;
        self.blank_before_next_block = false;
    }

    fn formula(&mut self, source: &str, notation: math::Notation) {
        self.flush();
        if self.block_blank {
            self.rows.pop();
            self.block_blank = false;
        }
        let room = math::Room {
            cell: image::cell_px(),
            cols: self.room.max(1) as u16,
            rows: MAX_MATH_ROWS,
            colour: maths_colour(&self.theme),
            scale: self.scale,
        };
        let formula = if self.pictures {
            match notation {
                math::Notation::Latex => math::render(source, &room),
                math::Notation::Typst => math::render_typst(source, &room),
            }
        } else {
            None
        };
        let Some(formula) = formula else {
            let is_latex = notation == math::Notation::Latex;
            let style = if is_latex {
                self.code_style()
            } else {
                self.block_style()
            };
            let body = match is_latex {
                true => source,
                false => source.trim_end_matches(['\n', '\r']),
            };
            let lines: Vec<&str> = body
                .split('\n')
                .map(|line| line.trim_end_matches('\r'))
                .collect();
            for (i, line) in lines.iter().enumerate() {
                if i == 0 && is_latex {
                    self.line.push(Span::styled("$$", style));
                }
                if !is_latex {
                    self.line.push(Span::styled("  ".to_owned(), style));
                }
                self.line.push(Span::styled((*line).to_owned(), style));
                if i + 1 == lines.len() && is_latex {
                    self.line.push(Span::styled("$$", style));
                }
                self.flush();
            }
            self.blank_before_next_block = true;
            return;
        };
        let rows = formula.cells.1.max(1);
        self.rows
            .push(Row::plain(vec![Span::raw(FORMULA.to_string())]));
        for _ in 1..rows {
            self.rows.push(Row::default());
        }
        self.images.push(formula);
        self.blank_before_next_block = false;
    }

    fn inline(&mut self, source: &str) {
        let formula = if self.table.is_some() || !self.pictures {
            None
        } else {
            let room = math::Room {
                cell: image::cell_px(),
                cols: self.room.max(1) as u16,
                rows: 1,
                colour: maths_colour(&self.theme),
                scale: self.scale,
            };
            math::render_inline(source, &room)
        };
        let Some(formula) = formula else {
            let style = self.code_style();
            self.text(&format!("${}$", source.replace(['\n', '\r'], " ")), style);
            return;
        };
        let mut reserved = String::with_capacity(formula.cells.0.max(1) as usize);
        reserved.push(FORMULA);
        for _ in 1..formula.cells.0.max(1) {
            reserved.push(GUTTER);
        }
        self.line.push(Span::raw(reserved));
        self.images.push(formula);
    }

    fn text(&mut self, s: &str, style: Style) {
        if let Some(table) = &mut self.table {
            if let Some(cell) = table.rows.last_mut().and_then(|r| r.last_mut()) {
                cell.spans.push(Span::styled(s.to_owned(), style));
            }
            return;
        }
        self.line.push(Span::styled(s.to_owned(), style));
    }

    fn active_bytes(&self) -> usize {
        if let Some(table) = &self.table {
            return table
                .rows
                .last()
                .and_then(|row| row.last())
                .map_or(0, |cell| cell.spans.iter().map(|s| s.content.len()).sum());
        }
        self.line.iter().map(|s| s.content.len()).sum()
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) if self.code => {
                let mut lines = t.split('\n').peekable();
                while let Some(l) = lines.next() {
                    if l.is_empty() && lines.peek().is_none() {
                        break;
                    }
                    self.line
                        .push(Span::styled("  ".to_owned(), self.block_style()));
                    for (kind, text) in syntax::highlight(&self.lang, l, &mut self.code_state) {
                        let style = self.block_style().patch(kind.style(&self.theme.syntax));
                        self.line.push(Span::styled(text.to_owned(), style));
                    }
                    self.flush();
                }
            }
            Event::Text(t) if self.math_block.is_some() => {
                if let Some(body) = &mut self.math_block {
                    body.push_str(&t);
                }
            }
            Event::Text(t) => {
                let style = self.style();
                self.text(&t, style);
            }
            Event::Code(t) => {
                let start = self.active_bytes();
                self.text(&t, self.code_style());
                let end = self.active_bytes();
                if end > start {
                    if let Some(table) = &mut self.table {
                        if let Some(cell) = table.rows.last_mut().and_then(|r| r.last_mut()) {
                            cell.code.push(start..end);
                        }
                    } else {
                        self.line_code.push(start..end);
                    }
                }
            }
            Event::DisplayMath(t) => self.formula(&t, math::Notation::Latex),
            Event::InlineMath(t) => self.inline(&t),
            Event::SoftBreak | Event::HardBreak => self.flush(),
            Event::Rule => {
                self.start_block();
                self.line.push(Span::styled(
                    "─".repeat(40),
                    Style::new().fg(self.theme.md_hr),
                ));
                self.flush();
                self.blank_before_next_block = true;
            }
            Event::TaskListMarker(done) => {
                self.line
                    .push(Span::raw(if done { "[x] " } else { "[ ] " }));
            }
            Event::Html(t) | Event::InlineHtml(t) => {
                let style = self.style();
                self.text(t.trim_end_matches('\n'), style);
            }
            Event::FootnoteReference(t) => {
                let style = self.style();
                self.text(&format!("[^{t}]"), style);
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.lists.is_empty() {
                    self.start_block();
                } else {
                    self.flush();
                }
            }
            Tag::Heading { level, .. } => {
                self.start_block();
                let style = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => Style::new()
                        .add_modifier(Modifier::BOLD)
                        .fg(self.theme.md_heading),
                    _ => Style::new().add_modifier(Modifier::BOLD),
                };
                self.styles.push(style);
            }
            Tag::CodeBlock(kind) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(tag) => Language::parse(&tag),
                    CodeBlockKind::Indented => Language::Plain,
                };
                self.start_block();
                if matches!(&lang, Language::Tagged(tag) if tag == math::TYPST) {
                    self.math_block = Some(String::new());
                } else {
                    self.code = true;
                    self.lang = lang;
                    self.code_state = State::default();
                }
            }
            Tag::BlockQuote(_) => {
                self.start_block();
                self.quote += 1;
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.start_block();
                } else {
                    self.flush();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let bullet = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let b = format!("{n}. ");
                        *n += 1;
                        b
                    }
                    _ => "• ".to_owned(),
                };
                self.bullet = Some(bullet);
            }
            Tag::Emphasis => self
                .styles
                .push(Style::new().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(Style::new().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self
                .styles
                .push(Style::new().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.styles.push(
                    Style::new()
                        .add_modifier(Modifier::UNDERLINED)
                        .fg(self.theme.md_link),
                );
                self.link = Some(OpenLink {
                    url: dest_url.to_string(),
                    start: self.active_bytes(),
                });
            }
            Tag::Table(_) => {
                self.start_block();
                self.table = Some(Table::default());
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableCell => {
                if let Some(row) = self.table.as_mut().and_then(|t| t.rows.last_mut()) {
                    row.push(TableCell::default());
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.blank_before_next_block = true;
            }
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.flush();
                self.blank_before_next_block = true;
            }
            TagEnd::CodeBlock => match self.math_block.take() {
                Some(body) => self.formula(&body, math::Notation::Typst),
                None => {
                    self.code = false;
                    self.lang = Language::Plain;
                    self.code_state = State::default();
                    self.flush();
                    self.blank_before_next_block = true;
                }
            },
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.blank_before_next_block = true;
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                self.blank_before_next_block = true;
            }
            TagEnd::Item => self.flush(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some(link) = self.link.take() {
                    let end = self.active_bytes();
                    let valid = browser::is_link(&link.url);
                    let url: Arc<str> = Arc::from(link.url.as_str());
                    let (spans, links) = match self
                        .table
                        .as_mut()
                        .and_then(|t| t.rows.last_mut())
                        .and_then(|r| r.last_mut())
                    {
                        Some(cell) => (&mut cell.spans, &mut cell.links),
                        None => (&mut self.line, &mut self.line_links),
                    };
                    if valid && end > link.start {
                        links.push(RowLink {
                            bytes: link.start..end,
                            url: Arc::clone(&url),
                        });
                    }
                    let shown: String = spans.iter().map(|s| s.content.as_ref()).collect();
                    if !link.url.is_empty() && !shown.ends_with(&link.url) {
                        spans.push(Span::styled(
                            format!(" <{}>", link.url),
                            Style::new().fg(self.theme.muted),
                        ));
                        if valid {
                            let url_start = end + 2;
                            links.push(RowLink {
                                bytes: url_start..url_start + link.url.len(),
                                url,
                            });
                        }
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    t.head_rows = t.rows.len();
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.table_rows(t);
                }
                self.blank_before_next_block = true;
            }
            _ => {}
        }
    }

    fn table_rows(&mut self, t: Table) {
        let cols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let mut natural = vec![0; cols];
        let mut longest_word = vec![1; cols];
        let mut rows = t.rows;
        let link_style = Style::new()
            .add_modifier(Modifier::UNDERLINED)
            .fg(self.theme.md_link);
        for row in &mut rows {
            for cell in row.iter_mut() {
                style_bare_urls(&mut cell.spans, &mut cell.links, &cell.code, link_style);
            }
            for (i, cell) in row.iter().enumerate() {
                natural[i] = natural[i].max(spans_width(&cell.spans));
                longest_word[i] = longest_word[i].max(longest_word_width(&cell.spans));
            }
        }
        let widths = column_widths(&natural, &longest_word, self.room);
        let sep = Style::new().fg(self.theme.muted);
        for (r, row) in rows.into_iter().enumerate() {
            let head = r < t.head_rows;
            let cells: Vec<(Vec<Line<'static>>, Vec<Link>)> = (0..cols)
                .map(|i| match row.get(i) {
                    Some(cell) => wrap_cell_links(cell, widths[i], head),
                    None => (vec![Line::default()], Vec::new()),
                })
                .collect();
            let height = cells.iter().map(|(c, _)| c.len()).max().unwrap_or(1).max(1);
            for line in 0..height {
                for (i, (cell_lines, cell_links)) in cells.iter().enumerate() {
                    if i > 0 {
                        self.line.push(Span::styled(" │ ", sep));
                    }
                    let cell_byte = self.line.iter().map(|s| s.content.len()).sum::<usize>();
                    let spans = cell_lines
                        .get(line)
                        .map(|item| item.spans.clone())
                        .unwrap_or_default();
                    for link in cell_links.iter().filter(|link| link.line == line) {
                        if let Some(bytes) = col_range_to_bytes(&spans, link.start, link.end) {
                            self.line_links.push(RowLink {
                                bytes: cell_byte + bytes.start..cell_byte + bytes.end,
                                url: Arc::clone(&link.url),
                            });
                        }
                    }
                    let pad = widths[i].saturating_sub(spans_width(&spans));
                    self.line.extend(spans);
                    self.line.push(Span::raw(" ".repeat(pad)));
                }
                self.flush();
            }
            if head && r + 1 == t.head_rows {
                let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                self.line.push(Span::styled(rule.join("─┼─"), sep));
                self.flush();
            }
        }
    }
}

fn longest_word_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .flat_map(|s| s.content.split_whitespace())
        .map(|w| w.width())
        .max()
        .unwrap_or(1)
}

pub fn column_widths(natural: &[usize], min: &[usize], room: usize) -> Vec<usize> {
    let cols = natural.len();
    if cols == 0 {
        return Vec::new();
    }
    let separators = 3 * cols.saturating_sub(1);
    let total: usize = natural.iter().sum();
    if total <= room.saturating_sub(separators) {
        return natural.to_vec();
    }
    let mut floors: Vec<usize> = (0..cols)
        .map(|i| min.get(i).copied().unwrap_or(1).min(natural[i]).max(1))
        .collect();
    let floor_total: usize = floors.iter().sum();
    let budget = room.saturating_sub(separators).max(cols);
    if floor_total > budget {
        floors = vec![1; cols];
        let mut widths = floors.clone();
        let want: Vec<usize> = natural.iter().map(|n| n.saturating_sub(1)).collect();
        let asked: usize = want.iter().sum();
        let spare = budget.saturating_sub(cols);
        for (i, w) in want.iter().enumerate() {
            widths[i] += (w * spare).checked_div(asked).unwrap_or(0);
        }
        return top_up(widths, natural, budget);
    }
    let mut widths = floors.clone();
    let mut order: Vec<usize> = (0..cols).collect();
    order.sort_by_key(|i| natural[*i]);
    let mut left = budget.saturating_sub(floor_total);
    let mut unresolved = cols;
    for (position, i) in order.iter().enumerate() {
        let want = natural[*i].saturating_sub(widths[*i]);
        let fair = left.checked_div(unresolved).unwrap_or(0);
        if want <= fair {
            widths[*i] += want;
            left -= want;
            unresolved -= 1;
        } else {
            let rest = &order[position..];
            let asked: usize = rest
                .iter()
                .map(|j| natural[*j].saturating_sub(widths[*j]))
                .sum();
            for j in rest {
                let want = natural[*j].saturating_sub(widths[*j]);
                let share = (want * left).checked_div(asked).unwrap_or(0);
                widths[*j] += share;
            }
            break;
        }
    }
    top_up(widths, natural, budget)
}

fn top_up(mut widths: Vec<usize>, natural: &[usize], budget: usize) -> Vec<usize> {
    let mut spare = budget.saturating_sub(widths.iter().sum::<usize>());
    while spare > 0 {
        let Some((i, _)) = widths
            .iter()
            .enumerate()
            .filter(|(i, w)| **w < natural[*i])
            .max_by_key(|(_, w)| **w)
        else {
            break;
        };
        widths[i] += 1;
        spare -= 1;
    }
    widths
}

fn wrap_cell_links(cell: &TableCell, width: usize, head: bool) -> (Vec<Line<'static>>, Vec<Link>) {
    let bold = if head {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    let spans = cell
        .spans
        .iter()
        .map(|span| Span::styled(span.content.clone(), span.style.patch(bold)))
        .collect();
    let row = Row {
        first: Vec::new(),
        rest: Vec::new(),
        spans,
        links: cell.links.clone(),
    };
    wrap_with_links(&row, width.max(1))
}

fn col_range_to_bytes(spans: &[Span<'_>], start: u16, end: u16) -> Option<Range<usize>> {
    let mut col = 0usize;
    let mut byte = 0usize;
    let mut from = None;
    let mut to = None;
    for span in spans {
        for ch in span.content.chars() {
            let cw = ch.width().unwrap_or(0);
            let clen = ch.len_utf8();
            if from.is_none() && col >= usize::from(start) {
                from = Some(byte);
            }
            col += cw;
            byte += clen;
            if col >= usize::from(end) {
                to = Some(byte);
                break;
            }
        }
        if to.is_some() {
            break;
        }
    }
    let from = from?;
    let to = to.unwrap_or(byte);
    (to > from).then_some(from..to)
}

fn dim(theme: &Theme) -> Style {
    Style::new().fg(theme.muted)
}

#[derive(Clone, Copy)]
struct View {
    expand: bool,
    thinking: bool,
    spinner: usize,
    activity: bool,
    room: (u16, u16),
    images: bool,
    scale: f32,
}

fn thinking_rows(text: &str, shown: bool, theme: &Theme, room: usize) -> Vec<Row> {
    let text = text.trim();
    let bar = Style::new().fg(theme.thinking_text);
    if !shown {
        let n = text.lines().count();
        let plural = if n == 1 { "" } else { "s" };
        return vec![Row::plain(vec![Span::styled(
            format!("∴ thought for {n} line{plural} · ctrl+t shows it"),
            dim(theme).add_modifier(Modifier::ITALIC),
        )])];
    }
    let mut rows = markdown_over(
        text,
        theme,
        bar.add_modifier(Modifier::ITALIC),
        room.saturating_sub(2),
        false,
        1.0,
        &mut Vec::new(),
    );
    for row in &mut rows {
        row.first.insert(0, Span::styled("│ ", bar));
        row.rest.insert(0, Span::styled("│ ", bar));
    }
    rows
}

fn user_rows(
    text: &str,
    theme: &Theme,
    room: usize,
    pictures: bool,
    scale: f32,
    images: &mut Vec<Formula>,
) -> Vec<Row> {
    let mut rows = markdown_over(
        text,
        theme,
        Style::new().fg(theme.user_message_text),
        room,
        pictures,
        scale,
        images,
    );
    let marker = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
    for (i, row) in rows.iter_mut().enumerate() {
        row.first = vec![Span::styled(
            if i == 0 { "› " } else { "  " }.to_owned(),
            marker,
        )];
        row.rest = vec![Span::styled("  ".to_owned(), marker)];
    }
    rows
}

fn entry_render(
    entry: &Entry,
    view: View,
    theme: &Theme,
    now: Instant,
) -> (Vec<Line<'static>>, Vec<Formula>, Vec<Link>) {
    let width = view.room.0 as usize;
    match entry {
        Entry::Tool {
            tasks,
            name,
            detail,
            result,
            diff,
            timeout,
            spent,
            live_output,
            ..
        } => {
            let elapsed = spent.map(|spent| tasks_elapsed_text(spent.elapsed(now)));
            let (mut rows, mut bg) = tool_block(
                name,
                detail,
                result.as_ref(),
                diff.as_deref(),
                &view,
                Timing {
                    elapsed: elapsed.as_deref(),
                    limit: *timeout,
                },
                theme,
            );
            if result.is_none() && !live_output.is_empty() {
                let lines: Vec<_> = live_output.lines().collect();
                let hidden = if view.expand {
                    0
                } else {
                    lines.len().saturating_sub(PREVIEW_LINES)
                };
                if hidden > 0 {
                    rows.push(Row::plain(vec![Span::styled(
                        format!("… {hidden} earlier lines · ctrl+o shows all"),
                        dim(theme),
                    )]));
                }
                rows.extend(lines[hidden..].iter().map(|line| {
                    Row::plain(vec![Span::styled(
                        (*line).to_owned(),
                        Style::new().fg(theme.tool_output),
                    )])
                }));
            }
            background_block(&mut rows, &mut bg, tasks, view.spinner, now, theme);
            let (lines, links) = shaded(&rows, bg, width);
            (lines, Vec::new(), links)
        }
        Entry::Compaction(v) => {
            let (rows, bg) =
                compaction_block(v, view.thinking, view.expand, view.spinner, theme, width);
            let (lines, links) = shaded(&rows, bg, width);
            (lines, Vec::new(), links)
        }
        entry => {
            let mut formulas = Vec::new();
            let rows = entry_rows(entry, view, theme, &mut formulas);
            let mut lines = Vec::new();
            let mut links = Vec::new();
            for row in &rows {
                let base = lines.len();
                let (wrapped, row_links) = wrap_with_links(row, width);
                for mut link in row_links {
                    link.line += base;
                    links.push(link);
                }
                lines.extend(wrapped);
            }
            (lines, formulas, links)
        }
    }
}

fn entry_rows(entry: &Entry, view: View, theme: &Theme, images: &mut Vec<Formula>) -> Vec<Row> {
    match entry {
        Entry::Thinking(text) => thinking_rows(text, view.thinking, theme, view.room.0 as usize),
        Entry::User(text) => user_rows(
            text,
            theme,
            view.room.0 as usize,
            view.images,
            view.scale,
            images,
        ),
        Entry::Assistant(text) => markdown_over(
            text,
            theme,
            Style::new(),
            view.room.0 as usize,
            view.images,
            view.scale,
            images,
        ),
        Entry::Image(image) => {
            let mut out: Vec<Row> = vec![Row::plain(vec![Span::styled(
                image::fallback(&image.name, image.width, image.height),
                dim(theme),
            )])];
            if view.images {
                let fit = image::fit((image.width, image.height), (view.room.0, image::MAX_ROWS));
                out.extend(iter::repeat_n(Row::plain(Vec::new()), fit.rows as usize));
            }
            out
        }
        Entry::Note(kind, text) => {
            let style = match kind {
                NoteKind::Info => dim(theme),
                NoteKind::Plugin => Style::new().fg(theme.tool_output),
                NoteKind::Warn => Style::new().fg(theme.warning),
                NoteKind::Error => Style::new().fg(theme.error),
            };
            text.lines()
                .map(|l| Row::plain(vec![Span::styled(l.to_owned(), style)]))
                .collect()
        }
        Entry::Tool { .. } | Entry::Compaction(_) => Vec::new(),
    }
}

fn compaction_block(
    v: &CompactionView,
    thinking: bool,
    expand: bool,
    spinner: usize,
    theme: &Theme,
    room: usize,
) -> (Vec<Row>, Color) {
    let accent = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
    let muted = Style::new().fg(theme.tool_output);
    let italic = muted.add_modifier(Modifier::ITALIC);
    let (lead, bg) = match &v.state {
        CompactState::Running => (
            format!("{} ", SPINNER[spinner % SPINNER.len()]),
            theme.tool_pending_bg,
        ),
        CompactState::Done(_) => ("✻ ".to_owned(), theme.compact_done_bg),
        CompactState::Failed(_) => ("✻ ".to_owned(), theme.tool_error_bg),
    };
    let mut rows = vec![Row::plain(vec![
        Span::styled(lead, Style::new().fg(theme.warning)),
        Span::styled("compaction", accent),
        Span::styled(format!("  {}", v.header), muted),
    ])];
    let reasoning = v.reasoning.trim();
    if !reasoning.is_empty() {
        rows.push(Row::default());
        if expand && thinking {
            rows.extend(thinking_rows(
                reasoning,
                true,
                theme,
                room.saturating_sub(2),
            ));
        } else {
            let hint = if thinking {
                "ctrl+o shows all"
            } else {
                "ctrl+t shows it"
            };
            rows.push(Row::plain(vec![Span::styled(
                format!(
                    "∴ reasoned for {} lines · {hint}",
                    reasoning.lines().count()
                ),
                italic,
            )]));
        }
    }
    if !v.summary.trim().is_empty() {
        rows.push(Row::default());
        let lines: Vec<&str> = v.summary.trim_end().lines().collect();
        let running = matches!(v.state, CompactState::Running);
        if expand || lines.len() <= PREVIEW_LINES {
            rows.extend(markdown(&v.summary, theme, room));
        } else {
            let note = muted.add_modifier(Modifier::ITALIC);
            let (shown, hidden) = if running {
                let hidden = lines.len() - PREVIEW_LINES;
                (
                    lines[hidden..].join("\n"),
                    format!("… {hidden} earlier lines"),
                )
            } else {
                (
                    lines[..PREVIEW_LINES].join("\n"),
                    format!("… {} more lines", lines.len() - PREVIEW_LINES),
                )
            };
            rows.extend(markdown(&shown, theme, room));
            rows.push(Row::plain(vec![Span::styled(
                format!("{hidden} · ctrl+o shows all"),
                note,
            )]));
        }
    }
    match &v.state {
        CompactState::Done(line) if !line.is_empty() => {
            rows.push(Row::default());
            rows.push(Row::plain(vec![Span::styled(line.clone(), italic)]));
        }
        CompactState::Failed(why) => {
            rows.push(Row::default());
            rows.push(Row::plain(vec![Span::styled(
                format!("compaction failed: {why}"),
                Style::new().fg(theme.tool_error_text),
            )]));
        }
        _ => {}
    }
    (rows, bg)
}

fn tool_output(name: &str, content: &str) -> (Vec<String>, Option<String>) {
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    if name != "bash" {
        return (lines, None);
    }
    let status = match lines.first().map(String::as_str) {
        Some("exit code 0") => {
            lines.remove(0);
            None
        }
        Some(first)
            if first.starts_with("exit code")
                || first.starts_with("timed out")
                || first.starts_with("killed by")
                || first.starts_with("cancelled") =>
        {
            Some(lines.remove(0))
        }
        _ => None,
    };
    lines.retain(|l| l != "--- stdout ---" && l != "--- stderr ---");
    (lines, status)
}

fn background_block(
    rows: &mut [Row],
    bg: &mut Color,
    tasks: &[TaskView],
    spinner: usize,
    now: Instant,
    theme: &Theme,
) {
    if tasks.is_empty() {
        return;
    }
    let running = tasks.iter().any(|task| task.state == TaskState::Running);
    let unknown = tasks
        .iter()
        .any(|task| task.state == TaskState::Unavailable);
    *bg = if running || unknown {
        theme.tool_pending_bg
    } else if tasks.iter().all(|task| task.state == TaskState::Succeeded) {
        theme.tool_success_bg
    } else {
        theme.tool_error_bg
    };
    if let Some(row) = rows.first_mut() {
        if running {
            row.spans.insert(
                0,
                Span::styled(
                    format!("{} ", SPINNER[spinner % SPINNER.len()]),
                    Style::new().fg(theme.warning),
                ),
            );
        }
        for task in tasks {
            row.spans.push(Span::styled(
                format!(
                    "  [{}: {} · {}]",
                    task.id,
                    task.state.label(),
                    tasks_elapsed_text(task.elapsed(now))
                ),
                dim(theme),
            ));
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Timing<'a> {
    elapsed: Option<&'a str>,
    limit: Option<u64>,
}

impl Timing<'_> {
    fn words(&self) -> String {
        let mut words = String::new();
        if let Some(elapsed) = self.elapsed {
            words.push_str(&format!(" · {elapsed}"));
        }
        if let Some(seconds) = self.limit {
            if self.elapsed.is_some() {
                words.push_str(&format!(" of {seconds}s"));
            } else {
                words.push_str(&format!(" · {seconds}s limit"));
            }
        }
        words
    }
}

fn tool_block(
    name: &str,
    detail: &str,
    result: Option<&(bool, String)>,
    diff: Option<&str>,
    view: &View,
    timing: Timing<'_>,
    theme: &Theme,
) -> (Vec<Row>, Color) {
    let (expand, spinner) = (view.expand, view.spinner);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let accent = Style::new()
        .fg(theme.tool_title)
        .add_modifier(Modifier::BOLD);
    let mut detail_lines = detail.lines();
    let first = detail_lines.next().unwrap_or_default().to_owned();
    let mut header = Vec::new();
    if result.is_none() && !view.activity {
        header.push(Span::styled(
            format!("{} ", SPINNER[spinner % SPINNER.len()]),
            Style::new().fg(theme.warning),
        ));
    }
    if name == "bash" && !first.is_empty() {
        header.push(Span::styled("$ ", accent));
        header.push(Span::styled(first, bold));
    } else {
        header.push(Span::styled(name.to_owned(), accent));
        if !first.is_empty() {
            header.push(Span::raw(" "));
            header.push(Span::styled(first, bold));
        }
    }
    let tail = timing.words();
    if !tail.is_empty() {
        header.push(Span::styled(tail, dim(theme)));
    }
    let mut rows = vec![Row::plain(header)];
    let more: Vec<&str> = detail_lines.collect();
    if expand {
        rows.extend(
            more.iter()
                .map(|l| Row::plain(vec![Span::styled((*l).to_owned(), bold)])),
        );
    } else if !more.is_empty() {
        rows[0].spans.push(Span::styled(" …", dim(theme)));
    }
    let Some((ok, content)) = result else {
        return (rows, theme.tool_pending_bg);
    };
    let (bg, text) = if *ok {
        (theme.tool_success_bg, Style::new().fg(theme.tool_output))
    } else {
        (theme.tool_error_bg, Style::new().fg(theme.tool_error_text))
    };
    let (lines, status) = tool_output(name, content);
    let note = Style::new()
        .fg(theme.tool_output)
        .add_modifier(Modifier::ITALIC);
    let mut body: Vec<Row> = Vec::new();
    if let (Some(diff), true) = (diff, *ok) {
        body = diff_rows(diff, expand, theme);
    } else if name == "read" && *ok && !expand {
        body.push(Row::plain(vec![Span::styled(
            format!("{} lines", lines.len()),
            note,
        )]));
    } else if expand || lines.len() <= PREVIEW_LINES {
        body.extend(
            lines
                .iter()
                .map(|l| Row::plain(vec![Span::styled(l.clone(), text)])),
        );
    } else if name == "bash" {
        let hidden = lines.len() - PREVIEW_LINES;
        body.push(Row::plain(vec![Span::styled(
            format!("… {hidden} earlier lines · ctrl+o shows all"),
            note,
        )]));
        body.extend(
            lines[hidden..]
                .iter()
                .map(|l| Row::plain(vec![Span::styled(l.clone(), text)])),
        );
    } else {
        body.extend(
            lines[..PREVIEW_LINES]
                .iter()
                .map(|l| Row::plain(vec![Span::styled(l.clone(), text)])),
        );
        body.push(Row::plain(vec![Span::styled(
            format!(
                "… {} more lines · ctrl+o shows all",
                lines.len() - PREVIEW_LINES
            ),
            note,
        )]));
    }
    if let Some(status) = status {
        body.push(Row::plain(vec![Span::styled(
            status,
            Style::new()
                .fg(theme.tool_error_text)
                .add_modifier(Modifier::BOLD),
        )]));
    }
    if !body.is_empty() {
        rows.push(Row::default());
        rows.extend(body);
    }
    (rows, bg)
}

const DIFF_PREVIEW: usize = 16;

fn diff_rows(diff: &str, expand: bool, theme: &Theme) -> Vec<Row> {
    let lines: Vec<&str> = diff.lines().collect();
    let width = lines
        .iter()
        .filter_map(|l| l.get(1..)?.split(' ').next())
        .map(str::len)
        .max()
        .unwrap_or(1);
    let shown = if expand {
        lines.len()
    } else {
        lines.len().min(DIFF_PREVIEW)
    };
    let gutter = Style::new().fg(theme.tool_diff_context);
    let mut rows = Vec::new();
    for line in &lines[..shown] {
        let (tag, rest) = line.split_at(line.len().min(1));
        if tag == "~" {
            rows.push(Row::plain(vec![Span::styled(
                format!("{:>width$}   ⋯", ""),
                gutter,
            )]));
            continue;
        }
        let (number, text) = rest.split_once(' ').unwrap_or((rest, ""));
        let (sign, style) = match tag {
            "-" => ("-", Style::new().fg(theme.tool_diff_removed)),
            "+" => ("+", Style::new().fg(theme.tool_diff_added)),
            _ => (" ", Style::new().fg(theme.tool_output)),
        };
        rows.push(Row {
            first: vec![
                Span::styled(sign.to_owned(), style),
                Span::styled(format!("{number:>width$} │ "), gutter),
            ],
            rest: vec![Span::styled(format!(" {:>width$} │ ", ""), gutter)],
            spans: vec![Span::styled(text.to_owned(), style)],
            links: Vec::new(),
        });
    }
    if shown < lines.len() {
        rows.push(Row::plain(vec![Span::styled(
            format!("… {} more lines · ctrl+o shows all", lines.len() - shown),
            Style::new()
                .fg(theme.tool_output)
                .add_modifier(Modifier::ITALIC),
        )]));
    }
    rows
}

fn shaded(rows: &[Row], bg: Color, width: usize) -> (Vec<Line<'static>>, Vec<Link>) {
    let fill = Style::new().bg(bg);
    let blank = || Line::from(Span::styled(" ".repeat(width), fill));
    let inner = width.saturating_sub(2).max(1);
    let mut out = vec![blank()];
    let mut links = Vec::new();
    for row in rows {
        let base = out.len();
        let (wrapped, row_links) = wrap_with_links(row, inner);
        for mut link in row_links {
            link.line += base;
            link.start = link.start.saturating_add(1);
            link.end = link.end.saturating_add(1);
            links.push(link);
        }
        for line in wrapped {
            let used = spans_width(&line.spans);
            let mut spans = vec![Span::styled(" ", fill)];
            spans.extend(
                line.spans
                    .into_iter()
                    .map(|s| Span::styled(s.content, s.style.bg(bg))),
            );
            spans.push(Span::styled(
                " ".repeat(width.saturating_sub(used + 1)),
                fill,
            ));
            out.push(Line::from(spans));
        }
    }
    out.push(blank());
    (out, links)
}

#[cfg_attr(test, derive(Clone))]
struct At {
    line: usize,
    column: Option<u16>,
    picture: Picture,
    source: Option<FormulaText>,
    id: u32,
}

#[cfg_attr(test, derive(Clone))]
struct Picture {
    image: Image,
    cells: image::Fit,
}

#[cfg_attr(test, derive(Clone))]
struct FormulaText {
    tex: Arc<str>,
    inline: bool,
    typst: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LayoutKey {
    width: u16,
    expand: bool,
    thinking: bool,
    images: bool,
    scale: u32,
    cell: (u32, u32),
}

pub struct Cached {
    key: LayoutKey,
    lines: Vec<Line<'static>>,
    text: Arc<[String]>,
    pictures: Vec<At>,
    links: Vec<Link>,
    attachment: Option<image::Fit>,
}

fn transcript_view(app: &App, width: u16, activity: bool) -> View {
    View {
        expand: app.expand_tools,
        thinking: app.show_thinking,
        spinner: app.spinner,
        activity,
        room: (width.max(1), image::MAX_ROWS),
        images: app.protocol != image::Protocol::Text,
        scale: app.header.math_scale,
    }
}

fn refresh_transcript(
    entries: &[Entry],
    cache: &mut [Option<Cached>],
    cache_theme: &mut Option<Theme>,
    view: View,
    theme: &Theme,
    now: Instant,
) {
    if cache_theme.as_ref() != Some(theme) {
        cache.fill_with(|| None);
        *cache_theme = Some(theme.clone());
    }
    let key = LayoutKey {
        width: view.room.0,
        expand: view.expand,
        thinking: view.thinking,
        images: view.images,
        scale: view.scale.to_bits(),
        cell: image::cell_px(),
    };
    for (index, (entry, cached)) in entries.iter().zip(cache).enumerate() {
        let running = match entry {
            Entry::Tool { result, tasks, .. } => {
                result.is_none() || tasks.iter().any(|task| task.state == TaskState::Running)
            }
            Entry::Compaction(view) => view.state == CompactState::Running,
            _ => false,
        };
        if !running && cached.as_ref().is_some_and(|cached| cached.key == key) {
            continue;
        }
        let (mut lines, formulas, links) = entry_render(entry, view, theme, now);
        let pictures = resolve_formulas(index, &mut lines, formulas);
        let attachment = match entry {
            Entry::Image(image) => Some(image::fit((image.width, image.height), view.room)),
            _ => None,
        };
        let text = lines.iter().map(plain).collect();
        *cached = Some(Cached {
            key,
            lines,
            text,
            pictures,
            links,
            attachment,
        });
    }
}

fn resolve_formulas(entry: usize, lines: &mut [Line<'static>], formulas: Vec<Formula>) -> Vec<At> {
    let mut pictures = Vec::with_capacity(formulas.len());
    let mut row = 0;
    for (index, formula) in formulas.into_iter().enumerate() {
        while let Some(line) = lines.get_mut(row) {
            let Some(column) = unmark(line) else {
                row += 1;
                continue;
            };
            let (line, column) = if formula.inline {
                (row, Some(column as u16))
            } else {
                *line = Line::default();
                (row, None)
            };
            pictures.push(At {
                line,
                column,
                picture: Picture {
                    cells: image::Fit {
                        cols: formula.cells.0.max(1),
                        rows: formula.cells.1.max(1),
                        scaled: true,
                    },
                    image: formula.image,
                },
                source: Some(FormulaText {
                    tex: formula.source.into(),
                    inline: formula.inline,
                    typst: formula.notation == math::Notation::Typst,
                }),
                id: picture_id(entry, index + 1),
            });
            break;
        }
    }
    pictures
}

fn transcript_len(cache: &[Option<Cached>]) -> usize {
    let rows: usize = cache.iter().flatten().map(|entry| entry.lines.len()).sum();
    rows + cache.len().saturating_sub(1)
}

fn transcript_entries(cache: &[Option<Cached>]) -> impl Iterator<Item = (usize, usize, &Cached)> {
    let mut start = 0;
    cache.iter().enumerate().filter_map(move |(index, entry)| {
        if index > 0 {
            start += 1;
        }
        let entry = entry.as_ref()?;
        let first = start;
        start += entry.lines.len();
        Some((index, first, entry))
    })
}

struct TranscriptRows {
    visible: Vec<Line<'static>>,
    text: CopyLines,
    sources: Vec<Source>,
    links: Vec<Link>,
    placed: Vec<Placed>,
}

fn transcript_rows(
    entries: &[Entry],
    cache: &[Option<Cached>],
    question: Vec<Line<'static>>,
    viewport: Range<usize>,
) -> TranscriptRows {
    let mut rows = TranscriptRows {
        visible: Vec::with_capacity(viewport.len()),
        text: CopyLines::default(),
        sources: Vec::new(),
        links: Vec::new(),
        placed: Vec::new(),
    };
    for (index, start, entry) in transcript_entries(cache) {
        rows.add_gap(start, &viewport);
        rows.add_visible(start, &entry.lines, &viewport);
        rows.text.append(Arc::clone(&entry.text));
        if let (Some(cells), Entry::Image(image)) = (entry.attachment, &entries[index]) {
            rows.place(
                start + 1,
                0,
                picture_id(index, 0),
                cells,
                image,
                &viewport,
                true,
            );
        }
        for at in &entry.pictures {
            rows.add_picture(start, at, &viewport);
        }
        for link in &entry.links {
            let line = start + link.line;
            if viewport.contains(&line) {
                rows.links.push(Link {
                    line,
                    start: link.start,
                    end: link.end,
                    url: Arc::clone(&link.url),
                });
            }
        }
    }
    let start = rows.text.len();
    if !question.is_empty() {
        let text: Arc<[String]> = question.iter().map(plain).collect();
        for (offset, row_text) in text.iter().enumerate() {
            let line = start + offset;
            if viewport.contains(&line) {
                rows.links.extend(line_bare_links(line, row_text));
            }
        }
        rows.add_visible(start, &question, &viewport);
        rows.text.append(text);
    }
    rows
}

impl TranscriptRows {
    fn add_gap(&mut self, end: usize, viewport: &Range<usize>) {
        while self.text.len() < end {
            if viewport.contains(&self.text.len()) {
                self.visible.push(Line::default());
            }
            self.text.blank();
        }
    }

    fn add_visible(&mut self, start: usize, lines: &[Line<'static>], viewport: &Range<usize>) {
        let first = viewport.start.saturating_sub(start);
        let end = viewport.end.saturating_sub(start).min(lines.len());
        if first < end {
            self.visible.extend_from_slice(&lines[first..end]);
        }
    }

    fn add_picture(&mut self, start: usize, at: &At, viewport: &Range<usize>) {
        let line = start + at.line;
        let column = at.column.unwrap_or(0);
        let Picture { image, cells } = &at.picture;
        if let Some(source) = &at.source
            && !source.tex.is_empty()
        {
            self.sources.push(Source {
                line,
                column,
                rows: cells.rows,
                cols: cells.cols,
                inline: source.inline,
                typst: source.typst,
                tex: Arc::clone(&source.tex),
            });
        }
        self.place(
            line,
            column,
            at.id,
            *cells,
            image,
            viewport,
            at.source.is_none(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn place(
        &mut self,
        line: usize,
        column: u16,
        id: u32,
        cells: image::Fit,
        image: &Image,
        viewport: &Range<usize>,
        crop_to_fit: bool,
    ) {
        if image::band(line, cells.rows, viewport.start, viewport.len()).is_some() {
            self.placed.push(Placed {
                line,
                column,
                id,
                box_: cells,
                pixels: (image.width, image.height),
                data: image.data.clone(),
                crop_to_fit,
            });
        }
    }
}

#[cfg(test)]
fn transcript_with_images(
    app: &mut App,
    width: u16,
    activity: bool,
) -> (Vec<Line<'static>>, Vec<At>) {
    refresh_lead(app, width, activity);
    let rows = transcript_rows(
        &app.entries,
        &app.cache,
        Vec::new(),
        0..transcript_len(&app.cache),
    );
    let mut pictures = Vec::new();
    for (index, start, entry) in transcript_entries(&app.cache) {
        if let (Some(cells), Entry::Image(image)) = (entry.attachment, &app.entries[index]) {
            pictures.push(At {
                line: start + 1,
                column: None,
                picture: Picture {
                    image: image.clone(),
                    cells,
                },
                source: None,
                id: picture_id(index, 0),
            });
        }
        pictures.extend(entry.pictures.iter().cloned().map(|mut picture| {
            picture.line += start;
            picture
        }));
    }
    (rows.visible, pictures)
}

fn picture_id(entry: usize, within: usize) -> u32 {
    (entry as u32) * 64 + within as u32 + 1
}

fn maths_colour(theme: &Theme) -> (u8, u8, u8) {
    match theme.text {
        Color::Rgb(r, g, b) => (r, g, b),
        _ => match theme.appearance {
            Appearance::Light => (24, 24, 24),
            Appearance::Dark => (232, 232, 232),
        },
    }
}

fn unmark(line: &mut Line<'static>) -> Option<usize> {
    let mut column = 0;
    for span in &mut line.spans {
        let Some(at) = span.content.find(FORMULA) else {
            column += span.content.width();
            continue;
        };
        let before = &span.content[..at];
        let column = column + before.width();
        let chars: Vec<char> = span.content.chars().collect();
        let from = before.chars().count();
        let mut to = from;
        while to < chars.len() && (chars[to] == FORMULA || chars[to] == GUTTER) {
            to += 1;
        }
        let mut blanked: String = chars[..from].iter().collect();
        blanked.extend(iter::repeat_n(' ', to - from));
        blanked.extend(chars[to..].iter());
        *span.content.to_mut() = blanked;
        return Some(column);
    }
    None
}

fn plain(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn selected_style(theme: &Theme) -> Style {
    Style::new().bg(theme.selected_bg).fg(theme.selection_fg)
}

fn shade(line: &mut Line<'static>, from: usize, to: usize, theme: &Theme) {
    if to <= from {
        return;
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut index = 0usize;
    for span in mem::take(&mut line.spans) {
        let text = span.content.into_owned();
        let mut run = String::new();
        let mut selected: Option<bool> = None;
        for c in text.chars() {
            let here = index >= from && index < to;
            index += 1;
            if selected != Some(here) {
                flush(&mut out, &mut run, selected, span.style, theme);
                selected = Some(here);
            }
            run.push(c);
        }
        flush(&mut out, &mut run, selected, span.style, theme);
    }
    line.spans = out;
}

fn flush(
    out: &mut Vec<Span<'static>>,
    run: &mut String,
    selected: Option<bool>,
    style: Style,
    theme: &Theme,
) {
    if run.is_empty() {
        return;
    }
    let text = mem::take(run);
    out.push(match selected {
        Some(true) => Span::styled(text, style.patch(selected_style(theme))),
        _ => Span::styled(text, style),
    });
}

pub(super) fn home_relative(path: &Path) -> String {
    let shown = path.display().to_string();
    match env::var("HOME") {
        Ok(home) if !home.is_empty() && shown.starts_with(&home) => {
            format!("~{}", &shown[home.len()..])
        }
        _ => shown,
    }
}

fn draw_panels(frame: &mut Frame<'_>, panels: &[PanelView], area: Rect, theme: &Theme) {
    let mut y = area.y;
    for panel in panels {
        if y >= area.bottom() {
            break;
        }
        let height = (panel.rows.len() as u16)
            .saturating_add(2)
            .min(area.bottom() - y);
        let room = area.width.saturating_sub(4) as usize;
        let lines: Vec<Line> = panel
            .rows
            .iter()
            .map(|row| match row {
                PanelRow::Text(spans) => Line::from(
                    spans
                        .iter()
                        .map(|span| {
                            let style = match span.tone {
                                Tone::Text => Style::new().fg(theme.tool_output),
                                Tone::Muted => dim(theme),
                                Tone::Success => Style::new().fg(theme.success),
                                Tone::Warning => Style::new().fg(theme.warning),
                                Tone::Error => Style::new().fg(theme.error),
                                Tone::Emphasis => {
                                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
                                }
                            };
                            Span::styled(span.text.clone(), style)
                        })
                        .collect::<Vec<_>>(),
                ),
                PanelRow::Progress {
                    completed,
                    total,
                    label,
                } => {
                    let width = room.saturating_sub(label.width().saturating_add(3));
                    let filled = if *total == 0 {
                        0
                    } else {
                        ((*completed as u128 * width as u128) / *total as u128).min(width as u128)
                            as usize
                    };
                    Line::from(vec![
                        Span::raw(format!("{label} [")),
                        Span::styled("━".repeat(filled), Style::new().fg(theme.accent)),
                        Span::styled("─".repeat(width.saturating_sub(filled)), dim(theme)),
                        Span::raw("]"),
                    ])
                }
            })
            .collect();
        let block = Block::bordered()
            .title(format!("{} · {}", panel.plugin, panel.title))
            .border_style(Style::new().fg(theme.border_muted));
        frame.render_widget(
            Paragraph::new(lines).block(block),
            Rect::new(area.x, y, area.width, height),
        );
        y = y.saturating_add(height);
    }
}

pub fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let area = frame.area();
    app.covered.clear();
    if let Some(dialog) = &mut app.ask {
        dialog.drawn = false;
    }
    let inner_width = area.width.saturating_sub(2) as usize;
    let layout = app.editor.layout(inner_width.max(1));
    let editor_rows = layout.rows.len().clamp(1, MAX_EDITOR_ROWS);
    let queued: Vec<Line> = app
        .steering
        .iter()
        .map(|text| ("steering › ", text))
        .chain(app.queue.iter().map(|text| ("queued › ", text)))
        .take(3)
        .map(|(label, text)| {
            let first = text.lines().next().unwrap_or_default();
            Line::from(vec![
                Span::styled(label, dim(&app.theme)),
                Span::raw(first.to_owned()),
            ])
        })
        .collect();
    let panel_rows = app
        .plugin_panels
        .iter()
        .map(|panel| panel.rows.len() + 2)
        .sum::<usize>()
        .min(area.height as usize / 3);
    let [
        transcript_area,
        panels_area,
        queue_area,
        activity_area,
        editor_area,
        status_area,
    ] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(panel_rows as u16),
        Constraint::Length(queued.len() as u16),
        Constraint::Length(1),
        Constraint::Length(editor_rows as u16 + 2),
        Constraint::Length(1),
    ])
    .areas(area);

    let (cursor_row, cursor_col) = layout.cursor;
    let top = (cursor_row + 1).saturating_sub(editor_rows);
    let shown: Vec<Line> = layout.rows[top..(top + editor_rows).min(layout.rows.len())]
        .iter()
        .copied()
        .map(Line::raw)
        .collect();
    let border = if app.editor.text().trim_start().starts_with('!') {
        app.theme.bash_mode
    } else if app.busy.is_some() {
        app.theme.border_muted
    } else {
        app.theme.border_accent
    };
    let editor = Paragraph::new(shown).block(
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(border)),
    );
    frame.render_widget(editor, editor_area);

    if let Some(name) = &app.worker
        && let Some(index) = app.team.iter().position(|worker| &worker.name == name)
    {
        draw_worker(frame, index, app, transcript_area);
    } else {
        draw_transcript(frame, app, transcript_area, true);
    }
    draw_panels(frame, &app.plugin_panels, panels_area, &app.theme);

    frame.render_widget(Paragraph::new(queued), queue_area);

    let activity = match app.ask_surface() {
        Some(AskSurface::Below) => Line::from(vec![
            Span::styled("question below ", Style::new().fg(app.theme.accent)),
            Span::styled("· end to see it", dim(&app.theme)),
        ]),
        Some(AskSurface::AtEnd | AskSurface::Unseen) => Line::from(vec![
            Span::styled("question ", Style::new().fg(app.theme.accent)),
            Span::styled(
                app.ask.as_ref().map_or(String::new(), AskDialog::help),
                dim(&app.theme),
            ),
        ]),
        Some(AskSurface::Covered) | None => match (&app.busy, &app.stopped) {
            (Some(activity), _) => {
                let spin = SPINNER[app.spinner % SPINNER.len()];
                let what = if app.cancelling {
                    "cancelling…".to_owned()
                } else {
                    match activity {
                        Activity::Waiting => format!("waiting for {}", app.header.model),
                        Activity::Thinking => "thinking".to_owned(),
                        Activity::Compacting => "compacting the conversation".to_owned(),
                        Activity::Writing => "writing".to_owned(),
                        Activity::Tool(name) => format!("running {name}"),
                    }
                };
                Line::from(vec![
                    Span::styled(format!("{spin} "), Style::new().fg(app.theme.warning)),
                    Span::raw(what),
                    Span::styled("  esc to cancel", dim(&app.theme)),
                ])
            }
            (None, Some(reason)) => Line::from(Span::styled(
                format!("session stopped: {reason}"),
                Style::new().fg(app.theme.error),
            )),
            (None, None) => match app.copied.filter(|at| at.elapsed() < COPY_NOTE) {
                Some(_) => {
                    let mut spans = vec![Span::styled(
                        format!("copied {}", app.copied_what),
                        Style::new().fg(app.theme.success),
                    )];
                    if app.copied_what == "the selection" {
                        spans.push(Span::styled(
                            "  (shift+drag still selects in the terminal)",
                            dim(&app.theme),
                        ));
                    }
                    Line::from(spans)
                }
                None => Line::from(Span::styled(
                    "enter send · shift+enter newline · /help",
                    dim(&app.theme),
                )),
            },
        },
    };
    frame.render_widget(Paragraph::new(activity), activity_area);

    if app.ask.is_none() && app.task_picker.is_none() {
        frame.set_cursor_position(Position::new(
            editor_area.x + 1 + cursor_col as u16,
            editor_area.y + 1 + (cursor_row - top) as u16,
        ));
    }

    let workspace = home_relative(&app.header.workspace);
    let right = app.header.status.render(&StatusData {
        provider: &app.header.provider,
        model: &app.header.model,
        usage: app.usage,
        cost: app.cost,
        priced: app.header.priced,
        quota: app.quota.as_ref(),
        running_tasks: app.running_tasks,
        workers: Workers {
            live: app.team.iter().filter(|worker| !worker.finished).count(),
            active: app
                .team
                .iter()
                .filter(|worker| !worker.finished && worker.state == "running")
                .count(),
        },
        context: app.context,
        window: app.header.context_window,
        workspace: &workspace,
        now: SystemTime::now(),
    });
    if !app.header.status.contains(Field::Workspace) {
        let room = (status_area.width as usize).saturating_sub(right.width() + 2);
        let left = keep_tail(&workspace, room);
        frame.render_widget(
            Paragraph::new(left).style(Style::new().fg(app.theme.muted)),
            status_area,
        );
    }
    frame.render_widget(
        Paragraph::new(right)
            .style(Style::new().fg(app.theme.muted))
            .alignment(Alignment::Right),
        status_area,
    );

    draw_menu(frame, app, editor_area);

    let mut surface = None;
    if let Some(selected) = app.overview {
        surface = Some(draw_overview(frame, app, selected, area));
    }
    if let Some(picker) = &app.resume {
        surface = Some(draw_resume(frame, picker, area, &app.theme));
    }
    if let Some(tree) = &mut app.tree {
        surface = Some(draw_tree(frame, tree, area, &app.theme));
    }
    if let Some(confirm) = &app.confirm {
        surface = Some(draw_confirm(frame, confirm, area, &app.theme));
    }
    if let Some(dialog) = &app.settings {
        surface = Some(draw_settings(frame, dialog, area, &app.theme));
    }
    if let Some(dialog) = &app.permissions {
        surface = Some(draw_permissions(frame, dialog, area, &app.theme));
    }
    if let Some(picker) = &app.themes {
        surface = Some(draw_themes(frame, picker, area, &app.theme));
    }
    if let Some(picker) = &app.task_picker {
        surface = Some(draw_tasks(
            frame,
            picker,
            &app.task_views,
            area,
            app.now,
            &app.theme,
        ));
    }
    app.open_url_at = None;
    if let Some(login) = &app.login {
        let (seen, link) = draw_login(frame, login, area, app.spinner, &app.theme);
        app.open_url_at = link;
        surface = Some(seen);
    }
    let had_dialog = app.dialog_seen.is_some();
    let opened = !had_dialog && surface.is_some();
    app.dialog_seen = surface;
    if opened || (had_dialog && app.dialog_seen.is_none()) {
        app.selection = None;
    }
    if app.dialog_seen.is_some() {
        app.covered.push(area);
    }
    shade_dialog(frame, app);
}

fn shade_dialog(frame: &mut Frame<'_>, app: &App) {
    let (Some(seen), Some(sel)) = (app.dialog_seen.as_ref(), app.selection) else {
        return;
    };
    if sel.is_empty() {
        return;
    }
    let (first, last) = sel.ends();
    let buf = frame.buffer_mut();
    let height = seen.lines.len() as u16;
    for line in first.line..=last.line.min(seen.lines.len().saturating_sub(1)) {
        let row = seen.area.y.saturating_add(line as u16);
        if line as u16 >= height || row >= seen.area.bottom() {
            break;
        }
        let chars = seen.lines[line].chars().count();
        let from = if line == first.line { first.ch } else { 0 };
        let to = if line == last.line {
            last.ch.min(chars)
        } else {
            chars
        };
        for ch in from..to {
            let col = seen.area.x.saturating_add(ch as u16);
            if col >= seen.area.right() {
                break;
            }
            let cell = &mut buf[(col, row)];
            cell.set_style(cell.style().patch(selected_style(&app.theme)));
        }
    }
}

fn ask_rows(
    dialog: &AskDialog,
    width: usize,
    room: Option<usize>,
    theme: &Theme,
) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let width = width.max(8);
    let accent = Style::new().fg(theme.accent);
    let question = &dialog.asked.question;
    let has_preview = question
        .choices
        .iter()
        .any(|choice| !choice.preview.trim().is_empty());
    let panel = (has_preview && width >= PREVIEW_SIDE_MIN).then(|| (width * 2 / 5).clamp(20, 48));
    let column_width = panel.map_or(width, |panel| width - panel - 2);
    let preview = dialog
        .choice(dialog.selected)
        .and_then(|row| question.choices.get(row))
        .map(|choice| choice.preview.as_str())
        .unwrap_or_default();

    let mut column: Vec<Line<'static>> = vec![Line::default()];
    for line in wrap_columns(&question.question, column_width.saturating_sub(2), 4) {
        column.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(line, Style::new().add_modifier(Modifier::BOLD)),
        ]));
    }
    column.push(Line::default());
    let rows = dialog.rows();
    for (index, choice) in question.choices.iter().enumerate() {
        column.extend(choice_rows(
            column_width,
            index + 1,
            &choice.label,
            &choice.description,
            choice.recommended,
            index == dialog.selected,
            theme,
        ));
    }
    if question.allow_other && rows > 0 {
        column.extend(choice_rows(
            column_width,
            question.choices.len() + 1,
            "Type something…",
            "an answer of your own",
            false,
            dialog.selected + 1 == rows,
            theme,
        ));
    }
    if panel.is_none() && has_preview {
        let wrapped: Vec<Vec<String>> = question
            .choices
            .iter()
            .map(|choice| {
                if choice.preview.trim().is_empty() {
                    Vec::new()
                } else {
                    wrap_columns(&choice.preview, column_width.saturating_sub(4), usize::MAX)
                }
            })
            .collect();
        let tallest = wrapped.iter().map(Vec::len).max().unwrap_or(0);
        let cap = match room {
            Some(room) => room.saturating_sub(column.len() + 4).min(MAX_PREVIEW_ROWS),
            None => MAX_PREVIEW_ROWS,
        };
        let shown = tallest.min(cap);
        if shown > 0 {
            let selected = dialog
                .choice(dialog.selected)
                .and_then(|row| wrapped.get(row));
            column.push(Line::default());
            column.push(Line::from(vec![
                Span::raw("    "),
                Span::styled("preview", dim(theme)),
            ]));
            for index in 0..shown {
                column.push(match selected.and_then(|lines| lines.get(index)) {
                    Some(line) => Line::from(vec![
                        Span::raw("    "),
                        Span::styled(line.clone(), Style::new()),
                    ]),
                    None => Line::default(),
                });
            }
            if tallest > shown {
                let more = selected.map_or(0, |lines| lines.len().saturating_sub(shown));
                let plural = if more == 1 { "" } else { "s" };
                let footer = if more == 0 {
                    String::new()
                } else {
                    format!("… {more} more line{plural}")
                };
                column.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(footer, dim(theme)),
                ]));
            }
        }
    }
    column.push(Line::default());
    let mut note = None;
    let (label, text) = match &dialog.stage {
        AskStage::Choosing => ("", ""),
        AskStage::Noting { text, .. } => ("note › ", text.as_str()),
        AskStage::Typing { text } => ("answer › ", text.as_str()),
    };
    if !matches!(dialog.stage, AskStage::Choosing) {
        let room = column_width.saturating_sub(2 + label.width());
        let used = text.width().min(room);
        let col = (2 + label.width() + used).min(column_width.saturating_sub(1));
        note = Some((column.len(), col));
        column.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(label.to_owned(), accent),
            Span::styled(
                keep_tail(text, room),
                Style::new().add_modifier(Modifier::UNDERLINED),
            ),
        ]));
    }
    if let Some(error) = &dialog.error {
        column.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                clip(error, column_width.saturating_sub(2)),
                Style::new().fg(theme.error),
            ),
        ]));
    }

    let mut rule = "── Question ".to_owned();
    rule.push_str(&"─".repeat(width.saturating_sub(rule.width())));
    let mut lines = vec![Line::from(Span::styled(
        rule,
        Style::new().fg(theme.border_accent),
    ))];
    let cursor = note.map(|(row, col)| (row + 1, col));
    match panel {
        Some(panel_width) => {
            let right = preview_panel(preview, panel_width, column.len(), theme);
            for index in 0..column.len() {
                lines.push(with_panel(
                    column.get(index),
                    right.get(index),
                    column_width,
                    theme,
                ));
            }
        }
        None => lines.extend(column),
    }
    (lines, cursor)
}

fn preview_panel(preview: &str, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut panel = vec![Line::from(Span::styled("preview", dim(theme)))];
    let wrapped = if preview.trim().is_empty() {
        Vec::new()
    } else {
        wrap_columns(preview, width, usize::MAX)
    };
    let room = rows.saturating_sub(1);
    let shown = if wrapped.len() > room {
        room.saturating_sub(1)
    } else {
        wrapped.len()
    };
    for line in wrapped.iter().take(shown) {
        panel.push(Line::from(Span::styled(line.clone(), Style::new())));
    }
    if wrapped.len() > shown {
        let more = wrapped.len() - shown;
        let plural = if more == 1 { "" } else { "s" };
        panel.push(Line::from(Span::styled(
            format!("… {more} more line{plural}"),
            dim(theme),
        )));
    }
    panel
}

fn with_panel(
    left: Option<&Line<'static>>,
    right: Option<&Line<'static>>,
    column_width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = left.map(|line| line.spans.clone()).unwrap_or_default();
    let used: usize = spans.iter().map(|span| span.content.width()).sum();
    spans.push(Span::raw(" ".repeat(column_width.saturating_sub(used))));
    spans.push(Span::styled("│ ", dim(theme)));
    if let Some(right) = right {
        spans.extend(right.spans.clone());
    }
    Line::from(spans)
}

const MAX_PREVIEW_ROWS: usize = 10;

const PREVIEW_SIDE_MIN: usize = 64;

fn choice_rows(
    width: usize,
    number: usize,
    label: &str,
    description: &str,
    recommended: bool,
    selected: bool,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let accent = Style::new().fg(theme.accent);
    let style = if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    let marker = if recommended { "  (recommended)" } else { "" };
    let budget = width.saturating_sub(4 + marker.width()).max(4);
    let mut spans = vec![
        Span::styled(if selected { "  › " } else { "    " }, accent),
        Span::styled(format!("{number}. {}", clip(label, budget)), style),
    ];
    if recommended {
        spans.push(Span::styled(marker, Style::new().fg(theme.success)));
    }
    let mut lines = vec![Line::from(spans)];
    for line in wrap_columns(description, width.saturating_sub(6), 3) {
        if line.is_empty() {
            continue;
        }
        lines.push(Line::from(vec![
            Span::raw("      "),
            Span::styled(line, dim(theme)),
        ]));
    }
    lines
}

fn draw_confirm(frame: &mut Frame<'_>, confirm: &Confirm, area: Rect, theme: &Theme) -> Seen {
    let width = area.width.saturating_sub(4).min(84);
    let inner = width.saturating_sub(2) as usize;
    let (what, asked) = confirm.asked();
    let lines = vec![
        Line::from(Span::styled(keep_head(&what, inner), Style::new())),
        Line::from(Span::styled(keep_head(&asked, inner), Style::new())),
        Line::default(),
        Line::from(Span::styled(
            keep_head("y summarize · n do not · esc stay where you are", inner),
            dim(theme),
        )),
    ];
    modal(
        frame,
        area,
        width,
        " Leave this branch ",
        lines,
        None,
        theme,
    )
    .seen
}

fn draw_menu(frame: &mut Frame<'_>, app: &mut App, editor_area: Rect) {
    const ROWS: usize = 8;
    let Some(popup) = app.popup() else {
        return;
    };
    let selected = popup.selected;
    let top = (selected + 1).saturating_sub(ROWS);
    let label_width = popup
        .items
        .iter()
        .map(|(label, _)| label.width())
        .max()
        .unwrap_or(0);
    let accent = Style::new().fg(app.theme.accent);
    let room = (editor_area.width as usize).saturating_sub(4);
    let lines: Vec<Line> = popup
        .items
        .iter()
        .enumerate()
        .skip(top)
        .take(ROWS)
        .map(|(i, (label, about))| {
            let chosen = i == selected;
            let label = keep_tail(label, room);
            let mut spans = vec![
                Span::styled(if chosen { "› " } else { "  " }, accent),
                Span::styled(
                    format!("{label:<label_width$}"),
                    if chosen {
                        accent.add_modifier(Modifier::BOLD)
                    } else {
                        Style::new()
                    },
                ),
            ];
            if !about.is_empty() {
                spans.push(Span::styled(format!("  {about}"), dim(&app.theme)));
            }
            Line::from(spans)
        })
        .collect();
    let height = lines.len() as u16 + 2;
    let rect = Rect::new(
        editor_area.x,
        editor_area.y.saturating_sub(height),
        editor_area.width,
        height.min(editor_area.y),
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(dim(&app.theme))
                .title_bottom(Span::styled(popup.hint, dim(&app.theme))),
        ),
        rect,
    );
    app.covered.push(rect);
}

fn login_title(login: &Login) -> String {
    let c = login.choice();
    if login.purpose() == Purpose::Model {
        return match login.in_force() {
            Some((provider, model)) if !model.is_empty() => {
                format!(" Model · {provider} / {model} ")
            }
            Some((provider, _)) => format!(" Model · {provider} "),
            None => " Model ".to_owned(),
        };
    }
    if c.custom {
        return " Add a compatible server ".to_owned();
    }
    format!(" Log in to {} ", c.name)
}

fn draw_login(
    frame: &mut Frame<'_>,
    login: &Login,
    area: Rect,
    spinner: usize,
    theme: &Theme,
) -> (Seen, Option<Rect>) {
    let mut link_at = None;
    let width = area.width.saturating_sub(4).min(76);
    let inner = width.saturating_sub(2) as usize;
    let accent = Style::new().fg(theme.accent);
    let mut lines: Vec<Line> = Vec::new();
    let mut cursor = None;
    let title = match &login.stage {
        Stage::Pick => {
            lines.push(Line::from("Choose a provider".bold()));
            lines.push(Line::default());
            let name_width = login
                .choices
                .iter()
                .filter(|c| !c.custom)
                .map(|c| c.name.width())
                .max()
                .unwrap_or(0);
            for (i, c) in login.choices.iter().enumerate() {
                let chosen = i == login.selected;
                let mut spans = vec![
                    Span::styled(if chosen { "› " } else { "  " }, accent),
                    Span::styled(
                        format!("{:<name_width$}", c.name),
                        if chosen {
                            Style::new().add_modifier(Modifier::BOLD)
                        } else {
                            Style::new()
                        },
                    ),
                ];
                if !c.detail.is_empty() {
                    spans.push(Span::styled(format!("  {}", c.detail), dim(theme)));
                }
                if !c.status.is_empty() {
                    spans.push(Span::styled(
                        format!("  {}", c.status),
                        Style::new().fg(theme.success),
                    ));
                }
                lines.push(Line::from(spans));
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "↑↓ choose · enter select · esc close",
                dim(theme),
            )));
            " Log in ".to_owned()
        }
        Stage::ClaudeSetup => {
            lines.push(Line::from(
                "Experimental Claude Code (external login)".bold(),
            ));
            for text in [provider::CLAUDE_CODE_SETUP, provider::CLAUDE_CODE_AUTH] {
                for line in wrap_text(text, inner) {
                    lines.push(Line::from(Span::styled(line, dim(theme))));
                }
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled("esc back", dim(theme))));
            login_title(login)
        }
        Stage::Fill => {
            let (fields, at) = (&login.fields, login.at);
            for (i, f) in fields.iter().enumerate().take(at + 1) {
                let shown = if f.masked() {
                    "•".repeat(f.value.chars().count())
                } else {
                    f.value.clone()
                };
                if i < at {
                    let shown = if shown.is_empty() {
                        "(none)".into()
                    } else {
                        shown
                    };
                    let label = format!("{}: ", f.label);
                    let room = inner.saturating_sub(label.width());
                    lines.push(Line::from(vec![
                        Span::styled(label, dim(theme)),
                        Span::raw(keep_tail(&shown, room)),
                    ]));
                    continue;
                }
                lines.push(Line::from(Span::styled(
                    f.label,
                    Style::new().add_modifier(Modifier::BOLD),
                )));
                let visible = keep_tail(&shown, inner.saturating_sub(3));
                cursor = Some((lines.len(), 2 + visible.width()));
                lines.push(Line::from(vec![
                    Span::styled("› ", accent),
                    Span::raw(visible),
                ]));
                if f.masked() {
                    if let Some(page) = provider::key_page(&login.choice().name) {
                        lines.push(Line::from(Span::styled(
                            format!("get one at {page}"),
                            dim(theme),
                        )));
                    }
                    let note = format!("stored in {}, readable only by you", login.auth_path);
                    lines.push(Line::from(Span::styled(
                        keep_tail(&note, inner),
                        dim(theme),
                    )));
                }
            }
            if let Some(e) = &login.error {
                lines.push(Line::from(Span::styled(
                    keep_tail(e, inner),
                    Style::new().fg(theme.error),
                )));
            }
            lines.push(Line::default());
            let enter = if login.choice().decision_only {
                "enter save"
            } else {
                "enter next"
            };
            let esc = if login.esc_closes() {
                "esc close"
            } else {
                "esc back"
            };
            lines.push(Line::from(Span::styled(
                format!("{enter} · {esc}"),
                dim(theme),
            )));
            login_title(login)
        }
        Stage::Checking { .. } => {
            let picker = login.purpose() == Purpose::Model;
            let spin = SPINNER[spinner % SPINNER.len()];
            lines.push(Line::from(vec![
                Span::styled(format!("{spin} "), Style::new().fg(theme.warning)),
                Span::raw(if picker {
                    "listing what every provider serves…"
                } else {
                    "checking the key and listing models…"
                }),
            ]));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                if picker { "esc close" } else { "esc back" },
                dim(theme),
            )));
            login_title(login)
        }
        Stage::SigningIn { .. } => {
            let d = &login.device;
            if let Some(code) = &d.code {
                lines.push(Line::from("A browser on any device signs this in".bold()));
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::styled("  1. open  ", dim(theme)),
                    Span::styled(
                        d.url.clone(),
                        Style::new()
                            .fg(theme.accent)
                            .add_modifier(Modifier::UNDERLINED),
                    ),
                ]));
                let start = "  1. open  ".width();
                let room = inner.saturating_sub(start);
                let shown = d.url.width().min(room);
                link_at = Some((lines.len() - 1, start, shown));
                lines.push(Line::from(vec![
                    Span::styled("  2. enter ", dim(theme)),
                    Span::styled(
                        code.clone(),
                        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                    ),
                ]));
                let spin = SPINNER[spinner % SPINNER.len()];
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::styled(format!("{spin} "), Style::new().fg(theme.warning)),
                    Span::raw("waiting for the sign-in…"),
                ]));
                lines.push(Line::from(Span::styled(
                    "the code is on your clipboard, ready to paste",
                    dim(theme),
                )));
            } else if let Some(why) = &d.error {
                for line in wrap_text(why, inner) {
                    lines.push(Line::from(Span::styled(line, Style::new().fg(theme.error))));
                }
            } else {
                let spin = SPINNER[spinner % SPINNER.len()];
                lines.push(Line::from(vec![
                    Span::styled(format!("{spin} "), Style::new().fg(theme.warning)),
                    Span::raw("asking for a sign-in code…"),
                ]));
            }
            if let Some(why) = &d.error
                && d.code.is_some()
            {
                lines.push(Line::default());
                for line in wrap_text(why, inner) {
                    lines.push(Line::from(Span::styled(line, Style::new().fg(theme.error))));
                }
            }
            lines.push(Line::default());
            let hint = if d.url.is_empty() {
                "esc cancel".to_owned()
            } else {
                "o open · c copy link · esc cancel".to_owned()
            };
            lines.push(Line::from(Span::styled(hint, dim(theme))));
            login_title(login)
        }
        Stage::Models {
            models,
            filter,
            selected,
            note,
        } => {
            lines.push(Line::from("Choose a model".bold()));
            if let Some(note) = note {
                for line in wrap_text(note, inner) {
                    lines.push(Line::from(Span::styled(
                        line,
                        Style::new().fg(theme.warning),
                    )));
                }
            }
            let visible = keep_tail(filter, inner.saturating_sub(10));
            cursor = Some((lines.len(), 10 + visible.width()));
            lines.push(Line::from(vec![
                Span::styled("filter  › ", accent),
                Span::raw(visible),
            ]));
            let list = matching(models, filter);
            let id_width = models
                .iter()
                .map(|p| p.model.width())
                .max()
                .unwrap_or(0)
                .min(inner.saturating_sub(12));
            let top = (selected + 1).saturating_sub(MODEL_ROWS);
            for (i, p) in list.iter().enumerate().skip(top).take(MODEL_ROWS) {
                let chosen = i == *selected;
                lines.push(Line::from(vec![
                    Span::styled(if chosen { "› " } else { "  " }, accent),
                    Span::styled(
                        format!(
                            "{:<width$}",
                            keep_head(&p.model, id_width),
                            width = id_width
                        ),
                        if chosen {
                            Style::new().add_modifier(Modifier::BOLD)
                        } else {
                            Style::new()
                        },
                    ),
                    Span::styled(format!("  {}", p.provider), dim(theme)),
                ]));
            }
            if list.is_empty() && !filter.trim().is_empty() {
                lines.push(Line::from(Span::styled(
                    keep_tail(
                        &format!("enter uses \"{}\" as the model name", filter.trim()),
                        inner,
                    ),
                    dim(theme),
                )));
            }
            lines.push(Line::default());
            let esc = if login.purpose() == Purpose::Model {
                "esc close"
            } else {
                "esc back"
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "{} of {} · type to filter · enter choose · {esc}",
                    list.len(),
                    models.len()
                ),
                dim(theme),
            )));
            if login.purpose() == Purpose::Model {
                lines.push(Line::from(Span::styled(
                    "ctrl+s also makes it the default, for new sessions",
                    dim(theme),
                )));
            }
            login_title(login)
        }
    };
    let at = modal(frame, area, width, &title, lines, cursor, theme);
    let link = link_at.map(|(row, col, len)| {
        let x = at.rect.x.saturating_add(1).saturating_add(col as u16);
        let room = at.rect.right().saturating_sub(1).saturating_sub(x);
        Rect::new(
            x,
            at.rect.y.saturating_add(1).saturating_add(row as u16),
            (len as u16).min(room),
            1,
        )
    });
    (at.seen, link)
}

fn modal(
    frame: &mut Frame<'_>,
    area: Rect,
    width: u16,
    title: &str,
    lines: Vec<Line<'_>>,
    cursor: Option<(usize, usize)>,
    theme: &Theme,
) -> Surface {
    let height = (lines.len() as u16 + 2).min(area.height);
    let inner = width.saturating_sub(2) as usize;
    let text: Vec<String> = lines
        .iter()
        .map(|line| plain(line).chars().take(inner).collect())
        .collect();
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 3,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(theme.border))
                .title(title.to_owned()),
        ),
        rect,
    );
    if let Some((row, col)) = cursor {
        frame.set_cursor_position(Position::new(
            rect.x + 1 + col as u16,
            rect.y + 1 + row as u16,
        ));
    }
    Surface {
        seen: Seen {
            area: Rect::new(
                rect.x.saturating_add(1),
                rect.y.saturating_add(1),
                rect.width.saturating_sub(2),
                rect.height.saturating_sub(2),
            ),
            top: 0,
            lines: text.into(),
            pictures: Vec::new(),
            links: Vec::new(),
        },
        rect,
    }
}

struct Surface {
    seen: Seen,
    rect: Rect,
}

fn draw_tree(frame: &mut Frame<'_>, tree: &mut Tree, area: Rect, theme: &Theme) -> Seen {
    let width = area.width as usize;
    let height = area.height as usize;
    let accent = Style::new().fg(theme.accent);
    let room = height.saturating_sub(5).max(1);
    tree.rows = room;
    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            keep_head(
                &if tree.user_only {
                    " conversation tree · prompts only".to_owned()
                } else {
                    " conversation tree".to_owned()
                },
                width,
            ),
            accent.add_modifier(Modifier::BOLD),
        )),
        Line::default(),
    ];
    let rows = tree.visible();
    let top = tree.offset();
    let mut drawn = 0;
    for (i, row) in rows.iter().enumerate().skip(top).take(room) {
        let chosen = i == tree.selected;
        let label = keep_head(&tree.label(row), width.saturating_sub(2));
        let style = if chosen {
            Style::new().add_modifier(Modifier::BOLD)
        } else if tree.is_here(row) {
            Style::new().fg(theme.success)
        } else if tree.is_other(row) {
            dim(theme)
        } else {
            Style::new()
        };
        lines.push(Line::from(vec![
            Span::styled(if chosen { "› " } else { "  " }, accent),
            Span::styled(label, style),
        ]));
        drawn += 1;
    }
    if rows.is_empty() {
        lines.push(Line::from(Span::styled("no messages yet", dim(theme))));
        drawn += 1;
    }
    for _ in drawn..room {
        lines.push(Line::default());
    }
    let leaves = tree.leaves().len();
    let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let counts = if leaves > 1 {
        format!(
            "{} · {} · {}",
            plural(tree.points.len(), "message"),
            plural(tree.prompts(), "prompt"),
            plural(leaves, "branch end")
        )
    } else {
        format!(
            "{} · {}",
            plural(tree.points.len(), "message"),
            plural(tree.prompts(), "prompt")
        )
    };
    lines.push(Line::from(Span::styled(
        keep_head(&counts, width),
        dim(theme),
    )));
    let mut move_keys = "↑↓ move".to_owned();
    if leaves > 1
        && let Some(ends) = tree.keys.ends()
    {
        move_keys.push_str(&format!(" · {ends}"));
    }
    move_keys.push_str(" · ctrl+u prompts only");
    for keys in [
        move_keys,
        "enter continue here · ctrl+x copy · esc closes".to_owned(),
    ] {
        lines.push(Line::from(Span::styled(
            keep_head(&keys, width),
            dim(theme),
        )));
    }
    lines.truncate(height);
    let text: Vec<String> = lines
        .iter()
        .map(|line| plain(line).chars().take(width).collect())
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines), area);
    Seen {
        area,
        top: 0,
        lines: text.into(),
        pictures: Vec::new(),
        links: Vec::new(),
    }
}

fn draw_resume(frame: &mut Frame<'_>, picker: &SessionPicker, area: Rect, theme: &Theme) -> Seen {
    let width = area.width.saturating_sub(4).min(96);
    let inner = width.saturating_sub(2) as usize;
    let accent = Style::new().fg(theme.accent);
    if let Some((id, editor)) = &picker.rename {
        let title = picker
            .sessions()
            .iter()
            .find(|s| &s.id == id)
            .map_or("", |s| s.title.as_str());
        let (before, after) = editor.text().split_at(editor.cursor());
        let before = keep_tail(before, inner.saturating_sub(9));
        let after = keep_head(after, inner.saturating_sub(8 + before.width()));
        let cursor = Some((1, 8 + before.width()));
        return modal(
            frame,
            area,
            width,
            " Rename transcript ",
            vec![
                Line::raw(keep_head(&clean(title), inner)),
                Line::from(vec![
                    Span::styled("name  › ", accent),
                    Span::raw(before),
                    Span::raw(after),
                ]),
                Line::raw("enter save · empty clears the name · esc cancel"),
            ],
            cursor,
            theme,
        )
        .seen;
    }
    if let Some(title) = picker.confirming.as_ref().and_then(|id| {
        picker
            .sessions()
            .iter()
            .find(|session| &session.id == id)
            .map(|session| clean(&session.title))
    }) {
        return modal(
            frame,
            area,
            width,
            " Delete transcript? ",
            vec![
                Line::styled(
                    "press y to permanently delete · esc cancels",
                    Style::new().fg(theme.error),
                ),
                Line::raw(keep_head(&title, inner)),
            ],
            None,
            theme,
        )
        .seen;
    }
    let now = SystemTime::now();
    let mut lines: Vec<Line> = Vec::new();
    let visible_filter = keep_tail(picker.filter(), inner.saturating_sub(10));
    let cursor = Some((0, 10 + visible_filter.width()));
    lines.push(Line::from(vec![
        Span::styled("filter  › ", accent),
        Span::raw(visible_filter),
    ]));
    let shown = picker.visible().len();
    let page = SESSION_ROWS.min(usize::from(area.height.saturating_sub(6)).max(1));
    let top = (picker.selected + 1).saturating_sub(page);
    for (i, s) in picker.visible().enumerate().skip(top).take(page) {
        let chosen = i == picker.selected;
        let plural = if s.prompts == 1 { "" } else { "s" };
        let meta = format!("  {} · {} prompt{plural}", age(s.updated, now), s.prompts);
        let head = if s.forked_from.is_some() {
            format!("↳ {}", clean(&s.title))
        } else {
            clean(&s.title)
        };
        let room = inner.saturating_sub(2 + meta.width());
        let title = keep_head(&head, room);
        let pad = room.saturating_sub(title.width());
        lines.push(Line::from(vec![
            Span::styled(if chosen { "› " } else { "  " }, accent),
            Span::styled(
                title,
                if chosen {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                },
            ),
            Span::raw(" ".repeat(pad)),
            Span::styled(meta, dim(theme)),
        ]));
    }
    if shown == 0 {
        let empty = if picker.sessions().is_empty() {
            "no saved conversations in this workspace"
        } else {
            "no transcript matches"
        };
        lines.push(Line::from(Span::styled(empty, dim(theme))));
    }
    lines.push(Line::default());
    lines.push(Line::styled(
        format!(
            "{} of {} · enter resume · ctrl+r rename · ctrl+d delete · esc close",
            shown,
            picker.sessions().len()
        ),
        dim(theme),
    ));
    if picker.pending {
        lines.push(Line::raw("saving…"));
    } else if let Some(status) = &picker.status {
        lines.push(Line::raw(clean(status)));
    }
    modal(frame, area, width, " Transcripts ", lines, cursor, theme).seen
}

fn draw_settings(
    frame: &mut Frame<'_>,
    dialog: &SettingsDialog,
    area: Rect,
    theme: &Theme,
) -> Seen {
    let width = area.width.saturating_sub(4).min(84);
    let inner = width.saturating_sub(2) as usize;
    let accent = Style::new().fg(theme.accent);
    let label_width = ROWS.iter().map(|r| r.label().width()).max().unwrap_or(0);
    let mut lines: Vec<Line> = Vec::new();
    let mut cursor = None;
    for (i, setting) in ROWS.iter().enumerate() {
        let chosen = i == dialog.selected;
        let label = format!("{:<label_width$}  ", setting.label());
        let room = inner.saturating_sub(2 + label.width());
        let value = match (&dialog.editing, chosen) {
            (Some(text), true) => {
                cursor = Some((lines.len(), 2 + label.width() + text.width()));
                Span::styled(
                    text.clone(),
                    Style::new().add_modifier(Modifier::UNDERLINED),
                )
            }
            _ => Span::styled(keep_tail(&dialog.value(*setting), room), accent),
        };
        lines.push(Line::from(vec![
            Span::styled(if chosen { "› " } else { "  " }, accent),
            Span::styled(
                label,
                if chosen {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                },
            ),
            value,
        ]));
    }
    lines.push(Line::default());
    let help = match &dialog.error {
        Some(e) => Span::styled(keep_tail(e, inner), Style::new().fg(theme.error)),
        None => Span::styled(keep_tail(dialog.current().help(), inner), dim(theme)),
    };
    lines.push(Line::from(help));
    let keys = if dialog.editing.is_some() {
        "enter save · esc cancel"
    } else {
        "↑↓ choose · enter change · esc close"
    };
    lines.push(Line::from(Span::styled(keys, dim(theme))));
    modal(frame, area, width, " Settings ", lines, cursor, theme).seen
}

fn draw_tasks(
    frame: &mut Frame<'_>,
    picker: &TaskPicker,
    views: &[TaskView],
    area: Rect,
    now: Instant,
    theme: &Theme,
) -> Seen {
    let width = area.width.saturating_sub(4).min(64);
    let inner = width.saturating_sub(2) as usize;
    if let Some(id) = &picker.confirming {
        return modal(
            frame,
            area,
            width,
            " Cancel background task? ",
            vec![
                Line::raw(keep_head(id, inner)),
                Line::styled("y confirm · esc back", Style::new().fg(theme.warning)),
            ],
            None,
            theme,
        )
        .seen;
    }

    let page = usize::from(area.height.saturating_sub(3)).clamp(1, 12);
    let top = (picker.selected + 1).saturating_sub(page);
    let accent = Style::new().fg(theme.accent);
    let mut lines = Vec::new();
    for (index, view) in views.iter().enumerate().skip(top).take(page) {
        let selected = index == picker.selected;
        let label = format!(
            "{}  {}  {}",
            view.id,
            view.state.label(),
            tasks_elapsed_text(view.elapsed(now))
        );
        let style = if selected {
            Style::new().add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        lines.push(Line::from(vec![
            Span::styled(if selected { "› " } else { "  " }, accent),
            Span::styled(keep_head(&label, inner.saturating_sub(2)), style),
        ]));
    }
    if views.is_empty() {
        lines.push(Line::styled("no background tasks", dim(theme)));
    }
    let keys = match views.get(picker.selected) {
        Some(view) if view.state == TaskState::Running => "↑↓ select · c cancel · esc close",
        Some(_) => "↑↓ select · esc close",
        None => "esc close",
    };
    lines.push(Line::styled(keys, dim(theme)));
    modal(frame, area, width, " Background tasks ", lines, None, theme).seen
}

fn draw_themes(frame: &mut Frame<'_>, picker: &ThemePicker, area: Rect, theme: &Theme) -> Seen {
    let width = area.width.saturating_sub(4).min(72);
    let inner = width.saturating_sub(2) as usize;
    let accent = Style::new().fg(theme.accent);
    let name_width = picker
        .entries
        .iter()
        .map(|e| e.name.width())
        .max()
        .unwrap_or(0)
        .min(inner / 2);
    let mut lines: Vec<Line> = Vec::new();
    let top = picker.offset();
    for (i, entry) in picker.entries.iter().enumerate().skip(top).take(THEME_ROWS) {
        let chosen = i == picker.selected;
        let was = if entry.name == picker.original {
            "*"
        } else {
            " "
        };
        let name = format!("{:<name_width$}", entry.name);
        let note = keep_tail(&entry.note(), inner.saturating_sub(3 + name_width + 12));
        let style = if entry.theme.is_ok() {
            Style::new()
        } else {
            Style::new().fg(theme.error)
        };
        lines.push(Line::from(vec![
            Span::styled(if chosen { "› " } else { "  " }, accent),
            Span::styled(
                format!("{was}{name}"),
                if chosen {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                },
            ),
            Span::styled(
                format!("  {:<12}", entry.source.label()),
                if chosen { accent } else { dim(theme) },
            ),
            Span::styled(note, dim(theme)),
        ]));
    }
    lines.push(Line::default());
    let help = match &picker.current().theme {
        Ok(_) => format!(
            "{} · {} · enter uses it and saves it",
            picker.current().name,
            picker.current().note()
        ),
        Err(e) => format!("{} · {e}", picker.current().name),
    };
    lines.push(Line::from(Span::styled(
        keep_tail(&help, inner),
        match &picker.current().theme {
            Ok(_) => dim(theme),
            Err(_) => Style::new().fg(theme.error),
        },
    )));
    lines.push(Line::from(Span::styled(
        "* was in force · ↑↓ preview · enter choose · esc back",
        dim(theme),
    )));
    modal(frame, area, width, " Theme ", lines, None, theme).seen
}

fn draw_permissions(
    frame: &mut Frame<'_>,
    dialog: &Permissions,
    area: Rect,
    theme: &Theme,
) -> Seen {
    let width = area.width.saturating_sub(4).min(88);
    let inner = width.saturating_sub(2) as usize;
    let accent = Style::new().fg(theme.accent);
    let rule_width = dialog
        .rows
        .iter()
        .map(|r| r.rule.width())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line> = Vec::new();
    let mut cursor = None;
    for (i, row) in dialog.rows.iter().enumerate() {
        let chosen = i == dialog.selected;
        let mark = if row.editable { "" } else { "·" };
        let rule = format!("{:<rule_width$}{mark}", row.rule);
        let what = if row.kind == Kind::FsRead || row.kind == Kind::FsWrite {
            let mut text = format!("{} {}", row.kind.label(), row.root);
            if !row.exclude.is_empty() {
                text.push_str(&format!("  exclude [{}]", row.exclude));
            }
            text
        } else if row.kind == Kind::Net {
            format!("network {}", row.root)
        } else {
            format!("{} {}", row.kind.label(), row.root)
        };
        let value = match (&dialog.editing, chosen) {
            (Some(text), true) => {
                cursor = Some((lines.len(), 2 + rule.width() + 1 + text.width()));
                Span::styled(
                    text.clone(),
                    Style::new().add_modifier(Modifier::UNDERLINED),
                )
            }
            _ => {
                let room = inner.saturating_sub(2 + rule.width() + 1);
                Span::styled(
                    keep_head(&what, room),
                    if row.editable { accent } else { dim(theme) },
                )
            }
        };
        lines.push(Line::from(vec![
            Span::styled(if chosen { "› " } else { "  " }, accent),
            Span::styled(
                rule,
                if chosen {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                },
            ),
            Span::raw(" "),
            value,
        ]));
    }
    if dialog.rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "this project's policy grants nothing yet",
            dim(theme),
        )));
    }
    lines.push(Line::default());
    if let Some(typed) = &dialog.adding {
        lines.push(Line::from(vec![
            Span::styled("add  › ", accent),
            Span::styled(
                typed.clone(),
                Style::new().add_modifier(Modifier::UNDERLINED),
            ),
        ]));
        cursor = Some((lines.len() - 1, 2 + 5 + typed.width()));
        match &dialog.draft {
            Draft::Ready(preview) => {
                lines.push(Line::from(Span::styled(
                    keep_head(&preview.line, inner),
                    accent,
                )));
                lines.push(Line::from(Span::styled(
                    keep_head(&preview.summary, inner),
                    dim(theme),
                )));
                if let Some(note) = &preview.note {
                    lines.push(Line::from(Span::styled(keep_head(note, inner), dim(theme))));
                }
            }
            Draft::Invalid(e) => lines.push(Line::from(Span::styled(
                keep_head(e, inner),
                Style::new().fg(theme.error),
            ))),
            Draft::Empty => {
                for line in ADD_HELP {
                    lines.push(Line::from(Span::styled(keep_tail(line, inner), dim(theme))));
                }
            }
        }
        if let Some(hint) = dialog.hint() {
            lines.push(Line::from(Span::styled(
                keep_head(&hint, inner),
                dim(theme),
            )));
        }
        if let Some(e) = &dialog.error {
            lines.push(Line::from(Span::styled(
                keep_tail(e, inner),
                Style::new().fg(theme.error),
            )));
        }
    } else {
        let help = match &dialog.error {
            Some(e) => Span::styled(keep_tail(e, inner), Style::new().fg(theme.error)),
            None => Span::styled(keep_tail(&dialog.help(), inner), dim(theme)),
        };
        lines.push(Line::from(help));
    }
    lines.push(Line::from(Span::styled(
        format!(
            "{} · {}",
            keep_tail(&dialog.source.policy_path, inner / 2),
            keep_tail(&dialog.source.global_path, inner / 2)
        ),
        dim(theme),
    )));
    let keys = if dialog.adding.is_some() {
        "enter add · tab complete · esc cancel"
    } else if dialog.editing.is_some() {
        "enter save · esc cancel"
    } else {
        "↑↓ choose · enter change · esc close"
    };
    lines.push(Line::from(Span::styled(keys, dim(theme))));
    modal(
        frame,
        area,
        width,
        " Permissions for this project ",
        lines,
        cursor,
        theme,
    )
    .seen
}

fn keep_head(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut used = 1;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > max {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    out
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(20);
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.width() + 1 + word.width() > width {
            out.push(mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out.truncate(4);
    out
}

fn wrap_columns(text: &str, width: usize, max: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out: Vec<String> = Vec::new();
    for raw in text.lines() {
        let mut line = String::new();
        for word in raw.split_whitespace() {
            if !line.is_empty() && line.width() + 1 + word.width() > width {
                out.push(mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        out.push(line);
    }
    if out.len() > max {
        out.truncate(max);
        if let Some(last) = out.last_mut() {
            last.push('…');
        }
    }
    out
}

fn clip(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > max {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

fn keep_tail(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: Vec<char> = Vec::new();
    let mut used = 1;
    for c in s.chars().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > max {
            break;
        }
        used += w;
        out.push(c);
    }
    iter::once('…').chain(out.into_iter().rev()).collect()
}

fn draw_overview(frame: &mut Frame<'_>, app: &mut App, selected: usize, area: Rect) -> Seen {
    let sessions = app.team.len() + 1;
    let rows = sessions + 2;
    let selected = selected.min(rows - 1);
    let hint = match selected
        .checked_sub(1)
        .and_then(|index| app.team.get(index))
    {
        Some(worker) if worker.finished => {
            "tab/↑↓ select · enter open · PgUp/PgDn history · d remove · esc back"
        }
        Some(_) => "tab/↑↓ select · enter open · PgUp/PgDn history · i/x · esc back",
        None => "tab/↑↓ select · enter open · PgUp/PgDn history · esc back",
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(app.theme.border_accent))
        .title(" agent sessions ")
        .title_bottom(Line::from(Span::styled(hint, dim(&app.theme))));
    frame.render_widget(Clear, area);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let list_width = (inner.width / 3)
        .clamp(20, 36)
        .min(inner.width.saturating_sub(16));
    let [list_area, detail_area] =
        Layout::horizontal([Constraint::Length(list_width), Constraint::Min(0)]).areas(inner);
    draw_session_list(frame, app, selected, list_area);
    let (heading, empty) = match selected {
        0 => (
            Line::from(Span::styled(
                " lead ",
                Style::new()
                    .fg(app.theme.accent)
                    .add_modifier(Modifier::BOLD),
            )),
            "your conversation",
        ),
        index if index < sessions => {
            let worker = &app.team[index - 1];
            let state = worker_state(worker);
            let (glyph, colour) = overview_mark(state, &app.theme);
            (
                Line::from(vec![
                    Span::styled(
                        format!(" {} ", worker.name),
                        Style::new()
                            .fg(app.theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{glyph} {state} "), Style::new().fg(colour)),
                    Span::styled(format!("· {} ", worker.model), dim(&app.theme)),
                ]),
                "nothing yet",
            )
        }
        _ => {
            let bus = selected == sessions;
            (
                Line::from(Span::styled(
                    if bus { " bus " } else { " command queue " },
                    Style::new()
                        .fg(app.theme.accent)
                        .add_modifier(Modifier::BOLD),
                )),
                if bus {
                    "no messages yet; workers reach each other directly"
                } else {
                    "the queue is empty"
                },
            )
        }
    };
    let detail = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(app.theme.border_accent))
        .title(heading);
    let detail_inner = detail.inner(detail_area);
    frame.render_widget(detail, detail_area);
    match selected {
        0 => draw_transcript(frame, app, detail_inner, false),
        index if index < sessions => draw_worker_transcript(frame, index - 1, app, detail_inner),
        index => {
            let bus = index == sessions;
            let lines = if bus {
                bus_lines(app)
            } else {
                queue_lines(app)
            };
            draw_board(frame, app, lines, empty, detail_inner);
        }
    }
    let lines: Vec<String> = (0..inner.height)
        .map(|y| {
            (0..inner.width)
                .map(|x| {
                    frame.buffer_mut()[(inner.x + x, inner.y + y)]
                        .symbol()
                        .to_owned()
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    Seen {
        area: inner,
        top: 0,
        lines: lines.into(),
        pictures: Vec::new(),
        links: Vec::new(),
    }
}

fn draw_board(
    frame: &mut Frame<'_>,
    app: &mut App,
    lines: Vec<Line<'static>>,
    empty: &str,
    inner: Rect,
) {
    app.board_height = inner.height as usize;
    if lines.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(empty, dim(&app.theme)))),
            inner,
        );
        return;
    }
    let wrapped = wrap_styled(lines, inner.width as usize);
    let height = inner.height as usize;
    let start = wrapped
        .len()
        .saturating_sub(height.saturating_add(app.board_scroll.min(wrapped.len())));
    frame.render_widget(Paragraph::new(wrapped[start..].to_vec()), inner);
}

fn wrap_styled(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return lines;
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    for line in lines {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0;
        for span in line.spans {
            let style = span.style;
            let mut chunk = String::new();
            for ch in span.content.chars() {
                let cells = ch.width().unwrap_or(0);
                if used > 0 && used + cells > width {
                    if !chunk.is_empty() {
                        spans.push(Span::styled(mem::take(&mut chunk), style));
                    }
                    out.push(Line::from(mem::take(&mut spans)));
                    used = 0;
                }
                chunk.push(ch);
                used += cells;
            }
            if !chunk.is_empty() {
                spans.push(Span::styled(chunk, style));
            }
        }
        out.push(Line::from(spans));
    }
    out
}

fn draw_session_list(frame: &mut Frame<'_>, app: &App, selected: usize, area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(app.theme.border_muted))
        .title(" sessions ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let name_width = inner.width.saturating_sub(12) as usize;
    let mut rows: Vec<Line> = Vec::new();
    for index in 0..=app.team.len() {
        let chosen = index == selected;
        let (name, state, glyph, colour) = if index == 0 {
            ("lead", "you", '●', app.theme.muted)
        } else {
            let worker = &app.team[index - 1];
            let state = worker_state(worker);
            let (glyph, colour) = overview_mark(state, &app.theme);
            (worker.name.as_str(), state, glyph, colour)
        };
        let short = state.split_whitespace().next().unwrap_or(state);
        let mut spans = vec![
            Span::styled(
                if chosen { "▸ " } else { "  " },
                Style::new().fg(app.theme.accent),
            ),
            Span::styled(
                format!("{name:<name_width$}"),
                if chosen {
                    Style::new()
                        .fg(app.theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(app.theme.text)
                },
            ),
            Span::styled(format!(" {glyph} "), Style::new().fg(colour)),
        ];
        if chosen {
            spans.push(Span::styled(short, Style::new().fg(colour)));
        }
        rows.push(Line::from(spans));
    }
    rows.push(Line::default());
    let bus = index_row(
        app.team.len() + 1,
        selected,
        "bus",
        app.bus.len(),
        &app.theme,
    );
    rows.push(bus);
    let waiting = app
        .jobs
        .iter()
        .filter(|item| matches!(item.state, QueueState::Pending | QueueState::Claimed { .. }))
        .count();
    let queue = index_row(app.team.len() + 2, selected, "queue", waiting, &app.theme);
    rows.push(queue);
    frame.render_widget(Paragraph::new(rows), inner);
}

fn index_row(
    index: usize,
    selected: usize,
    name: &str,
    count: usize,
    theme: &Theme,
) -> Line<'static> {
    let chosen = index == selected;
    Line::from(vec![
        Span::styled(
            if chosen { "▸ " } else { "  " },
            Style::new().fg(theme.accent),
        ),
        Span::styled(
            format!("{name} "),
            if chosen {
                Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(theme.text)
            },
        ),
        Span::styled(format!("({count})"), dim(theme)),
    ])
}

fn bus_lines(app: &App) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    for message in &app.bus {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            format!("{} → {}", message.from, message.to),
            Style::new()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        )));
        for text in message.text.lines() {
            lines.push(Line::from(Span::styled(
                text.to_owned(),
                Style::new().fg(app.theme.text),
            )));
        }
    }
    lines
}

fn queue_lines(app: &App) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    for item in &app.jobs {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let (state, colour) = match &item.state {
            QueueState::Pending => ("pending".to_owned(), app.theme.muted),
            QueueState::Claimed { by } => (format!("running ({by})"), app.theme.success),
            QueueState::Done { ok: true } => ("done".to_owned(), app.theme.success),
            QueueState::Done { ok: false } => ("failed".to_owned(), app.theme.error),
            QueueState::Lost => ("lost".to_owned(), app.theme.warning),
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("#{} ", item.id),
                Style::new()
                    .fg(app.theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(state, Style::new().fg(colour)),
            Span::styled(format!("  · enqueued by {}", item.owner), dim(&app.theme)),
        ]));
        for command in item.command.lines() {
            lines.push(Line::from(Span::styled(
                command.to_owned(),
                Style::new().fg(app.theme.text),
            )));
        }
        if !item.why.is_empty() {
            for why in item.why.lines() {
                lines.push(Line::from(Span::styled(
                    format!("why: {why}"),
                    dim(&app.theme),
                )));
            }
        }
    }
    lines
}

fn worker_state(worker: &Render) -> &str {
    if worker.state.is_empty() {
        "starting"
    } else {
        &worker.state
    }
}

fn overview_mark(state: &str, theme: &Theme) -> (char, Color) {
    if state.starts_with("running") {
        ('●', theme.success)
    } else if state.starts_with("finished") {
        ('✓', theme.muted)
    } else if state.starts_with("failed") || state.starts_with("stopped") {
        ('✗', theme.error)
    } else if state.starts_with("idle") {
        ('○', theme.muted)
    } else {
        ('…', theme.dim)
    }
}

fn draw_worker(frame: &mut Frame<'_>, index: usize, app: &mut App, area: Rect) {
    let worker = &app.team[index];
    let state = worker_state(worker);
    let [head, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "▸ agent transcript ",
                Style::new()
                    .fg(app.theme.border_accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{} · {state}", worker.name),
                Style::new().fg(app.theme.accent),
            ),
            Span::styled(
                "  · esc/ctrl+b sessions · ↑↓ scroll · enter steer",
                dim(&app.theme),
            ),
        ])),
        head,
    );
    draw_worker_transcript(frame, index, app, body);
}

pub struct WorkerTranscript {
    name: String,
    entries: Vec<Entry>,
    cache: Vec<Option<Cached>>,
    theme: Option<Theme>,
}

impl WorkerTranscript {
    fn new(worker: &Render) -> Self {
        let entries = worker_entries(worker);
        let cache = iter::repeat_with(|| None).take(entries.len()).collect();
        Self {
            name: worker.name.clone(),
            entries,
            cache,
            theme: None,
        }
    }

    pub(super) fn same_beats(&self, previous: &[Render], next: &[Render]) -> bool {
        let previous = previous.iter().find(|worker| worker.name == self.name);
        let next = next.iter().find(|worker| worker.name == self.name);
        matches!((previous, next), (Some(previous), Some(next)) if previous.beats == next.beats)
    }
}

fn draw_worker_transcript(frame: &mut Frame<'_>, index: usize, app: &mut App, body: Rect) {
    let worker = &app.team[index];
    let view = transcript_view(app, body.width, false);
    let selection = transcript_selection(app);
    if app
        .worker_transcript
        .as_ref()
        .is_some_and(|layout| layout.name != worker.name)
    {
        app.worker_transcript = None;
    }
    let layout = app
        .worker_transcript
        .get_or_insert_with(|| WorkerTranscript::new(worker));
    let drawn = layout.draw(
        frame,
        body,
        view,
        &app.theme,
        app.now,
        (&mut app.worker_scroll, &mut app.worker_total),
        selection,
    );
    app.worker_height = usize::from(body.height);
    drawn.apply(app);
}

pub(crate) struct TranscriptPreview {
    layout: WorkerTranscript,
    total: usize,
}

impl TranscriptPreview {
    pub(crate) fn new(beats: Vec<Beat>) -> Self {
        let worker = Render {
            beats,
            ..Render::default()
        };
        Self {
            layout: WorkerTranscript::new(&worker),
            total: 0,
        }
    }

    pub(crate) fn update(&mut self, beats: Vec<Beat>) {
        let total = self.total;
        *self = Self::new(beats);
        self.total = total;
    }

    pub(crate) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        scroll: &mut usize,
        options: (bool, bool, usize),
    ) {
        let (thinking, expand, spinner) = options;
        let view = View {
            expand,
            thinking,
            spinner,
            activity: false,
            room: (area.width.max(1), image::MAX_ROWS),
            images: false,
            scale: 1.0,
        };
        self.layout.draw(
            frame,
            area,
            view,
            theme,
            Instant::now(),
            (scroll, &mut self.total),
            None,
        );
    }
}

impl WorkerTranscript {
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        view: View,
        theme: &Theme,
        now: Instant,
        position: (&mut usize, &mut usize),
        selection: Option<Selection>,
    ) -> DrawnTranscript {
        refresh_transcript(
            &self.entries,
            &mut self.cache,
            &mut self.theme,
            view,
            theme,
            now,
        );
        let (scroll, previous) = position;
        let viewport = transcript_viewport(
            scroll,
            previous,
            transcript_len(&self.cache),
            usize::from(area.height),
        );
        let rows = transcript_rows(&self.entries, &self.cache, Vec::new(), viewport.clone());
        draw_transcript_rows(frame, area, rows, viewport.start, *scroll, selection, theme)
    }
}

fn worker_entries(worker: &Render) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let now = Instant::now();
    let wall_now = SystemTime::now();
    for beat in &worker.beats {
        match beat {
            Beat::Prompt(text) => out.push(Entry::User(text.clone())),
            Beat::Text(text) => match out.last_mut() {
                Some(Entry::Assistant(held)) => held.push_str(text),
                _ => out.push(Entry::Assistant(text.clone())),
            },
            Beat::Thinking(text) => match out.last_mut() {
                Some(Entry::Thinking(held)) => held.push_str(text),
                _ => out.push(Entry::Thinking(text.clone())),
            },
            Beat::Call {
                name,
                detail,
                timeout,
                started,
            } => out.push(Entry::Tool {
                id: String::new(),
                tasks: Vec::new(),
                name: name.clone(),
                detail: detail.clone(),
                result: None,
                diff: None,
                timeout: *timeout,
                spent: started
                    .and_then(|started| {
                        now.checked_sub(wall_now.duration_since(started).unwrap_or_default())
                    })
                    .map(Spent::Running),
                live_output: String::new(),
            }),
            Beat::Result {
                ok,
                content,
                diff,
                images,
                ended,
            } => {
                for image in images {
                    out.push(Entry::Image(image.clone()));
                }
                match out
                    .iter_mut()
                    .rev()
                    .find(|entry| matches!(entry, Entry::Tool { result: None, .. }))
                {
                    Some(Entry::Tool {
                        result,
                        diff: held,
                        spent,
                        ..
                    }) => {
                        *result = Some((*ok, content.clone()));
                        *held = diff.clone();
                        if let Some(Spent::Running(started)) = *spent {
                            let elapsed = now.saturating_duration_since(started);
                            let since_end = ended
                                .and_then(|ended| wall_now.duration_since(ended).ok())
                                .unwrap_or_default();
                            *spent = Some(Spent::Took(elapsed.saturating_sub(since_end)));
                        }
                    }
                    _ => out.push(Entry::Note(NoteKind::Info, content.clone())),
                }
            }
            Beat::Note(text) => out.push(Entry::Note(NoteKind::Info, text.clone())),
            Beat::Spend { input, output, .. } => out.push(Entry::Note(
                NoteKind::Info,
                format!("{input} in · {output} out"),
            )),
        }
    }
    out
}

fn refresh_lead(app: &mut App, width: u16, activity: bool) {
    let view = transcript_view(app, width, activity);
    refresh_transcript(
        &app.entries,
        &mut app.cache,
        &mut app.cache_theme,
        view,
        &app.theme,
        app.now,
    );
}

fn draw_transcript(frame: &mut Frame<'_>, app: &mut App, area: Rect, activity: bool) {
    refresh_lead(app, area.width, activity);
    let height = usize::from(area.height);
    let draw_question = app.ask_surface().is_some_and(AskSurface::draws);
    let (question, cursor) = if draw_question {
        app.ask.as_ref().map_or_else(
            || (Vec::new(), None),
            |dialog| ask_rows(dialog, usize::from(area.width), Some(height), &app.theme),
        )
    } else {
        (Vec::new(), None)
    };
    if draw_question
        && !question.is_empty()
        && let Some(dialog) = &mut app.ask
    {
        dialog.drawn = true;
    }
    let question_start = transcript_len(&app.cache);
    let total = question_start + question.len();
    let viewport = transcript_viewport(&mut app.scroll, &mut app.total_lines, total, height);
    let rows = transcript_rows(&app.entries, &app.cache, question, viewport.clone());
    let drawn = draw_transcript_rows(
        frame,
        area,
        rows,
        viewport.start,
        app.scroll,
        transcript_selection(app),
        &app.theme,
    );
    if let Some((row, col)) = cursor {
        let line = question_start + row;
        if viewport.contains(&line) {
            frame.set_cursor_position(Position::new(
                area.x + (col as u16).min(area.width.saturating_sub(1)),
                area.y + (line - viewport.start) as u16,
            ));
        }
    }
    drawn.apply(app);
}

fn transcript_viewport(
    scroll: &mut usize,
    previous: &mut usize,
    total: usize,
    height: usize,
) -> Range<usize> {
    if *scroll > 0 && total > *previous {
        *scroll = scroll.saturating_add(total - *previous);
    }
    *scroll = (*scroll).min(total.saturating_sub(height));
    *previous = total;
    let top = total.saturating_sub(height + *scroll);
    top..top + height
}

fn transcript_selection(app: &App) -> Option<Selection> {
    app.selection
        .filter(|selection| !selection.is_empty() && !app.transcript_covered())
}

struct DrawnTranscript {
    seen: Seen,
    placed: Vec<Placed>,
    badge: Option<Rect>,
}

impl DrawnTranscript {
    fn apply(self, app: &mut App) {
        app.view_height = usize::from(self.seen.area.height);
        app.seen = Some(self.seen);
        app.images = self.placed;
        app.jump_badge = self.badge;
    }
}

fn draw_transcript_rows(
    frame: &mut Frame<'_>,
    area: Rect,
    mut rows: TranscriptRows,
    top: usize,
    scroll: usize,
    selection: Option<Selection>,
    theme: &Theme,
) -> DrawnTranscript {
    if let Some(sel) = selection {
        let (first, last) = sel.ends();
        for (offset, line) in rows.visible.iter_mut().enumerate() {
            let index = top + offset;
            if index < first.line || index > last.line {
                continue;
            }
            let from = if index == first.line { first.ch } else { 0 };
            let to = if index == last.line {
                last.ch
            } else {
                usize::MAX
            };
            shade(line, from, to, theme);
        }
    }
    frame.render_widget(Paragraph::new(rows.visible), area);
    DrawnTranscript {
        seen: Seen {
            area,
            top,
            lines: rows.text,
            pictures: rows.sources,
            links: rows.links,
        },
        placed: rows.placed,
        badge: draw_jump_badge(frame, area, scroll, theme),
    }
}

fn draw_jump_badge(
    frame: &mut Frame<'_>,
    area: Rect,
    scroll: usize,
    theme: &Theme,
) -> Option<Rect> {
    if scroll == 0 {
        return None;
    }
    let plural = if scroll == 1 { "" } else { "s" };
    let full = format!(" ↓ {scroll} more line{plural} · end or click jumps to the end ");
    let short = format!(" ↓ {scroll} more · end ");
    let note = if full.width() <= area.width as usize {
        full
    } else {
        short
    };
    let w = (note.width() as u16).min(area.width);
    let r = Rect::new(
        area.right().saturating_sub(w),
        area.bottom().saturating_sub(1),
        w,
        1,
    );
    frame.render_widget(
        Paragraph::new(note).style(Style::new().fg(theme.selection_fg).bg(theme.warning)),
        r,
    );
    Some(r)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;
    use crate::agent::End;
    use crate::provider::Image;
    use crate::provider::Usage;
    use crate::questions::{Asked, Outcome as QuestionOutcome, Selection as QuestionSelection};
    use crate::store::{Point, PointKind, Summary};
    use crate::team::{Beat, BusMessage, QueueItem, QueueState, Render};
    use crate::tui::app::{Action, Cell, Drawn};
    use crate::tui::app::{AgentEvent, Header, Spent};
    use crate::tui::keys::Keys;
    use crate::tui::notify::Notify;
    use crate::tui::permissions::{
        Kind, Permissions, Row as PermissionRow, Source as PermissionSource,
    };
    use crate::tui::settings::Values;
    use crate::tui::status;
    use crate::tui::status::Template;
    use crate::tui::theme;
    use crate::tui::theme::{Theme, ThemeTables};
    use crate::tui::tree::Tree;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;
    use saddle_wit::saddle::host::ask::{Choice as AskChoice, Question as AskedQuestion};
    use std::sync::mpsc::Receiver;
    use std::time::Duration;
    use std::time::SystemTime;

    fn img(name: &str, w: u32, h: u32) -> Image {
        Image {
            media_type: "image/png".into(),
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".into(),
            name: name.into(),
            width: w,
            height: h,
        }
    }

    #[test]
    fn plugin_panels_draw_in_labelled_frames_and_clear_without_transcript_entries() {
        let mut app = bare_app();
        let entries = app.entries.len();
        app.agent(AgentEvent::Panels(vec![PanelView {
            plugin: "plugin.features".into(),
            title: "background work".into(),
            rows: vec![PanelRow::Progress {
                completed: 1,
                total: 2,
                label: "index".into(),
            }],
        }]));
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let rendered = screen(&terminal);
        assert!(rendered.contains("plugin.features · background work"));
        assert!(rendered.contains("index ["));
        assert_eq!(app.entries.len(), entries);
        app.agent(AgentEvent::Panels(Vec::new()));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(!screen(&terminal).contains("plugin.features"));
    }

    #[test]
    #[ignore = "manual warm redraw benchmark"]
    fn warm_transcript_redraw_benchmark() {
        for entries in [20, 400] {
            let mut app = bare_app();
            let paragraph = "A line of transcript text with **bold**, *italics*, and `code`.\n\n";
            for index in 0..entries {
                app.entries.push(Entry::Assistant(format!(
                    "Entry {index}\n\n{}",
                    paragraph.repeat(20)
                )));
                app.cache.push(None);
            }
            let mut terminal = Terminal::new(TestBackend::new(90, 32)).unwrap();
            for _ in 0..5 {
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            }
            let mut samples = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                for _ in 0..40 {
                    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                }
                samples.push(start.elapsed() / 40);
            }
            samples.sort_unstable();
            println!(
                "{entries} entries, {} rows: {:?}/frame (median)",
                app.total_lines, samples[2]
            );
        }
    }

    #[test]
    fn warm_redraw_shares_offscreen_rows_and_copies_both_formula_notations() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.extend([
            Entry::Assistant("first $x$ and $y$\n\n$$\\frac{a}{b}$$".into()),
            Entry::Assistant("```typst-math\nfrac(c, d)\n```".into()),
            Entry::Assistant(format!("{}final row", "middle\n\n".repeat(40))),
        ]);
        app.cache.resize_with(app.entries.len(), || None);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let first = app.seen.clone().unwrap();
        assert!(first.top > first.pictures.last().unwrap().line);
        assert!(app.images.is_empty());
        assert_eq!(first.pictures.len(), 4);
        assert_eq!(first.pictures[0].line, first.pictures[1].line);
        assert!(first.pictures[0].column < first.pictures[1].column);
        let cached_text = Arc::clone(&app.cache[0].as_ref().unwrap().text);
        let end = first.lines.len() - 1;
        app.selection = Some(Selection {
            anchor: Cell { line: 0, ch: 0 },
            focus: Cell {
                line: end,
                ch: usize::MAX,
            },
            dragging: true,
        });
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.seen.as_ref().unwrap(), &first);
        assert!(Arc::ptr_eq(
            &cached_text,
            &app.cache[0].as_ref().unwrap().text
        ));
        let copy = app.selected_text().unwrap();
        assert!(copy.contains(r"first \(x\) and \(y\)"), "{copy}");
        assert!(copy.contains(r"\[\frac{a}{b}\]"), "{copy}");
        assert!(copy.contains("```typst-math\nfrac(c, d)\n```"), "{copy}");
        assert!(copy.ends_with("final row"), "{copy}");
    }

    #[test]
    fn layout_changes_refresh_styled_rows_and_formula_positions() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.agent(AgentEvent::Call {
            id: "call".into(),
            name: "bash".into(),
            detail: "show".into(),
            timeout: None,
        });
        app.agent(AgentEvent::Result {
            ok: true,
            content: (0..30).map(|i| format!("result {i}\n")).collect(),
            diff: None,
            images: Vec::new(),
        });
        app.entries.push(Entry::Assistant(
            "before the formula and after those words $x^2$ end".into(),
        ));
        app.cache.push(None);
        let mut wide = Terminal::new(TestBackend::new(90, 25)).unwrap();
        wide.draw(|frame| draw(frame, &mut app)).unwrap();
        let original = app.seen.as_ref().unwrap().pictures[0].clone();
        app.expand_tools = true;
        wide.draw(|frame| draw(frame, &mut app)).unwrap();
        let expanded = app.seen.as_ref().unwrap().pictures[0].clone();
        assert!(expanded.line > original.line);
        assert_eq!(expanded.column, original.column);

        let mut narrow = Terminal::new(TestBackend::new(32, 25)).unwrap();
        narrow.draw(|frame| draw(frame, &mut app)).unwrap();
        let resized = app.seen.as_ref().unwrap().pictures[0].clone();
        assert_ne!(resized.column, expanded.column);
        let preview = Color::Rgb(19, 40, 71);
        app.theme.text = preview;
        narrow.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.seen.as_ref().unwrap().pictures[0], resized);
        let warm = narrow.backend().buffer().clone();
        let warm_text = app.seen.clone();
        app.cache.iter_mut().for_each(|entry| *entry = None);
        narrow.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(narrow.backend().buffer(), &warm);
        assert_eq!(app.seen, warm_text);

        app.protocol = image::Protocol::Text;
        narrow.draw(|frame| draw(frame, &mut app)).unwrap();
        let seen = app.seen.as_ref().unwrap();
        assert!(seen.pictures.is_empty());
        assert!(seen.lines.iter().any(|row| row.contains("$x^2$")));
    }

    #[test]
    fn managed_tool_spinner_advances_without_new_beats_and_timer_freezes_on_result() {
        let started = SystemTime::now() - Duration::from_secs(5);
        let call = Beat::Call {
            name: "bash".into(),
            detail: "sleep 5".into(),
            timeout: None,
            started: Some(started),
        };
        let mut preview = TranscriptPreview::new(vec![call.clone()]);
        let mut terminal = Terminal::new(TestBackend::new(72, 10)).unwrap();
        let mut scroll = 0;
        let theme = Theme::default();
        let area = Rect::new(0, 0, 72, 10);
        terminal
            .draw(|frame| preview.draw(frame, area, &theme, &mut scroll, (true, false, 0)))
            .unwrap();
        assert!(screen(&terminal).contains("⠋ $ sleep 5 · 5."));
        terminal
            .draw(|frame| preview.draw(frame, area, &theme, &mut scroll, (true, false, 1)))
            .unwrap();
        assert!(screen(&terminal).contains("⠙ $ sleep 5"));
        preview.update(vec![
            call,
            Beat::Result {
                ok: true,
                content: "".into(),
                diff: None,
                images: Vec::new(),
                ended: Some(started + Duration::from_secs(3)),
            },
        ]);
        terminal
            .draw(|frame| preview.draw(frame, area, &theme, &mut scroll, (true, false, 2)))
            .unwrap();
        let finished = screen(&terminal);
        assert!(finished.contains("$ sleep 5 · 3.0s"), "{finished}");
        assert!(!finished.contains('⠹'), "{finished}");
    }

    #[test]
    fn managed_and_worker_previews_render_the_same_transcript_cells() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Text;
        app.show_thinking = true;
        let beats = vec![
            Beat::Prompt("Check the **workspace**".into()),
            Beat::Thinking("Reading *the files*".into()),
            Beat::Call {
                name: "read".into(),
                detail: "README.md".into(),
                timeout: None,
                started: None,
            },
            Beat::Result {
                ok: true,
                content: "Found the instructions".into(),
                diff: None,
                images: Vec::new(),
                ended: None,
            },
            Beat::Text("**Done**".into()),
        ];
        app.team.push(Render {
            name: "worker".into(),
            beats: beats.clone(),
            ..Render::default()
        });
        let mut worker = Terminal::new(TestBackend::new(72, 20)).unwrap();
        let mut managed = Terminal::new(TestBackend::new(72, 20)).unwrap();
        let area = Rect::new(0, 0, 72, 20);
        worker
            .draw(|frame| draw_worker_transcript(frame, 0, &mut app, area))
            .unwrap();
        let mut preview = TranscriptPreview::new(beats);
        managed
            .draw(|frame| {
                preview.draw(frame, area, &app.theme, &mut 0, (true, app.expand_tools, 0))
            })
            .unwrap();
        assert_eq!(worker.backend().buffer(), managed.backend().buffer());
        assert!(screen(&managed).contains("Reading the files"));
    }

    #[test]
    fn worker_transcript_reuses_layout_until_beats_or_width_change() {
        let mut app = bare_app();
        let mut worker = Render {
            name: "scout".into(),
            beats: vec![Beat::Text("first answer".into())],
            ..Render::default()
        };
        app.worker = Some(worker.name.clone());
        app.agent(AgentEvent::Workers(vec![worker.clone()]));
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        let text = |app: &App| {
            Arc::clone(
                &app.worker_transcript.as_ref().unwrap().cache[0]
                    .as_ref()
                    .unwrap()
                    .text,
            )
        };
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let initial = text(&app);
        worker.state = "idle".into();
        app.agent(AgentEvent::Workers(vec![worker.clone()]));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(Arc::ptr_eq(&initial, &text(&app)));
        worker.beats[0] = Beat::Text("second answer".into());
        app.agent(AgentEvent::Workers(vec![worker]));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let updated = text(&app);
        assert!(!Arc::ptr_eq(&initial, &updated));
        assert!(screen(&terminal).contains("second answer"));
        terminal
            .draw(|frame| draw_worker_transcript(frame, 0, &mut app, Rect::new(0, 0, 8, 10)))
            .unwrap();
        assert!(!Arc::ptr_eq(&updated, &text(&app)));
    }

    #[test]
    fn drawing_a_worker_does_not_validate_the_lead_cache_for_a_new_theme() {
        let mut app = bare_app();
        app.entries.push(Entry::Assistant("lead text".into()));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let previous = Arc::clone(&app.cache[0].as_ref().unwrap().text);
        let worker = Render {
            beats: vec![Beat::Text("worker text".into())],
            ..Render::default()
        };
        app.theme.text = Color::Rgb(19, 40, 71);
        let area = app.seen.as_ref().unwrap().area;
        app.agent(AgentEvent::Workers(vec![worker]));
        terminal
            .draw(|frame| draw_worker_transcript(frame, 0, &mut app, area))
            .unwrap();
        assert!(Arc::ptr_eq(&previous, &app.cache[0].as_ref().unwrap().text));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(!Arc::ptr_eq(
            &previous,
            &app.cache[0].as_ref().unwrap().text
        ));
    }

    #[test]
    fn two_attached_pictures_are_both_placed() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::User("look at these".into()));
        app.cache.push(None);
        app.entries.push(Entry::Image(img("one.png", 64, 64)));
        app.cache.push(None);
        app.entries.push(Entry::Image(img("two.png", 64, 64)));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(
            app.images.len(),
            2,
            "both pictures are placed: {:?}",
            app.images
        );
        assert_ne!(app.images[0].id, app.images[1].id, "with different ids");
        assert!(
            app.images.iter().all(|picture| picture.crop_to_fit),
            "attachments crop to the cell box"
        );
        let area = Rect::new(0, 0, 80, 40);
        let plan = plan_images(
            image::Protocol::Kitty,
            &app.drawn,
            &app.images,
            area,
            0,
            &[],
        );
        assert_eq!(plan.place.len(), 2, "{plan:?}");
        assert_ne!(
            plan.place[0].0, plan.place[1].0,
            "on different rows: {plan:?}"
        );
    }

    #[test]
    fn the_rows_left_for_a_picture_are_the_box_it_is_drawn_in() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::User("look".into()));
        app.cache.push(None);
        app.entries.push(Entry::Image(img("shot.png", 1000, 400)));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let area = app.seen.as_ref().unwrap().area;
        let box_ = image::fit((1000, 400), (area.width, image::MAX_ROWS));
        assert_eq!(app.images[0].box_, box_, "fitted to the transcript width");
        let (lines, at) = transcript_with_images(&mut app, area.width, false);
        let start = at[0].line;
        let reserved = lines.len().saturating_sub(start);
        assert_eq!(reserved, box_.rows as usize, "{box_:?}");
        assert_ne!(
            image::fit((1000, 400), (area.width - 4, image::MAX_ROWS)).rows,
            box_.rows,
            "this picture is the case where the two widths disagree"
        );
    }

    #[test]
    fn a_picture_is_placed_while_any_of_it_is_on_screen() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::User("look at this".into()));
        app.cache.push(None);
        app.entries.push(Entry::Image(img("shot.png", 64, 64)));
        app.cache.push(None);
        let below: String = (0..60).map(|i| format!("line {i}\n")).collect();
        app.entries.push(Entry::User(below));
        app.cache.push(None);

        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.seen.as_ref().unwrap();
        let (width, height, total) = (seen.area.width, app.view_height, app.total_lines);
        let (_, at) = transcript_with_images(&mut app, width, false);
        let start = at[0].line;

        let want_top = start + 1;
        app.scroll = total.saturating_sub(height + want_top);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.seen.as_ref().unwrap();
        assert_eq!(
            seen.top, want_top,
            "the picture's first row is off the top of the screen"
        );

        assert_eq!(
            app.images.len(),
            1,
            "the picture is still placed: {:?}",
            app.images
        );
        let placed = &app.images[0];
        assert_eq!(placed.line, start);
        let plan = plan_images(
            image::Protocol::Kitty,
            &app.drawn,
            &app.images,
            seen.area,
            seen.top,
            &[],
        );
        assert_eq!(plan.place.len(), 1, "{plan:?}");
        assert_eq!(
            plan.place[0].0, 0,
            "drawn from the top of the area: {plan:?}"
        );
        assert_eq!(
            plan.drawn.shown[0].3, 1,
            "one row of the picture is above the fold: {:?}",
            plan.drawn.shown
        );
    }

    fn placement_field(escape: &str, key: &str) -> Option<u32> {
        let body = escape.strip_prefix("\x1b_Ga=p,")?.strip_suffix("\x1b\\")?;
        body.split(',').find_map(|field| {
            let (name, value) = field.split_once('=')?;
            (name == key).then(|| value.parse().ok()).flatten()
        })
    }

    fn assert_well_formed_placement(escape: &str) {
        let body = escape
            .strip_prefix("\x1b_Ga=p,")
            .and_then(|rest| rest.strip_suffix("\x1b\\"))
            .unwrap_or_else(|| panic!("not a kitty placement: {escape:?}"));
        assert!(!escape.contains(",,"), "an empty field: {escape:?}");
        for field in body.split(',') {
            let (key, value) = field
                .split_once('=')
                .unwrap_or_else(|| panic!("a field without a value: {escape:?}"));
            assert!(
                !key.is_empty() && !value.is_empty(),
                "an empty field refuses the whole placement: {escape:?}"
            );
            assert!(
                ["i", "p", "q", "C", "c", "r", "x", "y", "w", "h"].contains(&key),
                "unknown field {key}: {escape:?}"
            );
        }
        assert_eq!(placement_field(escape, "q"), Some(2), "{escape:?}");
        assert_eq!(placement_field(escape, "C"), Some(1), "{escape:?}");
        assert_eq!(placement_field(escape, "p"), Some(1), "{escape:?}");
        assert!(
            placement_field(escape, "i").is_some(),
            "no image id: {escape:?}"
        );
    }

    #[test]
    fn seven_pictures_of_every_shape_are_placed_well_formed_at_every_scroll() {
        let shapes = [
            ("icon.png", 64, 64),
            ("odd.png", 133, 61),
            ("small.png", 320, 200),
            ("wide.png", 640, 360),
            ("fits.png", 1000, 400),
            ("tall.png", 1200, 2400),
            ("huge.png", 3024, 1964),
        ];
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        for (index, (name, width, height)) in shapes.iter().enumerate() {
            app.entries.push(Entry::User(format!("picture {index}")));
            app.cache.push(None);
            app.entries.push(Entry::Image(img(name, *width, *height)));
            app.cache.push(None);
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let total = app.total_lines;
        let mut drawn = Drawn::default();
        let mut placed = vec![0usize; shapes.len()];
        for scroll in 0..=total {
            app.scroll = scroll;
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let seen = app.seen.clone().unwrap();
            let (area, top, height) = (seen.area, seen.top, app.view_height);
            let plan = plan_images(
                image::Protocol::Kitty,
                &drawn,
                &app.images,
                area,
                top,
                &app.covered,
            );
            for (row, column, escape) in &plan.place {
                assert_well_formed_placement(escape);
                assert!(
                    *row < height,
                    "placed below the area at scroll {scroll}: {row}"
                );
                assert!(
                    *column < area.width,
                    "placed past the right edge at scroll {scroll}"
                );
                let id = placement_field(escape, "i").unwrap();
                let picture = app
                    .images
                    .iter()
                    .find(|placed| placed.id == id)
                    .unwrap_or_else(|| panic!("id {id} was not in the transcript"));
                let index = shapes
                    .iter()
                    .position(|(_, width, height)| (*width, *height) == picture.pixels)
                    .unwrap_or_else(|| panic!("no shape for {id}"));
                let name = shapes[index].0;
                placed[index] += 1;
                let (from, rows) = image::band(picture.line, picture.box_.rows, top, height)
                    .expect("a placed picture is on screen");
                let window = image::Window {
                    full: picture.box_,
                    from,
                    rows,
                };
                match image::crop_in(picture.pixels, &window, image::cell_px()) {
                    Some((y, h)) => assert_eq!(
                        (placement_field(escape, "y"), placement_field(escape, "h")),
                        (Some(y), Some(h)),
                        "the band of {name} is the cells it is drawn in: {escape:?}"
                    ),
                    None => assert!(
                        placement_field(escape, "y").is_none()
                            && placement_field(escape, "h").is_none(),
                        "a whole {name} sends no source rectangle: {escape:?}"
                    ),
                }
                if picture.box_.scaled {
                    assert_eq!(
                        (placement_field(escape, "c"), placement_field(escape, "r")),
                        (Some(u32::from(picture.box_.cols)), Some(u32::from(rows))),
                        "the box of {name} is what it was fitted to: {escape:?}"
                    );
                } else {
                    assert!(
                        placement_field(escape, "c").is_none()
                            && placement_field(escape, "r").is_none(),
                        "a {name} that fits sends no cell box: {escape:?}"
                    );
                }
            }
            for picture in &app.images {
                let Some((from, rows)) = image::band(picture.line, picture.box_.rows, top, height)
                else {
                    continue;
                };
                let row = picture.line + usize::from(from) - top;
                assert!(
                    plan.drawn
                        .shown
                        .iter()
                        .any(|(shown_row, _, id, shown_from, shown_rows)| {
                            *id == picture.id
                                && *shown_row == row
                                && *shown_from == from
                                && *shown_rows == rows
                        }),
                    "a visible picture is not on screen at scroll {scroll}: {plan:?}"
                );
            }
            drawn = plan.drawn;
        }
        assert!(
            placed.iter().all(|count| *count > 0),
            "every picture was placed at some scroll: {placed:?}"
        );
    }

    fn block_runs(row: &Row) -> Vec<(String, Option<Color>)> {
        wrap(row, 200)
            .iter()
            .flat_map(|l| {
                l.spans
                    .iter()
                    .filter(|s| !s.content.is_empty())
                    .map(|s| (s.content.to_string(), s.style.fg))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn distinct(runs: &[(String, Option<Color>)]) -> usize {
        let mut seen: Vec<Option<Color>> = runs.iter().map(|(_, c)| *c).collect();
        seen.sort_by_key(|c| format!("{c:?}"));
        seen.dedup();
        seen.len()
    }

    #[test]
    fn the_fence_tag_reaches_the_highlighter() {
        assert_eq!(Language::parse("rust"), Language::Tagged("rust".into()));
        let rows = markdown("```rust\nlet x = 1;\n```", &Theme::default(), 80);
        let runs = block_runs(&rows[0]);
        assert!(
            runs.iter()
                .any(|(t, c)| t == "let" && *c == Some(Theme::default().syntax.keyword)),
            "{runs:?}"
        );
    }

    fn prompt(text: &str) -> Vec<(String, Modifier)> {
        let theme = Theme::default();
        let view = View {
            expand: true,
            thinking: false,
            spinner: 0,
            activity: false,
            room: (80, 24),
            images: false,
            scale: 1.0,
        };
        entry_rows(&Entry::User(text.into()), view, &theme, &mut Vec::new())
            .into_iter()
            .flat_map(|row| row.spans)
            .map(|s| (s.content.into_owned(), s.style.add_modifier))
            .collect()
    }

    fn marked(text: &str, modifier: Modifier) -> Vec<String> {
        prompt(text)
            .into_iter()
            .filter(|(_, m)| m.contains(modifier))
            .map(|(s, _)| s)
            .collect()
    }

    fn drawn(text: &str) -> String {
        prompt(text).into_iter().map(|(s, _)| s).collect()
    }

    #[test]
    fn a_word_in_asterisks_is_italic_in_a_prompt() {
        assert_eq!(marked("make *this* italic", Modifier::ITALIC), ["this"]);
        assert_eq!(marked("**this** is bold", Modifier::BOLD), ["this"]);
        assert_eq!(drawn("make *this* italic"), "make this italic");
        assert_eq!(marked("*one* and *two*", Modifier::ITALIC), ["one", "two"]);
        assert_eq!(marked("*whole line*", Modifier::ITALIC), ["whole line"]);
    }

    #[test]
    fn three_asterisks_are_bold_and_italic_together() {
        assert_eq!(
            marked("***test***", Modifier::BOLD | Modifier::ITALIC),
            ["test"]
        );
        assert_eq!(marked("*a* **b** ***c***", Modifier::ITALIC), ["a", "c"]);
        assert_eq!(marked("*a* **b** ***c***", Modifier::BOLD), ["b", "c"]);
        assert_eq!(drawn("x ***y*** z"), "x y z");
    }

    #[test]
    fn a_prompt_follows_markdown_even_where_that_eats_a_character() {
        assert_eq!(drawn("2*3*4"), "234");
        assert_eq!(marked("2*3*4", Modifier::ITALIC), ["3"]);
        assert_eq!(
            marked("src/*.rs with tests/*.rs", Modifier::ITALIC),
            [".rs with tests/"]
        );
        assert_eq!(drawn("src/*.rs alone"), "src/*.rs alone");
        assert_eq!(drawn("an *unclosed one"), "an *unclosed one");
    }

    #[test]
    fn a_prompt_is_markdown_in_every_other_way_too() {
        let rows = entry_rows(
            &Entry::User("first\nsecond".into()),
            View {
                expand: true,
                thinking: false,
                spinner: 0,
                activity: false,
                room: (80, 24),
                images: false,
                scale: 1.0,
            },
            &Theme::default(),
            &mut Vec::new(),
        );
        assert_eq!(rows[0].first[0].content.as_ref(), "› ");
        assert_eq!(rows[1].first[0].content.as_ref(), "  ");
        let themed = Theme::default();
        let rows = entry_rows(
            &Entry::User("```rust\nlet x = 1;\n```".into()),
            View {
                expand: true,
                thinking: false,
                spinner: 0,
                activity: false,
                room: (80, 24),
                images: false,
                scale: 1.0,
            },
            &themed,
            &mut Vec::new(),
        );
        let joined: String = rows
            .iter()
            .flat_map(|r| r.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(joined.contains("let"), "{joined:?}");
        assert!(
            rows.iter()
                .flat_map(|r| r.spans.iter())
                .any(|s| s.style.fg == Some(themed.syntax.keyword)),
            "the fence was not highlighted"
        );
    }

    #[test]
    fn a_prompt_keeps_its_own_colour() {
        let theme = Theme::default();
        let rows = entry_rows(
            &Entry::User("plain and *marked* and `code`".into()),
            View {
                expand: true,
                thinking: false,
                spinner: 0,
                activity: false,
                room: (80, 24),
                images: false,
                scale: 1.0,
            },
            &theme,
            &mut Vec::new(),
        );
        let spans: Vec<&Span> = rows.iter().flat_map(|r| r.spans.iter()).collect();
        for span in &spans {
            assert_ne!(span.style.fg, None, "a run lost its colour: {span:?}");
        }
        assert!(
            spans.iter().any(|s| s.content.as_ref().contains("plain")
                && s.style.fg == Some(theme.user_message_text)),
            "{spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content.as_ref() == "code" && s.style.fg == Some(theme.md_code)),
            "{spans:?}"
        );
    }

    #[test]
    fn a_fenced_block_with_a_language_is_highlighted_and_one_without_is_not() {
        let theme = Theme::default();
        let rows = markdown("```rust\nlet x: u32 = foo(1);\n```", &theme, 80);
        let runs = block_runs(&rows[0]);
        let colours = distinct(&runs);
        assert!(colours > 2, "not highlighted: {runs:?}");
        let joined: String = runs.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(joined, "  let x: u32 = foo(1);");

        let rows = markdown("```\nlet x = 1;\n```", &theme, 80);
        let runs = block_runs(&rows[0]);
        assert_eq!(distinct(&runs), 1, "{runs:?}");
    }

    #[test]
    fn a_multiline_block_comment_stays_a_comment_on_every_line() {
        let theme = Theme::default();
        let rows = markdown("```rust\n/* one\ntwo */ let x = 1;\n```", &theme, 80);
        for row in rows.iter().take(2) {
            let runs = block_runs(row);
            assert_eq!(runs[0].0, "  ", "{runs:?}");
            assert_eq!(runs[1].1, Some(theme.syntax.comment), "{runs:?}");
        }
        let runs = block_runs(&rows[1]);
        assert!(
            runs.iter()
                .any(|(t, c)| t == "let" && *c == Some(theme.syntax.keyword)),
            "{runs:?}"
        );
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn wrapping_keeps_indent_and_splits_long_words() {
        let row = Row {
            first: vec![Span::raw("› ")],
            rest: vec![Span::raw("  ")],
            spans: vec![Span::raw("aaa bbb ccc")],
            links: Vec::new(),
        };
        assert_eq!(text(&wrap(&row, 9)), ["› aaa bbb", "  ccc"]);
        let code = Row::plain(vec![Span::raw("    fn x()")]);
        assert_eq!(text(&wrap(&code, 40)), ["    fn x()"]);
        let long = Row::plain(vec![Span::raw("abcdefghij")]);
        assert_eq!(text(&wrap(&long, 4)), ["abcd", "efgh", "ij"]);
        let styled = Row::plain(vec![
            Span::raw("one "),
            Span::styled("two", code_style(&Theme::default())),
        ]);
        let lines = wrap(&styled, 20);
        assert_eq!(lines[0].spans.len(), 2);
    }

    #[test]
    fn markdown_blocks() {
        let md = "# Title\n\nSome **bold** and `code`.\n\n- one\n- two\n  wrapped\n\n```rust\nfn main() {\n    x();\n}\n```\n\n| a | bb |\n|---|----|\n| ccc | d |\n";
        let rows: Vec<String> = markdown(md, &Theme::default(), 80)
            .iter()
            .flat_map(|r| text(&wrap(r, 80)))
            .collect();
        assert_eq!(
            rows,
            [
                "Title",
                "",
                "Some bold and code.",
                "",
                "• one",
                "• two",
                "  wrapped",
                "",
                "  fn main() {",
                "      x();",
                "  }",
                "",
                "a   │ bb",
                "────┼───",
                "ccc │ d ",
            ]
        );
    }

    #[test]
    fn long_paths_keep_their_end() {
        assert_eq!(keep_tail("/a/b/project", 20), "/a/b/project");
        assert_eq!(keep_tail("/very/long/path/project", 10), "…h/project");
        assert_eq!(keep_tail("/x", 0), "");
    }

    fn table_text(text: &str, room: usize) -> Vec<String> {
        markdown(text, &Theme::default(), room)
            .iter()
            .map(|r| {
                r.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn a_table_is_fitted_to_the_room_instead_of_wrapped_apart() {
        let md = "| a | b | c |\n|---|---|---|\n| alpha | beta | gamma |";
        for room in [80usize, 40, 24, 16] {
            let rows = table_text(md, room);
            for row in &rows {
                assert!(
                    row.width() <= room.max(4),
                    "room {room}: {row:?} is {} wide",
                    row.width()
                );
            }
            assert!(
                rows.iter().any(|r| r.contains('┼')),
                "room {room}: {rows:?}"
            );
            assert!(
                rows.iter().any(|r| r.contains('│')),
                "room {room}: {rows:?}"
            );
        }
    }

    #[test]
    fn a_narrow_column_wraps_its_cell_rather_than_pushing_the_row_off() {
        let md = "| gap | pi | opencode | saddle |\n|---|---|---|---|\n\
                  | plugin system | TypeScript extensions with registerTool and lifecycle events | plugins and custom tools | none yet |";
        let rows = table_text(md, 60);
        assert!(rows.iter().all(|r| r.width() <= 60), "{rows:#?}");
        let saddles = rows.iter().filter(|r| r.contains("saddle")).count();
        assert!(saddles >= 1, "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("plugin")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("system")), "{rows:#?}");
        assert!(
            !rows
                .iter()
                .any(|r| r.contains("plugi ") && !r.contains("plugin")),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_table_that_fits_keeps_its_natural_widths() {
        let widths = column_widths(&[3, 6, 4], &[3, 6, 4], 80);
        assert_eq!(widths, vec![3, 6, 4]);
        let wide = column_widths(&[60, 60, 60], &[8, 8, 8], 40);
        assert!(wide.iter().sum::<usize>() <= 40, "{wide:?}");
        assert!(wide.iter().all(|w| *w >= 8), "{wide:?}");
        let mixed = column_widths(&[4, 40, 5], &[4, 8, 5], 30);
        assert_eq!(mixed[0], 4, "{mixed:?}");
        assert_eq!(mixed[2], 5, "{mixed:?}");
        assert!(mixed[1] < 40, "{mixed:?}");
        let tiny = column_widths(&[20, 20], &[20, 20], 3);
        assert_eq!(tiny.len(), 2);
        assert!(tiny.iter().all(|w| *w >= 1), "{tiny:?}");
        assert!(tiny.iter().sum::<usize>() <= 3, "{tiny:?}");
        assert_eq!(column_widths(&[], &[], 40), Vec::<usize>::new());
    }

    #[test]
    fn a_finished_compaction_shows_its_first_lines_and_ctrl_o_shows_the_rest() {
        let summary = (1..=20)
            .map(|n| format!("line {n} of the summary"))
            .collect::<Vec<_>>()
            .join("\n");
        let block = |state: CompactState, expand: bool| {
            let view = CompactionView {
                header: "24 messages".to_owned(),
                reasoning: String::new(),
                summary: summary.clone(),
                state,
                blocks: true,
            };
            let (rows, _) = compaction_block(&view, false, expand, 0, &Theme::default(), 80);
            rows.iter()
                .flat_map(|r| text(&wrap(r, 80)))
                .collect::<Vec<_>>()
        };

        let collapsed = block(CompactState::Done(String::new()), false);
        assert!(
            collapsed
                .iter()
                .any(|l| l.contains("line 1 of the summary")),
            "the gist is not shown: {collapsed:#?}"
        );
        assert!(
            collapsed
                .iter()
                .any(|l| l.contains("… 15 more lines · ctrl+o shows all")),
            "a collapsed summary does not say how much it hides: {collapsed:#?}"
        );
        assert!(
            !collapsed
                .iter()
                .any(|l| l.contains("line 20 of the summary")),
            "a collapsed summary showed its end: {collapsed:#?}"
        );
        assert!(
            collapsed.len() < 12,
            "a collapsed summary took {} lines",
            collapsed.len()
        );

        let expanded = block(CompactState::Done(String::new()), true);
        assert!(
            expanded
                .iter()
                .any(|l| l.contains("line 20 of the summary")),
            "ctrl+o did not show the whole summary: {expanded:#?}"
        );

        let running = block(CompactState::Running, false);
        assert!(
            running.iter().any(|l| l.contains("line 20 of the summary")),
            "a streaming summary hides the text that just arrived: {running:#?}"
        );
        assert!(
            running
                .iter()
                .any(|l| l.contains("… 15 earlier lines · ctrl+o shows all")),
            "a streaming summary does not say how much came before: {running:#?}"
        );
    }

    #[test]
    fn a_compaction_collapses_its_reasoning_with_the_summary() {
        let reasoning = (1..=12)
            .map(|n| format!("thought {n} of the compaction"))
            .collect::<Vec<_>>()
            .join("\n");
        let block = |thinking: bool, expand: bool| {
            let view = CompactionView {
                header: "24 messages".to_owned(),
                reasoning: reasoning.clone(),
                summary: "kept: the parser rewrite".to_owned(),
                state: CompactState::Done(String::new()),
                blocks: true,
            };
            let (rows, _) = compaction_block(&view, thinking, expand, 0, &Theme::default(), 80);
            rows.iter()
                .flat_map(|r| text(&wrap(r, 80)))
                .collect::<Vec<_>>()
        };

        let collapsed = block(true, false);
        assert!(
            collapsed
                .iter()
                .any(|l| l.contains("∴ reasoned for 12 lines · ctrl+o shows all")),
            "a collapsed compaction does not offer the key that opens it: {collapsed:#?}"
        );
        assert!(
            !collapsed.iter().any(|l| l.contains("thought 1 of")),
            "the reasoning was laid out unasked: {collapsed:#?}"
        );

        let expanded = block(true, true);
        assert!(
            expanded.iter().any(|l| l.contains("thought 1 of")),
            "ctrl+o did not open the reasoning with the rest: {expanded:#?}"
        );

        let off = block(false, true);
        assert!(!off.iter().any(|l| l.contains("thought 1 of")), "{off:#?}");
        assert!(
            off.iter().any(|l| l.contains("· ctrl+t shows it")),
            "{off:#?}"
        );
    }

    fn view(expand: bool) -> View {
        View {
            expand,
            thinking: false,
            spinner: 0,
            activity: false,
            room: (80, image::MAX_ROWS),
            images: false,
            scale: 1.0,
        }
    }

    #[test]
    fn tool_blocks_show_the_call_and_the_useful_end_of_the_output() {
        let block = |name: &str, detail: &str, ok: bool, content: &str, expand: bool| {
            let (rows, bg) = tool_block(
                name,
                detail,
                Some(&(ok, content.into())),
                None,
                &view(expand),
                Timing {
                    elapsed: None,
                    limit: None,
                },
                &Theme::default(),
            );
            let lines: Vec<String> = rows.iter().flat_map(|r| text(&wrap(r, 80))).collect();
            (lines, bg)
        };
        let output = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let passing = format!("exit code 0\n--- stdout ---\n{output}");
        let (lines, _) = block("bash", "", true, "exit code 0", false);
        assert_eq!(lines.first().map(String::as_str), Some("bash"), "{lines:?}");
        let (lines, bg) = block("bash", "cargo test", true, &passing, false);
        assert_eq!(bg, Theme::default().tool_success_bg);
        assert_eq!(
            lines,
            [
                "$ cargo test",
                "",
                "… 5 earlier lines · ctrl+o shows all",
                "line 6",
                "line 7",
                "line 8",
                "line 9",
                "line 10",
            ]
        );
        let (lines, _) = block("bash", "cargo test", true, &passing, true);
        assert_eq!(lines.len(), 12, "expanded: header, gap, ten lines");

        let failing = "exit code 101\n--- stderr ---\nerror: boom";
        let (lines, bg) = block("bash", "cargo build", false, failing, false);
        assert_eq!(bg, Theme::default().tool_error_bg);
        assert_eq!(lines, ["$ cargo build", "", "error: boom", "exit code 101"]);

        let (lines, _) = block("read", "src/x.rs", true, "a\nb\nc", false);
        assert_eq!(lines, ["read src/x.rs", "", "3 lines"]);
        let (lines, _) = block("write", "a.txt", true, "wrote 2 bytes to a.txt", false);
        assert_eq!(lines, ["write a.txt", "", "wrote 2 bytes to a.txt"]);

        let (rows, bg) = tool_block(
            "bash",
            "sleep 9",
            None,
            None,
            &view(false),
            Timing {
                elapsed: None,
                limit: None,
            },
            &Theme::default(),
        );
        let diff = "~\n-12 old line\n+12 new line, long enough to wrap around\n 13 next\n";
        let (edit_rows, _) = tool_block(
            "edit",
            "src/x.rs",
            Some(&(true, "edited src/x.rs at line 12".into())),
            Some(diff),
            &view(false),
            Timing {
                elapsed: None,
                limit: None,
            },
            &Theme::default(),
        );
        let shown: Vec<String> = edit_rows.iter().flat_map(|r| text(&wrap(r, 30))).collect();
        assert_eq!(
            shown,
            [
                "edit src/x.rs",
                "",
                "     ⋯",
                "-12 │ old line",
                "+12 │ new line, long enough to",
                "    │ wrap around",
                " 13 │ next",
            ]
        );
        assert_eq!(bg, Theme::default().tool_pending_bg);
        assert_eq!(text(&wrap(&rows[0], 80)), ["⠋ $ sleep 9"]);
    }

    #[test]
    fn named_launch_shows_live_output_then_replaces_it_with_the_result() {
        let mut app = bare_app();
        app.agent(AgentEvent::Call {
            id: "launch".into(),
            name: "run_binary".into(),
            detail: "sim /usr/bin/echo hello".into(),
            timeout: Some(60),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        app.agent(AgentEvent::LiveOutput {
            id: "other".into(),
            text: "wrong call".into(),
        });
        app.agent(AgentEvent::LiveOutput {
            id: "launch".into(),
            text: "stderr:\nsim: Waiting for MPA approval...".into(),
        });
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let pending = screen(&terminal);
        assert!(pending.contains("Waiting for MPA approval"), "{pending}");
        assert!(!pending.contains("wrong call"), "{pending}");
        app.agent(AgentEvent::Result {
            ok: true,
            content: "exit code 0\nhello".into(),
            diff: None,
            images: Vec::new(),
        });
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let finished = screen(&terminal);
        assert!(finished.contains("exit code 0"), "{finished}");
        assert!(!finished.contains("Waiting for MPA approval"), "{finished}");
    }

    #[test]
    fn a_call_in_flight_spins_at_the_bottom_and_not_in_its_block() {
        let mut app = bare_app();
        let now = Instant::now();
        app.now = now;
        app.agent(AgentEvent::Call {
            id: "c1".into(),
            name: "bash".into(),
            detail: "sleep 9".into(),
            timeout: None,
        });
        if let Some(Entry::Tool { spent, .. }) = app.entries.last_mut() {
            *spent = Some(Spent::Running(now - Duration::from_secs(5)));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let shown = screen(&terminal);
        assert!(shown.contains("running bash"), "{shown}");
        assert!(shown.contains("$ sleep 9 · 5.0s"), "{shown}");
        assert_eq!(shown.matches('⠋').count(), 1, "one spinner: {shown}");

        let mut worker = Render {
            name: "runtime".into(),
            state: "running".into(),
            ..Render::default()
        };
        worker.beats = vec![Beat::Call {
            name: "bash".into(),
            detail: "sleep 9".into(),
            timeout: None,
            started: None,
        }];
        app.agent(AgentEvent::Workers(vec![worker]));
        app.worker = Some("runtime".into());
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let viewed = screen(&terminal);
        assert!(viewed.contains("⠋ $ sleep 9"), "{viewed}");
    }

    #[test]
    fn a_call_with_a_deadline_says_what_it_is_capped_at() {
        let (rows, _) = tool_block(
            "bash",
            "sleep 9",
            None,
            None,
            &view(false),
            Timing {
                elapsed: Some("5.0s"),
                limit: Some(30),
            },
            &Theme::default(),
        );
        assert_eq!(text(&wrap(&rows[0], 80)), ["⠋ $ sleep 9 · 5.0s of 30s"]);
        let (rows, _) = tool_block(
            "read",
            "src/lib.rs",
            None,
            None,
            &view(false),
            Timing {
                elapsed: None,
                limit: Some(30),
            },
            &Theme::default(),
        );
        assert_eq!(text(&wrap(&rows[0], 80)), ["⠋ read src/lib.rs · 30s limit"]);
    }

    #[test]
    fn the_transcript_shows_the_deadline_the_call_was_given() {
        let mut app = bare_app();
        let now = Instant::now();
        app.now = now;
        app.agent(AgentEvent::Call {
            id: "c1".into(),
            name: "bash".into(),
            detail: "cargo test".into(),
            timeout: Some(60),
        });
        if let Some(Entry::Tool { spent, .. }) = app.entries.last_mut() {
            *spent = Some(Spent::Running(now - Duration::from_secs(5)));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let shown = screen(&terminal);
        assert!(shown.contains("$ cargo test · 5.0s of 60s"), "{shown}");
    }

    #[test]
    fn the_transcript_ticks_a_running_command_and_a_running_task_from_its_own_start() {
        let mut app = bare_app();
        let now = Instant::now();
        app.now = now;
        app.agent(AgentEvent::Call {
            id: "c1".into(),
            name: "bash".into(),
            detail: "sleep 9".into(),
            timeout: None,
        });
        if let Some(Entry::Tool { spent, .. }) = app.entries.last_mut() {
            *spent = Some(Spent::Running(now - Duration::from_secs(5)));
        }
        let (lines, _) = transcript_with_images(&mut app, 80, false);
        let shown = lines.iter().map(plain).collect::<Vec<_>>().join("\n");
        assert!(shown.contains("⠋ $ sleep 9 · 5.0s"), "{shown}");

        app.agent(AgentEvent::Result {
            ok: true,
            content: "started task-1".into(),
            diff: None,
            images: Vec::new(),
        });
        app.agent(AgentEvent::Tasks(vec![TaskView {
            id: "task-1".into(),
            call: Some("c1".into()),
            state: TaskState::Running,
            started: now - Duration::from_secs(12),
            stopped: None,
        }]));
        app.now = now;
        let (lines, _) = transcript_with_images(&mut app, 120, false);
        let shown = lines.iter().map(plain).collect::<Vec<_>>().join("\n");
        assert!(shown.contains("[task-1: running · 12s]"), "{shown}");
        assert!(shown.contains("⠋ $ sleep 9"), "still pending: {shown}");

        app.agent(AgentEvent::Tasks(vec![TaskView {
            id: "task-1".into(),
            call: Some("c1".into()),
            state: TaskState::Succeeded,
            started: now - Duration::from_secs(12),
            stopped: Some(now - Duration::from_secs(2)),
        }]));
        app.now = now + Duration::from_secs(30);
        let (lines, _) = transcript_with_images(&mut app, 120, false);
        let shown = lines.iter().map(plain).collect::<Vec<_>>().join("\n");
        assert!(shown.contains("[task-1: completed · 10s]"), "{shown}");
    }

    #[test]
    fn the_status_line_counts_only_running_background_tasks() {
        let mut app = bare_app();
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let now = Instant::now();
        let task = |id: &str, state| TaskView {
            id: id.into(),
            call: None,
            state,
            started: now,
            stopped: (state != TaskState::Running).then_some(now),
        };
        app.agent(AgentEvent::Tasks(vec![
            task("a", TaskState::Running),
            task("b", TaskState::Running),
            task("c", TaskState::Succeeded),
        ]));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains(" · 2 tasks · "));

        app.agent(AgentEvent::Tasks(vec![
            task("a", TaskState::Running),
            task("b", TaskState::Cancelled),
        ]));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains(" · 1 task · "));

        app.agent(AgentEvent::Tasks(vec![task("a", TaskState::Failed)]));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = screen(&terminal);
        assert!(!shown.contains("task"), "{shown}");
        assert!(!shown.contains(" ·  · "), "{shown}");
    }

    #[test]
    fn a_call_in_flight_and_a_finished_one_both_show_how_long_it_took() {
        let (rows, bg) = tool_block(
            "bash",
            "sleep 9",
            None,
            None,
            &view(false),
            Timing {
                elapsed: Some("5.0s"),
                limit: None,
            },
            &Theme::default(),
        );
        assert_eq!(text(&wrap(&rows[0], 80)), ["⠋ $ sleep 9 · 5.0s"]);
        assert_eq!(bg, Theme::default().tool_pending_bg);
        let (rows, bg) = tool_block(
            "bash",
            "cargo test",
            Some(&(true, "exit code 0".into())),
            None,
            &view(false),
            Timing {
                elapsed: Some("1m 05s"),
                limit: None,
            },
            &Theme::default(),
        );
        assert_eq!(text(&wrap(&rows[0], 80)), ["$ cargo test · 1m 05s"]);
        assert_eq!(bg, Theme::default().tool_success_bg);
        let (rows, _) = tool_block(
            "bash",
            "cargo test",
            Some(&(true, "exit code 0".into())),
            None,
            &view(false),
            Timing {
                elapsed: None,
                limit: None,
            },
            &Theme::default(),
        );
        assert_eq!(text(&wrap(&rows[0], 80)), ["$ cargo test"]);
    }

    #[test]
    fn shading_spans_the_full_width_with_padding() {
        let rows = vec![Row::plain(vec![Span::raw("$ ls")])];
        let (lines, _) = shaded(&rows, Theme::default().tool_success_bg, 20);
        assert_eq!(
            text(&lines),
            [
                " ".repeat(20),
                format!(" $ ls{}", " ".repeat(15)),
                " ".repeat(20)
            ]
        );
        assert!(
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .all(|s| s.style.bg == Some(Theme::default().tool_success_bg))
        );
    }

    #[test]
    fn a_catppuccin_flavour_paints_the_screen() {
        let tables = ThemeTables::new();
        let mut app = bare_app();
        app.theme = theme::build("catppuccin-mocha", &tables).unwrap();
        app.entries.push(Entry::User("hello".into()));
        app.cache.push(None);
        app.entries
            .push(Entry::Assistant("```rust\nlet x = 1;\n```".into()));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let seen: Vec<Color> = (0..buf.area.height)
            .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].fg)
            .collect();
        let mauve = Color::Rgb(0xcb, 0xa6, 0xf7);
        let keyword = Color::Rgb(0xcb, 0xa6, 0xf7);
        let number = Color::Rgb(0xfa, 0xb3, 0x87);
        assert!(seen.contains(&mauve), "the frame is Mocha's mauve");
        assert!(seen.contains(&number), "the number is Mocha's peach");
        assert!(seen.contains(&keyword), "the keyword is Mocha's mauve");
        assert!(
            !seen.contains(&Color::Rgb(165, 214, 255)),
            "the previous palette's string colour is gone"
        );
    }

    #[test]
    fn a_sign_in_on_screen_shows_the_address_and_the_code() {
        let mut app = bare_app();
        let choice = |name: &str, oauth: bool| Choice {
            name: name.into(),
            detail: String::new(),
            status: if oauth {
                "not signed in".into()
            } else {
                String::new()
            },
            needs_key: !oauth,
            has_key: false,
            needs_base_url: false,
            model: None,
            custom: false,
            oauth,
            decision_only: false,
        };
        let mut login = Login::new(
            vec![choice("openai", false), choice("openai-chatgpt", true)],
            vec![],
            Some("openai-chatgpt"),
            true,
            "~/.local/state/saddle/auth.json".into(),
        );
        let Some(Outcome::SignIn(id, _)) = login.take_pending() else {
            panic!("a sign-in to start");
        };
        app.open_login(login);
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(text.contains("Log in to openai-chatgpt"), "{text}");
        assert!(text.contains("asking for a sign-in code"), "{text}");

        app.login.as_mut().unwrap().device_code(
            id,
            Ok((
                "https://auth.openai.com/codex/device".into(),
                "FPAT-OKEE6".into(),
            )),
        );
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(
            text.contains("https://auth.openai.com/codex/device"),
            "{text}"
        );
        assert!(
            text.contains("FPAT-OKEE6"),
            "the code is on screen:\n{text}"
        );
        assert!(text.contains("waiting for the sign-in"), "{text}");
        assert!(text.contains("o open · c copy link · esc cancel"), "{text}");
        assert!(
            text.contains("ready to paste"),
            "the clipboard line must fit the box rather than be cut:\n{text}"
        );

        app.login
            .as_mut()
            .unwrap()
            .signed_in(id, Err("the login code expired".into()));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(text.contains("the login code expired"), "{text}");
        assert!(
            !text.contains("FPAT-OKEE6"),
            "the old code is gone:\n{text}"
        );
    }

    #[test]
    fn the_question_about_leaving_a_branch_is_drawn_over_the_transcript() {
        let mut app = bare_app();
        app.agent(AgentEvent::Text("a reply on the branch".into()));
        app.confirm = Some(Confirm {
            left: 3,
            rewind_to: Some(5),
            text: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(
            text.contains("3 messages would be left behind"),
            "the question is not on screen:\n{text}"
        );
        assert!(
            text.contains("y summarize · n do not · esc stay where you are"),
            "the keys are not on screen:\n{text}"
        );
        assert!(
            text.contains("Leave this branch"),
            "the title is not on screen:\n{text}"
        );
        assert!(app.dialog_seen.is_some(), "the question is its own surface");
    }

    #[test]
    fn a_drag_inside_a_dialog_copies_the_dialog_text() {
        let mut app = bare_app();
        app.settings = Some(SettingsDialog::new(Values {
            provider: "synthetic".into(),
            model: "hf:zai-org/GLM-5.3".into(),
            effort: None,
            max_tokens: None,
            context_window: None,
            window: 128_000,
            status: String::new(),
            max_steps: None,
            auto_compact: true,
            idle_compact: true,
            background_compact: true,
            show_reasoning: true,
            expand_tools: false,
            config_path: "~/.config/saddle/config.toml".into(),
            policy_path: "~/.config/saddle/config.toml".into(),
        }));
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.dialog_seen.clone().expect("the dialog's text was kept");
        let wanted = seen
            .lines
            .iter()
            .find(|l| l.contains("provider"))
            .unwrap_or_else(|| panic!("no provider row in {:?}", seen.lines));
        let row = seen
            .lines
            .iter()
            .position(|l| l.contains("provider"))
            .unwrap() as u16
            + seen.area.y;
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: seen.area.x,
            row,
            modifiers: KeyModifiers::NONE,
        });
        app.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: seen.area.right().saturating_sub(1),
            row,
            modifiers: KeyModifiers::NONE,
        });
        let copied = app.mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: seen.area.right().saturating_sub(1),
            row,
            modifiers: KeyModifiers::NONE,
        });
        let Some(Action::Copy(text, what)) = copied else {
            panic!("a drag in the dialog must copy, got {copied:?}");
        };
        assert_eq!(what, "the selection");
        assert_eq!(text, wanted.trim(), "the whole row, as drawn");

        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let at = (seen.area.x, row);
        assert_eq!(
            buf[at].bg, app.theme.selected_bg,
            "the first cell of the row is highlighted"
        );
    }

    #[test]
    fn a_drag_in_a_dialog_highlights_nothing_in_the_transcript() {
        let mut app = bare_app();
        for i in 0..3 {
            app.entries
                .push(Entry::User(format!("transcript line {i}")));
            app.cache.push(None);
        }
        app.settings = Some(SettingsDialog::new(Values {
            provider: "synthetic".into(),
            model: "m".into(),
            effort: None,
            max_tokens: None,
            context_window: None,
            window: 1,
            status: String::new(),
            max_steps: None,
            auto_compact: true,
            idle_compact: true,
            background_compact: true,
            show_reasoning: true,
            expand_tools: false,
            config_path: "c".into(),
            policy_path: "c".into(),
        }));
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.dialog_seen.clone().unwrap();
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: seen.area.x,
            row: seen.area.y,
            modifiers: KeyModifiers::NONE,
        });
        app.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: seen.area.x + 6,
            row: seen.area.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let highlight = app.theme.selected_bg;
        let mut outside = 0;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let inside = seen.area.contains(Position::new(x, y));
                if !inside && buf[(x, y)].bg == highlight {
                    outside += 1;
                }
            }
        }
        assert_eq!(
            outside, 0,
            "the highlight must not appear outside the dialog"
        );
        assert_eq!(buf[(seen.area.x, seen.area.y)].bg, highlight);
        assert_eq!(buf[(seen.area.x, seen.area.y + 1)].bg, highlight);
    }

    #[test]
    fn a_drag_past_a_dialog_stops_at_its_edge_and_closing_drops_it() {
        let mut app = bare_app();
        app.entries.push(Entry::User("a transcript line".into()));
        app.cache.push(None);
        app.settings = Some(SettingsDialog::new(Values {
            provider: "synthetic".into(),
            model: "m".into(),
            effort: None,
            max_tokens: None,
            context_window: None,
            window: 1,
            status: String::new(),
            max_steps: None,
            auto_compact: true,
            idle_compact: true,
            background_compact: true,
            show_reasoning: true,
            expand_tools: false,
            config_path: "c".into(),
            policy_path: "c".into(),
        }));
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.dialog_seen.clone().unwrap();
        let first = seen.area.y;
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: seen.area.x,
            row: first,
            modifiers: KeyModifiers::NONE,
        });
        app.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: seen.area.x + 4,
            row: 29,
            modifiers: KeyModifiers::NONE,
        });
        let sel = app.selection.expect("a selection");
        assert_eq!(sel.focus.line, seen.lines.len() - 1);
        assert!(
            !app.selected_text()
                .unwrap_or_default()
                .contains("a transcript line"),
            "the transcript must not be in the copy"
        );

        app.settings = None;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.dialog_seen, None);
        assert_eq!(app.selection, None);

        app.entries
            .push(Entry::User("another transcript line".into()));
        app.cache.push(None);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let transcript = app.seen.clone().unwrap();
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: transcript.area.x,
            row: transcript.area.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(
            app.selection.is_some(),
            "the transcript is selectable again"
        );
        app.settings = Some(SettingsDialog::new(Values {
            provider: "synthetic".into(),
            model: "m".into(),
            effort: None,
            max_tokens: None,
            context_window: None,
            window: 1,
            status: String::new(),
            max_steps: None,
            auto_compact: true,
            idle_compact: true,
            background_compact: true,
            show_reasoning: true,
            expand_tools: false,
            config_path: "c".into(),
            policy_path: "c".into(),
        }));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.selection, None, "the old selection did not survive");
    }

    #[test]
    fn the_model_picker_shows_every_providers_list_and_names_the_model_in_force() {
        let mut app = bare_app();
        let choice = |name: &str, model: &str| Choice {
            name: name.into(),
            detail: String::new(),
            status: "logged in".into(),
            needs_key: true,
            has_key: true,
            needs_base_url: false,
            model: Some(model.into()),
            custom: false,
            oauth: false,
            decision_only: false,
        };
        let mut login = Login::for_all_models(
            vec![
                choice("synthetic", "gpt-5.6-sol"),
                choice("openai", "gpt-5.4"),
            ],
            "synthetic",
            "gpt-5.6-sol",
            "auth.json".into(),
        );
        let Some(Outcome::ListAll(id)) = login.take_pending() else {
            panic!("a listing to ask for");
        };
        login.models(
            id,
            Ok(Listed {
                picks: vec![
                    Pick {
                        provider: "synthetic".into(),
                        model: "gpt-5.6-luna".into(),
                    },
                    Pick {
                        provider: "synthetic".into(),
                        model: "gpt-5.6-sol".into(),
                    },
                    Pick {
                        provider: "openai".into(),
                        model: "gpt-5.4".into(),
                    },
                ],
                failed: Vec::new(),
            }),
        );
        app.open_login(login);
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(text.contains("Model · synthetic / gpt-5.6-sol"), "{text}");
        for m in ["gpt-5.6-luna", "gpt-5.6-sol", "gpt-5.4"] {
            assert!(text.contains(m), "{m} is missing:\n{text}");
        }
        for p in ["synthetic", "openai"] {
            assert!(text.contains(p), "{p} is missing:\n{text}");
        }
        assert!(text.contains("type to filter"), "{text}");
        assert!(text.contains("esc close"), "{text}");
        assert!(
            matches!(
                &app.login.as_ref().unwrap().stage,
                Stage::Models { selected: 1, .. }
            ),
            "the highlight starts on the current model: {:?}",
            app.login.as_ref().unwrap().stage
        );

        for c in "openai".chars() {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(text.contains("filter  › openai"), "{text}");
        assert!(
            !text.contains("gpt-5.6-luna"),
            "the filter hides the other provider:\n{text}"
        );
        assert!(text.contains("gpt-5.4"), "{text}");
    }

    #[test]
    fn the_sign_in_link_is_a_thing_a_click_can_open() {
        let mut app = bare_app();
        let choice = Choice {
            name: "openai-chatgpt".into(),
            detail: String::new(),
            status: "not signed in".into(),
            needs_key: false,
            has_key: false,
            needs_base_url: false,
            model: None,
            custom: false,
            oauth: true,
            decision_only: false,
        };
        let mut login = Login::new(
            vec![choice],
            vec![],
            Some("openai-chatgpt"),
            true,
            "auth.json".into(),
        );
        let Some(Outcome::SignIn(id, _)) = login.take_pending() else {
            panic!("a sign-in to start");
        };
        app.open_login(login);
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.open_url_at, None);

        app.login.as_mut().unwrap().device_code(
            id,
            Ok((
                "https://auth.openai.com/codex/device".into(),
                "FPAT-OKEE6".into(),
            )),
        );
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let at = app
            .open_url_at
            .expect("the link was drawn, so it has cells");
        let screen = terminal.backend().buffer();
        assert_eq!(
            screen[(at.x, at.y)].symbol(),
            "h",
            "the target starts at the link"
        );
        let start = at.x + at.width - 1;
        assert_eq!(screen[(start, at.y)].symbol(), "e", "and ends with it");
        let click = |column, row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let up = |column, row| MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            app.mouse(click(at.x + 3, at.y)),
            None,
            "pressing selects nothing yet"
        );
        assert_eq!(
            app.mouse(up(at.x + 3, at.y)),
            Some(Action::OpenUrl(
                "https://auth.openai.com/codex/device".into()
            ))
        );
        assert_eq!(app.mouse(click(at.x, at.y + 1)), None, "that is the code");
        app.mouse(up(at.x, at.y + 1));
        assert_eq!(app.mouse(click(0, 0)), None);
        app.mouse(up(0, 0));

        app.mouse(click(at.x, at.y));
        app.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: at.x + 4,
            row: at.y,
            modifiers: KeyModifiers::NONE,
        });
        let copied = app.mouse(up(at.x + 4, at.y));
        let Some(Action::Copy(text, _)) = copied else {
            panic!("a drag on the link must select it, got {copied:?}");
        };
        assert!(text.starts_with("http"), "{text}");
    }

    #[test]
    fn a_formula_picture_is_not_cropped_to_its_cell_box() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries
            .push(Entry::Assistant("$$\\frac{1}{3}$$".into()));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(!app.images.is_empty(), "the formula is placed");
        assert!(
            app.images.iter().all(|picture| !picture.crop_to_fit),
            "a formula is already rendered to its box"
        );
    }

    #[test]
    fn a_formula_asks_for_the_rows_it_reserved_rather_than_its_pixel_size() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::Assistant(
            "and therefore $$\\frac{1}{3}$$ holds".into(),
        ));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert_eq!(at.len(), 1, "one formula, one picture");
        let At { line, picture, .. } = &at[0];
        let Picture { image, cells } = picture;
        assert!(cells.scaled, "a formula is always drawn in a cell box");
        assert!(cells.rows > 1, "a display fraction takes multiple rows");
        let end = *line + usize::from(cells.rows);
        assert!(
            lines[*line..end]
                .iter()
                .all(|row| plain(row).trim().is_empty())
        );
        assert!(lines[end..].iter().any(|row| plain(row).contains("holds")));
        assert!(
            image.height > cells.rows as u32 * image::cell_px().1,
            "the raster is finer than the box: {:?}",
            image
        );
    }

    #[test]
    fn a_formula_written_the_other_ways_people_write_it_is_typeset() {
        assert_eq!(delimiters(r"so \(x^2\) is").as_ref(), "so $x^2$ is");
        assert_eq!(
            delimiters(r"\[ \frac{a}{b} \]").as_ref(),
            "$$\\frac{a}{b}$$"
        );
        assert_eq!(delimiters("a $ x^2 $ b").as_ref(), "a $x^2$ b");
        assert_eq!(delimiters("a $ x $ b").as_ref(), "a $x$ b");
        assert_eq!(delimiters(r"$ \theta $").as_ref(), "$\\theta$");
        let money = "costs $5 and $10 today";
        assert_eq!(delimiters(money).as_ref(), money);
        let prose = "from $ here to $ there";
        assert_eq!(delimiters(prose).as_ref(), prose);
        let fenced = "```\n\\(x\\) and $ y $\n```\n";
        assert_eq!(delimiters(fenced).as_ref(), fenced);
        let span = "a `\\(x\\)` b";
        assert_eq!(delimiters(span).as_ref(), span);
        let after = "```\nx\n```\n\nso \\(x^2\\) holds, and `a` too.";
        assert_eq!(
            delimiters(after).as_ref(),
            "```\nx\n```\n\nso $x^2$ holds, and `a` too."
        );
        assert_eq!(delimiters("a ` b and \\(x\\)").as_ref(), "a ` b and $x$");
        assert!(matches!(delimiters("a $x$ b"), Cow::Borrowed(_)));
        assert!(matches!(delimiters("plain prose"), Cow::Borrowed(_)));
    }

    #[test]
    fn unfinished_delimiters_leave_long_suffixes_borrowed() {
        let text = format!(
            "{}{}{}",
            r"see \( x and \[ y; ".repeat(2_000),
            r"\$ x ".repeat(3_000),
            (1..=300)
                .map(|len| "`".repeat(len) + "x")
                .collect::<String>(),
        );
        assert!(matches!(delimiters(&text), Cow::Borrowed(found) if found == text));
    }

    #[test]
    fn delimiter_lookahead_preserves_code_and_escaped_unicode() {
        for scalar in ['🦀', 'é', '𝑥', '測', '\u{301}'] {
            for len in 1..=8 {
                let ticks = "`".repeat(len);
                let unmatched = "`".repeat(len + 1);
                let protected = format!(r"prose {unmatched} prefix {ticks}\(no\) $ y ${ticks}");
                let input = format!("{protected} $ \\{scalar} $ \\(\u{2003}{scalar} \u{2003}\\)");
                let expected = format!("{protected} $\\{scalar}$ ${scalar}$");
                assert_eq!(delimiters(&input), expected, "input: {input:?}");
            }
        }
    }

    #[test]
    fn cached_backtick_matches_agree_with_a_fresh_search() {
        for encoded in 0..3_usize.pow(7) {
            let mut lengths = encoded;
            let text = (0..7)
                .map(|_| {
                    let len = 1 + lengths % 3;
                    lengths /= 3;
                    "`".repeat(len) + "x"
                })
                .collect::<String>();
            let mut cache = BacktickRuns::default();
            let mut i = 0;
            while i < text.len() {
                let len = text[i..].find('x').unwrap();
                let from = i + len;
                let mut start = from + 1;
                let expected = text.get(start..).and_then(|rest| {
                    rest.split_terminator('x').find_map(|run| {
                        let end = start + run.len();
                        start = end + 1;
                        (run.len() == len).then_some(end)
                    })
                });
                let actual = cache.close(text.as_bytes(), from, len);
                assert_eq!(actual, expected, "input: {text:?} at {i}");
                i = actual.unwrap_or(from) + 1;
            }
        }
    }

    #[test]
    fn a_formula_in_tex_s_own_delimiters_is_drawn_too() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries
            .push(Entry::Assistant("so \\(x^2\\) holds".into()));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert_eq!(at.len(), 1, "one formula, one picture");
        assert_eq!(at[0].column, Some(3), "{:?}", plain(&lines[at[0].line]));
        assert!(
            lines.iter().all(|l| !plain(l).contains("\\(x^2\\)")),
            "the source is not what is shown"
        );
    }

    #[test]
    fn a_copy_of_a_drawn_formula_is_the_tex_it_was_drawn_from() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::Assistant(
            "by parts\n\n$$\\int u\\,dv=uv-\\int v\\,du$$\n\nso \\(x^2\\) holds".into(),
        ));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(60, 40)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.seen.clone().expect("the transcript was drawn");
        assert_eq!(
            seen.pictures.len(),
            2,
            "one block and one in a line: {:?}",
            seen.pictures
        );
        let last = seen.lines.len() - 1;
        app.selection = Some(Selection {
            anchor: Cell { line: 0, ch: 0 },
            focus: Cell { line: last, ch: 60 },
            dragging: false,
        });
        let text = app.selected_text().expect("a copy");
        assert!(
            text.contains("\\[\\int u\\,dv=uv-\\int v\\,du\\]"),
            "{text:?}"
        );
        assert!(text.contains("\\(x^2\\)"), "{text:?}");
        assert!(!text.contains("$$"), "{text:?}");
        assert_eq!(text.matches("x^2").count(), 1, "{text:?}");
    }

    #[test]
    fn a_fence_that_says_typst_math_is_a_formula_and_a_plain_typst_fence_is_code() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::Assistant(
            "the rule\n\n```typst-math\nfrac(a, b)\n```\n\nand\n\n```typst\nfrac(a, b)\n```\n"
                .into(),
        ));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert_eq!(at.len(), 1, "one fence is a formula");
        let shown: Vec<String> = lines.iter().map(plain).collect();
        assert_eq!(
            shown.iter().filter(|l| l.contains("frac(a, b)")).count(),
            1,
            "the code block still shows the text it was written with: {shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|l| l.starts_with("  ") && l.contains("frac(a, b)")),
            "it is drawn as a code block, in the block's own colour and indent: {shown:?}"
        );
        assert!(
            shown.iter().all(|l| !l.contains(math::TYPST)),
            "the tag itself is markdown, not content: {shown:?}"
        );
    }

    #[test]
    fn a_typst_formula_that_cannot_be_typeset_is_shown_as_the_block_it_was_written_as() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries
            .push(Entry::Assistant("```typst-math\nzzz qqq\n```\n".into()));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert!(at.is_empty(), "nothing was typeset, so nothing is placed");
        let shown: Vec<String> = lines.iter().map(plain).collect();
        assert!(
            shown.iter().any(|l| l.trim_end() == "  zzz qqq"),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .all(|l| !l.contains("$$") && !l.contains("\\[")),
            "not the other invocation's delimiters: {shown:?}"
        );
    }

    #[test]
    fn a_copy_of_a_typst_formula_is_the_fence_that_asks_for_it() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::Assistant(
            "so\n\n```typst-math\nfrac(a, b)\n```\n".into(),
        ));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.seen.clone().expect("the transcript was drawn");
        assert_eq!(seen.pictures.len(), 1, "{:?}", seen.pictures);
        let last = seen.lines.len() - 1;
        app.selection = Some(Selection {
            anchor: Cell { line: 0, ch: 0 },
            focus: Cell { line: last, ch: 60 },
            dragging: false,
        });
        let text = app.selected_text().expect("a copy");
        assert!(text.contains("```typst-math\nfrac(a, b)\n```"), "{text:?}");
        assert!(!text.contains("\\["), "not TeX's delimiters: {text:?}");
    }

    #[test]
    fn a_copy_from_a_terminal_with_no_pictures_keeps_what_it_shows() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Text;
        app.entries.push(Entry::Assistant("so $x^2$ holds".into()));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.seen.clone().expect("the transcript was drawn");
        assert!(seen.pictures.is_empty(), "{:?}", seen.pictures);
        let last = seen.lines.len() - 1;
        app.selection = Some(Selection {
            anchor: Cell { line: 0, ch: 0 },
            focus: Cell { line: last, ch: 60 },
            dragging: false,
        });
        let text = app.selected_text().expect("a copy");
        assert!(text.contains("so $x^2$ holds"), "{text:?}");
        assert!(!text.contains("\\("), "{text:?}");
    }

    #[test]
    fn a_formula_in_a_line_takes_cells_of_that_line() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries
            .push(Entry::Assistant("if $x^2$ holds then".into()));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert_eq!(at.len(), 1, "one formula, one picture");
        let At {
            line,
            column,
            picture,
            ..
        } = &at[0];
        assert_eq!(
            *column,
            Some(3),
            "`if ` is three cells: {:?}",
            plain(&lines[*line])
        );
        assert_eq!(picture.cells.rows, 1, "one row, whatever the formula is");
        assert!(
            picture.cells.cols > 1,
            "as wide as it is: {:?}",
            picture.cells
        );
        let shown = plain(&lines[*line]);
        let words: Vec<&str> = shown.split_whitespace().collect();
        assert_eq!(words, ["if", "holds", "then"], "{shown:?}");
        assert!(!shown.contains(FORMULA) && !shown.contains(GUTTER));
        assert!(
            lines.iter().all(|l| !plain(l).contains(FORMULA)),
            "every formula was placed"
        );
    }

    #[test]
    fn a_formula_in_a_line_moves_to_the_next_row_whole() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        let words = "1234 5678 9012 3456 7890 1234 5678 9012";
        app.entries
            .push(Entry::Assistant(format!("{words} $\\frac{{a}}{{b}}$ end")));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 40, false);
        assert_eq!(at.len(), 1, "one formula, one picture");
        let At {
            line,
            column,
            picture,
            ..
        } = &at[0];
        assert!(*line > 0, "it was moved off the row it was written on");
        assert_eq!(*column, Some(0), "to the start of the next row");
        let shown = plain(&lines[*line]);
        assert_eq!(
            shown.trim(),
            "end",
            "the words after it are on the row it moved to: {shown:?}"
        );
        assert!(
            shown.starts_with(&" ".repeat(picture.cells.cols as usize)),
            "the run takes its whole width on that row: {shown:?}"
        );
    }

    #[test]
    fn a_terminal_with_no_pictures_gets_an_inline_formula_as_its_source() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Text;
        app.entries
            .push(Entry::Assistant("if $x^2$ holds then".into()));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert!(at.is_empty(), "nothing to place");
        assert!(
            lines.iter().any(|l| plain(l).contains("$x^2$")),
            "the source is what is shown"
        );
    }

    #[test]
    fn a_formula_in_a_table_cell_stays_its_source() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::Assistant(
            "| a | b |\n|---|---|\n| $x^2$ | y |".into(),
        ));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert!(at.is_empty(), "nothing to place");
        assert!(
            lines.iter().any(|l| plain(l).contains("$x^2$")),
            "the source is what the table shows"
        );
    }

    #[test]
    fn the_theme_list_is_drawn_with_the_theme_it_offers() {
        let mut app = bare_app();
        let tables: ThemeTables = toml::from_str("[mine]\nborder = \"#ff0000\"\n").unwrap();
        let name = app.theme.name.clone();
        app.open_themes(ThemePicker::collect(&tables, &name));
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(text.contains("Theme"), "{text}");
        for entry in ["default", "dark", "light", "mono", "system", "mine"] {
            assert!(text.contains(entry), "{entry} is not in the list:\n{text}");
        }
        assert!(text.contains("›"), "the highlight is marked:\n{text}");
        assert!(text.contains("built in"), "the source is shown:\n{text}");
        assert!(text.contains("config.toml"), "{text}");

        while app.themes.as_ref().unwrap().current().name != "mine" {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(
            app.theme.border,
            Color::Rgb(0xff, 0x00, 0x00),
            "the drawing is now `mine`"
        );
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let reds = (0..buf.area.height)
            .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
            .filter(|&(x, y)| buf[(x, y)].fg == Color::Rgb(0xff, 0x00, 0x00))
            .count();
        assert!(reds > 0, "the frame is drawn in the previewed theme");
    }

    #[test]
    fn task_modal_draws_empty_state_live_rows_and_confirmation() {
        let mut app = bare_app();
        let mut terminal = Terminal::new(TestBackend::new(72, 12)).unwrap();
        app.paste("/tasks");
        assert_eq!(
            app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(screen(&terminal).contains("no background tasks"));

        let now = app.now;
        app.agent(AgentEvent::Tasks(vec![
            TaskView {
                id: "task-live".into(),
                call: None,
                state: TaskState::Running,
                started: now - Duration::from_secs(3),
                stopped: None,
            },
            TaskView {
                id: "task-done".into(),
                call: None,
                state: TaskState::Succeeded,
                started: now - Duration::from_secs(5),
                stopped: Some(now - Duration::from_secs(4)),
            },
        ]));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(text.contains("› task-live  running  3.0s"));
        assert!(text.contains("task-done  completed  1.0s"));
        assert!(text.contains("c cancel"));

        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let text = screen(&terminal);
        assert!(text.contains("Cancel background task?"));
        assert!(text.contains("task-live"));
        assert!(text.contains("y confirm · esc back"));
    }

    fn screen(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn bare_app() -> App {
        App::new(Header {
            provider: "mock".into(),
            model: "mock-model".into(),
            workspace: "/ws".into(),
            audit: "/a.jsonl".into(),
            notes: Vec::new(),
            show_reasoning: true,
            expand_tools: false,
            max_steps: None,
            context_window: 128_000,
            priced: false,
            mouse: false,
            status: Template::default(),
            images: None,
            theme: None,
            notify: Notify::Off,
            math_scale: 1.0,
            keys: Keys::default(),
        })
    }

    fn pending_question(question: &str) -> (AskDialog, Receiver<QuestionOutcome>) {
        let (asked, answers) = Asked::pair(AskedQuestion {
            question: question.into(),
            choices: vec![
                AskChoice {
                    label: "first".into(),
                    description: String::new(),
                    preview: String::new(),
                    recommended: false,
                },
                AskChoice {
                    label: "second".into(),
                    description: String::new(),
                    preview: String::new(),
                    recommended: false,
                },
            ],
            allow_other: false,
            allow_note: true,
        });
        (AskDialog::new(asked), answers)
    }

    #[test]
    fn a_prompt_queued_during_a_turn_appears_in_the_pending_strip() {
        let mut app = bare_app();
        app.busy = Some(Activity::Waiting);
        app.editor.set("follow up\nsecond line".into());
        assert!(
            app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT))
                .is_none()
        );

        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = screen(&terminal);
        assert!(shown.contains("queued › follow up"), "{shown}");
        assert!(!shown.contains("second line"), "{shown}");
    }

    #[test]
    fn a_team_job_does_not_take_up_space_in_the_pending_strip() {
        let mut app = bare_app();
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let initial_height = app.view_height;

        app.agent(AgentEvent::Queue(vec![QueueItem {
            id: 1,
            command: "echo team job".into(),
            why: String::new(),
            owner: "lead".into(),
            state: QueueState::Pending,
        }]));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.view_height, initial_height);
        assert!(!screen(&terminal).contains("echo team job"));
    }

    #[test]
    fn the_pending_strip_shows_steering_before_queued_prompts_in_at_most_three_rows() {
        let mut app = bare_app();
        app.steering = ["first steer".into(), "second steer".into()].into();
        app.queue = ["first queued".into(), "second queued".into()].into();

        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = screen(&terminal);
        let pending: Vec<_> = shown
            .lines()
            .filter(|line| line.starts_with("steering › ") || line.starts_with("queued › "))
            .collect();
        assert_eq!(
            pending,
            [
                "steering › first steer",
                "steering › second steer",
                "queued › first queued",
            ]
        );
    }

    #[test]
    fn the_overview_page_lists_the_team_and_shares_the_bus_and_queue() {
        fn runtime() -> Render {
            Render {
                name: "runtime".into(),
                brief: "probe the build".into(),
                state: "running".into(),
                turns: 1,
                beats: vec![
                    Beat::Prompt("probe the build".into()),
                    Beat::Thinking("the reload path is here".into()),
                    Beat::Text("Looking at **the loader** now.".into()),
                    Beat::Call {
                        name: "bash".into(),
                        detail: "grep -n reload src".into(),
                        timeout: None,
                        started: None,
                    },
                    Beat::Result {
                        ok: true,
                        content: "src/lib.rs:17: fn reload".into(),
                        diff: None,
                        images: Vec::new(),
                        ended: None,
                    },
                ],
                ..Render::default()
            }
        }
        let mut app = bare_app();
        app.show_thinking = true;
        app.agent(AgentEvent::Text("the lead's own words".into()));
        app.agent(AgentEvent::Workers(vec![
            runtime(),
            Render {
                name: "tests".into(),
                state: "idle".into(),
                turns: 2,
                ..Render::default()
            },
        ]));
        app.agent(AgentEvent::Bus(vec![BusMessage {
            from: "lead".into(),
            to: "runtime".into(),
            text: "check the loader".into(),
        }]));
        app.agent(AgentEvent::Queue(vec![QueueItem {
            id: 1,
            command: "cargo test -p saddle-cap".into(),
            why: "not two at once".into(),
            owner: "lead".into(),
            state: QueueState::Pending,
        }]));
        let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(app.key(ctrl_b), Some(Action::Workers));
        assert_eq!(app.overview, Some(1), "opens on the running worker");
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        app.editor.set("zzz-prompt".into());
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let shown = screen(&terminal);
        assert!(shown.contains("agent sessions"), "{shown}");
        assert!(shown.contains("╭ sessions"), "{shown}");
        assert!(shown.contains("╭ runtime ● running"), "{shown}");
        assert!(shown.contains("tests"), "{shown}");
        assert!(shown.contains("bus (1)"), "{shown}");
        assert!(shown.contains("queue (1)"), "{shown}");
        assert!(shown.contains("the reload path is here"), "{shown}");
        assert!(shown.contains("Looking at the loader now."), "{shown}");
        assert!(!shown.contains("**"), "markdown markers: {shown}");
        assert!(shown.contains("grep -n reload src"), "{shown}");
        assert!(shown.contains("src/lib.rs:17"), "{shown}");
        assert!(!shown.contains("zzz-prompt"), "{shown}");
        assert_eq!(app.key(KeyEvent::from(KeyCode::Down)), None);
        assert_eq!(app.overview, Some(2), "the idle worker");
        app.key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.overview, Some(3), "the bus");
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let bus = screen(&terminal);
        assert!(bus.contains("lead → runtime"), "{bus}");
        assert!(bus.contains("check the loader"), "{bus}");
        app.key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.overview, Some(4), "the queue");
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let queue = screen(&terminal);
        assert!(queue.contains("#1"), "{queue}");
        assert!(queue.contains("pending"), "{queue}");
        assert!(queue.contains("cargo test -p saddle-cap"), "{queue}");
        assert_eq!(app.key(KeyEvent::from(KeyCode::Enter)), None);
        assert_eq!(app.overview, Some(4));
        assert_eq!(app.key(KeyEvent::from(KeyCode::Char('i'))), None);
        assert_eq!(app.key(KeyEvent::from(KeyCode::Char('x'))), None);
        assert_eq!(app.key(KeyEvent::from(KeyCode::Char('1'))), None);
        assert_eq!(app.overview, Some(1));
        assert_eq!(
            app.key(KeyEvent::from(KeyCode::Enter)),
            Some(Action::OpenWorker("runtime".into()))
        );
        app.worker = Some("runtime".into());
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let viewed = screen(&terminal);
        assert!(viewed.contains("agent transcript runtime"), "{viewed}");
        assert!(viewed.contains("esc/ctrl+b sessions"), "{viewed}");
        assert_eq!(
            app.key(KeyEvent::from(KeyCode::Esc)),
            Some(Action::WorkerBack)
        );
        assert_eq!(app.overview, Some(1));
        assert!(app.worker.is_none());
        assert_eq!(app.key(ctrl_b), None);
        assert!(app.overview.is_none());
        let mut empty = bare_app();
        assert_eq!(empty.key(ctrl_b), Some(Action::Workers));
        assert_eq!(empty.overview, Some(0));
        terminal.draw(|frame| draw(frame, &mut empty)).unwrap();
        let none = screen(&terminal);
        assert!(none.contains("agent sessions"), "{none}");
        assert!(none.contains("╭ lead"), "{none}");
        assert!(none.contains("bus (0)"), "{none}");
        assert!(none.contains("queue (0)"), "{none}");
        assert!(none.contains("esc back"), "{none}");
        empty.overview = None;
        empty.editor.set("/workers".into());
        assert_eq!(
            empty.key(KeyEvent::from(KeyCode::Enter)),
            Some(Action::Workers)
        );
        assert_eq!(empty.overview, Some(0));
        app.worker = Some("runtime".into());
        app.overview = None;
        app.editor.set("keep going".to_string());
        assert!(matches!(
            app.key(KeyEvent::from(KeyCode::Enter)),
            Some(Action::WorkerInput(_))
        ));
        assert_eq!(app.key(ctrl_b), Some(Action::WorkerBack));
        assert_eq!(app.overview, Some(1));
    }

    #[test]
    fn a_board_stays_selected_when_the_team_has_no_workers() {
        let mut app = bare_app();
        app.overview = Some(0);
        app.agent(AgentEvent::Workers(Vec::new()));
        app.key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.overview, Some(1));
        app.agent(AgentEvent::Workers(Vec::new()));
        assert_eq!(app.overview, Some(1), "the bus row keeps the selection");
        app.key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.overview, Some(2));
        app.agent(AgentEvent::Bus(Vec::new()));
        app.agent(AgentEvent::Queue(Vec::new()));
        assert_eq!(app.overview, Some(2), "the queue row keeps the selection");
    }

    #[test]
    fn the_page_scrolls_a_sessions_history_and_a_boards_full_text() {
        let mut app = bare_app();
        app.show_thinking = true;
        let mut many = Render {
            name: "runtime".into(),
            state: "idle".into(),
            ..Render::default()
        };
        many.beats = (0..60)
            .map(|line| Beat::Text(format!("turn line {line}\n")))
            .collect();
        app.agent(AgentEvent::Workers(vec![many]));
        app.agent(AgentEvent::Bus(vec![BusMessage {
            from: "lead".into(),
            to: "runtime".into(),
            text: (0..60)
                .map(|line| format!("bus line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        }]));
        app.agent(AgentEvent::Queue(vec![QueueItem {
            id: 7,
            command: "cargo test -p saddle-cap\ncargo test -p saddle-policy".into(),
            why: "one after the other".into(),
            owner: "lead".into(),
            state: QueueState::Pending,
        }]));
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        app.overview = Some(1);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let tail = screen(&terminal);
        assert!(tail.contains("turn line 59"), "{tail}");
        app.key(KeyEvent::from(KeyCode::PageUp));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(app.worker_scroll > 0);
        let older = screen(&terminal);
        assert!(!older.contains("turn line 59"), "{older}");
        assert!(older.contains("PgUp/PgDn history"), "{older}");
        app.overview = Some(2);
        app.board_scroll = 0;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let bus = screen(&terminal);
        assert!(bus.contains("bus line 59"), "{bus}");
        app.key(KeyEvent::from(KeyCode::Home));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let oldest = screen(&terminal);
        assert!(oldest.contains("bus line 0"), "{oldest}");
        app.overview = Some(3);
        app.board_scroll = 0;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let queue = screen(&terminal);
        assert!(queue.contains("cargo test -p saddle-cap"), "{queue}");
        assert!(queue.contains("cargo test -p saddle-policy"), "{queue}");
        assert!(queue.contains("why: one after the other"), "{queue}");
    }

    #[test]
    fn reasoning_renders_markdown_emphasis_and_paragraphs_inside_its_gutter() {
        let theme = Theme::default();
        let reasoning = "***Testing the library***\n\nChecking **results**.\n\n- a long list entry that wraps onto another line";
        let rows = thinking_rows(reasoning, true, &theme, 30);
        let lines: Vec<_> = rows.iter().flat_map(|row| text(&wrap(row, 30))).collect();
        let shown = lines.join("\n");
        assert!(
            shown.contains("│ Testing the library\n│ \n│ Checking results."),
            "{shown}"
        );
        assert!(!shown.contains("***") && !shown.contains("**"), "{shown}");
        assert!(rows[0].spans.iter().any(|span| {
            span.content.contains("Testing")
                && span
                    .style
                    .add_modifier
                    .contains(Modifier::BOLD | Modifier::ITALIC)
        }));
        assert!(
            lines
                .iter()
                .all(|line| line.starts_with("│ ") && line.width() <= 30)
        );
        let folded = thinking_rows(reasoning, false, &theme, 30);
        assert_eq!(folded.len(), 1);
        assert!(text(&wrap(&folded[0], 80))[0].contains("ctrl+t shows it"));
        let view = CompactionView {
            header: "earlier conversation".into(),
            reasoning: reasoning.into(),
            summary: String::new(),
            state: CompactState::Running,
            blocks: false,
        };
        let (rows, _) = compaction_block(&view, true, true, 0, &theme, 30);
        let shown = rows
            .iter()
            .flat_map(|row| text(&wrap(row, 30)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            shown.contains("│ Testing the library") && !shown.contains("***"),
            "{shown}"
        );
        let (rows, _) = compaction_block(&view, true, false, 0, &theme, 30);
        let folded = rows
            .iter()
            .flat_map(|row| text(&wrap(row, 30)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !folded.contains("│ Testing the library"),
            "a closed compaction showed its reasoning: {folded}"
        );
        assert!(folded.contains("∴ reasoned for 5 lines"), "{folded}");
    }

    #[test]
    fn reasoning_shows_dimmed_and_folds_away() {
        let mut app = bare_app();
        app.agent(AgentEvent::Reasoning(
            "\nFirst, read the file.\nThen fix it.".into(),
        ));
        app.agent(AgentEvent::Text("Fixed.".into()));
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(
            all.contains("│ First, read the file.\n│ Then fix it.\n\nFixed."),
            "{all}"
        );
        app.show_thinking = false;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(
            all.contains("∴ thought for 2 lines · ctrl+t shows it"),
            "{all}"
        );
        assert!(!all.contains("First, read"), "{all}");
    }

    #[test]
    fn the_selection_is_drawn_highlighted() {
        let mut app = bare_app();
        app.agent(AgentEvent::Text(
            "a selected reply\nsplit over two lines".into(),
        ));
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let area = app.seen.as_ref().expect("transcript geometry").area;
        let first = app
            .seen
            .as_ref()
            .unwrap()
            .lines
            .iter()
            .position(|l| l.starts_with("a selected"))
            .expect("the reply line");

        app.selection = Some(Selection {
            anchor: Cell { line: first, ch: 2 },
            focus: Cell {
                line: first,
                ch: 10,
            },
            dragging: false,
        });
        let top = app.seen.as_ref().unwrap().top;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let row = area.y + (first - top) as u16;
        assert_eq!(buf[(0, row)].bg, Color::Reset, "before the anchor");
        assert_eq!(buf[(2, row)].bg, Color::Rgb(42, 74, 112));
        assert_eq!(buf[(9, row)].bg, Color::Rgb(42, 74, 112));
        assert_eq!(buf[(10, row)].bg, Color::Reset, "past the focus");
    }

    #[test]
    fn shade_splits_spans_where_the_selection_starts_and_ends() {
        let mut line = Line::from(vec![
            Span::raw("abc"),
            Span::styled("def", Style::new().fg(Theme::default().error)),
        ]);
        shade(&mut line, 2, 5, &Theme::default());
        assert_eq!(plain(&line), "abcdef", "the text is unchanged");
        let highlighted: String = line
            .spans
            .iter()
            .filter(|s| s.style.bg == Some(Color::Rgb(42, 74, 112)))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(highlighted, "cde", "only the covered characters");
        let plain_part: String = line
            .spans
            .iter()
            .filter(|s| s.style.bg.is_none())
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(plain_part, "abf");
        assert_eq!(line.spans.last().unwrap().style.fg, Some(Color::Red));
        let mut whole = Line::from(vec![Span::raw("xy")]);
        shade(&mut whole, 0, usize::MAX, &Theme::default());
        assert_eq!(whole.spans.len(), 1);
        assert_eq!(whole.spans[0].style.bg, Some(Color::Rgb(42, 74, 112)));
    }

    #[test]
    fn the_permissions_editor_lists_what_the_project_grants() {
        let mut app = bare_app();
        app.permissions = Some(Permissions::new(
            vec![
                PermissionRow {
                    rule: "agent.fs-read[0]".into(),
                    kind: Kind::FsRead,
                    root: "workspace".into(),
                    exclude: ".env*".into(),
                    on: true,
                    editable: true,
                    locked: None,
                },
                PermissionRow {
                    rule: "agent.exec".into(),
                    kind: Kind::Exec,
                    root: String::new(),
                    exclude: String::new(),
                    on: true,
                    editable: false,
                    locked: Some("exec is granted in the policy file".into()),
                },
            ],
            PermissionSource {
                policy_path: "~/.config/saddle/policies/home%me%proj.toml".into(),
                global_path: "~/.config/saddle/policy.toml".into(),
                text: "version = 1\n".into(),
                base: String::new(),
            },
            saddle_cap::Roots::default(),
        ));
        let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        for want in [
            "Permissions for this project",
            "› agent.fs-read[0]",
            "read workspace  exclude [.env*]",
            "agent.exec      ·",
            "run commands",
            "home%me%proj.toml",
        ] {
            assert!(all.contains(want), "missing {want:?} in\n{all}");
        }
        if let Some(dialog) = &mut app.permissions {
            dialog.selected = 1;
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(all.contains("exec is granted in the policy file"), "{all}");
    }

    #[test]
    fn the_add_prompt_shows_the_entry_before_it_is_written() {
        let mut app = bare_app();
        app.permissions = Some(Permissions::new(
            Vec::new(),
            PermissionSource {
                policy_path: "~/.config/saddle/policies/home%me%proj.toml".into(),
                global_path: "~/.config/saddle/policy.toml".into(),
                text: "version = 1\n".into(),
                base: "[agent]\nnet = [{ host = \"*\" }]\n".into(),
            },
            saddle_cap::Roots::default(),
        ));
        if let Some(dialog) = &mut app.permissions {
            dialog.begin_add();
            for c in "net https://api.example.com/v2/catalogue".chars() {
                dialog.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        for want in [
            "add  › net https://api.example.com/v2/catalogue",
            r#"[[agent.net]]  host = "api.example.com""#,
            r#"scheme = "https""#,
            "net grant for https://api.example.com:443",
            "own list replaces config.toml's 1 `net` entry",
            "enter add · tab complete · esc cancel",
        ] {
            assert!(all.contains(want), "missing {want:?} in\n{all}");
        }
        if let Some(dialog) = &mut app.permissions {
            dialog.retry("net https://".into());
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(all.contains("needs a host"), "{all}");
    }

    #[test]
    fn a_theme_paints_the_screen_so_a_custom_one_actually_shows() {
        let mut app = bare_app();
        app.entries = vec![Entry::User("hello".into())];
        app.theme = Theme {
            accent: Color::Rgb(255, 0, 255),
            muted: Color::Rgb(0, 255, 0),
            ..Theme::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let painted = |colour: Color| {
            (0..buffer.area.height)
                .any(|y| (0..buffer.area.width).any(|x| buffer[(x, y)].fg == colour))
        };
        assert!(
            painted(Color::Rgb(255, 0, 255)),
            "the accent is used somewhere"
        );
        assert!(painted(Color::Rgb(0, 255, 0)), "and the muted colour");

        let mut app = bare_app();
        app.entries = vec![Entry::User("hello".into())];
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let cyan = (0..buffer.area.height)
            .any(|y| (0..buffer.area.width).any(|x| buffer[(x, y)].fg == Color::Cyan));
        assert!(cyan, "the default theme is unchanged");
    }

    #[test]
    fn the_built_in_themes_build_and_the_light_one_differs() {
        for name in theme::builtin_names() {
            let theme =
                theme::build(name, &ThemeTables::new()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(theme.name, name);
        }
        let light = theme::build("light", &ThemeTables::new()).unwrap();
        let default = Theme::default();
        assert_ne!(light.accent, default.accent, "light is a different theme");
        assert_ne!(
            light.tool_pending_bg, default.tool_pending_bg,
            "and not just the accent"
        );
    }

    #[test]
    fn the_slash_menu_sits_above_the_editor() {
        let mut app = bare_app();
        app.editor.set("/lo".into());
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let rows: Vec<String> = screen(&terminal).lines().map(str::to_owned).collect();
        assert!(rows[15].starts_with("╰ ↑↓ select"), "{}", rows[15]);
        assert!(
            rows[11].contains("› /login") && rows[11].contains("choose a provider"),
            "{}",
            rows[11]
        );
        assert!(rows[12].contains("  /logout [provider]"), "{}", rows[12]);
        assert!(rows[13].contains("  /clone"), "{}", rows[13]);
        assert!(rows[14].contains("  /reload"), "{}", rows[14]);
    }

    #[test]
    fn the_tree_draws_every_message_with_here_marked_and_other_branches_dimmed() {
        let point = |node, kind, preview: &str, here, active| Point {
            node,
            parent: None,
            kind,
            preview: preview.into(),
            text: String::new(),
            here,
            active,
        };
        let mut app = bare_app();
        app.tree = Some(Tree::new(vec![
            point(1, PointKind::User, "fix the build", false, true),
            point(2, PointKind::Assistant, "looking", false, true),
            point(3, PointKind::Tool, "tool results", false, true),
            point(4, PointKind::User, "a branch left behind", false, false),
            point(5, PointKind::Summary, "we compacted here", true, true),
        ]));
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(all.contains("conversation tree"), "{all}");
        assert!(all.contains("❯ fix the build"), "{all}");
        assert!(all.contains("◆ looking"), "{all}");
        assert!(all.contains("⚙ tool results"), "{all}");
        assert!(all.contains("⋯ we compacted here   ← here"), "{all}");
        assert!(
            all.contains("❯ a branch left behind   (other branch)"),
            "{all}"
        );
        assert!(all.contains("enter continue here"), "{all}");
        assert_eq!(
            app.dialog_seen.as_ref().map(|s| s.lines.len()),
            Some(20),
            "the tree drew {} rows of 20",
            app.dialog_seen.as_ref().map_or(0, |s| s.lines.len())
        );
        assert!(all.contains("5 messages"), "{all}");
    }

    #[test]
    fn the_tree_fills_the_screen_and_scrolls_inside_it() {
        let mut app = bare_app();
        let points = (1..=40)
            .map(|n| Point {
                node: n,
                parent: (n > 1).then(|| n - 1),
                kind: PointKind::Assistant,
                preview: format!("message {n}"),
                text: String::new(),
                here: n == 40,
                active: true,
            })
            .collect();
        let mut tree = Tree::new(points);
        tree.selected = 39;
        app.tree = Some(tree);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app
            .dialog_seen
            .as_ref()
            .expect("the tree is its own surface");
        assert_eq!(seen.lines.len(), 20, "every row of the screen");
        assert_eq!((seen.area.height, seen.top), (20, 0));
        assert_eq!(app.tree.as_ref().unwrap().rows, 15);
        assert!(
            seen.lines[0].contains("conversation tree"),
            "{:?}",
            seen.lines
        );
        assert!(
            seen.lines[16].contains("message 40"),
            "the keyboard's row is not the last row of the list: {:?}",
            seen.lines
        );
        assert!(seen.lines[16].starts_with('›'), "{:?}", &seen.lines[16]);
        assert!(seen.lines[17].contains("40 messages"), "{:?}", seen.lines);
        assert!(seen.lines[19].contains("esc closes"), "{:?}", seen.lines);
        assert!(
            !seen.lines[1].contains("saddle ·"),
            "the header shows through: {:?}",
            seen.lines
        );
    }

    #[test]
    fn settings_and_resume_dialogs_draw() {
        let mut app = bare_app();
        app.settings = Some(SettingsDialog::new(Values {
            provider: "synthetic".into(),
            model: "hf:zai-org/GLM-5.3".into(),
            effort: Some("high".into()),
            max_tokens: None,
            context_window: None,
            window: 262_144,
            status: status::DEFAULT_STATUS.into(),
            max_steps: None,
            auto_compact: true,
            idle_compact: true,
            background_compact: true,
            show_reasoning: true,
            expand_tools: false,
            config_path: "~/.config/saddle/config.toml".into(),
            policy_path: "~/.config/saddle/policy.toml".into(),
        }));
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        for want in [
            "Settings",
            "› Provider",
            "  Reasoning effort",
            "  Max output tokens",
            "  Show reasoning",
            "  Permissions for this project",
            "enter opens /login",
        ] {
            assert!(all.contains(want), "missing {want:?} in\n{all}");
        }

        app.settings = None;
        let now = SystemTime::now();
        app.resume = Some(SessionPicker::new(vec![Summary {
            id: "a".into(),
            title: "fix the flaky test in the sandbox crate".into(),
            name: None,
            prompts: 3,
            messages: 9,
            model: "mock-model".into(),
            forked_from: None,
            worker: false,
            updated: now - Duration::from_secs(600),
        }]));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(all.contains("Transcripts"), "{all}");
        assert!(
            all.contains("› fix the flaky test in the sandbox crate"),
            "{all}"
        );
        assert!(all.contains("10m ago · 3 prompts"), "{all}");
    }

    #[test]
    fn a_tools_question_is_the_end_of_the_transcript_with_subtext_and_a_recommendation() {
        let mut app = bare_app();
        let (asked, _answers) = Asked::pair(AskedQuestion {
            question: "Which approach should the loader take?".into(),
            choices: vec![
                AskChoice {
                    label: "rewrite it".into(),
                    description: "cleaner boundary".into(),
                    preview: "+ let host = prepare(component)?;\n- let host = legacy(component)?;"
                        .into(),
                    recommended: true,
                },
                AskChoice {
                    label: "patch it".into(),
                    description: String::new(),
                    preview: String::new(),
                    recommended: false,
                },
            ],
            allow_other: true,
            allow_note: true,
        });
        app.ask = Some(AskDialog::new(asked));
        for line in 0..30 {
            app.note(NoteKind::Info, &format!("line {line} of what was said"));
        }
        app.note(
            NoteKind::Info,
            "a line of the conversation that must stay visible",
        );
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(
            all.contains("a line of the conversation that must stay visible"),
            "the transcript was covered:\n{all}"
        );
        assert!(
            all.contains("↑↓ choose · 1-9 jump · enter answer · n note · esc dismiss"),
            "the keys are on the frame's own line:\n{all}"
        );
        for want in [
            "Question",
            "Which approach should the loader take?",
            "› 1. rewrite it",
            "(recommended)",
            "cleaner boundary",
            "2. patch it",
            "3. Type something…",
            "an answer of your own",
            "preview",
            "+ let host = prepare(component)?;",
            "↑↓ choose · 1-9 jump · enter answer · n note · esc dismiss",
        ] {
            assert!(all.contains(want), "missing {want:?} in\n{all}");
        }

        let row_of = |needle: &str| {
            let buf = terminal.backend().buffer();
            (0..buf.area.height).find(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, *y)].symbol())
                    .collect::<String>()
                    .contains(needle)
            })
        };
        let subtext = row_of("cleaner boundary").expect("the subtext row");
        let below = row_of("Which approach").expect("the question row");
        let said = row_of("a line of the conversation").expect("the transcript line");
        assert!(
            below > said && subtext > below,
            "the question is below the conversation, and its subtext below its label"
        );
        let buf = terminal.backend().buffer();
        let col = (0..buf.area.width)
            .find(|x| buf[(*x, subtext)].symbol() == "c")
            .unwrap();
        assert_eq!(
            buf[(col, subtext)].style().fg,
            Some(app.theme.muted),
            "the subtext is drawn in the quiet colour"
        );

        if let Some(dialog) = &mut app.ask {
            dialog.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
            assert!(matches!(dialog.stage, AskStage::Noting { .. }));
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(all.contains("note ›"), "{all}");
        assert!(
            all.contains("note on \"rewrite it\" · enter send"),
            "the frame's line names the choice the note belongs to and what enter does: {all}"
        );
        assert!(
            all.contains("a line of the conversation that must stay visible"),
            "the note line did not cover the transcript either:\n{all}"
        );

        for _ in 0..4 {
            app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(app.scroll > 0, "the transcript scrolled under the question");
        assert!(
            !all.contains("Which approach should the loader take?"),
            "the question scrolled out of view rather than staying pinned:\n{all}"
        );
        assert!(
            all.contains("end to see it"),
            "and the frame says where it is:\n{all}"
        );
        app.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains("Which approach should the loader take?"));
    }

    #[test]
    fn moving_through_a_questions_choices_keeps_its_question_and_choices_on_the_screen() {
        let mut app = bare_app();
        let (asked, _answers) = Asked::pair(AskedQuestion {
            question: "Where should the words you type go?".into(),
            choices: (1..=3)
                .map(|n| AskChoice {
                    label: format!("choice {n}"),
                    description: "a line about it".into(),
                    preview: (0..14)
                        .map(|line| format!("preview line {line} of choice {n}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    recommended: n == 1,
                })
                .collect(),
            allow_other: true,
            allow_note: true,
        });
        app.ask = Some(AskDialog::new(asked));
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        for turn in 0..8 {
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            let all = screen(&terminal);
            assert!(
                all.contains("Where should the words you type go?"),
                "turn {turn} lost the question itself:\n{all}"
            );
            assert!(
                all.contains("1. choice 1") && all.contains("3. choice 3"),
                "turn {turn} lost the choices:\n{all}"
            );
            assert_eq!(app.scroll, 0, "turn {turn} scrolled the transcript");
            if turn == 0 {
                assert!(
                    all.contains("more line"),
                    "the preview was cut short:\n{all}"
                );
            }
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }

        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(
            all.contains("note ›"),
            "the note line is on the screen:\n{all}"
        );
        assert!(
            all.contains("note on \"choice"),
            "and the frame says which choice it is for:\n{all}"
        );
        assert!(all.contains("empty note is none"), "{all}");
        assert!(
            all.contains("Where should the words you type go?"),
            "the question is still readable while its note is written:\n{all}"
        );
    }

    #[test]
    fn a_questions_block_keeps_one_height_and_puts_the_cursor_where_the_note_is() {
        let theme = Theme::default();
        let (asked, _answers) = Asked::pair(AskedQuestion {
            question: "which one?".into(),
            choices: vec![
                AskChoice {
                    label: "short".into(),
                    description: "a line".into(),
                    preview: "one line".into(),
                    recommended: false,
                },
                AskChoice {
                    label: "long".into(),
                    description: String::new(),
                    preview: (0..12)
                        .map(|n| format!("line {n}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    recommended: true,
                },
                AskChoice {
                    label: "none".into(),
                    description: String::new(),
                    preview: String::new(),
                    recommended: false,
                },
            ],
            allow_other: true,
            allow_note: true,
        });
        let mut dialog = AskDialog::new(asked);
        let mut heights = Vec::new();
        for row in 0..dialog.rows() {
            dialog.selected = row;
            heights.push(ask_rows(&dialog, 80, Some(24), &theme).0.len());
        }
        assert!(
            heights.windows(2).all(|pair| pair[0] == pair[1]),
            "the block changed height while the choices were walked: {heights:?}"
        );
        dialog.stage = AskStage::Noting {
            choice: 0,
            text: "half".into(),
        };
        let (lines, cursor) = ask_rows(&dialog, 80, Some(24), &theme);
        let (row, col) = cursor.expect("a note has a cursor");
        let text = plain(&lines[row]);
        let written = "  note › half";
        assert!(
            text.starts_with(written),
            "the cursor is on the note line: {text:?}"
        );
        assert_eq!(
            col,
            written.width(),
            "the cursor follows the words, never past the edge"
        );
        assert!(col < 80);
    }

    #[test]
    fn a_question_waits_on_the_lead_while_the_team_page_owns_the_keys() {
        let mut app = bare_app();
        let (dialog, answers) = pending_question("which way for the lead?");
        app.ask = Some(dialog);
        app.agent(AgentEvent::Workers(vec![Render {
            name: "runtime".into(),
            state: "running".into(),
            beats: vec![Beat::Text("the worker's own words".into())],
            ..Render::default()
        }]));
        app.agent(AgentEvent::Bus(vec![BusMessage {
            from: "lead".into(),
            to: "runtime".into(),
            text: "the bus words".into(),
        }]));
        app.agent(AgentEvent::Queue(vec![QueueItem {
            id: 4,
            command: "the queue words".into(),
            why: String::new(),
            owner: "lead".into(),
            state: QueueState::Pending,
        }]));
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains("which way for the lead?"));

        let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(app.key(ctrl_b), Some(Action::Workers));
        assert_eq!(app.overview, Some(1), "the running worker opens");
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let worker = screen(&terminal);
        assert!(worker.contains("the worker's own words"), "{worker}");
        assert!(!worker.contains("which way for the lead?"), "{worker}");
        assert_eq!(app.ask.as_ref().unwrap().selected, 0);
        assert_eq!(app.key(KeyEvent::from(KeyCode::Char('1'))), None);
        assert_eq!(app.overview, Some(1), "the digit picked the page's row");
        assert_eq!(
            app.ask.as_ref().unwrap().selected,
            0,
            "the digit did not move the question's highlight"
        );
        assert_eq!(app.key(KeyEvent::from(KeyCode::Char('n'))), None);
        assert!(matches!(
            app.ask.as_ref().unwrap().stage,
            AskStage::Choosing
        ));
        assert!(answers.try_recv().is_err());

        assert_eq!(app.key(KeyEvent::from(KeyCode::Down)), None);
        assert_eq!(app.overview, Some(2));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let bus = screen(&terminal);
        assert!(bus.contains("the bus words"), "{bus}");
        assert!(!bus.contains("which way for the lead?"), "{bus}");
        assert_eq!(app.key(KeyEvent::from(KeyCode::Enter)), None);
        assert!(answers.try_recv().is_err());

        assert_eq!(app.key(KeyEvent::from(KeyCode::Down)), None);
        assert_eq!(app.overview, Some(3));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let queue = screen(&terminal);
        assert!(queue.contains("the queue words"), "{queue}");
        assert!(!queue.contains("which way for the lead?"), "{queue}");
        assert_eq!(app.key(KeyEvent::from(KeyCode::Enter)), None);
        assert!(answers.try_recv().is_err());

        assert_eq!(app.key(KeyEvent::from(KeyCode::Esc)), None);
        assert!(app.overview.is_none());
        assert!(
            app.ask.is_some(),
            "escape closed the page, not the question"
        );
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains("which way for the lead?"));
    }

    #[test]
    fn a_full_worker_transcript_does_not_show_or_answer_the_leads_question() {
        let mut app = bare_app();
        let (dialog, answers) = pending_question("which way for the lead?");
        app.ask = Some(dialog);
        app.agent(AgentEvent::Workers(vec![Render {
            name: "runtime".into(),
            state: "running".into(),
            beats: vec![Beat::Text("the worker's own words".into())],
            ..Render::default()
        }]));
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains("which way for the lead?"));

        app.worker = Some("runtime".into());
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = screen(&terminal);
        assert!(shown.contains("agent transcript runtime"), "{shown}");
        assert!(shown.contains("the worker's own words"), "{shown}");
        assert!(!shown.contains("which way for the lead?"), "{shown}");

        app.editor.set("steer the worker".into());
        app.paste(" now");
        assert_eq!(app.editor.text(), "steer the worker now");
        assert!(
            matches!(
                app.key(KeyEvent::from(KeyCode::Enter)),
                Some(Action::WorkerInput(_))
            ),
            "enter still steers the worker"
        );
        assert!(answers.try_recv().is_err());
        assert_eq!(
            app.key(KeyEvent::from(KeyCode::Esc)),
            Some(Action::WorkerBack)
        );
        assert!(app.ask.is_some());
    }

    #[test]
    fn a_modal_keeps_its_own_keys_while_a_question_waits() {
        let mut app = bare_app();
        let (dialog, answers) = pending_question("which way for the lead?");
        app.ask = Some(dialog);
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains("which way for the lead?"));

        app.settings = Some(SettingsDialog::new(Values {
            provider: "mock".into(),
            model: "mock-model".into(),
            effort: None,
            max_tokens: None,
            context_window: None,
            window: 128_000,
            status: status::DEFAULT_STATUS.into(),
            max_steps: None,
            auto_compact: true,
            idle_compact: true,
            background_compact: true,
            show_reasoning: true,
            expand_tools: false,
            config_path: "~/.config/saddle/config.toml".into(),
            policy_path: "~/.config/saddle/policy.toml".into(),
        }));
        let before = app.settings.as_ref().unwrap().selected;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let shown = screen(&terminal);
        assert!(shown.contains("Settings"), "{shown}");
        assert!(!shown.contains("which way for the lead?"), "{shown}");
        assert_eq!(app.key(KeyEvent::from(KeyCode::Down)), None);
        assert_eq!(app.settings.as_ref().unwrap().selected, before + 1);
        assert_eq!(app.ask.as_ref().unwrap().selected, 0);
        assert!(answers.try_recv().is_err());

        assert_eq!(app.key(KeyEvent::from(KeyCode::Esc)), None);
        assert!(app.settings.is_none());
        assert!(
            app.ask.is_some(),
            "escape closed the dialog, not the question"
        );
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains("which way for the lead?"));
        assert_eq!(app.key(KeyEvent::from(KeyCode::Enter)), None);
        let Ok(QuestionOutcome::Answered(reply)) = answers.try_recv() else {
            panic!("the question was answered once it returned");
        };
        assert!(matches!(reply.selection, QuestionSelection::Chosen(0)));
    }

    #[test]
    fn a_question_answers_only_after_it_is_drawn_and_in_view() {
        let mut app = bare_app();
        let (dialog, answers) = pending_question("which way for the lead?");
        app.ask = Some(dialog);
        for line in 0..40 {
            app.note(NoteKind::Info, &format!("line {line}"));
        }
        assert_eq!(app.ask_surface(), Some(AskSurface::Unseen));
        assert_eq!(app.key(KeyEvent::from(KeyCode::Enter)), None);
        assert!(answers.try_recv().is_err());
        assert!(app.editor.text().is_empty());

        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.ask_surface(), Some(AskSurface::AtEnd));
        assert!(screen(&terminal).contains("which way for the lead?"));

        assert_eq!(app.key(KeyEvent::from(KeyCode::Char('2'))), None);
        assert_eq!(app.ask.as_ref().unwrap().selected, 1);
        assert!(answers.try_recv().is_err(), "a digit is only a highlight");

        for _ in 0..3 {
            assert_eq!(app.key(KeyEvent::from(KeyCode::PageUp)), None);
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(app.scroll > 0);
        assert_eq!(app.ask_surface(), Some(AskSurface::Below));
        let below = screen(&terminal);
        assert!(!below.contains("which way for the lead?"), "{below}");
        assert!(below.contains("end to see it"), "{below}");
        assert_eq!(app.key(KeyEvent::from(KeyCode::Enter)), None);
        assert!(
            answers.try_recv().is_err(),
            "enter cannot answer off screen"
        );
        assert_eq!(app.key(KeyEvent::from(KeyCode::Char('n'))), None);
        assert!(matches!(
            app.ask.as_ref().unwrap().stage,
            AskStage::Choosing
        ));

        assert_eq!(app.key(KeyEvent::from(KeyCode::End)), None);
        assert_eq!(app.scroll, 0);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(screen(&terminal).contains("which way for the lead?"));
        assert_eq!(app.key(KeyEvent::from(KeyCode::Enter)), None);
        let Ok(QuestionOutcome::Answered(reply)) = answers.try_recv() else {
            panic!("end brought the question back and enter answered it");
        };
        assert!(matches!(reply.selection, QuestionSelection::Chosen(1)));
    }

    #[test]
    fn a_scrolled_question_still_dismisses_and_cancels_on_purpose() {
        let mut app = bare_app();
        let (dialog, answers) = pending_question("which way for the lead?");
        app.ask = Some(dialog);
        for line in 0..40 {
            app.note(NoteKind::Info, &format!("line {line}"));
        }
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        app.key(KeyEvent::from(KeyCode::PageUp));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.ask_surface(), Some(AskSurface::Below));
        assert_eq!(app.key(KeyEvent::from(KeyCode::Esc)), None);
        assert!(app.ask.is_none());
        let Ok(QuestionOutcome::Dismissed) = answers.try_recv() else {
            panic!("escape dismissed the question it could not see");
        };

        let (dialog, answers) = pending_question("which way now?");
        app.ask = Some(dialog);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        app.key(KeyEvent::from(KeyCode::PageUp));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.ask_surface(), Some(AskSurface::Below));
        assert_eq!(
            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::Cancel)
        );
        assert!(app.ask.is_none());
        assert!(answers.try_recv().is_err());
    }

    #[test]
    fn the_scroll_badge_offers_a_jump_and_records_where_it_is() {
        let mut app = bare_app();
        for i in 0..40 {
            app.note(NoteKind::Info, &format!("line {i}"));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(app.jump_badge, None, "at the bottom there is no badge");
        app.scroll = 10;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let all = screen(&terminal);
        assert!(
            all.contains("↓ 10 more lines · end or click jumps to the end"),
            "{all}"
        );
        let badge = app.jump_badge.expect("badge drawn");
        assert_eq!(
            badge.y, 14,
            "on the last transcript row, above the activity line"
        );
        assert_eq!(badge.right(), 80);
    }

    #[test]
    fn draws_a_session() {
        let mut app = App::new(Header {
            provider: "mock".into(),
            model: "mock-model".into(),
            workspace: "/ws".into(),
            audit: "/state/audit/s.jsonl".into(),
            notes: Vec::new(),
            show_reasoning: true,
            expand_tools: false,
            max_steps: None,
            context_window: 128_000,
            priced: false,
            mouse: false,
            status: Template::default(),
            images: None,
            theme: None,
            notify: Notify::Off,
            math_scale: 1.0,
            keys: Keys::default(),
        });
        app.entries.push(Entry::User("fix the build".into()));
        app.cache.push(None);
        app.busy = Some(Activity::Waiting);
        app.agent(AgentEvent::Text("Looking at **it**.".into()));
        app.agent(AgentEvent::Call {
            id: "test-call".into(),
            name: "bash".into(),
            detail: "cargo build".into(),
            timeout: None,
        });
        app.agent(AgentEvent::Result {
            images: Vec::new(),
            ok: false,
            content: "denied: agent has no exec grant".into(),
            diff: None,
        });
        app.agent(AgentEvent::Reply {
            usage: Usage {
                input: 1200,
                output: 80,
                cache_read: 0,
                cache_write: 0,
            },
            cost: 0.0,
        });
        app.agent(AgentEvent::TurnEnd(End::Answered));
        app.editor.set("next".into());

        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let screen: Vec<String> = {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_owned())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect()
        };
        let all = screen.join("\n");
        for want in [
            "saddle · mock · mock-model",
            "› fix the build",
            "Looking at it.",
            " $ cargo build",
            " denied: agent has no exec grant",
            "│next",
            "↑1.2k ↓80 cache 0 · ctx 1.3k/128.0k · mock mock-model",
        ] {
            assert!(all.contains(want), "missing {want:?} in\n{all}");
        }
        assert!(screen[19].starts_with("/ws"), "{}", screen[19]);
        let row = screen
            .iter()
            .position(|l| l.contains("denied: agent"))
            .unwrap() as u16;
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(0, row)].bg, Theme::default().tool_error_bg);
        assert_eq!(buf[(59, row)].bg, Theme::default().tool_error_bg);
        let column = screen[row as usize].find("denied:").unwrap() as u16;
        assert_eq!(buf[(column, row)].fg, Theme::default().error);
        assert_ne!(buf[(column, row)].fg, buf[(column, row)].bg);
        assert_eq!(terminal.backend().cursor_position(), Position::new(5, 17));
    }
    #[test]
    fn background_blocks_use_pending_until_host_completion_and_distinguish_failure() {
        let theme = Theme::default();
        for (state, expected) in [
            (TaskState::Running, theme.tool_pending_bg),
            (TaskState::Succeeded, theme.tool_success_bg),
            (TaskState::Failed, theme.tool_error_bg),
            (TaskState::Cancelled, theme.tool_error_bg),
            (TaskState::TimedOut, theme.tool_error_bg),
        ] {
            let (mut rows, mut bg) = tool_block(
                "bash",
                "sleep 9",
                Some(&(true, "launch succeeded".into())),
                None,
                &view(false),
                Timing {
                    elapsed: None,
                    limit: None,
                },
                &theme,
            );
            let now = Instant::now();
            background_block(
                &mut rows,
                &mut bg,
                &[TaskView {
                    id: "task-host".into(),
                    call: Some("call".into()),
                    state,
                    started: now - Duration::from_secs(5),
                    stopped: Some(now - Duration::from_secs(3)),
                }],
                0,
                now,
                &theme,
            );
            assert_eq!(bg, expected);
            let line = text(&wrap(&rows[0], 200)).join(" ");
            assert!(line.contains(state.label()), "{line}");
            assert!(line.contains("2.0s"), "{line}");
        }
    }

    #[test]
    fn a_formula_with_a_transpose_in_it_is_drawn_rather_than_shown_as_its_source() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::Assistant(
            "a push moves it by \\(\\delta\\). The very same fixed rule\nbecomes\n$$\nr^\\top \\delta > b-r^\\top h_q.\n$$\n\nand the rule could be $r^\\top h>b(c)$ itself".into(),
        ));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert_eq!(at.len(), 3, "one in a line, one block, one more in a line");
        assert!(
            lines.iter().all(|l| !plain(l).contains("\\top")),
            "the source is not what is shown: {:?}",
            lines.iter().map(plain).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_rate_bound_with_a_slanted_inequality_is_drawn_rather_than_shown_as_its_source() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Kitty;
        app.entries.push(Entry::Assistant(
            "the gap is $k \\epsilon^2 \\gtrsim \\log n$ here".into(),
        ));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert_eq!(at.len(), 1, "the formula is a picture in the line");
        assert!(
            lines.iter().all(|l| !plain(l).contains("gtrsim")),
            "the source is not what is shown: {:?}",
            lines.iter().map(plain).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_display_formula_left_to_its_source_keeps_the_lines_it_was_written_on() {
        let mut app = bare_app();
        app.protocol = image::Protocol::Text;
        app.entries.push(Entry::Assistant(
            "becomes\n$$\nr^\\foo > b\n\\qquad \\bar{y} < c\n$$".into(),
        ));
        app.cache.push(None);
        let (lines, at) = transcript_with_images(&mut app, 80, false);
        assert!(at.is_empty(), "a terminal with no pictures places none");
        let shown: Vec<String> = lines
            .iter()
            .map(|l| plain(l).trim_end().to_owned())
            .collect();
        assert!(
            shown.ends_with(&[
                "$$".to_owned(),
                "r^\\foo > b".to_owned(),
                "\\qquad \\bar{y} < c".to_owned(),
                "$$".to_owned(),
            ]),
            "{shown:?}"
        );
    }

    #[test]
    fn clicking_a_markdown_or_bare_link_in_the_transcript_opens_it() {
        let mut app = bare_app();
        app.entries.push(Entry::Assistant(
            "Read [Technical Design](https://example.com/design) or visit https://example.com/a_b_(1). Also [local](docs/plan.md)."
                .into(),
        ));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let seen = app.seen.as_ref().expect("transcript seen");
        let row_offset = seen
            .lines
            .iter()
            .skip(seen.top)
            .position(|line| line.contains("Technical Design"))
            .expect("rendered link row") as u16;
        let y = seen.area.y + row_offset;
        let line = &seen.lines[seen.top + usize::from(row_offset)];
        let label_x = seen.area.x + line.find("Technical Design").unwrap() as u16;
        let angle_url_x = seen.area.x + line.find("https://example.com/design").unwrap() as u16;
        let bare_x = seen.area.x + line.find("https://example.com/a_b_(1)").unwrap() as u16;
        let local_x = seen.area.x + line.find("local").unwrap() as u16;

        let click = |column, row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let up = |column, row| MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        assert_eq!(app.mouse(click(label_x + 4, y)), None);
        assert_eq!(
            app.mouse(up(label_x + 4, y)),
            Some(Action::OpenUrl("https://example.com/design".into()))
        );

        assert_eq!(app.mouse(click(angle_url_x + 5, y)), None);
        assert_eq!(
            app.mouse(up(angle_url_x + 5, y)),
            Some(Action::OpenUrl("https://example.com/design".into()))
        );

        assert_eq!(app.mouse(click(bare_x + 10, y)), None);
        assert_eq!(
            app.mouse(up(bare_x + 10, y)),
            Some(Action::OpenUrl("https://example.com/a_b_(1)".into()))
        );

        let bare_cell = &terminal.backend().buffer()[(bare_x, y)];
        assert!(bare_cell.modifier.contains(Modifier::UNDERLINED));
        assert_eq!(bare_cell.fg, app.theme.md_link);

        assert_eq!(app.mouse(click(local_x + 1, y)), None);
        assert_eq!(app.mouse(up(local_x + 1, y)), None);

        app.mouse(click(label_x, y));
        app.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: label_x + 9,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.mouse(up(label_x + 9, y)),
            Some(Action::Copy("Technical".into(), "the selection"))
        );
    }

    #[test]
    fn clicking_any_wrapped_line_of_a_long_url_opens_the_full_address() {
        let url = "https://example.com/very/long/path/segment/one/two/three/four/five/six";
        let mut app = bare_app();
        app.entries.push(Entry::Assistant(format!("See {url}")));
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let (area, top, hits) = {
            let seen = app.seen.as_ref().expect("transcript seen");
            let hits: Vec<_> = seen
                .links
                .iter()
                .filter(|link| link.url.as_ref() == url)
                .cloned()
                .collect();
            (seen.area, seen.top, hits)
        };
        assert!(
            hits.len() >= 2,
            "long url must span multiple wrapped lines: {hits:?}"
        );
        for hit in hits {
            let x = area.x + hit.start;
            let y = area.y + (hit.line - top) as u16;
            app.mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            });
            assert_eq!(
                app.mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: x,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                }),
                Some(Action::OpenUrl(url.into()))
            );
        }
    }

    #[test]
    fn clicking_a_url_inside_a_shaded_tool_block_or_markdown_table_opens_it() {
        let mut app = bare_app();
        app.entries.push(Entry::Tool {
            id: "1".into(),
            name: "bash".into(),
            detail: "echo".into(),
            result: Some((true, "link: https://example.com/tool-output".into())),
            diff: None,
            timeout: None,
            spent: None,
            tasks: Vec::new(),
            live_output: String::new(),
        });
        app.entries.push(Entry::Assistant(
            "| Item | Ref |\n| --- | --- |\n| Spec | [Doc](https://example.com/spec) |\n".into(),
        ));
        app.cache.push(None);
        app.cache.push(None);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let (area, top, tool_hit, table_hit) = {
            let seen = app.seen.as_ref().expect("transcript seen");
            let tool_hit = seen
                .links
                .iter()
                .find(|link| link.url.as_ref() == "https://example.com/tool-output")
                .cloned()
                .expect("tool output url link");
            let table_hit = seen
                .links
                .iter()
                .find(|link| link.url.as_ref() == "https://example.com/spec")
                .cloned()
                .expect("table markdown link");
            (seen.area, seen.top, tool_hit, table_hit)
        };
        let tool_y = area.y + (tool_hit.line - top) as u16;
        let tool_x = area.x + tool_hit.start;
        assert_eq!(terminal.backend().buffer()[(tool_x, tool_y)].symbol(), "h");
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: tool_x,
            row: tool_y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: tool_x,
                row: tool_y,
                modifiers: KeyModifiers::NONE,
            }),
            Some(Action::OpenUrl("https://example.com/tool-output".into()))
        );

        let table_y = area.y + (table_hit.line - top) as u16;
        let table_x = area.x + table_hit.start;
        assert_eq!(
            terminal.backend().buffer()[(table_x, table_y)].symbol(),
            "D"
        );
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: table_x,
            row: table_y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: table_x,
                row: table_y,
                modifiers: KeyModifiers::NONE,
            }),
            Some(Action::OpenUrl("https://example.com/spec".into()))
        );
    }
}
