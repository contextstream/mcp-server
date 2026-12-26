//! The text of a `context` answer: what stays in it when it does not fit.
//!
//! `context` answers in its text alone. A client that is sent a text and a
//! structured part may show its model only the structured one, and inside one
//! token budget the two copies of the same context crowded each other out:
//! what was left of the structured part was often its budget report. So the
//! text holds everything the agent should know, and this module makes it fit.
//!
//! The text is read as blocks ([`text_blocks`]): a line that begins with a
//! tag, such as `[GROUNDING] …`, together with the lines under it; the context
//! pack from `[CTX]` to `[/CTX]`; a `<system-reminder>`; the coordination
//! notices. A tag further on in a line, or on an indented line, is part of the
//! block it stands in. Every block has a tier ([`tier_of`]):
//!
//! - Tiers 0, 1 and 2 are left out in that order, the largest block of a tier
//!   first, and one of them is cut short instead when that is enough.
//! - Tier 3 is what the agent has to know: lessons, preferences, the prior
//!   work found for the message, notices. It is only shortened, all of it by
//!   one measure, and one entry of each kind always stays.
//! - Coordination notices are shortened before anything is left out for their
//!   sake ([`fit_notices`]). Messages between sessions can be thousands of
//!   characters long, and the whole notice is one call away.
//! - The context pack keeps its beginning, however tight the budget.
//!
//! [`fit_answer`] says in one line what was left out or cut, and ends the text
//! with the scope line. Sizes are bytes of the JSON the text is sent in
//! ([`wire_len`]), as the budget counts them.

use serde_json::Value;

use super::display_title::one_line;
use super::excerpt::{excerpt, group_digits, OneLine};
use crate::notices;

const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";
const PACK_OPEN: &str = "[CTX]";
const PACK_CLOSE: &str = "[/CTX]";
const NOTICE_TAG: &str = "[COORDINATION]";

/// The mark at the end of a text that was cut short.
const CUT_MARK: &str = "…[truncated]";

/// The least a block of the lower tiers keeps when it is cut short: less of it
/// reads as noise, so the block is left out instead.
const MIN_PART_BYTES: usize = 800;

/// Below this measure an entry of tier 3 says too little: entries are left out
/// then, of the kind that has the most.
const MIN_ENTRY_BYTES: usize = 240;

/// How many times the common measure a block of several entries may take.
const SEVERAL_ENTRIES: usize = 3;

/// The context pack keeps a fifth of the room, unless the room is smaller than
/// this.
const PACK_SHARE: usize = 5;
const PACK_SHARE_FROM_BYTES: usize = 1_500;

/// The most a cut note takes, and below which room the short one is written.
const NOTE_BYTES: usize = 240;
const SHORT_NOTE_BELOW_BYTES: usize = 1_000;

/// The largest answer a caller can ask for.
pub(super) const MOST_TOKENS: usize = 4_000;

/// The bytes `text` takes inside a JSON string.
pub(super) fn wire_len(text: &str) -> usize {
    text.chars().map(wire_char_len).sum()
}

fn wire_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

// ---- Reading the text as blocks ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A line with a tag and the lines under it, or lines without one.
    Lines,
    /// The context pack.
    Pack,
    /// A `<system-reminder>`: never left without its closing line.
    Reminder,
    /// Coordination notices, each to its acknowledge call.
    Notices,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Block {
    kind: Kind,
    /// 0 is left out first; 3 is only shortened.
    tier: u8,
    /// The tag without its brackets; empty for lines without one.
    tag: String,
    text: String,
    /// `wire_len(&text)`.
    size: usize,
}

impl Block {
    fn new(kind: Kind, tier: u8, tag: &str, text: &str) -> Self {
        Self {
            kind,
            tier,
            tag: tag.to_string(),
            text: text.to_string(),
            size: wire_len(text),
        }
    }

    fn push(&mut self, line: &str) {
        self.text.push_str(line);
        self.size += wire_len(line);
    }

    fn set(&mut self, text: String) {
        self.size = wire_len(&text);
        self.text = text;
    }

    /// How large a part of the common measure of tier 3 it may take.
    fn weight(&self) -> usize {
        match (self.kind, self.tag.as_str()) {
            (Kind::Notices | Kind::Reminder, _) | (_, "GROUNDING") => SEVERAL_ENTRIES,
            _ => 1,
        }
    }
}

fn total(blocks: &[Block]) -> usize {
    blocks.iter().map(|block| block.size).sum()
}

/// The tag `line` begins with: `GROUNDING` of `[GROUNDING] Prior work …`, also
/// after a few symbols such as an emoji. `None` for every other line: a list
/// entry that holds a tag, an indented line, a sentence in brackets.
fn heading_tag(line: &str) -> Option<&str> {
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    let at = line.find('[')?;
    let lead = &line[..at];
    if lead.chars().count() > 4
        || lead
            .chars()
            .any(|c| c.is_alphanumeric() || c.is_ascii_punctuation())
    {
        return None;
    }
    let rest = &line[at + 1..];
    let tag = &rest[..rest.find(']')?];
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let is_tag = tag.len() >= 2
        && tag.len() <= 48
        && tag.starts_with(|c: char| c.is_ascii_uppercase())
        && tag
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || "_- —".contains(c));
    is_tag.then_some(tag)
}

