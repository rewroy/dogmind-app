//! Keeping a conversation inside the context, as Dogmind does, in three stages: old tool outputs are trimmed first, then
//! the model writes a checkpoint of the middle, and last the oldest turns go. A checkpoint request extends the
//! conversation it sums up (same tools, same effort), so that Straydog prefills only what follows what it holds.

use crate::message::Message;

const SUMMARY_HEADER: &str = "[SUMMARY OF EARLIER TURNS]\n## Main-model Session Checkpoint\n";
pub const TRIMMED_TOOL_CHARS: usize = 600;
/// What an output must be over what is kept of it to be kept whole as well: the marker that says where takes this much.
const KEPT_MARKER: usize = 1024;
/// Messages kept verbatim after the system prompt.
const HEAD: usize = 6;
/// The least reasoning that may stand in for a checkpoint the model wrote only in its thinking, twice: below this it is a few lines of working, not a sum of the work (the real case was 6,405 characters).
pub const MIN_THOUGHT_CHECKPOINT: usize = 1_000;
/// The newest messages stage 0 leaves alone.
const RECENT: usize = 8;
/// What is kept of a request whose turn went with the oldest messages.
const MOST_OF_A_REQUEST: usize = 4000;

/// How the person is told that the earlier conversation became a checkpoint, and that the oldest turns went with none.
pub const SUMMARIZED: &str = "Session compacted: the earlier conversation is now a summary";
pub const DROPPED: &str = "Session compacted: the oldest turns were dropped";
/// What a summary says, after how many, where no checkpoint stands for the messages that went.
const WERE_DROPPED: &str = " earlier messages were dropped to fit the context.";

/// What the person is told in the place of a message that is a compaction's summary: those words are for the model, which goes on from them, and the person has the conversation itself. None:
/// any other message.
pub fn told_of_summary(message: &Message) -> Option<&'static str> {
    let summary = message.content.as_deref().filter(|_| message.role == "assistant")?.strip_prefix(SUMMARY_HEADER)?;
    let dropped = summary.trim_start_matches(|c: char| c.is_ascii_digit());
    Some(if dropped.len() < summary.len() && dropped.starts_with(WERE_DROPPED) { DROPPED } else { SUMMARIZED })
}

/// The summary `after` has and `before` did not, where a compaction made the one of the other. None: it was rewritten for another reason (a rewind, a trim).
pub fn new_summary<'a>(before: &[Message], after: &'a [Message]) -> Option<&'a Message> {
    let times = |messages: &[Message], summary: &Message| messages.iter().filter(|message| message.role == summary.role && message.content == summary.content).count();
    after.iter().rev().filter(|message| told_of_summary(message).is_some()).find(|summary| times(after, summary) > times(before, summary))
}

/// The output a turn may still need, of the context.
pub fn reserve(window: u64) -> u64 {
    16384u64.min(window / 4).max(1024)
}

pub fn needed(used: u64, window: u64) -> bool {
    window > 0 && used + reserve(window) >= window
}

/// Where the head ends: past the results of a round it holds, so that no tool result loses its call.
fn turn_start(messages: &[Message], mut at: usize) -> usize {
    while at < messages.len() && messages[at].role == "tool" {
        at += 1;
    }
    at
}

/// Where what is kept of the newest begins: at the call of the round a result there answers, back from it. (Forward, past the results,
/// a round of more calls than are kept went whole into the summary, the one the model had just made and not yet read.)
fn round_start(messages: &[Message], mut at: usize) -> usize {
    while at > 0 && at < messages.len() && messages[at].role == "tool" {
        at -= 1;
    }
    at
}

/// The first message of the round the model is in: its calls, answered and not yet read. The length when it is in none.
fn round_in_progress(messages: &[Message]) -> usize {
    match messages.iter().rposition(|message| message.role != "tool") {
        Some(at) if at + 1 < messages.len() && messages[at].tool_calls.is_some() => at,
        _ => messages.len(),
    }
}

