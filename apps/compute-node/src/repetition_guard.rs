//! Text repetition guard adapted from dsh-loop-detector (MIT).
//!
//! Upstream: viego-qiin/dsh-loop-detector, commit
//! 9833097a205f2fff62acdf0ce91501e9960c3550, src/detector.ts.
//! Attribution/license: docs/platform-node/third-party/dsh-loop-detector-LICENSE.txt.
//!
//! Only the three pure text detectors are adapted. No DSH events, automatic
//! retries, steering, token estimates, or output text are included in a hit.
//! Windows and offsets count Unicode scalar values rather than UTF-16 units.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::Serialize;

const WINDOW_CHARS: usize = 16_384;
const CHECK_EVERY: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Channel {
    Text,
    Reasoning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Periodic,
    Ngram,
    Anchor,
}

/// Diagnostic metadata only; never retain the user's generated passage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Hit {
    pub channel: Channel,
    pub kind: Kind,
    pub period_chars: usize,
    pub repeat_count: usize,
    pub observed_chars: u64,
    pub in_code_fence: bool,
}

#[derive(Default)]
pub(super) struct Guard {
    text: TextChannelState,
    reasoning: TextChannelState,
    hit: Option<Hit>,
}

impl Guard {
    /// The first match is returned once. Its location is independent of how an
    /// SSE producer splits this channel's text into nonempty deltas.
    pub fn feed(&mut self, channel: Channel, delta: &str) -> Option<Hit> {
        if self.hit.is_some() {
            return None;
        }
        let state = match channel {
            Channel::Text => &mut self.text,
            Channel::Reasoning => &mut self.reasoning,
        };
        for ch in delta.chars() {
            state.observed = state.observed.saturating_add(1);
            if channel == Channel::Text && state.fence.feed(ch) && state.fence.marker.is_none() {
                // Protect a completed fixture from retrospective n-gram
                // matches while it leaves the short detector window. Keep
                // the text itself: clearing at fence boundaries would hide
                // loops which repeat an entire prose-plus-code block.
                state.code_grace_until = state.observed.saturating_add(2048);
            }
            state.tail.push_back(ch);
            if state.tail.len() > WINDOW_CHARS {
                state.tail.pop_front();
            }
            // Use monotonically increasing input progress, not the bounded
            // window's length (which stops growing when it becomes full).
            if state.observed.is_multiple_of(CHECK_EVERY) {
                if let Some(hit) = state.check(channel) {
                    self.hit = Some(hit.clone());
                    return Some(hit);
                }
            }
        }
        None
    }

    /// Inspect the remaining suffix at EOS even when it is shorter than one
    /// scan step. Call only when the logical generation has actually ended.
    pub fn finish(&mut self) -> Option<Hit> {
        if self.hit.is_some() {
            return None;
        }
        for (channel, state) in [
            (Channel::Reasoning, &self.reasoning),
            (Channel::Text, &self.text),
        ] {
            if let Some(hit) = state.check(channel) {
                self.hit = Some(hit.clone());
                return Some(hit);
            }
        }
        None
    }

    pub fn hit(&self) -> Option<&Hit> {
        self.hit.as_ref()
    }
}

#[derive(Default)]
struct TextChannelState {
    tail: VecDeque<char>,
    observed: u64,
    fence: Fence,
    code_grace_until: u64,
}

impl TextChannelState {
    fn check(&self, channel: Channel) -> Option<Hit> {
        let in_code = channel == Channel::Text && self.fence.marker.is_some();
        let guarded_code =
            in_code || (channel == Channel::Text && self.observed < self.code_grace_until);
        let policy = Policy::for_channel(channel, guarded_code);
        if self.tail.len() < policy.min_chars {
            return None;
        }
        let chars: Vec<_> = self.tail.iter().copied().collect();
        let detected = detect(&chars, policy)?;
        Some(Hit {
            channel,
            kind: detected.kind,
            period_chars: detected.period,
            repeat_count: detected.repeats,
            observed_chars: self.observed,
            in_code_fence: in_code,
        })
    }
}

/// A deliberately small fenced-code tracker, not a Markdown renderer. It
/// recognizes line-start triple backticks/tildes with up to three spaces.
#[derive(Default)]
struct Fence {
    marker: Option<char>,
    candidate: Option<char>,
    run: usize,
    spaces: usize,
    prefix_done: bool,
}