/// What a block with this tag is worth when the text does not fit: 3 is only
/// shortened, the others are left out from 0 upwards. `line` is the line the
/// tag stands on.
fn tier_of(tag: &str, line: &str) -> u8 {
    match tag {
        // An entry somebody queued for this session is delivered once. The
        // standing advice to look for such entries is not one.
        "INSTRUCT" if line.contains("instruct(action=") => 0,
        "INSTRUCT" => 3,
        "LESSONS_WARNING"
        | "LESSONS"
        | "LESSON"
        | "COORDINATION"
        | "CONTEXTAGENTS"
        | "PARTIAL"
        | "PREFERENCE"
        | "PREFERENCES"
        | "PREFS"
        | "ACTION_REQUIRED"
        | "PROJECT_ROUTING"
        | "SCOPE_MISMATCH"
        | "RULES_NOTICE"
        | "VERSION_NOTICE"
        | "CTX_TIMEOUT"
        | "SETUP_REQUIRED"
        | "CONTEXT_PRESSURE"
        | "CHECKOUT_SCOPE"
        | "SAVING"
        | "GROUNDING"
        | "GROUNDING_UNAVAILABLE"
        // The rules the person taught: as binding as a lesson or a preference.
        | "COACHING"
        | "DECISION_GUARD"
        | "CRIT"
        | "HIGH" => 3,
        "INSTRUCTIONS"
        | "DECISION"
        | "DECISIONS"
        | "RECENT_DECISIONS"
        | "FLASH"
        | "FLASH_SUGGESTIONS"
        | "POST_COMPACTION_RESTORE"
        | "CTX-DELTA"
        | "WARNING" => 2,
        "SEARCH"
        | "CONTEXT"
        | "CONTEXTSTREAM"
        | "WIRE_BUDGET"
        | "AGENTIC"
        | "SUGGESTED_RULES"
        | "WARM_CACHE"
        | "ACCOUNT_CONTEXT"
        | "VCS"
        | "RECENT_CHANGES"
        | "GRAPH_SIGNALS"
        | "GRAPH_AVAILABLE"
        | "GRAPH_INGEST_NOTICE"
        | "TIME"
        | "CTX_FILTER" => 0,
        _ if tag.ends_with("ACTION REQUIRED") => 3,
        _ if tag.starts_with("MATCHED_SKILLS") || tag.starts_with("SKILL") => 2,
        _ if tag.starts_with("DIAGRAM") => 0,
        _ => 1,
    }
}

/// The tier of the tag `line` begins with, when it begins with one.
#[cfg(test)]
pub(super) fn context_wire_text_priority(line: &str) -> Option<u8> {
    heading_tag(line).map(|tag| tier_of(tag, line))
}

/// The heading the readable layout gives preferences without a tag.
fn is_preferences_heading(line: &str) -> bool {
    line.trim_start_matches(|c: char| !c.is_alphanumeric())
        .starts_with("USER PREFERENCES - MUST FOLLOW")
}

/// The blocks of `text`, in their order. Joined, they are the text without its
/// leading blank lines and without a reminder's opening or closing line that
/// has no partner: half a boundary says something false about what follows it.
fn text_blocks(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut blocks: Vec<Block> = Vec::new();
    // Whether a line without a tag belongs to the last block.
    let mut open = false;
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        let trimmed = line.trim();
        let mut end = at;
        if trimmed == REMINDER_OPEN {
            if let Some(close) = closing_line(&lines, at, REMINDER_OPEN, REMINDER_CLOSE) {
                end = close;
                blocks.push(reminder(&lines[at..=end]));
            }
            open = false;
        } else if trimmed == REMINDER_CLOSE {
            open = false;
        } else if trimmed.starts_with(PACK_OPEN) {
            let close = if trimmed.len() > PACK_OPEN.len() && trimmed.ends_with(PACK_CLOSE) {
                Some(at)
            } else {
                closing_line(&lines, at, PACK_OPEN, PACK_CLOSE)
            };
            end = close.unwrap_or(at);
            blocks.push(Block::new(Kind::Pack, 1, "CTX", &lines[at..=end].concat()));
            // A pack that lost its end goes on to the next tag.
            open = close.is_none();
        } else if let Some(last) = notice_end(&lines, at) {
            end = last;
            let notice = lines[at..=end].concat();
            blocks.push(Block::new(Kind::Notices, 3, "COORDINATION", &notice));
            open = false;
        } else if let Some(tag) = heading_tag(line) {
            blocks.push(Block::new(Kind::Lines, tier_of(tag, line), tag, line));
            open = true;
        } else if is_preferences_heading(line) {
            blocks.push(Block::new(Kind::Lines, 3, "PREFERENCES", line));
            open = true;
        } else if let Some(last) = blocks.last_mut().filter(|_| open || trimmed.is_empty()) {
            last.push(line);
        } else if !trimmed.is_empty() {
            blocks.push(Block::new(Kind::Lines, 1, "", line));
            open = true;
        }
        at = end + 1;
    }
    blocks
}

