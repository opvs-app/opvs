use regex::{Captures, Regex, RegexBuilder};

use super::matcher::{
    apply_common_option, compile_url_pattern, find_unescaped_slash, split_network_rule,
    split_options, NetworkCondition, RuleIndex,
};

const REGEX_SIZE_LIMIT: usize = 512 * 1024;
const REGEX_DFA_SIZE_LIMIT: usize = 512 * 1024;
const MAX_REPLACED_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_MATCHED_PREVIEWS: usize = 4;

#[derive(Debug)]
struct ReplaceSpec {
    /// Нормализованная исходная запись `/pat/rep/flags` для точечных `@@...$replace=/.../` исключений.
    raw: String,
    re: Regex,
    replacement: String,
    global: bool,
}

impl ReplaceSpec {
    fn parse(raw_val: &str) -> Option<Self> {
        let trimmed = raw_val.trim();
        let after_open = trimmed.strip_prefix('/')?;
        let mid_rel = find_unescaped_slash(after_open, 0)?;
        let pattern_raw = &after_open[..mid_rel];
        if pattern_raw.is_empty() {
            return None;
        }

        let after_mid = &after_open[mid_rel + 1..];
        let end_rel = find_unescaped_slash(after_mid, 0)?;
        let replacement_raw = &after_mid[..end_rel];
        let flags_raw = after_mid[end_rel + 1..].trim();

        let mut case_insensitive = false;
        let mut multi_line = false;
        let mut dot_matches_new_line = false;
        let mut global = false;

        for ch in flags_raw.chars() {
            match ch {
                'g' | 'G' => global = true,
                'i' | 'I' => case_insensitive = true,
                'm' | 'M' => multi_line = true,
                's' | 'S' => dot_matches_new_line = true,
                'u' | 'U' => {}
                _ => return None,
            }
        }

        let pattern = unescape_regex_pattern(pattern_raw);
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(case_insensitive)
            .multi_line(multi_line)
            .dot_matches_new_line(dot_matches_new_line)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
            .build()
            .ok()?;

        let replacement = unescape_replacement_template(replacement_raw);

        Some(Self {
            raw: trimmed.to_string(),
            re,
            replacement,
            global,
        })
    }

    fn apply(&self, text: &str) -> Option<String> {
        replace_with_js_template(&self.re, text, &self.replacement, self.global)
    }
}

#[derive(Debug)]
enum ExceptionSpec {
    /// `@@...$replace` — отменяет все обычные (не `important`) правила `$replace=` для запроса.
    All,
    /// `@@...$replace=/pat/rep/flags` — отменяет конкретное правило.
    Exact(String),
}

#[derive(Debug)]
struct ReplaceRule {
    cond: NetworkCondition,
    specs: Vec<ReplaceSpec>,
    preview: String,
}

#[derive(Debug)]
struct ReplaceException {
    cond: NetworkCondition,
    specs: Vec<ExceptionSpec>,
}

/// Движок правил `$replace=/pattern/replacement/flags` (AdGuard / uBO).
///
/// Работает поверх разжатого тела ответа в `opvs-shield-proxy` и корректно решает конфликт
/// связок `@@||v2.plrjs.org/*.xml` + `||v2.plrjs.org/*.xml$replace=/.../`: обычное сетевое
/// исключение `@@` пропускает запрос до сервера, но НЕ отменяет `$replace=` — отменяют его
/// только явные `@@...$replace` / `@@...$replace=/.../`.
///
/// По спецификации AdGuard правила `$replace=` обязаны иметь явное доменное ограничение
/// (`||host...` или `$domain=...`), глобальные правила отклоняются.
#[derive(Debug, Default)]
pub struct ReplaceEngine {
    rules: Vec<ReplaceRule>,
    rule_index: RuleIndex,
    exceptions: Vec<ReplaceException>,
    exception_index: RuleIndex,
}

