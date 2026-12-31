use std::collections::HashMap;

use regex::{Regex, RegexBuilder};

use crate::passthrough::domain_matches;

const REGEX_SIZE_LIMIT: usize = 256 * 1024;
const REGEX_DFA_SIZE_LIMIT: usize = 256 * 1024;

/// Скомпилированный матчер URL-паттерна из правил uBO / AdGuard (`||domain^`, `*`, `|`, `/regex/`).
#[derive(Debug, Default)]
pub enum UrlPattern {
    #[default]
    Any,
    Regex(Regex),
}

impl UrlPattern {
    pub fn matches(&self, url: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Regex(re) => re.is_match(url),
        }
    }
}

/// Матчер доменного ограничения из `$domain=...` или префикса HTML-правила.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainMatcher {
    /// Точный домен или любой его поддомен (`example.com` -> `example.com`, `sub.example.com`).
    Suffix(String),
    /// TLD-wildcard (`kinogo.*` -> `kinogo.biz`, `s1.kinogo.la`, `kinogo.co.uk`).
    WildcardTld(String),
}

impl DomainMatcher {
    /// Парсит один домен из списка `domain=` или HTML-префикса.
    /// Возвращает `None` для неподдерживаемых конструкций (например, `/regex/` или `*foo*`),
    /// чтобы вызывающий код отклонил правило целиком, а не расширил его до глобального.
    pub fn parse(raw: &str) -> Option<Self> {
        let low = raw.trim().to_ascii_lowercase();
        let clean = low.trim_end_matches('.');
        let clean = clean.strip_prefix("www.").unwrap_or(clean);
        if clean.is_empty() || clean.contains('/') || clean.contains(' ') {
            return None;
        }

        if let Some(prefix) = clean.strip_suffix(".*") {
            if prefix.is_empty() || prefix.contains('*') || !is_valid_domain_chars(prefix) {
                return None;
            }
            return Some(Self::WildcardTld(prefix.to_string()));
        }

        if clean.contains('*') || !clean.contains('.') || !is_valid_domain_chars(clean) {
            return None;
        }

        Some(Self::Suffix(clean.to_string()))
    }

    pub fn matches(&self, host: &str) -> bool {
        match self {
            Self::Suffix(dom) => domain_matches(host, dom),
            Self::WildcardTld(prefix) => wildcard_tld_matches(host, prefix),
        }
    }
}

fn is_valid_domain_chars(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.' || b == b'_'
        })
}

/// Проверяет совпадение `host` с маской `<prefix>.*` (например, `kinogo.*` или `sub.kinogo.*`).
/// Требует, чтобы после `<prefix>.` шёл именно TLD (1 метка или известный 2-меточный ccTLD).
fn wildcard_tld_matches(host: &str, prefix: &str) -> bool {
    let mut cur = host;
    loop {
        if let Some(rest) = cur.strip_prefix(prefix) {
            if let Some(tld) = rest.strip_prefix('.') {
                if !tld.is_empty() && is_tld_tail(tld) {
                    return true;
                }
            }
        }
        match cur.find('.') {
            Some(idx) => {
                cur = &cur[idx + 1..];
                if cur.len() <= prefix.len() + 1 {
                    break;
                }
            }
            None => break,
        }
    }
    false
}

fn is_tld_tail(tail: &str) -> bool {
    match tail.split_once('.') {
        None => true,
        Some((first, second)) => {
            !second.contains('.')
                && second.len() == 2
                && matches!(
                    first,
                    "co" | "com" | "org" | "net" | "gov" | "edu" | "ac" | "pp" | "spb" | "msk"
                )
        }
    }
}

/// Условия применимости сетевого правила (`$domain=`, типы ресурсов, `1p`/`3p`, `important`, `match-case`).
#[derive(Debug, Default)]
pub struct NetworkCondition {
    pub pattern: UrlPattern,
    /// Доменный якорь из `||host...` для быстрого O(1)-индексирования по целевому хосту.
    pub url_host_hint: Option<String>,
    pub include_domains: Vec<DomainMatcher>,
    pub exclude_domains: Vec<DomainMatcher>,
    pub include_types: Vec<&'static str>,
    pub exclude_types: Vec<&'static str>,
    /// `Some(true)` = `$third-party`/`$3p`, `Some(false)` = `$~third-party`/`$1p`.
    pub third_party: Option<bool>,
    pub important: bool,
    pub match_case: bool,
}