/// Where the unit that `lines[at]` opens is closed: `None` when it is not, or
/// when another one opens before that.
fn closing_line(lines: &[&str], at: usize, open: &str, close: &str) -> Option<usize> {
    (at + 1..lines.len())
        .take_while(|&index| lines[index].trim() != open)
        .find(|&index| lines[index].trim() == close)
}

/// The blocks of `text` whose tier is at least `tier`.
pub(super) fn text_from_tier(text: &str, tier: u8) -> String {
    text_blocks(text)
        .into_iter()
        .filter(|block| block.tier >= tier)
        .map(|block| block.text)
        .collect()
}

fn reminder(lines: &[&str]) -> Block {
    let mut tier = None;
    let mut tag = "";
    for line in lines {
        if let Some(found) = heading_tag(line) {
            if tier.is_none() {
                tag = found;
            }
            tier = tier.max(Some(tier_of(found, line)));
        }
    }
    Block::new(Kind::Reminder, tier.unwrap_or(1), tag, &lines.concat())
}

// ---- Cutting one block ----

/// As much of the beginning of `text` as takes at most `max` bytes.
fn head(text: &str, max: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += wire_char_len(c);
        if used > max {
            return &text[..at];
        }
    }
    text
}

/// `text` in at most `max` bytes. A cut one ends with [`CUT_MARK`], after a
/// whole line when one ends in the second half of what fits, else after a
/// whole word.
fn cut_text(text: &str, max: usize) -> String {
    if wire_len(text) <= max {
        return text.to_string();
    }
    let mark = wire_len(CUT_MARK) + wire_len("\n");
    if max <= 2 * mark {
        return head(text, max).trim_end().to_string();
    }
    let kept = head(text, max - mark);
    if let Some(at) = kept.rfind('\n').filter(|at| *at >= kept.len() / 2) {
        return format!("{}\n{CUT_MARK}", kept[..at].trim_end());
    }
    let word = kept
        .rfind(char::is_whitespace)
        .filter(|at| *at >= kept.len() / 4 * 3)
        .unwrap_or(kept.len());
    format!("{}{CUT_MARK}", kept[..word].trim_end())
}

/// `block`'s text in at most `max` bytes: with its closing line when it has
/// one, and empty when that leaves no room for the rest.
fn cut_block(block: &Block, max: usize) -> String {
    if block.size <= max {
        return block.text.clone();
    }
    if block.kind == Kind::Notices {
        return fit_notices(&block.text, max);
    }
    let text = block.text.trim_end();
    let line_feed = if block.text.ends_with('\n') { "\n" } else { "" };
    let close = match block.kind {
        Kind::Reminder => REMINDER_CLOSE,
        Kind::Pack if text.ends_with(PACK_CLOSE) => PACK_CLOSE,
        _ => "",
    };
    if close.is_empty() {
        let cut = cut_text(text, max.saturating_sub(wire_len(line_feed)));
        return if cut.is_empty() { cut } else { cut + line_feed };
    }
    let end = format!("\n{close}{line_feed}");
    let body = text.strip_suffix(close).unwrap_or(text).trim_end();
    let room = max.saturating_sub(wire_len(&end));
    // The opening line and a few words of what it opens.
    if room < 80 {
        return String::new();
    }
    cut_text(body, room) + &end
}

// ---- Coordination notices ----

/// One notice: its text and, apart from it, how urgent it is and the call that
/// acknowledges it, which are always shown whole.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Notice {
    /// The text after the tag, as it is shown on one line.
    text: String,
    /// ` (urgency=…) — ack via coordination(…)`.
    tail: String,
    /// 0 for information, 2 for what is marked as more than normal.
    rank: u8,
}

/// How far a notice's text may run over the lines after its first.
const NOTICE_MAX_LINES: usize = 60;

/// The text a notice keeps when notices have to be shortened.
const NOTICE_CHARS: [usize; 10] = [2_000, 1_500, 1_200, 1_000, 800, 640, 500, 400, 320, 240];
const NOTICE_SHORT_CHARS: usize = 240;
const NOTICE_SHORTEST_CHARS: [usize; 2] = [200, 160];

/// The last line of the coordination notice that begins at `lines[at]`: the
/// one with the call that acknowledges it. `None` when no notice begins there.
fn notice_end(lines: &[&str], at: usize) -> Option<usize> {
    if !lines[at].starts_with(NOTICE_TAG) {
        return None;
    }
    if notices::coordination_more_count(lines[at].trim_end()).is_some() {
        return Some(at);
    }
    (at..lines.len().min(at + NOTICE_MAX_LINES))
        .take_while(|&index| index == at || !lines[index].starts_with(NOTICE_TAG))
        .find(|&index| lines[index].contains(notices::COORDINATION_ACK))
}