impl ReplaceEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Пытается распарсить строку фильтр-листа как правило или исключение `$replace`.
    /// Возвращает `true`, если правило принято в индекс.
    pub fn add_rule_line(&mut self, line: &str) -> bool {
        if !contains_ascii_ignore_case(line, "replace") {
            return false;
        }
        let Some((is_exception, pattern_str, options_str)) = split_network_rule(line) else {
            return false;
        };

        let opts = split_options(options_str);
        let mut cond = NetworkCondition::default();

        if is_exception {
            let mut exc_specs = Vec::new();
            for opt in opts {
                if opt.eq_ignore_ascii_case("replace") {
                    exc_specs.push(ExceptionSpec::All);
                    continue;
                }
                if opt.len() > 8
                    && opt
                        .as_bytes()
                        .get(..8)
                        .is_some_and(|b| b.eq_ignore_ascii_case(b"replace="))
                {
                    let val = opt[8..].trim();
                    if val.is_empty() {
                        exc_specs.push(ExceptionSpec::All);
                    } else {
                        exc_specs.push(ExceptionSpec::Exact(val.to_string()));
                    }
                    continue;
                }
                if !apply_common_option(&mut cond, opt) {
                    return false;
                }
            }

            if exc_specs.is_empty() {
                return false;
            }

            let Some((url_pattern, url_host_hint)) =
                compile_url_pattern(pattern_str, cond.match_case)
            else {
                return false;
            };
            cond.pattern = url_pattern;
            cond.url_host_hint = url_host_hint;

            let exc = ReplaceException {
                cond,
                specs: exc_specs,
            };
            let idx = self.exceptions.len();
            self.exception_index.insert(idx, &exc.cond);
            self.exceptions.push(exc);
            return true;
        }

        let mut specs = Vec::new();
        for opt in opts {
            if opt.len() > 8
                && opt
                    .as_bytes()
                    .get(..8)
                    .is_some_and(|b| b.eq_ignore_ascii_case(b"replace="))
            {
                let Some(spec) = ReplaceSpec::parse(&opt[8..]) else {
                    return false;
                };
                specs.push(spec);
                continue;
            }
            if !apply_common_option(&mut cond, opt) {
                return false;
            }
        }

        if specs.is_empty() {
            return false;
        }

        let Some((url_pattern, url_host_hint)) = compile_url_pattern(pattern_str, cond.match_case)
        else {
            return false;
        };
        cond.pattern = url_pattern;
        cond.url_host_hint = url_host_hint;

        // Запрещаем глобальные `$replace=` без доменного якоря (`||host...`) и без `$domain=...`,
        // чтобы узкие правила не ломали посторонние сайты и плееры.
        if cond.url_host_hint.is_none() && cond.include_domains.is_empty() {
            return false;
        }

        let rule = ReplaceRule {
            cond,
            specs,
            preview: make_rule_preview(line),
        };
        let idx = self.rules.len();
        self.rule_index.insert(idx, &rule.cond);
        self.rules.push(rule);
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

    /// Быстрая проверка на стадии заголовков ответа: есть ли активные `$replace=` правила
    /// для этого запроса. Если `false` — тело ответа вообще не буферизуется (zero-buffering).
    pub fn has_matching_rules(
        &self,
        url: &str,
        url_host: &str,
        source_host: &str,
        resource_type: &str,
    ) -> bool {
        !self
            .active_specs_for(url, url_host, source_host, resource_type)
            .is_empty()
    }

    /// Последовательно применяет все активные `$replace=` правила к текстовому телу ответа.
    /// Возвращает `Some((rewritten_text, applied_count, matched_previews))`, только если тело реально изменилось.
    pub fn apply(
        &self,
        url: &str,
        url_host: &str,
        source_host: &str,
        resource_type: &str,
        body: &str,
    ) -> Option<(String, usize, Vec<String>)> {
        if body.is_empty() || body.len() > MAX_REPLACED_BODY_BYTES {
            return None;
        }

        let specs = self.active_specs_for(url, url_host, source_host, resource_type);
        if specs.is_empty() {
            return None;
        }

        let mut current: Option<String> = None;
        let mut applied = 0usize;
        let mut matched_previews: Vec<String> = Vec::new();

        for (spec, preview) in specs {
            let input = current.as_deref().unwrap_or(body);
            if let Some(next) = spec.apply(input) {
                current = Some(next);
                applied += 1;
                if matched_previews.len() < MAX_MATCHED_PREVIEWS
                    && !matched_previews.iter().any(|p| p == preview)
                {
                    matched_previews.push(preview.to_string());
                }
            }
        }

        current.map(|text| (text, applied, matched_previews))
    }

    fn active_specs_for<'a>(
        &'a self,
        url: &str,
        url_host: &str,
        source_host: &str,
        resource_type: &str,
    ) -> Vec<(&'a ReplaceSpec, &'a str)> {
        if self.rules.is_empty() {
            return Vec::new();
        }

        let mut rule_cands = Vec::new();
        self.rule_index
            .collect_candidates(url_host, source_host, &mut rule_cands);
        if rule_cands.is_empty() {
            return Vec::new();
        }

        let mut matched_rules: Vec<&ReplaceRule> = Vec::new();
        for idx in rule_cands {
            let rule = &self.rules[idx];
            if rule.cond.matches(url, url_host, source_host, resource_type) {
                matched_rules.push(rule);
            }
        }
        if matched_rules.is_empty() {
            return Vec::new();
        }

        let mut matched_exceptions: Vec<&ReplaceException> = Vec::new();
        if !self.exceptions.is_empty() {
            let mut exc_cands = Vec::new();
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
            .any(|exc| exc.specs.iter().any(|s| matches!(s, ExceptionSpec::All)));

        let mut out = Vec::new();
        for rule in matched_rules {
            if has_global_exception && !rule.cond.important {
                continue;
            }
            for spec in &rule.specs {
                if !rule.cond.important && is_spec_excepted(&spec.raw, &matched_exceptions) {
                    continue;
                }
                out.push((spec, rule.preview.as_str()));
            }
        }
        out
    }
}

