use regex::{Regex, RegexBuilder};

use super::matcher::{
    apply_common_option, compile_url_pattern, find_unescaped_slash, split_network_rule,
    split_options, NetworkCondition, RuleIndex,
};

const REGEX_SIZE_LIMIT: usize = 256 * 1024;
const REGEX_DFA_SIZE_LIMIT: usize = 256 * 1024;

#[derive(Debug)]
enum ParamMatcher {
    /// `$removeparam` без значения — удаляет все query-параметры (или в `@@` отменяет все правила).
    All,
    /// `$removeparam=utm_source` или инверсия `$removeparam=~id`.
    Exact { name: String, inverted: bool },
    /// `$removeparam=/^utm_/i` или инверсия `$removeparam=~/^id=/`.
    Regex { re: Regex, inverted: bool },
}

impl ParamMatcher {
    fn parse(raw_val: Option<&str>) -> Option<Self> {
        let Some(val) = raw_val.map(str::trim) else {
            return Some(Self::All);
        };
        if val.is_empty() {
            return Some(Self::All);
        }

        let (inverted, body) = match val.strip_prefix('~') {
            Some(rest) => (true, rest),
            None => (false, val),
        };
        if body.is_empty() {
            return None;
        }

        if let Some(after_open) = body.strip_prefix('/') {
            let close_rel = find_unescaped_slash(after_open, 0)?;
            let pattern_raw = &after_open[..close_rel];
            if pattern_raw.is_empty() {
                return None;
            }
            let flags = &after_open[close_rel + 1..];
            let re = compile_param_regex(pattern_raw, flags)?;
            return Some(Self::Regex { re, inverted });
        }

        Some(Self::Exact {
            name: body.to_string(),
            inverted,
        })
    }

    fn matches_param(&self, raw_pair: &str, raw_key: &str, decoded_key: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Exact { name, inverted } => {
                let hit = raw_key == name || decoded_key.is_some_and(|dk| dk == name);
                if *inverted {
                    !hit
                } else {
                    hit
                }
            }
            Self::Regex { re, inverted } => {
                let hit = re.is_match(raw_pair);
                if *inverted {
                    !hit
                } else {
                    hit
                }
            }
        }
    }

    fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    fn requires_explicit_scope(&self) -> bool {
        match self {
            Self::All => true,
            Self::Exact { inverted, .. } | Self::Regex { inverted, .. } => *inverted,
        }
    }
}

#[derive(Debug)]
struct RemoveParamRule {
    cond: NetworkCondition,
    matchers: Vec<ParamMatcher>,
}

/// Движок правил `$removeparam=` (uBO / AdGuard): вырезает трекинг- и рекламные query-параметры
/// с сохранением исходного кодирования нетронутых параметров и поддержкой `@@`-исключений.
#[derive(Debug, Default)]
pub struct RemoveParamEngine {
    rules: Vec<RemoveParamRule>,
    rule_index: RuleIndex,
    exceptions: Vec<RemoveParamRule>,
    exception_index: RuleIndex,
}

