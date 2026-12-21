use xa_skill_sdk::CoreDynamicTriggersRequest;

use crate::config::Profile;

fn is_ignored_char(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '，' | '。'
                | '！'
                | '？'
                | '、'
                | '；'
                | '：'
                | ','
                | '.'
                | '!'
                | '?'
                | '~'
                | '～'
                | '…'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '"'
                | '\''
        )
}

/// Characterwise normalization used for trigger validation and deduplication.
pub fn normalize_trigger(input: &str) -> String {
    input
        .chars()
        .filter(|c| !is_ignored_char(*c))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

struct NormalizedText {
    chars: Vec<char>,
    origin_ends: Vec<usize>,
}

fn normalize_with_origin(text: &str) -> NormalizedText {
    let mut chars = Vec::new();
    let mut origin_ends = Vec::new();
    for (byte_idx, ch) in text.char_indices() {
        if is_ignored_char(ch) {
            continue;
        }
        let end = byte_idx + ch.len_utf8();
        for lower in ch.to_lowercase() {
            chars.push(lower);
            origin_ends.push(end);
        }
    }
    NormalizedText { chars, origin_ends }
}

fn find_chars(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn trim_query(text: &str) -> String {
    text.trim_matches(|c: char| c.is_whitespace() || is_ignored_char(c))
        .to_string()
}

pub struct TriggerMatch<'a> {
    pub profile: &'a Profile,
    pub remainder: String,
    #[allow(dead_code)]
    pub starts_at_beginning: bool,
}

/// Match the best profile trigger (longest wins, then earliest position).
///
/// When `prefix_only` is true only triggers starting at the first spoken character match,
/// which is used to detect explicit role switches inside an active conversation.
pub fn match_profile<'a>(
    text: &str,
    profiles: &'a [Profile],
    prefix_only: bool,
) -> Option<TriggerMatch<'a>> {
    let normalized = normalize_with_origin(text);
    if normalized.chars.is_empty() {
        return None;
    }

    let mut best: Option<(&'a Profile, Vec<char>, usize)> = None;
    for profile in profiles {
        for trigger in &profile.triggers {
            let trigger_chars: Vec<char> = normalize_trigger(trigger).chars().collect();
            let Some(position) = find_chars(&normalized.chars, &trigger_chars) else {
                continue;
            };
            if prefix_only && position != 0 {
                continue;
            }
            let replace = match &best {
                None => true,
                Some((_, best_trigger, best_pos)) => {
                    trigger_chars.len() > best_trigger.len()
                        || (trigger_chars.len() == best_trigger.len() && position < *best_pos)
                }
            };
            if replace {
                best = Some((profile, trigger_chars, position));
            }
        }
    }

    let (profile, trigger_chars, position) = best?;
    let end_char = position + trigger_chars.len() - 1;
    let end_byte = normalized.origin_ends[end_char];
    let remainder = trim_query(&text[end_byte..]);
    Some(TriggerMatch {
        profile,
        remainder,
        starts_at_beginning: position == 0,
    })
}

pub fn find_profile<'a>(profiles: &'a [Profile], profile_id: &str) -> Option<&'a Profile> {
    profiles.iter().find(|profile| profile.id == profile_id)
}

pub fn collect_dynamic_triggers(profiles: &[Profile]) -> CoreDynamicTriggersRequest {
    let mut keywords = Vec::new();
    for profile in profiles {
        for trigger in &profile.triggers {
            let trigger = trigger.trim();
            if !trigger.is_empty() && !keywords.iter().any(|existing: &String| existing == trigger)
            {
                keywords.push(trigger.to_string());
            }
        }
    }
    CoreDynamicTriggersRequest {
        keywords,
        regex: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;

    fn profile(id: &str, name: &str, triggers: &[&str]) -> Profile {
        Profile {
            id: id.to_string(),
            name: name.to_string(),
            triggers: triggers.iter().map(|s| s.to_string()).collect(),
            provider: ProviderKind::Xiaozhi,
            duplex_mode: crate::config::DuplexMode::Half,
            continuous: true,
            session_timeout_secs: 30,
            model: String::new(),
            voice: String::new(),
            instructions: String::new(),
            xiaozhi: None,
        }
    }

    #[test]
    fn longest_trigger_wins() {
        let profiles = vec![
            profile("doubao", "豆包", &["我找豆包"]),
            profile("helper", "豆包助手", &["我找豆包助手"]),
        ];
        let found = match_profile("我找豆包助手你好", &profiles, false).unwrap();
        assert_eq!(found.profile.id, "helper");
        assert_eq!(found.remainder, "你好");
        assert!(found.starts_at_beginning);
    }

    #[test]
    fn strips_spaces_and_punctuation_around_trigger() {
        let profiles = vec![profile("zhaoyun", "赵云", &["我找赵云"])];
        let found = match_profile("  我找 赵云，今天天气怎么样？ ", &profiles, false).unwrap();
        assert_eq!(found.profile.id, "zhaoyun");
        assert_eq!(found.remainder, "今天天气怎么样");
        assert!(found.starts_at_beginning);
    }

    #[test]
    fn prefix_only_ignores_trigger_in_middle() {
        let profiles = vec![profile("zhaoyun", "赵云", &["我找赵云"])];
        assert!(match_profile("请问我找赵云", &profiles, true).is_none());
        let found = match_profile("请问我找赵云", &profiles, false).unwrap();
        assert_eq!(found.profile.id, "zhaoyun");
        assert!(!found.starts_at_beginning);
        assert_eq!(found.remainder, "");
    }

    #[test]
    fn empty_remainder_stays_empty() {
        let profiles = vec![profile("monkey", "猴哥", &["我找猴哥"])];
        let found = match_profile("我找猴哥！", &profiles, false).unwrap();
        assert_eq!(found.remainder, "");
    }

    #[test]
    fn case_and_spaces_are_normalized() {
        let profiles = vec![profile("zhao", "Zhao", &["Hey Zhao"])];
        let found = match_profile("hey, ZHAO! hello", &profiles, false).unwrap();
        assert_eq!(found.profile.id, "zhao");
        assert_eq!(found.remainder, "hello");
    }

    #[test]
    fn collects_unique_trimmed_keywords() {
        let profiles = vec![
            profile("a", "A", &["我找A", " 我找A ", "找A"]),
            profile("b", "B", &["我找B"]),
        ];
        let triggers = collect_dynamic_triggers(&profiles);
        assert_eq!(triggers.keywords, vec!["我找A", "找A", "我找B"]);
    }
}