/// Проверяет, подходит ли `Content-Type` (или расширение URL) для текстовой правки `$replace=`.
/// Защищает от бессмысленной буферизации видео/аудио/картинок/шрифтов/архивов.
pub fn is_replaceable_content_type(content_type: Option<&str>, url: &str) -> bool {
    if let Some(raw_ct) = content_type {
        let ct = raw_ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if ct.is_empty() {
            return is_textual_url_hint(url);
        }
        if ct.starts_with("text/") {
            return true;
        }
        if ct.starts_with("video/")
            || ct.starts_with("audio/")
            || ct.starts_with("image/")
            || ct.starts_with("font/")
        {
            return false;
        }
        if ct.contains("json")
            || ct.contains("xml")
            || ct.contains("javascript")
            || ct.contains("ecmascript")
            || ct.contains("mpegurl")
            || ct.contains("vnd.apple.mpegurl")
            || ct.contains("dash+xml")
        {
            return true;
        }
        if ct == "application/octet-stream" {
            return is_textual_url_hint(url);
        }
        return false;
    }

    is_textual_url_hint(url)
}

fn is_textual_url_hint(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    let path = low.split(['?', '#']).next().unwrap_or(&low);
    let last_seg = path.rsplit('/').next().unwrap_or("");
    let Some((_, ext)) = last_seg.rsplit_once('.') else {
        return true;
    };
    matches!(
        ext,
        "html"
            | "htm"
            | "xhtml"
            | "xml"
            | "json"
            | "js"
            | "mjs"
            | "css"
            | "txt"
            | "m3u8"
            | "mpd"
            | "vtt"
            | "srt"
            | "php"
            | "asp"
            | "aspx"
    )
}

fn make_rule_preview(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= 96 {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(93).collect();
        out.push_str("...");
        out
    }
}

fn is_spec_excepted(raw_spec: &str, exceptions: &[&ReplaceException]) -> bool {
    exceptions.iter().any(|exc| {
        exc.specs.iter().any(|es| match es {
            ExceptionSpec::All => true,
            ExceptionSpec::Exact(target) => target == raw_spec,
        })
    })
}

fn unescape_regex_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('/') => out.push('/'),
                Some(',') => out.push(','),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unescape_replacement_template(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('/') => out.push('/'),
                Some(',') => out.push(','),
                Some('$') => out.push_str("$$"),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn replace_with_js_template(
    re: &Regex,
    text: &str,
    template: &str,
    global: bool,
) -> Option<String> {
    if !global {
        let caps = re.captures(text)?;
        let m = caps.get(0)?;
        let mut out = String::with_capacity(text.len());
        out.push_str(&text[..m.start()]);
        expand_js_replacement(template, text, &caps, &mut out);
        out.push_str(&text[m.end()..]);
        if out.len() > MAX_REPLACED_BODY_BYTES || out == text {
            return None;
        }
        return Some(out);
    }

    let mut out: Option<String> = None;
    let mut last_end = 0usize;

    for caps in re.captures_iter(text) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last_end..m.start()]);
        expand_js_replacement(template, text, &caps, buf);
        last_end = m.end();
        if buf.len() > MAX_REPLACED_BODY_BYTES {
            return None;
        }
    }

    let mut result = out?;
    result.push_str(&text[last_end..]);
    if result.len() > MAX_REPLACED_BODY_BYTES || result == text {
        return None;
    }
    Some(result)
}