impl Fence {
    fn feed(&mut self, ch: char) -> bool {
        if ch == '\n' {
            self.candidate = None;
            self.run = 0;
            self.spaces = 0;
            self.prefix_done = false;
            return false;
        }
        if self.prefix_done {
            return false;
        }
        if ch == ' ' && self.run == 0 && self.spaces < 3 {
            self.spaces += 1;
            return false;
        }
        if !matches!(ch, '`' | '~')
            || self.marker.is_some_and(|marker| marker != ch)
            || self.candidate.is_some_and(|marker| marker != ch)
        {
            self.prefix_done = true;
            return false;
        }
        self.candidate = Some(ch);
        self.run += 1;
        if self.run == 3 {
            self.marker = if self.marker.is_some() {
                None
            } else {
                Some(ch)
            };
            self.prefix_done = true;
            return true;
        }
        false
    }
}

#[derive(Clone, Copy)]
struct Policy {
    min_chars: usize,
    period_repeats: usize,
    ngram_repeats: usize,
    anchor_repeats: usize,
}

impl Policy {
    const UPSTREAM: Self = Self {
        min_chars: 32,
        period_repeats: 4,
        ngram_repeats: 3,
        anchor_repeats: 2,
    };

    fn for_channel(channel: Channel, in_code: bool) -> Self {
        if in_code {
            // Legitimate generated fixtures/configs often repeat code lines.
            // Keep protection for sustained code loops, with higher thresholds.
            Self {
                min_chars: 2048,
                period_repeats: 32,
                ngram_repeats: 32,
                anchor_repeats: 4,
            }
        } else if channel == Channel::Text {
            Self {
                min_chars: 512,
                period_repeats: 8,
                ngram_repeats: 6,
                anchor_repeats: 3,
            }
        } else {
            Self {
                min_chars: 128,
                ..Self::UPSTREAM
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Detected {
    kind: Kind,
    period: usize,
    repeats: usize,
}

fn meaningful(unit: &[char]) -> bool {
    // Unicode letters/numbers (including Han) are sufficient evidence. Pure
    // symbols, separators, whitespace and single-character scribbles are not.
    let distinct: HashSet<_> = unit.iter().copied().collect();
    distinct.len() >= 2
        && unit.iter().filter(|ch| ch.is_alphanumeric()).count() * 10 >= unit.len() * 3
}

fn detect(text: &[char], policy: Policy) -> Option<Detected> {
    if text.len() < policy.min_chars {
        return None;
    }
    periodic(text, policy.period_repeats)
        .or_else(|| ngram(text, policy.ngram_repeats))
        .or_else(|| anchor(text, policy.anchor_repeats))
}

fn periodic(text: &[char], repeats: usize) -> Option<Detected> {
    let max = 256.min(text.len() / repeats);
    for period in 8..=max {
        let tail = &text[text.len() - period * repeats..];
        let unit = &tail[..period];
        if meaningful(unit) && tail.chunks_exact(period).all(|chunk| chunk == unit) {
            return Some(Detected {
                kind: Kind::Periodic,
                period,
                repeats,
            });
        }
    }
    None
}

fn ngram(text: &[char], repeats: usize) -> Option<Detected> {
    const SIZE: usize = 64;
    let window = &text[text.len().saturating_sub(2048)..];
    if window.len() < SIZE {
        return None;
    }
    let mut counts: HashMap<&[char], usize> = HashMap::new();
    for offset in (0..=window.len() - SIZE).step_by(16) {
        let unit = &window[offset..offset + SIZE];
        if !meaningful(unit) {
            continue;
        }
        let count = counts.entry(unit).or_default();
        *count += 1;
        if *count >= repeats {
            return Some(Detected {
                kind: Kind::Ngram,
                period: SIZE,
                repeats: *count,
            });
        }
    }
    None
}

fn anchor(text: &[char], repeats: usize) -> Option<Detected> {
    const SIZE: usize = 512;
    let window = &text[text.len().saturating_sub(8192)..];
    if window.len() < SIZE * repeats {
        return None;
    }
    let unit = &window[window.len() - SIZE..];
    if !meaningful(unit) {
        return None;
    }
    let mut count = 1;
    let mut end = window.len() - SIZE;
    let mut nearest = None;
    while end >= SIZE {
        let Some(offset) = window[..end].windows(SIZE).rposition(|part| part == unit) else {
            break;
        };
        nearest.get_or_insert(offset);
        count += 1;
        if count >= repeats {
            let mut extended = SIZE;
            let mut left = nearest.unwrap();
            let mut right = window.len() - SIZE;
            while left > 0 && right > 0 && window[left - 1] == window[right - 1] {
                extended += 1;
                left -= 1;
                right -= 1;
            }
            return Some(Detected {
                kind: Kind::Anchor,
                period: extended,
                repeats: count,
            });
        }
        end = offset;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    fn varied(rounds: usize) -> String {
        let words = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
        ];
        (0..rounds)
            .map(|i| format!("{i} {} ", words[i % words.len()]))
            .collect()
    }

    fn stream(text: &str, chunk_chars: usize, channel: Channel) -> Option<Hit> {
        let mut guard = Guard::default();
        let chars = chars(text);
        for chunk in chars.chunks(chunk_chars) {
            let chunk: String = chunk.iter().collect();
            if let Some(hit) = guard.feed(channel, &chunk) {
                return Some(hit);
            }
        }
        guard.finish()
    }

    #[test]
    fn upstream_english_periodic() {
        let hit = periodic(&chars(&"abcdefgh".repeat(20)), 4).unwrap();
        assert_eq!(hit.kind, Kind::Periodic);
        assert_eq!(hit.period, 8);
    }

    #[test]
    fn upstream_chinese_periodic() {
        assert!(periodic(&chars(&"这是一段重复的测试文本。".repeat(12)), 4).is_some());
    }

    #[test]
    fn upstream_repeating_code_is_detected_by_pure_core() {
        assert!(periodic(&chars(&"  console.log(values[index])\n".repeat(20)), 4).is_some());
    }

    #[test]
    fn upstream_symbol_separators_are_ignored() {
        for text in ["-".repeat(200), "|:---|:---|".repeat(20), "=".repeat(400)] {
            assert!(detect(&chars(&text), Policy::UPSTREAM).is_none());
        }
    }

    #[test]
    fn upstream_normal_prose_is_not_a_loop() {
        let text = "在软件工程中，重复代码是一种常见的坏味道。它让修改一处逻辑需要同时改动多个位置，也让阅读者难以判断哪一份才是权威实现。更麻烦的是，重复往往随时间漂移，两份副本渐渐产生细微差异，缺陷就藏在这些差异里。因此重构时常先提取公共函数，再用小步验证确保行为不变。不过抽象本身也有成本：过早抽象会让代码难以理解。";
        assert!(detect(&chars(text), Policy::UPSTREAM).is_none());
    }

    #[test]
    fn upstream_short_input_is_ignored() {
        assert!(detect(&chars("abc"), Policy::UPSTREAM).is_none());
        assert!(detect(&chars(&"abcdefgh".repeat(3)), Policy::UPSTREAM).is_none());
    }

    #[test]
    fn upstream_ngram_detects_three_aligned_blocks_with_separators() {
        let block =
            "a varied repeated passage with enough letters to occupy a whole 64 character block; ";
        let block: String = block.chars().take(64).collect();
        let text = format!("{block}{}{block}{}{block}", "\n".repeat(16), "!".repeat(16));
        assert_eq!(ngram(&chars(&text), 3).unwrap().kind, Kind::Ngram);
    }

    #[test]
    fn upstream_ngram_does_not_match_only_two_copies() {
        let block: String = varied(10).chars().take(64).collect();
        assert!(ngram(&chars(&format!("{block}{}{block}", "!".repeat(16))), 3).is_none());
    }

    #[test]
    fn upstream_anchor_detects_two_long_copies() {
        let segment = varied(60);
        let text = format!("{segment}中间插一句完全不同的话。{segment}");
        assert_eq!(anchor(&chars(&text), 2).unwrap().kind, Kind::Anchor);
    }

    #[test]
    fn upstream_anchor_does_not_match_varied_text() {
        assert!(anchor(&chars(&varied(60)), 2).is_none());
    }

    #[test]
    fn short_chinese_clauses_without_spaces_are_detected() {
        let hit = stream(&"继续。".repeat(100), 1, Channel::Reasoning).unwrap();
        assert_eq!(hit.channel, Channel::Reasoning);
        assert_eq!(hit.kind, Kind::Periodic);
    }

    #[test]
    fn stream_chunk_boundaries_do_not_change_first_hit() {
        let text = format!(
            "{}{}{}",
            varied(50),
            "接下来我们继续分析。".repeat(100),
            varied(80)
        );
        let expected = stream(&text, 1, Channel::Reasoning).unwrap();
        for chunk in [8, 64, 8192, text.chars().count()] {
            assert_eq!(
                stream(&text, chunk, Channel::Reasoning),
                Some(expected.clone())
            );
        }
    }

    #[test]
    fn text_channel_chunk_boundaries_are_equal_too() {
        let text = "这是一段反复生成而且没有新信息的内容。".repeat(100);
        let expected = stream(&text, 1, Channel::Text).unwrap();
        assert_eq!(
            stream(&text, text.chars().count(), Channel::Text),
            Some(expected)
        );
    }

    #[test]
    fn scanning_continues_after_retained_tail_is_full() {
        let prefix = varied(4000);
        assert!(prefix.chars().count() > WINDOW_CHARS * 2);
        let prefix_chars = prefix.chars().count() as u64;
        let text = format!("{prefix}{}", "循环开始以后没有任何新进展。".repeat(100));
        let hit = stream(&text, 8192, Channel::Reasoning).unwrap();
        assert!(hit.observed_chars > prefix_chars);
    }

    #[test]
    fn unicode_slices_and_combining_characters_are_safe() {
        let text = "这个步骤重复了👩🏽‍💻和组合字符e\u{301}，没有新的结果。".repeat(80);
        let expected = stream(&text, 1, Channel::Reasoning).unwrap();
        assert_eq!(stream(&text, 37, Channel::Reasoning), Some(expected));
    }

    #[test]
    fn channels_do_not_combine_to_create_a_hit() {
        let mut guard = Guard::default();
        let half = "接下来继续分析。".repeat(8);
        assert!(guard.feed(Channel::Reasoning, &half).is_none());
        assert!(guard.feed(Channel::Text, &half).is_none());
        assert!(guard.finish().is_none());
        assert!(guard.feed(Channel::Reasoning, &half.repeat(4)).is_some());
    }

    #[test]
    fn normal_numbered_list_and_code_fixtures_remain_available() {
        let list: String = (0..100)
            .map(|i| format!("{i}. 为第{i}个用户生成唯一编号与配置值value_{i}。\n"))
            .collect();
        assert!(stream(&list, 1, Channel::Text).is_none());
        for fence in ["```", "~~~"] {
            let code = format!(
                "{fence}javascript\n{}{fence}\n以下是代码说明。",
                "console.log(values[index]);\n".repeat(30)
            );
            assert!(stream(&code, 1, Channel::Text).is_none());
        }
    }

    #[test]
    fn sustained_loop_inside_code_is_still_detected() {
        let text = format!(
            "```javascript\n{}",
            "console.log(values[index]);\n".repeat(300)
        );
        let hit = stream(&text, 64, Channel::Text).unwrap();
        assert!(hit.in_code_fence);
    }

    #[test]
    fn repeated_prose_and_code_blocks_do_not_reset_detection() {
        let block = "下面打印当前值，不再进行任何新的工作。\n```js\nconsole.log(value);\n```\n";
        let text = block.repeat(100);
        let expected = stream(&text, 1, Channel::Text).unwrap();
        assert_eq!(
            stream(&text, text.chars().count(), Channel::Text),
            Some(expected)
        );
    }

    #[test]
    fn eos_inspects_an_incomplete_scan_step_and_hit_latches() {
        let mut guard = Guard::default();
        let text = "abcdefgh".repeat(17);
        // The repeated suffix starts after the previous scan and ends before
        // the next one. EOS must inspect it without waiting for more text.
        let mut guard_before_eos = Guard::default();
        let prefix: String = varied(20).chars().take(128).collect();
        assert!(guard_before_eos.feed(Channel::Reasoning, &prefix).is_none());
        assert!(guard_before_eos
            .feed(Channel::Reasoning, &"abcdefgh".repeat(4))
            .is_none());
        let hit = guard_before_eos.finish().unwrap();
        assert_eq!(hit.channel, Channel::Reasoning);
        assert!(guard_before_eos.hit().is_some());
        assert!(guard_before_eos
            .feed(Channel::Text, &text.repeat(10))
            .is_none());
        assert!(guard_before_eos.finish().is_none());
        assert!(guard.feed(Channel::Reasoning, &text.repeat(10)).is_some());
        assert!(guard.feed(Channel::Reasoning, &text).is_none());
    }

    #[test]
    fn retained_memory_is_bounded_and_metadata_contains_no_text() {
        let mut guard = Guard::default();
        guard.feed(Channel::Text, &varied(5000));
        assert!(guard.text.tail.len() <= WINDOW_CHARS);
        let hit = guard
            .feed(Channel::Reasoning, &"接下来继续分析。".repeat(100))
            .unwrap();
        let value = serde_json::to_value(hit).unwrap();
        assert_eq!(value["channel"], "reasoning");
        assert!(!value.as_object().unwrap().contains_key("evidence"));
        assert!(!value.to_string().contains("接下来"));
    }
}