/// Stage 0. Returns the characters saved. Past the head unless `head` too; and neither the newest messages nor the round in
/// progress, whose results the model has not read yet, unless `all`: a last resort, when nothing else is left to take.
pub fn trim_tool_outputs(messages: &mut [Message], want: usize, head: bool, all: bool) -> usize {
    let end = if all { messages.len() } else { messages.len().saturating_sub(RECENT).min(round_in_progress(messages)) };
    let mut saved = 0;
    for message in messages.iter_mut().take(end).skip(if head { 1 } else { 1 + HEAD }) {
        if saved >= want {
            break;
        }
        if message.role != "tool" {
            continue;
        }
        let Some(content) = &message.content else { continue };
        if content.len() <= TRIMMED_TOOL_CHARS + 64 {
            continue;
        }
        let mut cut = TRIMMED_TOOL_CHARS;
        while !content.is_char_boundary(cut) {
            cut -= 1;
        }
        // (all of it kept, so that what was trimmed is read back rather than done again: a build's log, a search, a file read; not for an
        // output that the longer marker would leave no shorter)
        let rest = (content.len() > TRIMMED_TOOL_CHARS + KEPT_MARKER).then(|| crate::tools::keep_whole_as("trimmed", content)).flatten()
            .map_or(String::new(), |file| format!("; all of it is in {}: read the part you need from there with read_file or search_files", file.display()));
        let trimmed = format!("{}\n--- trimmed by compaction: {} bytes{rest} ---", &content[..cut], content.len() - cut);
        if trimmed.len() >= content.len() {
            continue;
        }
        saved += content.len() - trimmed.len();
        message.content = Some(trimmed);
    }
    saved
}

/// Old pictures, oldest first, past the head unless `head` too, until `want` characters' worth have gone: a word stays in each one's place, and its file. Returns those characters.
pub fn trim_images(messages: &mut [Message], want: usize, head: bool) -> usize {
    let end = messages.len().saturating_sub(RECENT);
    let mut saved = 0;
    for message in messages.iter_mut().take(end).skip(if head { 1 } else { 1 + HEAD }) {
        if saved >= want {
            break;
        }
        saved += picture_notes(message, "an earlier turn was compacted");
    }
    saved
}

/// Every picture in the conversation becomes a word. Returns how many messages changed.
pub fn images_to_notes(messages: &mut [Message], why: &str) -> usize {
    // (by what was there: the note on a very small picture is longer than the picture counted)
    messages.iter_mut().filter(|message| !message.images.is_empty()).map(|message| {
        picture_notes(message, why);
    }).count()
}

fn picture_notes(message: &mut Message, why: &str) -> usize {
    let before = message.chars();
    let pictures = std::mem::take(&mut message.images);
    if pictures.is_empty() {
        return 0;
    }
    let mut text = message.content.take().unwrap_or_default();
    for picture in &pictures {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&crate::images::note_for(&picture.file, why));
    }
    message.content = Some(text);
    before.saturating_sub(message.chars())
}

/// What a compaction does to Claude's thinking: its blocks are bound to the history they were written after, and that has
/// just changed. Text and calls stay. A turn whose calls were just answered keeps its blocks, as the round it is in goes on.
pub fn strip_thinking(messages: &mut [Message]) {
    let round = messages.iter().rposition(|message| message.role != "tool").filter(|&at| at + 1 < messages.len() && messages[at].tool_calls.is_some());
    for (at, message) in messages.iter_mut().enumerate() {
        if Some(at) == round {
            continue;
        }
        let Some(serde_json::Value::Array(blocks)) = &mut message.provider_blocks else { continue };
        blocks.retain(|block| !matches!(block.get("type").and_then(serde_json::Value::as_str), Some("thinking" | "redacted_thinking")));
        if blocks.is_empty() {
            message.provider_blocks = None;
        }
    }
}

/// Whether anything lies between the head and the newest `keep` messages, for a checkpoint to sum up.
pub fn has_a_middle(messages: &[Message], keep: usize) -> bool {
    let head_end = turn_start(messages, (1 + HEAD).min(messages.len()));
    round_start(messages, messages.len().saturating_sub(keep)).max(head_end) > head_end
}

/// The reasoning of a reply that was all thinking, when it is a checkpoint after all: long enough (`MIN_THOUGHT_CHECKPOINT`) and in the shape the checkpoint prompt asks for, structured Markdown, which is
/// at least two heading lines, or a heading and three bullets. Plain working-out of the same length is not one, and the turns it would stand for go for good.
pub fn checkpoint_in_thinking(reasoning: &str) -> Option<String> {
    let text = reasoning.trim();
    if text.chars().count() < MIN_THOUGHT_CHECKPOINT {
        return None;
    }
    let lines = || text.lines().map(str::trim_start);
    let headings = lines().filter(|line| line.starts_with('#')).count();
    let bullets = lines().filter(|line| line.starts_with("- ") || line.starts_with("* ")).count();
    (headings >= 2 || (headings >= 1 && bullets >= 3)).then(|| text.to_string())
}

/// Where two conversations first differ: the first message the engine has to read again, as everything before it it holds. `None` when they are the same; the length of the shorter when one is the start of the other.
pub fn first_difference(before: &[Message], after: &[Message]) -> Option<usize> {
    let common = before.iter().zip(after).take_while(|(was, now)| was == now).count();
    (common < before.len() || common < after.len()).then_some(common)
}