/// The notices of `text`, and how many its last line says there are besides.
fn read_notices(text: &str) -> (Vec<Notice>, usize) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut found = Vec::new();
    let mut more = 0;
    let mut at = 0;
    while at < lines.len() {
        let Some(end) = notice_end(&lines, at) else {
            at += 1;
            continue;
        };
        if let Some(count) = notices::coordination_more_count(lines[at].trim_end()) {
            more += count;
        } else if let Some(notice) = read_notice(&lines[at..=end].concat()) {
            found.push(notice);
        }
        at = end + 1;
    }
    (found, more)
}

fn read_notice(text: &str) -> Option<Notice> {
    let text = text.strip_prefix(NOTICE_TAG)?;
    let ack = text.rfind(notices::COORDINATION_ACK)?;
    let (mut body, mut tail) = (text[..ack].trim(), text[ack..].trim_end().to_string());
    let mut urgency = String::new();
    if let Some(at) = body.rfind(" (urgency=") {
        let value = &body[at + " (urgency=".len()..];
        if let Some(value) = value.strip_suffix(')').filter(|value| !value.contains(')')) {
            urgency = value.trim().to_ascii_lowercase();
            tail = format!("{}{tail}", &body[at..]);
            body = &body[..at];
        }
    }
    Some(Notice {
        text: one_line(body),
        tail: one_line(&tail),
        rank: match urgency.as_str() {
            "info" | "low" => 0,
            "" | "normal" | "medium" => 1,
            _ => 2,
        },
    })
}

impl Notice {
    /// The notice with at most `max_chars` characters of its text, and whether
    /// that is less than all of it.
    fn line(&self, max_chars: usize) -> (String, bool) {
        let shown = excerpt(&self.text, OneLine::Collapsed, max_chars);
        if shown.is_whole() {
            return (format!("{NOTICE_TAG} {} {}", self.text, self.tail), false);
        }
        let line = format!(
            "{NOTICE_TAG} {}… [{} of {} characters] {}",
            shown.text.trim_end_matches('…'),
            group_digits(shown.shown_chars),
            group_digits(shown.total_chars),
            self.tail
        );
        (line, true)
    }
}

/// `found` as lines, each notice with as much text as `chars` gives its rank.
fn notice_lines(found: &[Notice], more: usize, chars: impl Fn(u8) -> usize) -> String {
    let mut lines = Vec::with_capacity(found.len() + 2);
    let mut cut = false;
    for notice in found {
        let (line, shortened) = notice.line(chars(notice.rank));
        lines.push(line);
        cut |= shortened;
    }
    if cut {
        lines.push(notices::COORDINATION_CUT_LINE.to_string());
    }
    if more > 0 {
        lines.push(notices::coordination_more_line(more));
    }
    lines.join("\n")
}

/// The coordination notices of `text` in at most `room` bytes. Their texts get
/// shorter first, those that only inform before the others; then whole notices
/// are left out, again those first and the last of them before the first, and
/// are counted in the line that says where the rest is read.
fn fit_notices(text: &str, room: usize) -> String {
    if wire_len(text) <= room {
        return text.to_string();
    }
    let end = if text.ends_with('\n') { "\n" } else { "" };
    let room = room.saturating_sub(wire_len(end));
    let (mut found, mut more) = read_notices(text);
    let informing_first = NOTICE_CHARS.iter().map(|chars| (*chars, usize::MAX));
    let then_the_others = NOTICE_CHARS
        .iter()
        .map(|chars| (NOTICE_SHORT_CHARS, *chars));
    let then_all = NOTICE_SHORTEST_CHARS.iter().map(|chars| (*chars, *chars));
    for (informing, others) in informing_first.chain(then_the_others).chain(then_all) {
        let lines = notice_lines(
            &found,
            more,
            |rank| if rank == 0 { informing } else { others },
        );
        if wire_len(&lines) <= room {
            return lines + end;
        }
    }
    let shortest = NOTICE_SHORTEST_CHARS[NOTICE_SHORTEST_CHARS.len() - 1];
    while let Some(lowest) = found.iter().map(|notice| notice.rank).min() {
        if let Some(last) = found.iter().rposition(|notice| notice.rank == lowest) {
            found.remove(last);
            more += 1;
        }
        let lines = notice_lines(&found, more, |_| shortest);
        if wire_len(&lines) <= room {
            return lines + end;
        }
    }
    String::new()
}

/// The size of `text`'s notices when each keeps [`NOTICE_SHORT_CHARS`].
fn short_notices_size(text: &str) -> usize {
    let (found, more) = read_notices(text);
    wire_len(&notice_lines(&found, more, |_| NOTICE_SHORT_CHARS)) + wire_len("\n")
}