impl NetworkCondition {
    /// Проверяет, подходит ли сетевой запрос под паттерн, домены, тип ресурса и `1p`/`3p`.
    pub fn matches(
        &self,
        url: &str,
        url_host: &str,
        source_host: &str,
        resource_type: &str,
    ) -> bool {
        if !self.include_types.is_empty() && !self.include_types.contains(&resource_type) {
            return false;
        }
        if !self.exclude_types.is_empty() && self.exclude_types.contains(&resource_type) {
            return false;
        }

        if let Some(want_3p) = self.third_party {
            let is_3p = is_third_party(url_host, source_host);
            if is_3p != want_3p {
                return false;
            }
        }

        if !self.include_domains.is_empty() || !self.exclude_domains.is_empty() {
            let ctx_host = if source_host.is_empty() {
                url_host
            } else {
                source_host
            };
            if !domain_list_matches(ctx_host, &self.include_domains, &self.exclude_domains) {
                return false;
            }
        }

        self.pattern.matches(url)
    }

    /// Истина, если правило имеет явное доменное или нетривиальное URL-ограничение
    /// (не может сработать на произвольном сайте).
    pub fn has_explicit_scope(&self) -> bool {
        self.url_host_hint.is_some()
            || !self.include_domains.is_empty()
            || !matches!(self.pattern, UrlPattern::Any)
    }
}

/// Разделяет сетевое правило на `(is_exception, pattern_str, options_str)`.
/// Корректно обрабатывает URL-regex вида `/^https:\/\/a\.com\/x$/$removeparam=foo`
/// и наличие `$` внутри регулярных выражений `$replace=/foo$/bar/`.
pub fn split_network_rule(line: &str) -> Option<(bool, &str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('[') {
        return None;
    }

    let (is_exception, body) = match trimmed.strip_prefix("@@") {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };

    // Отсекаем косметические и HTML-правила (`##`, `#@#`, `$$`, `$@$`, `#%#`, `#$#`, `#?#`)
    if body.contains("##")
        || body.contains("#@#")
        || body.contains("#%#")
        || body.contains("#$#")
        || body.contains("#?#")
        || body.contains("$$")
        || body.contains("$@$")
    {
        return None;
    }

    let dollar_idx = if body.starts_with('/') {
        let close_slash = find_unescaped_slash(body, 1)?;
        let rest = &body[close_slash + 1..];
        let rel = rest.find('$')?;
        close_slash + 1 + rel
    } else {
        body.find('$')?
    };

    let pattern_part = &body[..dollar_idx];
    let options_part = &body[dollar_idx + 1..];
    if options_part.is_empty() {
        return None;
    }

    Some((is_exception, pattern_part, options_part))
}

/// Разбивает строку опций после `$` по запятым, НЕ разрывая регулярные выражения
/// внутри `replace=/pat/rep/flags` и `removeparam=/pat/flags`.
pub fn split_options(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let cur_slice = &raw[start..];

        // Внутри `replace=/pat/rep/flags` нужно пропустить 2 неэкранированных `/` после открывающего.
        if let Some(after_eq) = strip_ascii_prefix(cur_slice, "replace=/") {
            let eq_offset = cur_slice.len() - after_eq.len();
            let regex_start = start + eq_offset;
            if let Some(mid) = find_unescaped_slash(raw, regex_start) {
                if let Some(end) = find_unescaped_slash(raw, mid + 1) {
                    let mut flags_end = end + 1;
                    while flags_end < bytes.len() && bytes[flags_end].is_ascii_alphabetic() {
                        flags_end += 1;
                    }
                    i = flags_end;
                    if i < bytes.len() && bytes[i] == b',' {
                        out.push(raw[start..i].trim());
                        i += 1;
                        start = i;
                        continue;
                    }
                    break;
                }
            }
            break;
        }

        // Внутри `removeparam=/pat/flags` или `removeparam=~/pat/flags` — 1 неэкранированный `/`.
        let rp_rest = strip_ascii_prefix(cur_slice, "removeparam=/")
            .or_else(|| strip_ascii_prefix(cur_slice, "removeparam=~/"));
        if let Some(after_slash) = rp_rest {
            let slash_offset = cur_slice.len() - after_slash.len();
            let regex_start = start + slash_offset;
            if let Some(end) = find_unescaped_slash(raw, regex_start) {
                let mut flags_end = end + 1;
                while flags_end < bytes.len() && bytes[flags_end].is_ascii_alphabetic() {
                    flags_end += 1;
                }
                i = flags_end;
                if i < bytes.len() && bytes[i] == b',' {
                    out.push(raw[start..i].trim());
                    i += 1;
                    start = i;
                    continue;
                }
                break;
            }
            break;
        }

        if bytes[i] == b',' {
            let tok = raw[start..i].trim();
            if !tok.is_empty() {
                out.push(tok);
            }
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }

    if start < raw.len() {
        let tail = raw[start..].trim();
        if !tail.is_empty() {
            out.push(tail);
        }
    }

    out
}