impl RemoveParamEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Пытается распарсить строку фильтр-листа как правило или исключение `$removeparam`.
    /// Возвращает `true`, если правило принято в индекс.
    pub fn add_rule_line(&mut self, line: &str) -> bool {
        if !contains_ascii_ignore_case(line, "removeparam") {
            return false;
        }
        let Some((is_exception, pattern_str, options_str)) = split_network_rule(line) else {
            return false;
        };

        let opts = split_options(options_str);
        let mut cond = NetworkCondition::default();
        let mut matchers = Vec::new();

        for opt in opts {
            if opt.eq_ignore_ascii_case("removeparam") {
                matchers.push(ParamMatcher::All);
                continue;
            }
            if opt.len() > 12
                && opt
                    .as_bytes()
                    .get(..12)
                    .is_some_and(|b| b.eq_ignore_ascii_case(b"removeparam="))
            {
                let Some(m) = ParamMatcher::parse(Some(&opt[12..])) else {
                    return false;
                };
                matchers.push(m);
                continue;
            }
            if !apply_common_option(&mut cond, opt) {
                return false;
            }
        }

        if matchers.is_empty() {
            return false;
        }

        let Some((url_pattern, url_host_hint)) = compile_url_pattern(pattern_str, cond.match_case)
        else {
            return false;
        };
        cond.pattern = url_pattern;
        cond.url_host_hint = url_host_hint;

        // Страховка: глобальный `$removeparam` (удалить всё) или инверсия `$removeparam=~id`
        // без явного домена/URL-паттерна снесут параметры вроде `?v=...` на всех сайтах.
        if !is_exception
            && matchers.iter().any(ParamMatcher::requires_explicit_scope)
            && !cond.has_explicit_scope()
        {
            return false;
        }

        let rule = RemoveParamRule { cond, matchers };
        if is_exception {
            let idx = self.exceptions.len();
            self.exception_index.insert(idx, &rule.cond);
            self.exceptions.push(rule);
        } else {
            let idx = self.rules.len();
            self.rule_index.insert(idx, &rule.cond);
            self.rules.push(rule);
        }

        true
    }

    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    pub fn exception_count(&self) -> usize {
        self.exceptions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Применяет `$removeparam`-правила к URL.
    /// Возвращает `Some((cleaned_url, removed_count))`, только если хотя бы один параметр удалён.
    pub fn apply(
        &self,
        url: &str,
        url_host: &str,
        source_host: &str,
        resource_type: &str,
    ) -> Option<(String, usize)> {
        if self.rules.is_empty() {
            return None;
        }

        let (base, query, fragment) = split_url_query(url)?;
        if query.is_empty() {
            return None;
        }

        let mut rule_cands = Vec::new();
        self.rule_index
            .collect_candidates(url_host, source_host, &mut rule_cands);
        if rule_cands.is_empty() {
            return None;
        }

        let mut matched_rules: Vec<&RemoveParamRule> = Vec::new();
        for idx in rule_cands {
            let rule = &self.rules[idx];
            if rule.cond.matches(url, url_host, source_host, resource_type) {
                matched_rules.push(rule);
            }
        }
        if matched_rules.is_empty() {
            return None;
        }

        let mut exc_cands = Vec::new();
        let mut matched_exceptions: Vec<&RemoveParamRule> = Vec::new();
        if !self.exceptions.is_empty() {
            self.exception_index
                .collect_candidates(url_host, source_host, &mut exc_cands);
            for idx in exc_cands {
                let exc = &self.exceptions[idx];
                if exc.cond.matches(url, url_host, source_host, resource_type) {
                    matched_exceptions.push(exc);
                }
            }
        }

        let has_global_exception = matched_exceptions
            .iter()
            .any(|exc| exc.matchers.iter().any(ParamMatcher::is_all));

        if has_global_exception {
            matched_rules.retain(|r| r.cond.important);
            if matched_rules.is_empty() {
                return None;
            }
        }

        let mut kept: Vec<&str> = Vec::new();
        let mut removed = 0usize;

        for raw_pair in query.split('&') {
            if raw_pair.is_empty() {
                let strip_all = matched_rules
                    .iter()
                    .any(|r| r.matchers.iter().any(ParamMatcher::is_all));
                if strip_all {
                    removed += 1;
                } else {
                    kept.push(raw_pair);
                }
                continue;
            }

            let raw_key = raw_pair.split_once('=').map(|(k, _)| k).unwrap_or(raw_pair);
            let decoded_key = percent_decode_if_needed(raw_key);

            let mut matched_important = false;
            let mut matched_normal = false;
            for rule in &matched_rules {
                if rule
                    .matchers
                    .iter()
                    .any(|m| m.matches_param(raw_pair, raw_key, decoded_key.as_deref()))
                {
                    if rule.cond.important {
                        matched_important = true;
                        break;
                    }
                    matched_normal = true;
                }
            }

            let should_remove = if matched_important {
                true
            } else if matched_normal {
                let protected = matched_exceptions.iter().any(|exc| {
                    exc.matchers
                        .iter()
                        .any(|m| m.matches_param(raw_pair, raw_key, decoded_key.as_deref()))
                });
                !protected
            } else {
                false
            };

            if should_remove {
                removed += 1;
            } else {
                kept.push(raw_pair);
            }
        }

        if removed == 0 {
            return None;
        }

        let mut out = String::with_capacity(url.len());
        out.push_str(base);
        if !kept.is_empty() {
            out.push('?');
            for (i, pair) in kept.iter().enumerate() {
                if i > 0 {
                    out.push('&');
                }
                out.push_str(pair);
            }
        }
        out.push_str(fragment);
        Some((out, removed))
    }
}

fn compile_param_regex(pattern_raw: &str, flags: &str) -> Option<Regex> {
    let mut case_insensitive = false;
    let mut multi_line = false;
    let mut dot_matches_new_line = false;

    for ch in flags.chars() {
        match ch {
            'i' | 'I' => case_insensitive = true,
            'm' | 'M' => multi_line = true,
            's' | 'S' => dot_matches_new_line = true,
            'g' | 'G' | 'u' | 'U' => {}
            _ => return None,
        }
    }

    let unescaped = pattern_raw.replace(r"\/", "/");
    RegexBuilder::new(&unescaped)
        .case_insensitive(case_insensitive)
        .multi_line(multi_line)
        .dot_matches_new_line(dot_matches_new_line)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .ok()
}