/// All notices as one block, where the first of them stood.
fn gather_notices(blocks: Vec<Block>) -> Vec<Block> {
    let mut gathered: Vec<Block> = Vec::with_capacity(blocks.len());
    let mut first = None;
    for block in blocks {
        match first {
            Some(at) if block.kind == Kind::Notices => {
                let notices: &mut Block = &mut gathered[at];
                if !notices.text.ends_with('\n') {
                    notices.push("\n");
                }
                notices.push(&block.text);
            }
            _ => {
                if block.kind == Kind::Notices {
                    first = Some(gathered.len());
                }
                gathered.push(block);
            }
        }
    }
    gathered
}

// ---- Fitting the text ----

/// A text made to fit, and what became of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Fitted {
    pub text: String,
    /// The tags of the blocks that were left out.
    pub left_out: Vec<String>,
    /// The tags of the blocks that were cut short.
    pub cut_short: Vec<String>,
    /// Whether coordination notices were shortened or left out. Their own
    /// lines say so.
    pub notices_cut: bool,
}

impl Fitted {
    /// Whether the text says everything it said before.
    pub(super) fn is_whole(&self) -> bool {
        self.left_out.is_empty() && self.cut_short.is_empty() && !self.notices_cut
    }
}

/// `text` in at most `room` bytes.
pub(super) fn fit_text(text: &str, room: usize) -> Fitted {
    let mut blocks = text_blocks(text);
    let mut fitted = Fitted::default();
    if total(&blocks) > room {
        blocks = gather_notices(blocks);
        share_room_with_notices(&mut blocks, room, &mut fitted);
        for tier in 0..=2 {
            leave_out_tier(&mut blocks, tier, room, &mut fitted);
        }
        shorten_critical(&mut blocks, room, &mut fitted);
    }
    fitted.text = blocks.into_iter().map(|block| block.text).collect();
    fitted
}

/// Notices get what the rest leaves them. When the rest needs the room, they
/// still get as much as their short form takes, up to a quarter of the room.
fn share_room_with_notices(blocks: &mut [Block], room: usize, fitted: &mut Fitted) {
    let all = total(blocks);
    let Some(notices) = blocks.iter_mut().find(|block| block.kind == Kind::Notices) else {
        return;
    };
    let left = room.saturating_sub(all - notices.size);
    let share = left.max(short_notices_size(&notices.text).min(room / 4));
    if notices.size > share {
        notices.set(fit_notices(&notices.text, share));
        fitted.notices_cut = true;
    }
}

/// Make room by the blocks of one of the lower tiers, until the text fits or
/// none is left. The context pack is the last of its tier to go, and then only
/// down to its share.
fn leave_out_tier(blocks: &mut Vec<Block>, tier: u8, room: usize, fitted: &mut Fitted) {
    loop {
        let over = total(blocks).saturating_sub(room);
        if over == 0 {
            return;
        }
        // The later of two blocks of one size goes first.
        let largest = |blocks: &[Block], pack: bool| {
            blocks
                .iter()
                .enumerate()
                .filter(|(_, block)| block.tier == tier && (pack || block.kind != Kind::Pack))
                .max_by_key(|(at, block)| (block.size, *at))
                .map(|(at, _)| at)
        };
        let Some(at) = largest(blocks, true) else {
            return;
        };
        let keep = blocks[at].size.saturating_sub(over);
        if keep >= MIN_PART_BYTES && blocks[at].kind != Kind::Reminder {
            cut_short(&mut blocks[at], keep, fitted);
            return;
        }
        if let Some(at) = largest(blocks, false) {
            fitted.left_out.push(blocks.remove(at).tag);
            continue;
        }
        let share = if room >= PACK_SHARE_FROM_BYTES {
            room / PACK_SHARE
        } else {
            0
        };
        let share = share.max(keep);
        if share >= MIN_ENTRY_BYTES {
            if blocks[at].size > share {
                cut_short(&mut blocks[at], share, fitted);
            }
        } else {
            fitted.left_out.push(blocks.remove(at).tag);
        }
        return;
    }
}

fn cut_short(block: &mut Block, max: usize, fitted: &mut Fitted) {
    block.set(cut_block(block, max));
    if block.kind == Kind::Notices {
        fitted.notices_cut = true;
    } else {
        fitted.cut_short.push(block.tag.clone());
    }
}