/// Компилирует URL-паттерн (пустой/`*`, `/regex/`, `||host...`, `|`, `^`, `*`)
/// с учётом `$match-case` и извлекает доменный хинт для быстрого индекса.
pub fn compile_url_pattern(raw: &str, match_case: bool) -> Option<(UrlPattern, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "*" || trimmed == "||" {
        return Some((UrlPattern::Any, None));
    }

    // Явное регулярное выражение `/.../`
    if trimmed.len() >= 2 && trimmed.starts_with('/') && trimmed.ends_with('/') {
        let inner = &trimmed[1..trimmed.len() - 1];
        if inner.is_empty() {
            return None;
        }
        let re = compile_safe_regex(inner, !match_case)?;
        return Some((UrlPattern::Regex(re), None));
    }

    let url_host_hint = extract_domain_anchor_hint(trimmed);
    let mut expr = String::with_capacity(trimmed.len() * 2 + 40);

    let mut rest = trimmed;
    if let Some(after) = rest.strip_prefix("||") {
        expr.push_str(r"^(?i:https?://(?:[a-z0-9-]+\.)*)");
        rest = after;
    } else if let Some(after) = rest.strip_prefix('|') {
        expr.push('^');
        rest = after;
    }

    let anchor_end = if let Some(before) = rest.strip_suffix('|') {
        rest = before;
        true
    } else {
        false
    };

    for ch in rest.chars() {
        match ch {
            '*' => expr.push_str(".*"),
            '^' => expr.push_str(r"(?:[^a-zA-Z0-9_.%-]|$)"),
            other => {
                if regex_syntax_meta(other) {
                    expr.push('\\');
                }
                expr.push(other);
            }
        }
    }

    if anchor_end {
        expr.push('$');
    }

    let re = compile_safe_regex(&expr, !match_case)?;
    Some((UrlPattern::Regex(re), url_host_hint))
}

/// Строгий парсер общих модификаторов (`domain=`, `from=`, типы ресурсов, `1p`/`3p`, `important`, `match-case`).
/// Любой неизвестный или неподдерживаемый ограничивающий модификатор (`app=`, `path=`, `to=`,
/// `denyallow=`, `header=`, `method=`, `badfilter` и т.д.) возвращает `false`, чтобы правило
/// было безопасно отклонено, а не расширено на посторонние сайты.
pub fn apply_common_option(cond: &mut NetworkCondition, opt: &str) -> bool {
    let low = opt.to_ascii_lowercase();
    if low == "important" {
        cond.important = true;
        return true;
    }
    if low == "match-case" {
        cond.match_case = true;
        return true;
    }
    if low == "all" || low == "network" {
        return true;
    }
    if low == "third-party" || low == "3p" {
        cond.third_party = Some(true);
        return true;
    }
    if low == "~third-party" || low == "first-party" || low == "1p" || low == "~3p" {
        cond.third_party = Some(false);
        return true;
    }

    if let Some(dom_list) = low
        .strip_prefix("domain=")
        .or_else(|| low.strip_prefix("from="))
    {
        if dom_list.trim().is_empty() {
            return false;
        }
        let mut parsed_any = false;
        for item in dom_list.split('|').map(str::trim).filter(|s| !s.is_empty()) {
            parsed_any = true;
            if let Some(neg) = item.strip_prefix('~') {
                let Some(dm) = DomainMatcher::parse(neg) else {
                    return false;
                };
                cond.exclude_domains.push(dm);
            } else {
                let Some(dm) = DomainMatcher::parse(item) else {
                    return false;
                };
                cond.include_domains.push(dm);
            }
        }
        return parsed_any;
    }

    let (negated, type_tok) = match low.strip_prefix('~') {
        Some(rest) => (true, rest),
        None => (false, low.as_str()),
    };

    if let Some(canonical) = map_resource_type_option(type_tok) {
        if negated {
            if !cond.exclude_types.contains(&canonical) {
                cond.exclude_types.push(canonical);
            }
        } else if !cond.include_types.contains(&canonical) {
            cond.include_types.push(canonical);
        }
        return true;
    }

    // Неизвестный модификатор — безопасно отбрасываем правило, чтобы не расширить его область.
    false
}