/// `[system, *head, summary, *recent]`, keeping the newest `keep` messages.
pub fn apply_checkpoint(messages: &[Message], checkpoint: &str, keep: usize) -> Vec<Message> {
    let head_end = turn_start(messages, (1 + HEAD).min(messages.len()));
    let recent_start = round_start(messages, messages.len().saturating_sub(keep)).max(head_end);
    let mut out = messages[..head_end].to_vec();
    let mut summary = format!("{SUMMARY_HEADER}{}", checkpoint.trim());
    // A model's sum of it may not have the words: what is being worked on must be there in the person's own.
    summary.push_str(&latest_request(&messages[head_end..recent_start], &messages[recent_start..]));
    out.push(Message::text("assistant", summary));
    out.extend(messages[recent_start..].iter().cloned().map(|message| Message { reasoning_content: None, ..message }));
    out
}

fn is_app_facts_msg(message: &Message) -> bool {
    matches!(message.role.as_str(), "user" | "system") && message.content.as_deref().is_some_and(crate::prompt::is_app_facts)
}

/// Whether a message is the person's own request: a user message that neither the app's nudges, app facts, nor a wake's notice are.
fn is_a_request(message: &Message) -> bool {
    message.role == "user" && message.notice.is_none() && !is_app_facts_msg(message) && !message.content.as_deref().is_some_and(crate::prompt::is_nudge)
}

/// What a lean checkpoint keeps, as indexes in order: the system message, the first user message, the latest request when it is another, and the round the model is in, which it has not read the results of.
/// Everything between them is what the checkpoint stands for.
fn lean_kept(messages: &[Message]) -> Vec<usize> {
    let first = messages.iter().position(is_a_request).or_else(|| messages.iter().position(|message| message.role == "user"));
    let latest = messages.iter().rposition(is_a_request).or(first);
    let mut kept: Vec<usize> = Vec::new();
    kept.extend(messages.first().filter(|message| message.role == "system").map(|_| 0));
    // Keep app_facts adjacent to the person's message (before in current sessions, after in legacy sessions).
    for at in first.into_iter().chain(latest.filter(|latest| Some(*latest) != first)) {
        kept.extend(facts_before(messages, at));
        kept.push(at);
        kept.extend(facts_after(messages, at));
    }
    kept.extend(round_in_progress(messages)..messages.len());
    kept.sort_unstable();
    kept.dedup();
    kept
}

/// The app's facts right before the message at `at`, if they are there ([`crate::prompt::app_facts`]).
fn facts_before(messages: &[Message], at: usize) -> Option<usize> {
    at.checked_sub(1).filter(|&prev| is_app_facts_msg(&messages[prev]))
}

/// The app's facts right after the message at `at`, if they are there ([`crate::prompt::app_facts`]).
fn facts_after(messages: &[Message], at: usize) -> Option<usize> {
    messages.get(at + 1).filter(|next| is_app_facts_msg(next)).map(|_| at + 1)
}

/// Whether anything lies between the first user message and the latest request or the round in progress, for a lean checkpoint to sum up.
pub fn has_a_lean_middle(messages: &[Message]) -> bool {
    lean_kept(messages).len() < messages.len()
}

/// `[system, first user message, summary, latest request, round in progress]`, for the checkpoint an automatic compaction writes: what is left after one is read again whole by the engine from the root, so it
/// is only what the work cannot go on without, and the checkpoint stands for the rest (what was trimmed or dropped of the outputs stays in its files). The latest request is kept as the person wrote it, which
/// is why the summary does not say it again. The calls of the round and all their results stay together.
pub fn apply_lean_checkpoint(messages: &[Message], checkpoint: &str) -> Vec<Message> {
    let first = messages.iter().position(is_a_request).or_else(|| messages.iter().position(|message| message.role == "user"));
    // (after the first message of the person's and any trailing app_facts with it)
    let first = first.map(|first| facts_after(messages, first).unwrap_or(first));
    let summary = Message::text("assistant", format!("{SUMMARY_HEADER}{}", checkpoint.trim()));
    let mut out = Vec::new();
    let mut summarized = false;
    for at in lean_kept(messages) {
        // (the summary goes in the place of what it stands for, after the first message of the person's)
        if !summarized && at > first.unwrap_or(0) {
            out.push(summary.clone());
            summarized = true;
        }
        let message = messages[at].clone();
        out.push(if summarized { Message { reasoning_content: None, ..message } } else { message });
    }
    if !summarized {
        out.push(summary);
    }
    out
}