/// Shorten what is left, tier 3, by one common measure. While that measure is
/// too small to say anything, an entry of the kind with the most entries is
/// left out, the last of them first; the last entry of a kind stays.
fn shorten_critical(blocks: &mut Vec<Block>, room: usize, fitted: &mut Fitted) {
    if total(blocks) <= room {
        return;
    }
    let others: usize = blocks
        .iter()
        .filter(|block| block.tier < 3)
        .map(|block| block.size)
        .sum();
    let room = room.saturating_sub(others);
    let mut measure = common_measure(blocks, room);
    while measure < MIN_ENTRY_BYTES {
        let entries = |tag: &str| {
            blocks
                .iter()
                .filter(|block| block.tier == 3 && block.tag == tag)
                .count()
        };
        let last_of_most = blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| block.tier == 3 && entries(&block.tag) > 1)
            .max_by_key(|(at, block)| (entries(&block.tag), *at))
            .map(|(at, _)| at);
        let Some(at) = last_of_most else {
            break;
        };
        fitted.left_out.push(blocks.remove(at).tag);
        measure = common_measure(blocks, room);
    }
    for block in blocks.iter_mut().filter(|block| block.tier == 3) {
        let max = measure.saturating_mul(block.weight());
        if block.size > max {
            cut_short(block, max, fitted);
        }
    }
}

/// The largest measure for which the blocks of tier 3, each at most its weight
/// times the measure long, take at most `room` bytes.
fn common_measure(blocks: &[Block], mut room: usize) -> usize {
    let mut critical: Vec<(usize, usize)> = blocks
        .iter()
        .filter(|block| block.tier == 3)
        .map(|block| (block.size, block.weight()))
        .collect();
    critical.sort_by_key(|(size, weight)| size.div_ceil(*weight));
    let mut weights: usize = critical.iter().map(|(_, weight)| weight).sum();
    for (size, weight) in critical {
        let measure = room / weights;
        if size > measure * weight {
            return measure;
        }
        room -= size;
        weights -= weight;
    }
    usize::MAX
}

// ---- The whole answer ----

/// The answer's text in at most `room` bytes: `text`, one line that says what
/// is missing when anything is, and `scope_line`, always whole and always
/// last. `asked_tokens` is the budget the caller named.
pub(super) fn fit_answer(text: &str, scope_line: &str, room: usize, asked_tokens: usize) -> Fitted {
    let end = format!("\n\n{scope_line}");
    let room = room.saturating_sub(wire_len(&end));
    let mut fitted = fit_text(text.trim_end(), room);
    if !fitted.left_out.is_empty() || !fitted.cut_short.is_empty() {
        let names = room >= SHORT_NOTE_BELOW_BYTES;
        let most = if names {
            NOTE_BYTES
        } else {
            wire_len(&cut_note(&Fitted::default(), asked_tokens, 0))
        };
        let lead = wire_len("\n\n");
        fitted = fit_text(text.trim_end(), room.saturating_sub(most + lead));
        let note = cut_note(&fitted, asked_tokens, if names { most } else { 0 });
        fitted.text = format!("{}\n\n{note}\n{scope_line}", fitted.text.trim_end());
        return fitted;
    }
    fitted.text = format!("{}{end}", fitted.text.trim_end());
    fitted
}

/// The line that says what is missing and how to get it, with the names of
/// what was left out and cut short as far as `max` bytes hold them.
fn cut_note(fitted: &Fitted, asked_tokens: usize, max: usize) -> String {
    let start = format!("[WIRE_BUDGET] Shortened to fit max_tokens={asked_tokens}");
    let end = if asked_tokens < MOST_TOKENS {
        format!(" context(max_tokens={MOST_TOKENS}) shows more.")
    } else {
        String::new()
    };
    let mut note = format!("{start}.");
    for (what, tags) in [
        ("Left out", &fitted.left_out),
        ("Cut short", &fitted.cut_short),
    ] {
        let names = counted(tags);
        let mut told = String::new();
        for (at, name) in names.iter().enumerate() {
            let rest = names.len() - at;
            let more = format!(" and {rest} more.");
            let next = if at == 0 {
                format!(" {what}: {name}")
            } else {
                format!("{told}, {name}")
            };
            let is_last = rest == 1;
            let room = max.saturating_sub(wire_len(&note) + wire_len(&end));
            if wire_len(&next) + if is_last { 1 } else { wire_len(&more) } > room {
                if at > 0 {
                    told.push_str(&more);
                }
                break;
            }
            told = next;
            if is_last {
                told.push('.');
            }
        }
        note.push_str(&told);
    }
    note + &end
}

/// Each tag once, in its first place, with how often it came.
fn counted(tags: &[String]) -> Vec<String> {
    let mut names: Vec<(&str, usize)> = Vec::new();
    for tag in tags {
        let tag = if tag.is_empty() { "other lines" } else { tag };
        match names.iter_mut().find(|(name, _)| *name == tag) {
            Some((_, count)) => *count += 1,
            None => names.push((tag, 1)),
        }
    }
    names
        .into_iter()
        .map(|(name, count)| match count {
            1 => name.to_string(),
            _ => format!("{name} ({count})"),
        })
        .collect()
}

// ---- The short form of the service's context ----

/// The kinds of pack items the answer already shows in blocks of their own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ShownKinds {
    pub preferences: bool,
    pub lessons: bool,
    pub vcs: bool,
    pub skills: bool,
    pub snapshots: bool,
}