fn map_resource_type_option(tok: &str) -> Option<&'static str> {
    match tok {
        "document" | "doc" => Some("document"),
        "subdocument" | "frame" => Some("subdocument"),
        "script" => Some("script"),
        "stylesheet" | "css" => Some("stylesheet"),
        "image" => Some("image"),
        "media" => Some("media"),
        "font" => Some("font"),
        "xmlhttprequest" | "xhr" | "fetch" => Some("xmlhttprequest"),
        "websocket" => Some("websocket"),
        "object" => Some("object"),
        "ping" | "beacon" => Some("ping"),
        "other" => Some("other"),
        _ => None,
    }
}

/// Проверяет, подходит ли хост под списки `include_domains` / `exclude_domains`.
pub fn domain_list_matches(
    host: &str,
    include_domains: &[DomainMatcher],
    exclude_domains: &[DomainMatcher],
) -> bool {
    if host.is_empty() {
        return include_domains.is_empty();
    }
    if exclude_domains.iter().any(|d| d.matches(host)) {
        return false;
    }
    if include_domains.is_empty() {
        return true;
    }
    include_domains.iter().any(|d| d.matches(host))
}

/// Извлекает нормализованный хост без `www.` и порта из URL.
pub fn extract_url_host(url: &str) -> String {
    let low = url.trim().to_ascii_lowercase();
    let rest = low.split_once("://").map(|(_, r)| r).unwrap_or(&low);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or("");
    host.trim_end_matches('.')
        .strip_prefix("www.")
        .unwrap_or(host.trim_end_matches('.'))
        .to_string()
}

/// Приблизительная проверка `third-party` по eTLD+1 (последние 2 метки, с учётом `.co.uk`/`.com.ua`/`.org.ru`).
pub fn is_third_party(url_host: &str, source_host: &str) -> bool {
    if url_host.is_empty() || source_host.is_empty() {
        return false;
    }
    registrable_domain(url_host) != registrable_domain(source_host)
}

fn registrable_domain(host: &str) -> &str {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() <= 2 {
        return host;
    }
    let last = parts[parts.len() - 1];
    let prev = parts[parts.len() - 2];
    let is_two_part_tld = last.len() == 2
        && matches!(
            prev,
            "co" | "com" | "org" | "net" | "gov" | "edu" | "ac" | "pp" | "spb" | "msk"
        );
    let keep = if is_two_part_tld && parts.len() >= 3 {
        3
    } else {
        2
    };
    let start_part = parts.len() - keep;
    let byte_offset: usize = parts[..start_part].iter().map(|p| p.len() + 1).sum();
    &host[byte_offset..]
}

/// Вызывает `cb` для самого хоста и каждого его родительского домена (`a.b.c` -> `a.b.c`, `b.c`).
pub fn for_each_host_suffix(host: &str, mut cb: impl FnMut(&str)) {
    if host.is_empty() {
        return;
    }
    let mut cur = host;
    loop {
        cb(cur);
        match cur.find('.') {
            Some(idx) => {
                let next = &cur[idx + 1..];
                if !next.contains('.') {
                    break;
                }
                cur = next;
            }
            None => break,
        }
    }
}

/// Вызывает `cb` для каждой метки хоста, за которой следует хотя бы одна точка
/// (для O(1)-поиска правил вида `kinogo.*` по ключу `kinogo`).
pub fn for_each_wildcard_label(host: &str, mut cb: impl FnMut(&str)) {
    if host.is_empty() {
        return;
    }
    let mut parts = host.split('.').peekable();
    while let Some(label) = parts.next() {
        if parts.peek().is_some() && !label.is_empty() {
            cb(label);
        }
    }
}

/// Ключ для индексирования `WildcardTld("sub.kinogo")` — последняя метка перед `.*` (`"kinogo"`).
pub fn wildcard_index_label(prefix: &str) -> &str {
    prefix.rsplit('.').next().unwrap_or(prefix)
}

/// Четырёхслойный индекс правил по `url_host_hint`, `include_domains` (suffix + wildcard TLD)
/// и глобальным правилам.
#[derive(Debug, Default)]
pub struct RuleIndex {
    by_url_host: HashMap<String, Vec<usize>>,
    by_source_host: HashMap<String, Vec<usize>>,
    by_wildcard_label: HashMap<String, Vec<usize>>,
    global: Vec<usize>,
}