/// Подстановка шаблона замены по правилам JS/AdGuard:
/// `$$` -> `$`, `$&` -> всё совпадение, `` $` `` -> префикс, `$'` -> суффикс,
/// `$1`..`$99` -> группа захвата (не склеивается с идущими следом буквами), `$<name>` -> именованная группа.
fn expand_js_replacement(template: &str, haystack: &str, caps: &Captures<'_>, dst: &mut String) {
    let bytes = template.as_bytes();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    let group_count = caps.len();

    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }

        if i + 1 >= bytes.len() {
            break;
        }

        dst.push_str(&template[seg_start..i]);
        let next = bytes[i + 1];

        match next {
            b'$' => {
                dst.push('$');
                i += 2;
                seg_start = i;
            }
            b'&' => {
                if let Some(m) = caps.get(0) {
                    dst.push_str(m.as_str());
                }
                i += 2;
                seg_start = i;
            }
            b'`' => {
                if let Some(m) = caps.get(0) {
                    dst.push_str(&haystack[..m.start()]);
                }
                i += 2;
                seg_start = i;
            }
            b'\'' => {
                if let Some(m) = caps.get(0) {
                    dst.push_str(&haystack[m.end()..]);
                }
                i += 2;
                seg_start = i;
            }
            b'<' => {
                if let Some(close_rel) = template[i + 2..].find('>') {
                    let name = &template[i + 2..i + 2 + close_rel];
                    if let Some(m) = caps.name(name) {
                        dst.push_str(m.as_str());
                    }
                    i = i + 2 + close_rel + 1;
                    seg_start = i;
                } else {
                    dst.push('$');
                    i += 1;
                    seg_start = i;
                }
            }
            b'0'..=b'9' => {
                let d1 = (next - b'0') as usize;
                let mut consumed = None;

                if i + 2 < bytes.len() && bytes[i + 2].is_ascii_digit() {
                    let d2 = (bytes[i + 2] - b'0') as usize;
                    let two_digit = d1 * 10 + d2;
                    if two_digit > 0 && two_digit < group_count {
                        consumed = Some((two_digit, 3usize));
                    }
                }
                if consumed.is_none() && d1 > 0 && d1 < group_count {
                    consumed = Some((d1, 2usize));
                }

                if let Some((idx, step)) = consumed {
                    if let Some(m) = caps.get(idx) {
                        dst.push_str(m.as_str());
                    }
                    i += step;
                    seg_start = i;
                } else {
                    dst.push('$');
                    i += 1;
                    seg_start = i;
                }
            }
            _ => {
                dst.push('$');
                i += 1;
                seg_start = i;
            }
        }
    }

    if seg_start < template.len() {
        dst.push_str(&template[seg_start..]);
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
    fn replace_strips_vast_ads_for_plrjs_even_when_plain_network_exception_exists() {
        let mut eng = ReplaceEngine::new();
        // Обычное `@@` исключение (без `$replace`) не отменяет `$replace=` правило
        assert!(!eng.add_rule_line("@@||v2.plrjs.org/*.xml$xmlhttprequest"));
        assert!(eng.add_rule_line(
            r"||v2.plrjs.org/*.xml$xmlhttprequest,replace=/<Ad\b[^>]*>[\s\S]*?<\/Ad>//gi"
        ));

        let url = "https://v2.plrjs.org/vast/preroll.xml?id=123";
        assert!(eng.has_matching_rules(url, "v2.plrjs.org", "animejoya.ru", "xmlhttprequest"));

        let xml = r#"<VAST version="3.0"><Ad id="1"><InLine><MediaFile>ad1.mp4</MediaFile></InLine></Ad><Ad id="2"><Wrapper/></Ad></VAST>"#;
        let (clean, applied, previews) = eng
            .apply(url, "v2.plrjs.org", "animejoya.ru", "xmlhttprequest", xml)
            .expect("должен вырезать оба <Ad> блока из VAST XML");
        assert_eq!(applied, 1);
        assert_eq!(previews.len(), 1);
        assert!(previews[0].contains("v2.plrjs.org"));
        assert_eq!(clean, r#"<VAST version="3.0"></VAST>"#);
    }

    #[test]
    fn replace_supports_capture_groups_escaped_chars_and_first_vs_global_flag() {
        let mut eng = ReplaceEngine::new();
        // Без флага `g` заменяется только первое совпадение; `$1tail` не путается с именем группы
        assert!(eng.add_rule_line(
            r#"||player.test/cfg.js$script,replace=/(ad_url\s*=\s*)['"][^'"]+['"]/$1''/"#
        ));
        // Экранированные запятая и доллар внутри `$replace`
        assert!(eng.add_rule_line(r"||player.test/price.js$script,replace=/fee\,1/price\,0\,\$5/g"));

        let js = r#"var ad_url = "https://ad.ru/1"; var ad_url = "https://ad.ru/2";"#;
        let (patched, _, _) = eng
            .apply(
                "https://player.test/cfg.js",
                "player.test",
                "site.test",
                "script",
                js,
            )
            .unwrap();
        assert_eq!(
            patched,
            r#"var ad_url = ''; var ad_url = "https://ad.ru/2";"#
        );

        let (patched2, _, _) = eng
            .apply(
                "https://player.test/price.js",
                "player.test",
                "site.test",
                "script",
                "fee,1 + fee,1",
            )
            .unwrap();
        assert_eq!(patched2, "price,0,$5 + price,0,$5");
    }

    #[test]
    fn replace_respects_replace_exceptions_and_important_override() {
        let mut eng = ReplaceEngine::new();
        assert!(eng.add_rule_line(r"||site.test/*.js$replace=/AD1/OK1/g"));
        assert!(eng.add_rule_line(r"||site.test/*.js$replace=/AD2/OK2/g"));
        assert!(eng.add_rule_line(r"||site.test/*.js$replace=/FORCED/CLEAN/g,important"));
        assert!(eng.add_rule_line(r"@@||site.test/part.js$replace=/AD1/OK1/g"));
        assert!(eng.add_rule_line(r"@@||site.test/all.js$replace"));

        // Точечное исключение отменяет только AD1, но AD2 и FORCED срабатывают
        let (r1, c1, _) = eng
            .apply(
                "https://site.test/part.js",
                "site.test",
                "site.test",
                "script",
                "AD1 AD2 FORCED",
            )
            .unwrap();
        assert_eq!(c1, 2);
        assert_eq!(r1, "AD1 OK2 CLEAN");

        // Глобальное `@@...$replace` отменяет AD1 и AD2, но не `important`
        let (r2, c2, _) = eng
            .apply(
                "https://site.test/all.js",
                "site.test",
                "site.test",
                "script",
                "AD1 AD2 FORCED",
            )
            .unwrap();
        assert_eq!(c2, 1);
        assert_eq!(r2, "AD1 AD2 CLEAN");
    }

    #[test]
    fn replace_rejects_generic_and_unknown_option_rules_and_handles_wildcard_domain() {
        let mut eng = ReplaceEngine::new();
        // Глобальные `$replace=` без домена и правила с неизвестными опциями обязаны отклоняться
        assert!(!eng.add_rule_line(r"*$document,replace=/<head>/<head><style>/"));
        assert!(!eng.add_rule_line(r"*.html$document,replace=/ads/ok/"));
        assert!(!eng.add_rule_line(r"||site.test/$document,replace=/a/b/,app=com.android.browser"));
        assert!(!eng.add_rule_line(r"||site.test/$document,replace=/a/b/,path=/watch"));
        assert!(!eng.add_rule_line(r"*$document,replace=/a/b/,domain=/^kinogo/"));

        // Wildcard TLD домен (`kinogo.*`) принимается, но срабатывает ТОЛЬКО на `kinogo.*`
        assert!(eng.add_rule_line(r"*$document,replace=/AD_BANNER/CLEAN/g,domain=kinogo.*"));
        assert_eq!(eng.rule_count(), 1);

        assert!(eng.has_matching_rules(
            "https://s1.kinogo.la/film/1",
            "s1.kinogo.la",
            "s1.kinogo.la",
            "document"
        ));
        assert!(!eng.has_matching_rules(
            "https://www.youtube.com/",
            "youtube.com",
            "youtube.com",
            "document"
        ));
        assert!(!eng.has_matching_rules(
            "https://open.spotify.com/",
            "open.spotify.com",
            "open.spotify.com",
            "document"
        ));
    }

    #[test]
    fn replaceable_content_type_accepts_text_and_rejects_binary_media() {
        assert!(is_replaceable_content_type(
            Some("application/xml; charset=utf-8"),
            "https://v2.plrjs.org/vast.xml"
        ));
        assert!(is_replaceable_content_type(
            Some("text/html; charset=utf-8"),
            "https://example.com/"
        ));
        assert!(is_replaceable_content_type(
            Some("application/vnd.apple.mpegurl"),
            "https://cdn.site/index.m3u8"
        ));
        assert!(!is_replaceable_content_type(
            Some("video/mp4"),
            "https://cdn.site/video.mp4"
        ));
        assert!(!is_replaceable_content_type(
            Some("image/webp"),
            "https://cdn.site/poster.webp"
        ));
        assert!(!is_replaceable_content_type(
            Some("application/octet-stream"),
            "https://cdn.site/chunk.ts"
        ));
        assert!(is_replaceable_content_type(
            Some("application/octet-stream"),
            "https://cdn.site/playlist.m3u8"
        ));
    }
}