impl ShownKinds {
    fn has(self, kind: &str) -> bool {
        match kind {
            "PR" => self.preferences,
            "L" => self.lessons,
            "VC" => self.vcs,
            "SK" => self.skills,
            "TN" => self.snapshots,
            _ => false,
        }
    }
}

/// The most characters one pack item shows in the short form.
fn pack_item_chars(kind: &str) -> usize {
    match kind {
        // A pointer to code or to an issue: its first line says which.
        "C" | "VC" => 200,
        // Written to be read whole: a summary of the project, what somebody
        // queued for this session, a warning.
        "SY" | "PK" | "F" | "I" | "WN" => 1_200,
        _ => 400,
    }
}

/// The most characters a block of a kind this module does not know keeps in
/// the short form.
const UNKNOWN_BLOCK_CHARS: usize = 1_000;

/// A pack item begins with its kind: `D:`, `N:`, `TN:`.
fn pack_item_kind(line: &str) -> Option<&str> {
    let (kind, _) = line.split_once(':')?;
    ((1..=3).contains(&kind.len()) && kind.chars().all(|c| c.is_ascii_uppercase())).then_some(kind)
}

/// Whether `line` of a pack ends the item before it: it begins another item
/// or a block, or closes the pack.
pub(super) fn ends_pack_item(line: &str) -> bool {
    let line = line.trim();
    pack_item_kind(line).is_some() || heading_tag(line).is_some()
}

/// Where the short form puts the next line.
enum Follow {
    /// Into the pack item at this place, which may show this many characters.
    Item(usize, usize),
    /// Under a kept block, which has this many characters left.
    Block(usize),
    Drop,
}

/// The service's context in its short form, which is the default.
///
/// The pack keeps every item it holds, one line each: the decisions and notes
/// that match the message are what the pack is for. Left out are only items
/// whose kind the answer shows elsewhere (`shown`) and the text of code
/// snippets. Items that only point somewhere (code, issues) come last, so they
/// are what a tight budget cuts. Outside the pack, blocks of a known kind are
/// kept or left out by name, and a kind that is not known is kept, cut short.
/// A new kind the service starts to send therefore reaches the agent.
pub(super) fn condense_context_for_concise(raw: &str, shown: ShownKinds) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut pack: Option<Vec<(u8, String)>> = None;
    let mut follow = Follow::Drop;
    // The lines of the `<system-reminder>` block being read, tags included.
    let mut reminder: Option<Vec<String>> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if pack.is_none() {
                follow = Follow::Drop;
            }
            continue;
        }

        // The rules the person taught their agent arrive as a reminder block
        // whose header is `[COACHING]`: kept whole and where it stands, as a
        // lesson is. Any other reminder block is left out.
        if let Some(mut block) = reminder.take() {
            block.push(trimmed.to_string());
            if trimmed != REMINDER_CLOSE {
                reminder = Some(block);
            } else if block.iter().any(|kept| kept.starts_with("[COACHING]")) {
                out.extend(block);
            }
            continue;
        }

        if let Some(items) = pack.as_mut() {
            if trimmed == PACK_CLOSE {
                close_pack(&mut out, pack.take());
                follow = Follow::Drop;
                continue;
            }
            if let Some(kind) = pack_item_kind(trimmed) {
                follow = Follow::Drop;
                if !shown.has(kind) {
                    let most = pack_item_chars(kind);
                    if !matches!(kind, "C" | "VC") {
                        follow = Follow::Item(items.len(), most);
                    }
                    let place = match kind {
                        "C" => 1,
                        "VC" => 2,
                        _ => 0,
                    };
                    items.push((place, first_chars(trimmed, most)));
                }
            } else if let Follow::Item(at, most) = follow {
                // A runbook's first line is its title and its body is the
                // answer, so an item's other lines are folded into its line.
                let kept = &mut items[at].1;
                let room = most.saturating_sub(kept.chars().count());
                if room > 1 {
                    kept.push(' ');
                    kept.push_str(&first_chars(trimmed, room - 1));
                }
            } else if items.is_empty() {
                items.push((0, first_chars(trimmed, pack_item_chars(""))));
            }
            continue;
        }

        if trimmed == REMINDER_OPEN {
            reminder = Some(vec![trimmed.to_string()]);
            follow = Follow::Drop;
        } else if trimmed == PACK_OPEN {
            pack = Some(Vec::new());
            follow = Follow::Drop;
        } else if let Some(tag) = heading_tag(trimmed) {
            follow = Follow::Drop;
            match tag {
                // Told by the answer itself, or about the whole project rather
                // than about the message.
                "CTX"
                | "CTX_DELTA"
                | "CTX_FILTER"
                | "WORKING_SET"
                | "SEARCH"
                | "CONTEXT"
                | "GRAPH_SIGNALS"
                | "GRAPH_AVAILABLE"
                | "GRAPH_INGEST_NOTICE" => {}
                "TIME" => out.push(short_time(trimmed)),
                "PREFERENCE" | "GROUNDING" | "PROJECT_ROUTING" | "RULES_NOTICE" | "VERSION"
                | "VERSION_NOTICE" | "CTX_TIMEOUT" | "SELF_HEAL" | "VCS" | "SKILL" | "SNAPSHOT"
                | "DECISION" | "DECISION_GUARD" | "PARTIAL" => out.push(trimmed.to_string()),
                _ if tag.starts_with("LESSON") || tag.starts_with("PREF") => {
                    out.push(trimmed.to_string());
                }
                _ => {
                    let first = first_chars(trimmed, UNKNOWN_BLOCK_CHARS);
                    follow = Follow::Block(UNKNOWN_BLOCK_CHARS - first.chars().count());
                    out.push(first);
                }
            }
        } else if let Follow::Block(room) = follow {
            let length = trimmed.chars().count() + 1;
            follow = if length <= room {
                out.push(trimmed.to_string());
                Follow::Block(room - length)
            } else {
                Follow::Drop
            };
        }
    }
    close_pack(&mut out, pack);

    if out.is_empty() {
        "Context loaded.".to_string()
    } else {
        out.join("\n")
    }
}