/// What the person last asked for, to say in a summary, if it is among what goes and not among what stays.
fn latest_request(going: &[Message], staying: &[Message]) -> String {
    if staying.iter().any(is_a_request) {
        return String::new();
    }
    going.iter().rev().find(|message| is_a_request(message)).and_then(|message| message.content.as_deref()).map_or(String::new(), |asked| {
        let asked: String = crate::prompt::typed_text(asked).chars().take(MOST_OF_A_REQUEST).collect();
        format!("\nThe user's latest request was among them:\n{asked}")
    })
}

/// Stage 2: the oldest whole turns after the head go until the rest fits `target_chars`.
pub fn truncate(messages: &[Message], target_chars: usize) -> Vec<Message> {
    let head_end = turn_start(messages, (1 + HEAD).min(messages.len()));
    let total: usize = messages.iter().map(Message::chars).sum();
    let mut cut = head_end;
    let mut dropped = 0;
    while total - dropped > target_chars && cut < messages.len().saturating_sub(1) {
        let next = turn_start(messages, cut + 1);
        // (the newest round stays, whatever it weighs: without it the model would not know what it has just done)
        if next >= messages.len() {
            break;
        }
        // (a call's results go with it, and count)
        dropped += messages[cut..next].iter().map(Message::chars).sum::<usize>();
        cut = next;
    }
    let mut out = messages[..head_end].to_vec();
    if cut > head_end {
        // No checkpoint says what the work is for, so the request it answers does not go with the rest.
        let summary = format!("{SUMMARY_HEADER}{}{WERE_DROPPED}{}", cut - head_end, latest_request(&messages[head_end..cut], &messages[cut..]));
        out.push(Message::text("assistant", summary));
    }
    out.extend_from_slice(&messages[cut..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{FunctionCall, ToolCall};

    fn conversation(turns: usize) -> Vec<Message> {
        let mut messages = vec![Message::text("system", "prompt")];
        for turn in 0..turns {
            messages.push(Message::text("user", format!("question {turn}")));
            messages.push(Message {
                role: "assistant".into(),
                tool_calls: Some(vec![ToolCall { id: format!("c{turn}"), kind: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: "{}".into() } }]),
                ..Message::default()
            });
            messages.push(Message::tool_result(&format!("c{turn}"), "x".repeat(5000)));
            messages.push(Message::text("assistant", format!("answer {turn}")));
        }
        messages
    }

    /// Only a summary is told of and not shown, in the words the person was told of it by; and a summary is new only where there was none like it before.
    #[test]
    fn a_summary_is_told_of_as_what_it_was() {
        let before = conversation(12);
        let checkpointed = apply_lean_checkpoint(&before, "12 files were read");
        let dropped = truncate(&before, 20_000);
        let told = |messages: &[Message]| messages.iter().filter_map(told_of_summary).collect::<Vec<_>>();
        assert_eq!((told(&before), told(&checkpointed), told(&dropped)), (vec![], vec![SUMMARIZED], vec![DROPPED]));
        assert!(told_of_summary(&Message::text("user", format!("{SUMMARY_HEADER}pasted"))).is_none(), "the person's own words");
        assert!(new_summary(&before, &checkpointed).is_some() && new_summary(&before, &dropped).is_some());
        assert!(new_summary(&checkpointed, &checkpointed[..3]).is_none(), "a rewind makes none");
        let again = apply_lean_checkpoint(&checkpointed, "12 files were read, and one written");
        assert!(new_summary(&checkpointed, &again).unwrap().content.as_deref().unwrap().ends_with("one written"));
    }

    fn no_orphans(messages: &[Message]) {
        for (at, message) in messages.iter().enumerate() {
            if message.role == "tool" {
                assert!(messages[..at].iter().rev().find(|m| m.role != "tool").is_some_and(|m| m.tool_calls.is_some()), "orphan tool result at {at}");
            }
        }
    }

    #[test]
    fn a_compaction_takes_the_thinking_but_not_from_the_round_in_progress() {
        let thought = || serde_json::json!([{"type": "thinking", "thinking": "t", "signature": "s"}, {"type": "text", "text": "a"}]);
        let only = || serde_json::json!([{"type": "thinking", "thinking": "t", "signature": "s"}]);
        let mut messages = vec![
            Message::text("user", "q"),
            Message { role: "assistant".into(), provider_blocks: Some(thought()), ..Message::default() },
            Message { role: "assistant".into(), provider_blocks: Some(only()), ..Message::default() },
            Message { role: "assistant".into(), tool_calls: Some(vec![]), provider_blocks: Some(thought()), ..Message::default() },
            Message::tool_result("x", "r"),
        ];
        strip_thinking(&mut messages);
        assert_eq!(messages[1].provider_blocks.as_ref().unwrap().as_array().unwrap().len(), 1);
        assert!(messages[2].provider_blocks.is_none());
        assert_eq!(messages[3].provider_blocks.as_ref().unwrap().as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_trigger_leaves_room_for_an_answer() {
        assert_eq!(reserve(262144), 16384);
        assert_eq!(reserve(8192), 2048);
        assert_eq!(reserve(1024), 1024);
        assert!(!needed(240_000, 262_144));
        assert!(needed(250_000, 262_144));
        assert!(!needed(1, 0));
    }

    #[test]
    fn stage_0_trims_only_old_tool_outputs() {
        let mut messages = conversation(10);
        let last_tool = messages.iter().rposition(|m| m.role == "tool").unwrap();
        let saved = trim_tool_outputs(&mut messages, usize::MAX, false, false);
        assert!(saved > 0);
        assert_eq!(messages[last_tool].content.as_ref().unwrap().len(), 5000);
        assert!(messages[3].content.as_ref().unwrap().len() == 5000, "the head stays");
        assert!(messages.iter().filter(|m| m.role == "tool").any(|m| m.content.as_ref().unwrap().contains("trimmed")));
    }

    /// A round of more calls than a checkpoint keeps stays whole, its calls and every result, and stage 0 leaves its results alone
    /// unless nothing else is left: the model has not read them yet.
    #[test]
    fn the_round_in_progress_stays_whole_whatever_its_size() {
        let mut messages = conversation(10);
        let calls: Vec<ToolCall> = (0..13).map(|at| ToolCall { id: format!("p{at}"), kind: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: "{}".into() } }).collect();
        messages.push(Message::text("user", "read them all"));
        messages.push(Message { role: "assistant".into(), tool_calls: Some(calls), ..Message::default() });
        messages.extend((0..13).map(|at| Message::tool_result(&format!("p{at}"), "y".repeat(5000))));
        for keep in [4, 12] {
            let out = apply_checkpoint(&messages, "the state", keep);
            no_orphans(&out);
            assert_eq!(out.iter().filter(|m| m.tool_call_id.as_deref().is_some_and(|id| id.starts_with('p'))).count(), 13, "keep {keep}");
            assert!(out.iter().any(|m| m.tool_calls.as_ref().is_some_and(|calls| calls.len() == 13)), "keep {keep}");
        }
        assert!(has_a_middle(&messages, 4));
        let mut trimmed = messages.clone();
        trim_tool_outputs(&mut trimmed, usize::MAX, true, false);
        assert!(trimmed.iter().rev().take(13).all(|m| m.content.as_ref().unwrap().len() == 5000), "the round in progress is not trimmed");
        assert!(trimmed[3].content.as_ref().unwrap().contains("trimmed"), "the head is, when asked");
        trim_tool_outputs(&mut trimmed, usize::MAX, true, true);
        assert!(trimmed.iter().rev().take(13).all(|m| m.content.as_ref().unwrap().contains("trimmed")), "all of it, as a last resort");
    }

    #[test]
    fn a_checkpoint_keeps_head_and_recent_and_no_orphans() {
        let messages = conversation(10);
        for keep in 1..12 {
            let out = apply_checkpoint(&messages, "the state", keep);
            no_orphans(&out);
            assert_eq!(out[0].role, "system");
            assert!(out.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains("the state"))));
            assert_eq!(out.last(), messages.last());
            assert!(out.len() < messages.len());
        }
    }

    #[test]
    fn a_checkpoint_says_the_request_in_the_persons_words_and_drops_the_thinking_after_the_head() {
        let mut messages = conversation(4);
        messages.push(Message::text("user", "the real request"));
        for turn in 0..10 {
            messages.push(Message { role: "assistant".into(), reasoning_content: Some("x".repeat(5000)), tool_calls: Some(vec![ToolCall { id: format!("n{turn}"), kind: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: "{}".into() } }]), ..Message::default() });
            messages.push(Message::tool_result(&format!("n{turn}"), "r"));
        }
        let out = apply_checkpoint(&messages, "the state", 4);
        no_orphans(&out);
        let said = out.iter().find(|message| message.content.as_deref().is_some_and(|text| text.starts_with(SUMMARY_HEADER))).unwrap();
        assert!(said.content.as_deref().unwrap().ends_with("The user's latest request was among them:\nthe real request"), "{said:?}");
        let after = out.iter().position(|message| message == said).unwrap();
        assert!(out[after..].iter().all(|message| message.reasoning_content.is_none()));
        // With the request among what stays, it is not said twice.
        let staying = apply_checkpoint(&conversation(10), "the state", 12);
        assert!(!staying.iter().any(|message| message.content.as_deref().is_some_and(|text| text.contains("latest request"))));
    }

    /// Thinking stands in for a checkpoint only with the length and the shape of one.
    #[test]
    fn thinking_is_a_checkpoint_only_when_it_is_long_and_structured() {
        let long = |shape: &str| format!("{shape}\n{}", "x".repeat(MIN_THOUGHT_CHECKPOINT));
        assert!(checkpoint_in_thinking(&long("## One\n## Two")).is_some(), "two headings");
        assert!(checkpoint_in_thinking(&long("# One\n  - a\n* b\n- c")).is_some(), "a heading and three bullets, however indented");
        assert!(checkpoint_in_thinking(&long("## One\n- a\n- b")).is_none(), "a heading and two bullets");
        assert!(checkpoint_in_thinking(&long("## One")).is_none(), "one heading");
        assert!(checkpoint_in_thinking(&long("- a\n- b\n- c\n- d")).is_none(), "bullets with no heading");
        assert!(checkpoint_in_thinking(&long("it has a # in it, and - dashes - too")).is_none(), "only at the start of a line");
        assert!(checkpoint_in_thinking("## One\n## Two\n- a\n- b\n- c").is_none(), "short");
        let whole = long("\n  ## One\n## Two\n\n");
        assert_eq!(checkpoint_in_thinking(&whole).as_deref(), Some(whole.trim()), "as written, less the blank at its ends");
    }

    #[test]
    fn two_conversations_differ_from_the_first_message_that_does() {
        let (a, b, c) = (Message::text("user", "a"), Message::text("user", "b"), Message::text("user", "c"));
        assert_eq!(first_difference(&[a.clone(), b.clone()], &[a.clone(), b.clone()]), None);
        assert_eq!(first_difference(&[], &[]), None);
        assert_eq!(first_difference(&[a.clone(), b.clone()], &[a.clone(), c.clone()]), Some(1));
        assert_eq!(first_difference(&[a.clone(), b.clone()], &[c.clone()]), Some(0));
        assert_eq!(first_difference(&[a.clone(), b.clone()], &[a.clone()]), Some(1), "one is the start of the other: the length of the shorter");
        assert_eq!(first_difference(&[a.clone()], &[a.clone(), b.clone(), c.clone()]), Some(1));
        assert_eq!(first_difference(&[], &[a]), Some(0));
    }

    fn call_of(id: &str, results: usize) -> Message {
        Message {
            role: "assistant".into(),
            reasoning_content: Some("thinking".into()),
            tool_calls: Some((0..results).map(|at| ToolCall { id: format!("{id}-{at}"), kind: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: "{}".into() } }).collect()),
            ..Message::default()
        }
    }

    fn results_of(id: &str, results: usize) -> Vec<Message> {
        (0..results).map(|at| Message::tool_result(&format!("{id}-{at}"), "r")).collect()
    }

    /// The text of each message, or the name of its calls and results, as a line to compare.
    fn shape(messages: &[Message]) -> Vec<String> {
        messages.iter().map(|message| match (message.role.as_str(), &message.tool_calls, &message.tool_call_id) {
            (_, Some(calls), _) => format!("calls {}", calls.iter().map(|call| call.id.as_str()).collect::<Vec<_>>().join(",")),
            (_, _, Some(id)) => format!("result {id}"),
            (role, _, _) => format!("{role}: {}", message.content.as_deref().unwrap_or("").lines().last().unwrap_or("")),
        }).collect()
    }

    /// An automatic compaction leaves the system message, the first user message, the summary, the latest request, and the round in progress: nothing else, whatever it weighed.
    #[test]
    fn a_lean_checkpoint_keeps_the_first_request_the_latest_and_the_round_in_progress() {
        let mut older = vec![call_of("a", 1)];
        older.extend(results_of("a", 1));
        older.push(Message::text("assistant", "an answer"));
        older.extend([Message::text("user", "second"), call_of("b", 2)]);
        older.extend(results_of("b", 2));
        // In the middle of a round: three calls at once, answered, and the model has not read them.
        let mut messages = vec![Message::text("system", "prompt"), Message::text("user", "first")];
        messages.extend(older.clone());
        messages.extend([Message::text("user", crate::prompt::CONTINUE_NUDGE), Message::text("user", "latest"), Message::text("assistant", "looking"), call_of("c", 3)]);
        messages.extend(results_of("c", 3));
        let out = apply_lean_checkpoint(&messages, " the state ");
        assert_eq!(shape(&out), ["system: prompt", "user: first", "assistant: the state", "user: latest", "calls c-0,c-1,c-2", "result c-0", "result c-1", "result c-2"]);
        assert!(out[2].content.as_deref().unwrap().starts_with(SUMMARY_HEADER) && out[2].content.as_deref().unwrap().ends_with("the state"));
        assert!(out[4].reasoning_content.is_none() && out[0] == messages[0] && out[1] == messages[1], "the thinking of what is kept goes, as a checkpoint's does");
        no_orphans(&out);
        assert!(has_a_lean_middle(&messages));

        // At the start of a turn: the new request is the last message, and there is no round.
        let mut messages = vec![Message::text("system", "prompt"), Message::text("user", "first")];
        messages.extend(older.clone());
        messages.push(Message::text("user", "new"));
        let out = apply_lean_checkpoint(&messages, "the state");
        assert_eq!(shape(&out), ["system: prompt", "user: first", "assistant: the state", "user: new"]);

        // In the first turn: the only request is the first and the latest, and it is not said twice.
        let mut messages = vec![Message::text("system", "prompt"), Message::text("user", "first")];
        for round in ["a", "b", "c"] {
            messages.push(call_of(round, 2));
            messages.extend(results_of(round, 2));
        }
        let out = apply_lean_checkpoint(&messages, "the state");
        assert_eq!(shape(&out), ["system: prompt", "user: first", "assistant: the state", "calls c-0,c-1", "result c-0", "result c-1"]);
        no_orphans(&out);
        assert!(!out.iter().any(|message| message.content.as_deref().is_some_and(|text| text.contains("latest request"))));
        assert!(out.len() < messages.len());
    }

    #[test]
    fn there_is_a_lean_middle_only_when_something_lies_between_what_is_kept() {
        let mut messages = vec![Message::text("system", "prompt"), Message::text("user", "first")];
        assert!(!has_a_lean_middle(&messages), "only the request");
        messages.push(call_of("a", 1));
        messages.extend(results_of("a", 1));
        assert!(!has_a_lean_middle(&messages), "only the round in progress");
        messages.extend([call_of("b", 1)]);
        messages.extend(results_of("b", 1));
        assert!(has_a_lean_middle(&messages), "a round before the one in progress");
        let mut turns = vec![Message::text("system", "prompt"), Message::text("user", "first"), Message::text("assistant", "answer"), Message::text("user", "second")];
        assert!(has_a_lean_middle(&turns), "an answer between two requests");
        turns.remove(2);
        assert!(!has_a_lean_middle(&turns), "two requests and nothing between");
    }

    #[test]
    fn truncation_fits_and_keeps_the_conversation_valid() {
        let messages = conversation(10);
        let out = truncate(&messages, 12000);
        no_orphans(&out);
        assert!(out.iter().map(Message::chars).sum::<usize>() <= 12000 + 200);
        assert_eq!(out.last(), messages.last());
    }

    fn pictured(text: &str) -> Message {
        Message { images: vec![crate::message::ImageRef { file: "a.png".into(), media_type: "image/png".into(), width: 3200, height: 3200 }], ..Message::text("user", text) }
    }

    #[test]
    fn a_picture_counts_by_its_pixels_and_not_by_any_bytes() {
        assert_eq!(pictured("").chars(), (10_000 + 8) * 3);
    }

    #[test]
    fn old_pictures_become_words_and_the_newest_and_the_head_stay() {
        let mut messages = vec![Message::text("system", "s"), pictured("in the head")];
        messages.extend((0..8).map(|at| Message::text("user", format!("m{at}"))));
        messages.push(pictured("old"));
        messages.extend((0..7).map(|at| Message::text("user", format!("n{at}"))));
        messages.push(pictured("new"));
        let last = messages.len() - 1;
        let old = last - 8;
        let saved = trim_images(&mut messages, usize::MAX, false);
        assert!(saved > 29_000, "{saved}");
        assert!(messages[old].images.is_empty());
        let said = messages[old].content.as_deref().unwrap();
        assert!(said.starts_with("old\n") && said.contains("a.png") && said.contains("not shown"), "{said}");
        assert_eq!((messages[1].images.len(), messages[last].images.len()), (1, 1));
        assert!(trim_images(&mut messages, usize::MAX, true) > 29_000);
        assert!(messages[1].images.is_empty(), "when the server has refused, the head too");
        assert_eq!(messages[last].images.len(), 1);
    }

    #[test]
    fn even_a_very_small_picture_counts_as_a_message_changed() {
        let tiny = Message { images: vec![crate::message::ImageRef { file: "a.png".into(), media_type: "image/png".into(), width: 8, height: 8 }], ..Message::text("user", "x") };
        let mut messages = vec![tiny, Message::text("user", "y")];
        assert_eq!(images_to_notes(&mut messages, "no reason"), 1);
        assert!(messages[0].images.is_empty() && messages[0].content.as_deref().unwrap().contains("no reason"));
        assert_eq!(images_to_notes(&mut messages, "no reason"), 0);
    }

    #[test]
    fn no_more_goes_than_was_asked_for() {
        let mut messages = vec![Message::text("system", "s")];
        messages.extend((0..10).map(|at| pictured(&format!("m{at}"))));
        messages.extend((0..8).map(|at| Message::text("user", format!("n{at}"))));
        trim_images(&mut messages, 1000, false);
        assert_eq!(messages.iter().filter(|message| message.images.is_empty() && message.role == "user" && message.content.as_deref().is_some_and(|text| text.contains("not shown"))).count(), 1);
    }

    #[test]
    fn truncation_counts_the_results_that_go_with_a_call_and_keeps_what_it_can() {
        let messages = conversation(10);
        let out = truncate(&messages, 30_000);
        let left: usize = out.iter().map(Message::chars).sum();
        assert!((20_000..=30_200).contains(&left), "only as much goes as has to: {left}");
    }

    #[test]
    fn truncation_keeps_the_request_being_worked_on() {
        let mut messages = conversation(4);
        messages.push(Message::text("user", "the real request"));
        for turn in 0..6 {
            messages.push(Message { role: "assistant".into(), tool_calls: Some(vec![ToolCall { id: format!("n{turn}"), kind: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: "{}".into() } }]), ..Message::default() });
            messages.push(Message::tool_result(&format!("n{turn}"), "x".repeat(5000)));
        }
        let out = truncate(&messages, 6000);
        no_orphans(&out);
        let said = out.iter().find(|message| message.content.as_deref().is_some_and(|text| text.starts_with(SUMMARY_HEADER))).unwrap();
        assert!(said.content.as_deref().unwrap().ends_with("The user's latest request was among them:\nthe real request"), "{said:?}");
        assert_eq!(out.last(), messages.last());
    }
    /// What stage 0 trims of an old tool output is kept whole on disk, and the trimmed output says where: the model reads it back instead of
    /// running the command or the search again.
    #[test]
    fn a_trimmed_output_says_where_all_of_it_is() {
        let mut messages = conversation(12);
        let long: String = (0..400).map(|line| format!("result line {line}\n")).collect();
        let at = messages.iter().position(|message| message.role == "tool").unwrap() + 4 * 4;
        messages[at].content = Some(long.clone());
        assert!(trim_tool_outputs(&mut messages, usize::MAX, false, false) > 0);
        let trimmed = messages[at].content.clone().unwrap();
        assert!(trimmed.contains("trimmed by compaction"), "{trimmed}");
        let file = trimmed.split("all of it is in ").nth(1).and_then(|rest| rest.split(": read the part").next()).expect("names the file");
        assert_eq!(std::fs::read_to_string(file).unwrap(), long);
    }

    #[test]
    fn lean_checkpoint_preserves_app_facts_before_user_and_first_request() {
        let facts1 = crate::prompt::app_facts("2026-12-16 13:00", None, &[]);
        let facts2 = crate::prompt::app_facts("2026-12-16 13:05", None, &[]);
        let mut wake = Message::text("user", "background job finished");
        wake.notice = Some(Vec::new());
        let messages = vec![
            Message::text("system", "sys"),
            Message::text("user", &facts1),
            Message::text("user", "first request"),
            Message::text("assistant", "first reply"),
            Message::text("user", "middle request"),
            Message::text("assistant", "middle reply"),
            Message::text("system", &facts2),
            Message::text("user", "latest request"),
            wake,
            Message::text("assistant", "working"),
        ];
        let out = apply_lean_checkpoint(&messages, "checkpoint body");
        assert_eq!(out[0].content.as_deref(), Some("sys"));
        assert_eq!(out[1].content.as_deref(), Some(facts1.as_str()));
        assert_eq!(out[2].content.as_deref(), Some("first request"));
        assert!(out[3].content.as_deref().unwrap().starts_with(SUMMARY_HEADER));
        assert!(out.iter().any(|m| m.content.as_deref() == Some(facts2.as_str())));
        assert!(out.iter().any(|m| m.content.as_deref() == Some("latest request")));
        assert!(!out.iter().any(|m| m.content.as_deref() == Some("middle request")));
    }

    #[test]
    fn latest_request_ignores_wake_notices() {
        let mut wake = Message::text("user", "timer woke");
        wake.notice = Some(Vec::new());
        let going = vec![Message::text("user", "real task"), wake];
        let staying = vec![Message::text("assistant", "done")];
        let note = latest_request(&going, &staying);
        assert!(note.contains("real task") && !note.contains("timer woke"), "{note}");
    }
}