impl RuleIndex {
    pub fn insert(&mut self, idx: usize, cond: &NetworkCondition) {
        if let Some(ref hint) = cond.url_host_hint {
            self.by_url_host.entry(hint.clone()).or_default().push(idx);
        } else if !cond.include_domains.is_empty() {
            for dm in &cond.include_domains {
                match dm {
                    DomainMatcher::Suffix(dom) => {
                        self.by_source_host
                            .entry(dom.clone())
                            .or_default()
                            .push(idx);
                    }
                    DomainMatcher::WildcardTld(prefix) => {
                        let key = wildcard_index_label(prefix);
                        self.by_wildcard_label
                            .entry(key.to_string())
                            .or_default()
                            .push(idx);
                    }
                }
            }
        } else {
            self.global.push(idx);
        }
    }

    /// Собирает уникальные индексы кандидатов для пары `(url_host, source_host)`.
    pub fn collect_candidates(&self, url_host: &str, source_host: &str, out: &mut Vec<usize>) {
        out.clear();
        for_each_host_suffix(url_host, |suffix| {
            if let Some(list) = self.by_url_host.get(suffix) {
                out.extend_from_slice(list);
            }
        });

        let eff_source = if source_host.is_empty() {
            url_host
        } else {
            source_host
        };
        for_each_host_suffix(eff_source, |suffix| {
            if let Some(list) = self.by_source_host.get(suffix) {
                out.extend_from_slice(list);
            }
        });

        if !self.by_wildcard_label.is_empty() {
            for_each_wildcard_label(eff_source, |label| {
                if let Some(list) = self.by_wildcard_label.get(label) {
                    out.extend_from_slice(list);
                }
            });
        }

        out.extend_from_slice(&self.global);
        if out.len() > 1 {
            out.sort_unstable();
            out.dedup();
        }
    }
}

pub fn compile_safe_regex(pattern: &str, case_insensitive: bool) -> Option<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .ok()
}

pub fn find_unescaped_slash(s: &str, from: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'/' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn extract_domain_anchor_hint(pattern: &str) -> Option<String> {
    let after = pattern.strip_prefix("||")?;
    let end = after
        .find(['/', '^', '*', '?', ':', '|'])
        .unwrap_or(after.len());
    let candidate = after[..end].trim().to_ascii_lowercase();
    let clean = candidate
        .trim_end_matches('.')
        .strip_prefix("www.")
        .unwrap_or(candidate.trim_end_matches('.'));
    if clean.len() >= 3
        && clean.contains('.')
        && clean
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        Some(clean.to_string())
    } else {
        None
    }
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let p = prefix.as_bytes();
    if s.as_bytes()
        .get(..p.len())
        .is_some_and(|b| b.eq_ignore_ascii_case(p))
    {
        Some(&s[p.len()..])
    } else {
        None
    }
}