fn close_pack(out: &mut Vec<String>, pack: Option<Vec<(u8, String)>>) {
    let Some(mut items) = pack else {
        return;
    };
    items.sort_by_key(|(place, _)| *place);
    out.push(PACK_OPEN.to_string());
    out.extend(items.into_iter().map(|(_, line)| line));
    out.push(PACK_CLOSE.to_string());
}

/// `line` itself, or its first `max` characters with the last of them an
/// ellipsis.
fn first_chars(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        return line.to_string();
    }
    let mut first: String = line.chars().take(max.saturating_sub(1)).collect();
    first.push('…');
    first
}

/// The time line without its Unix time, which says the same again.
fn short_time(line: &str) -> String {
    line.split("; unix_timestamp=")
        .next()
        .unwrap_or(line)
        .to_string()
}

// ---- What the service says beside its context ----

/// The most parts, warnings and characters of one warning that are named.
const NAMED_PARTS: usize = 6;
const NAMED_WARNINGS: usize = 5;
const WARNING_CHARS: usize = 1_200;

/// The lines for what the service reports beside its context text and that the
/// answer (`text`) does not say yet: parts that did not finish (`errors`) and
/// `warnings`, among them entries queued for this session, which are delivered
/// only once. Each line begins with a line feed.
pub(super) fn service_notes(
    errors: Option<&Value>,
    warnings: Option<&Value>,
    text: &str,
) -> String {
    let mut notes = String::new();
    let mut unfinished: Vec<String> = Vec::new();
    for error in strings(errors) {
        // Steps that choose or word something, not parts of the answer.
        let is_part = ![
            "intent classification",
            "semantic_analysis",
            "embedding_intent",
            "pre-distill",
        ]
        .iter()
        .any(|step| error.starts_with(step));
        let error = first_chars(&error, 160);
        if is_part && !unfinished.contains(&error) {
            unfinished.push(error);
        }
    }
    if !unfinished.is_empty() {
        let more = unfinished.len().saturating_sub(NAMED_PARTS);
        unfinished.truncate(NAMED_PARTS);
        if more > 0 {
            unfinished.push(format!("{more} more"));
        }
        notes.push_str(&format!(
            "\n[PARTIAL] Parts of this context did not finish, so something missing here may still exist: {}.",
            unfinished.join("; ").trim_end_matches('.')
        ));
    }

    let shown = one_line(text);
    let mut named = 0;
    for warning in strings(warnings) {
        // The inbox brings these, with the calls that belong to them.
        if warning.starts_with(NOTICE_TAG) || is_told(&warning, &shown) {
            continue;
        }
        if named == NAMED_WARNINGS {
            break;
        }
        named += 1;
        let tag = if heading_tag(&warning).is_some() {
            ""
        } else {
            "[WARNING] "
        };
        notes.push_str(&format!("\n{tag}{}", first_chars(&warning, WARNING_CHARS)));
    }
    notes
}

/// The texts of a list, each on one line.
fn strings(list: Option<&Value>) -> impl Iterator<Item = String> + '_ {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(one_line)
        .filter(|text| !text.is_empty())
}

/// Whether `shown`, the answer on one line, already says what `warning` says.
fn is_told(warning: &str, shown: &str) -> bool {
    if warning.contains("UPDATE REQUIRED:") {
        return shown.contains("[VERSION");
    }
    if warning.contains("RULES UPDATE:") {
        return shown.contains("[RULES_NOTICE]");
    }
    let body = match heading_tag(warning) {
        Some(_) => warning.split_once(']').map_or("", |(_, body)| body),
        None => warning,
    };
    let beginning: String = body.trim().chars().take(80).collect();
    !beginning.is_empty() && shown.contains(&beginning)
}

#[cfg(test)]
#[path = "context_answer_tests.rs"]
mod tests;