fn split_url_query(url: &str) -> Option<(&str, &str, &str)> {
    let (before_hash, fragment) = match url.find('#') {
        Some(idx) => (&url[..idx], &url[idx..]),
        None => (url, ""),
    };
    let q_idx = before_hash.find('?')?;
    Some((&before_hash[..q_idx], &before_hash[q_idx + 1..], fragment))
}

fn percent_decode_if_needed(raw: &str) -> Option<String> {
    if !raw.contains('%') {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removeparam_strips_exact_regex_inverted_and_preserves_encoding_and_fragment() {
        let mut eng = RemoveParamEngine::new();
        assert!(eng.add_rule_line("$removeparam=/^utm_/i"));
        assert!(eng.add_rule_line("||example.org^$removeparam=fbclid"));
        assert!(eng.add_rule_line("||strict.test/play$removeparam=~id"));
        assert!(eng.add_rule_line("||clean-all.test^$removeparam"));

        // 1. Regex + exact + сохранение фрагмента и нетронутого percent-encoding
        let url = "https://example.org/watch?v=a%2Fb&UTM_Source=ad&fbclid=123&utm_medium=cpc#t=10";
        let (cleaned, cnt) = eng
            .apply(url, "example.org", "example.org", "document")
            .expect("должен вырезать трекинг-параметры");
        assert_eq!(cnt, 3);
        assert_eq!(cleaned, "https://example.org/watch?v=a%2Fb#t=10");

        // 2. Инверсия `~id` оставляет только `id`
        let inv = eng
            .apply(
                "https://strict.test/play?id=42&ref=banner&click=9",
                "strict.test",
                "strict.test",
                "document",
            )
            .expect("должен оставить только id");
        assert_eq!(inv, ("https://strict.test/play?id=42".to_string(), 2));

        // 3. Пустой `$removeparam` чистит всю query-строку
        let all = eng
            .apply(
                "https://clean-all.test/page?a=1&b=2#sec",
                "clean-all.test",
                "clean-all.test",
                "document",
            )
            .expect("должен убрать все параметры");
        assert_eq!(all, ("https://clean-all.test/page#sec".to_string(), 2));

        // 4. URL без совпадений возвращает None
        assert!(eng
            .apply(
                "https://example.org/watch?v=clean",
                "example.org",
                "example.org",
                "document"
            )
            .is_none());
    }

    #[test]
    fn removeparam_respects_specific_and_global_exceptions_plus_important() {
        let mut eng = RemoveParamEngine::new();
        assert!(eng.add_rule_line("$removeparam=/^utm_/"));
        assert!(eng.add_rule_line("$removeparam=fbclid"));
        assert!(eng.add_rule_line("$removeparam=forced_ad,important"));
        assert!(eng.add_rule_line("@@||keep-utm.test^$removeparam=utm_source"));
        assert!(eng.add_rule_line("@@||bypass.test^$removeparam"));

        // Частичное исключение защищает только utm_source, но режет utm_campaign и fbclid
        let (res1, cnt1) = eng
            .apply(
                "https://keep-utm.test/p?utm_source=ok&utm_campaign=bad&fbclid=1",
                "keep-utm.test",
                "keep-utm.test",
                "document",
            )
            .unwrap();
        assert_eq!(cnt1, 2);
        assert_eq!(res1, "https://keep-utm.test/p?utm_source=ok");

        // Глобальное `@@...$removeparam` отменяет обычные правила, но не `important`
        let (res2, cnt2) = eng
            .apply(
                "https://bypass.test/p?utm_source=keep&fbclid=keep&forced_ad=drop",
                "bypass.test",
                "bypass.test",
                "document",
            )
            .unwrap();
        assert_eq!(cnt2, 1);
        assert_eq!(res2, "https://bypass.test/p?utm_source=keep&fbclid=keep");
    }

    #[test]
    fn removeparam_rejects_unscoped_strip_all_and_inverted_rules() {
        let mut eng = RemoveParamEngine::new();
        assert!(!eng.add_rule_line("$removeparam"));
        assert!(!eng.add_rule_line("*$removeparam=~id"));
        assert!(!eng.add_rule_line("$removeparam,app=com.android.browser"));
        assert!(eng.add_rule_line("||scoped.test^$removeparam"));
        assert!(eng.add_rule_line("$removeparam=~id,domain=scoped.test"));
        assert!(eng.add_rule_line("$removeparam=fbclid"));
        assert_eq!(eng.rule_count(), 3);
    }
}