fn regex_syntax_meta(c: char) -> bool {
    matches!(
        c,
        '\\' | '.' | '+' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_network_rule_and_options_preserve_commas_and_dollars_inside_replace_regex() {
        let line = r"||v2.plrjs.org/*.xml$xmlhttprequest,replace=/<Ad\b[^>]*>[\s\S]*?<\/Ad>//gi,domain=site.ru|~ok.ru";
        let (is_exc, pat, opts_raw) = split_network_rule(line).unwrap();
        assert!(!is_exc);
        assert_eq!(pat, "||v2.plrjs.org/*.xml");

        let opts = split_options(opts_raw);
        assert_eq!(
            opts,
            vec![
                "xmlhttprequest",
                r"replace=/<Ad\b[^>]*>[\s\S]*?<\/Ad>//gi",
                "domain=site.ru|~ok.ru"
            ]
        );

        let comma_replace = r"||example.com/a.js$replace=/foo(1,2)$/bar(3,4)/i,script";
        let (_, _, opts2_raw) = split_network_rule(comma_replace).unwrap();
        assert_eq!(
            split_options(opts2_raw),
            vec![r"replace=/foo(1,2)$/bar(3,4)/i", "script"]
        );

        let regex_url = r"/^https:\/\/track\.test\/api$/$removeparam=/^(utm|fb)_[a-z]+$/i,3p";
        let (exc3, pat3, opts3_raw) = split_network_rule(regex_url).unwrap();
        assert!(!exc3);
        assert_eq!(pat3, r"/^https:\/\/track\.test\/api$/");
        assert_eq!(
            split_options(opts3_raw),
            vec![r"removeparam=/^(utm|fb)_[a-z]+$/i", "3p"]
        );
    }

    #[test]
    fn domain_matcher_supports_wildcard_tld_and_rejects_unknown_options() {
        let m = DomainMatcher::parse("kinogo.*").unwrap();
        assert!(m.matches("kinogo.biz"));
        assert!(m.matches("s1.kinogo.la"));
        assert!(m.matches("kinogo.co.uk"));
        assert!(!m.matches("kinogo.evil.com"));
        assert!(!m.matches("youtube.com"));

        // Regex-домен и промежуточный wildcard должны отклоняться целиком
        assert!(DomainMatcher::parse("/^kinogo\\./").is_none());
        assert!(DomainMatcher::parse("*kinogo.ru").is_none());

        let mut cond = NetworkCondition::default();
        assert!(apply_common_option(&mut cond, "domain=kinogo.*|lordfilm.*"));
        assert_eq!(cond.include_domains.len(), 2);
        assert!(cond.matches("https://kinogo.la/", "kinogo.la", "kinogo.la", "document"));
        assert!(!cond.matches(
            "https://www.youtube.com/",
            "youtube.com",
            "youtube.com",
            "document"
        ));

        // Неизвестные ограничивающие опции обязаны возвращать false (отклонять правило)
        let mut cond2 = NetworkCondition::default();
        assert!(!apply_common_option(&mut cond2, "app=com.android.browser"));
        assert!(!apply_common_option(&mut cond2, "path=/watch"));
        assert!(!apply_common_option(&mut cond2, "to=example.com"));
        assert!(!apply_common_option(&mut cond2, "denyallow=safe.com"));
        assert!(!apply_common_option(&mut cond2, "domain=/^evil/"));
    }

    #[test]
    fn url_pattern_matching_and_rule_index_lookup_work() {
        let (pat, hint) = compile_url_pattern("||v2.plrjs.org/*.xml", false).unwrap();
        assert_eq!(hint.as_deref(), Some("v2.plrjs.org"));
        assert!(pat.matches("https://v2.plrjs.org/vast/ad.xml"));
        assert!(pat.matches("https://cdn.v2.plrjs.org/vast.xml?id=1"));
        assert!(!pat.matches("https://evilv2.plrjs.org/vast.xml"));

        let (cs_pat, _) = compile_url_pattern("||example.com/AdBanner.js", true).unwrap();
        assert!(cs_pat.matches("https://example.com/AdBanner.js"));
        assert!(!cs_pat.matches("https://example.com/adbanner.js"));

        let (cs_re, _) = compile_url_pattern(r"/\/Ads\//", true).unwrap();
        assert!(cs_re.matches("https://example.com/Ads/1.js"));
        assert!(!cs_re.matches("https://example.com/ads/1.js"));

        let mut cond = NetworkCondition {
            pattern: pat,
            url_host_hint: hint,
            ..Default::default()
        };
        assert!(apply_common_option(&mut cond, "match-case"));
        assert!(cond.match_case);
        assert!(apply_common_option(
            &mut cond,
            "domain=animejoya.ru|~safe.ru"
        ));
        assert!(apply_common_option(&mut cond, "xmlhttprequest"));

        assert!(cond.matches(
            "https://v2.plrjs.org/vast.xml",
            "v2.plrjs.org",
            "animejoya.ru",
            "xmlhttprequest"
        ));
        assert!(!cond.matches(
            "https://v2.plrjs.org/vast.xml",
            "v2.plrjs.org",
            "other.ru",
            "xmlhttprequest"
        ));
        assert!(!cond.matches(
            "https://v2.plrjs.org/vast.xml",
            "v2.plrjs.org",
            "animejoya.ru",
            "script"
        ));

        let mut index = RuleIndex::default();
        index.insert(7, &cond);
        let mut cands = Vec::new();
        index.collect_candidates("sub.v2.plrjs.org", "animejoya.ru", &mut cands);
        assert_eq!(cands, vec![7]);
        index.collect_candidates("unrelated.org", "animejoya.ru", &mut cands);
        assert!(cands.is_empty());

        // Проверка индекса по WildcardTld
        let mut wc_cond = NetworkCondition::default();
        assert!(apply_common_option(&mut wc_cond, "domain=kinogo.*"));
        index.insert(9, &wc_cond);
        index.collect_candidates("s2.kinogo.biz", "s2.kinogo.biz", &mut cands);
        assert_eq!(cands, vec![9]);
        index.collect_candidates("youtube.com", "youtube.com", &mut cands);
        assert!(cands.is_empty());
    }
}
