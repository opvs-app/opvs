pub mod html;
pub mod matcher;
pub mod removeparam;
pub mod replace;

use html::{is_html_content_type, HtmlFilterEngine};
use matcher::extract_url_host;
use removeparam::RemoveParamEngine;
use replace::{is_replaceable_content_type, ReplaceEngine};

/// Статистика скомпилированных расширенных правил (`$removeparam`, `$replace`, HTML-фильтрация).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtendedRulesStats {
    pub removeparam_rules: usize,
    pub removeparam_exceptions: usize,
    pub replace_rules: usize,
    pub replace_exceptions: usize,
    pub html_rules: usize,
    pub html_exceptions: usize,
}

impl ExtendedRulesStats {
    pub fn total_rules(self) -> usize {
        self.removeparam_rules + self.replace_rules + self.html_rules
    }

    pub fn total_exceptions(self) -> usize {
        self.removeparam_exceptions + self.replace_exceptions + self.html_exceptions
    }
}

const PROTECTED_BODY_DOMAINS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "spotify.com",
    "accounts.google.com",
];

fn is_protected_body_host(host: &str) -> bool {
    !host.is_empty()
        && PROTECTED_BODY_DOMAINS
            .iter()
            .any(|d| crate::passthrough::domain_matches(host, d))
}

/// Результат трансформации текстового тела ответа движком расширенных правил.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyTransformResult {
    pub body: String,
    pub replace_applied: usize,
    pub html_removed: usize,
    pub matched_rules: Vec<String>,
}

/// Единый движок расширенных правил AdGuard / uBlock Origin, которые не поддерживает `adblock-rust`:
/// - `$removeparam=` (очистка query-параметров до отправки запроса);
/// - `$replace=/pat/rep/flags` (правка ответов с корректным приоритетом поверх обычных `@@`);
/// - HTML-фильтрация `$$` / `$@$` / `##^` / `#@^` поверх потокового `lol_html`.
#[derive(Debug, Default)]
pub struct ExtendedRulesEngine {
    removeparam: RemoveParamEngine,
    replace: ReplaceEngine,
    html: HtmlFilterEngine,
}

impl ExtendedRulesEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Компилирует расширенные правила из набора текстовых фильтр-листов.
    pub fn from_filter_lists<I, S>(lists: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut engine = Self::new();
        for list in lists {
            engine.add_filter_list(list.as_ref());
        }
        engine
    }

    /// Сканирует фильтр-лист построчно и индексирует все поддерживаемые `$removeparam`,
    /// `$replace` и HTML-правила (`$$`, `$@$`, `##^`, `#@^`).
    pub fn add_filter_list(&mut self, list: &str) {
        for raw_line in list.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('!') || line.starts_with('[') {
                continue;
            }

            if (line.contains("$$")
                || line.contains("$@$")
                || line.contains("##^")
                || line.contains("#@^"))
                && self.html.add_rule_line(line) {
                    continue;
                }

            if line.contains('$') {
                let _ = self.removeparam.add_rule_line(line);
                let _ = self.replace.add_rule_line(line);
            }
        }
    }

    pub fn stats(&self) -> ExtendedRulesStats {
        ExtendedRulesStats {
            removeparam_rules: self.removeparam.rule_count(),
            removeparam_exceptions: self.removeparam.exception_count(),
            replace_rules: self.replace.rule_count(),
            replace_exceptions: self.replace.exception_count(),
            html_rules: self.html.rule_count(),
            html_exceptions: self.html.exception_count(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.removeparam.is_empty() && self.replace.is_empty() && self.html.is_empty()
    }

    /// Применяет правила `$removeparam=` к URL запроса.
    pub fn apply_removeparam(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
    ) -> Option<(String, usize)> {
        if self.removeparam.is_empty() || !url.contains('?') {
            return None;
        }
        let url_host = extract_url_host(url);
        let source_host = extract_url_host(source_url);
        self.removeparam
            .apply(url, &url_host, &source_host, resource_type)
    }

    /// Быстрая проверка на стадии заголовков ответа: нужно ли буферизовать тело ответа
    /// для `$replace=` или HTML-фильтрации. При `false` ответ идёт в zero-buffering стриминг.
    pub fn should_buffer_response(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
        content_type: Option<&str>,
    ) -> bool {
        if self.replace.is_empty() && self.html.is_empty() {
            return false;
        }

        let url_host = extract_url_host(url);
        if is_protected_body_host(&url_host) {
            return false;
        }
        let source_host = extract_url_host(source_url);

        if !self.replace.is_empty()
            && is_replaceable_content_type(content_type, url)
            && self
                .replace
                .has_matching_rules(url, &url_host, &source_host, resource_type)
        {
            return true;
        }

        if !self.html.is_empty()
            && (resource_type == "document" || resource_type == "subdocument")
            && is_html_content_type(content_type)
            && self.html.has_matching_rules(&url_host)
        {
            return true;
        }

        false
    }

    /// Применяет `$replace=` и HTML-фильтрацию к разжатому текстовому телу ответа.
    /// Возвращает `Some(...)`, только если тело реально изменилось.
    pub fn transform_response(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
        content_type: Option<&str>,
        body: &str,
    ) -> Option<BodyTransformResult> {
        if body.is_empty() || (self.replace.is_empty() && self.html.is_empty()) {
            return None;
        }

        let url_host = extract_url_host(url);
        if is_protected_body_host(&url_host) {
            return None;
        }
        let source_host = extract_url_host(source_url);

        let mut current: Option<String> = None;
        let mut replace_applied = 0usize;
        let mut html_removed = 0usize;
        let mut matched_rules: Vec<String> = Vec::new();

        if !self.replace.is_empty() && is_replaceable_content_type(content_type, url) {
            if let Some((rewritten, count, previews)) =
                self.replace
                    .apply(url, &url_host, &source_host, resource_type, body)
            {
                current = Some(rewritten);
                replace_applied = count;
                for p in previews {
                    if matched_rules.len() < 4 && !matched_rules.iter().any(|cur| cur == &p) {
                        matched_rules.push(p);
                    }
                }
            }
        }

        if !self.html.is_empty()
            && (resource_type == "document" || resource_type == "subdocument")
            && is_html_content_type(content_type)
        {
            let html_input = current.as_deref().unwrap_or(body);
            if let Some((cleaned, removed, previews)) = self.html.apply(&url_host, html_input) {
                current = Some(cleaned);
                html_removed = removed;
                for p in previews {
                    if matched_rules.len() < 4 && !matched_rules.iter().any(|cur| cur == &p) {
                        matched_rules.push(p);
                    }
                }
            }
        }

        current.map(|text| BodyTransformResult {
            body: text,
            replace_applied,
            html_removed,
            matched_rules,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_engine_indexes_mixed_filter_list_and_runs_full_pipeline() {
        let list = r#"
! Comments & ordinary rules are safely ignored
||doubleclick.net^
example.com##.banner
$removeparam=/^utm_/i
@@||v2.plrjs.org/*.xml$xmlhttprequest
||v2.plrjs.org/*.xml$xmlhttprequest,replace=/<Ad\b[^>]*>[\s\S]*?<\/Ad>//gi
cinema.test$$script[tag-content="adblockDetect"]
cinema.test##^div.ad-wall:has-text(Buy)
||cinema.test/$document,replace=/AD_CONFIG_FLAG\s*=\s*true/AD_CONFIG_FLAG=false/
"#;

        let engine = ExtendedRulesEngine::from_filter_lists([list]);
        let st = engine.stats();
        assert_eq!(st.removeparam_rules, 1);
        assert_eq!(st.replace_rules, 2);
        assert_eq!(st.html_rules, 2);
        assert_eq!(st.total_rules(), 5);

        // 1. $removeparam
        let (clean_url, stripped) = engine
            .apply_removeparam(
                "https://cinema.test/watch?id=10&utm_source=promo",
                "https://cinema.test/",
                "document",
            )
            .unwrap();
        assert_eq!(stripped, 1);
        assert_eq!(clean_url, "https://cinema.test/watch?id=10");

        // 2. $replace на VAST XML (v2.plrjs.org)
        assert!(engine.should_buffer_response(
            "https://v2.plrjs.org/vast.xml",
            "https://cinema.test/",
            "xmlhttprequest",
            Some("application/xml"),
        ));
        let vast_res = engine
            .transform_response(
                "https://v2.plrjs.org/vast.xml",
                "https://cinema.test/",
                "xmlhttprequest",
                Some("application/xml"),
                "<VAST><Ad id=\"1\"><MediaFile/></Ad></VAST>",
            )
            .unwrap();
        assert_eq!(vast_res.replace_applied, 1);
        assert_eq!(vast_res.html_removed, 0);
        assert_eq!(vast_res.body, "<VAST></VAST>");

        // 3. Совместный прогон $replace + HTML-фильтрации на одном HTML-документе
        let html = r#"<html><head><script>adblockDetect()</script><script>AD_CONFIG_FLAG = true;</script></head><body><div class="ad-wall">Buy VIP</div><div id="video">OK</div></body></html>"#;
        assert!(engine.should_buffer_response(
            "https://cinema.test/",
            "https://cinema.test/",
            "document",
            Some("text/html; charset=utf-8"),
        ));
        let html_res = engine
            .transform_response(
                "https://cinema.test/",
                "https://cinema.test/",
                "document",
                Some("text/html; charset=utf-8"),
                html,
            )
            .unwrap();
        assert_eq!(html_res.replace_applied, 1);
        assert_eq!(html_res.html_removed, 2);
        assert!(html_res.body.contains("AD_CONFIG_FLAG=false"));
        assert!(!html_res.body.contains("adblockDetect"));
        assert!(!html_res.body.contains("Buy VIP"));
        assert!(html_res.body.contains(r#"<div id="video">OK</div>"#));

        assert!(!vast_res.matched_rules.is_empty());
        assert!(!html_res.matched_rules.is_empty());

        // 4. Видеочанки никогда не буферизуются
        assert!(!engine.should_buffer_response(
            "https://cinema.test/chunk.mp4",
            "https://cinema.test/",
            "media",
            Some("video/mp4"),
        ));
    }

    #[test]
    fn protected_hosts_skip_third_party_replace_and_html_rules() {
        let list = r#"
        ||youtube.com/$document,replace=/<script>/<noscript>/g
        youtube.com$$script[tag-content="ytInitialData"]
        ||open.spotify.com/$document,replace=/Spotify/Broken/g
        "#;
        let engine = ExtendedRulesEngine::from_filter_lists([list]);
        assert!(!engine.should_buffer_response(
            "https://www.youtube.com/watch?v=1",
            "https://www.youtube.com/",
            "document",
            Some("text/html; charset=utf-8"),
        ));
        assert!(engine
            .transform_response(
                "https://www.youtube.com/watch?v=1",
                "https://www.youtube.com/",
                "document",
                Some("text/html; charset=utf-8"),
                "<script>ytInitialData = {};</script>",
            )
            .is_none());
        assert!(!engine.should_buffer_response(
            "https://open.spotify.com/",
            "https://open.spotify.com/",
            "document",
            Some("text/html; charset=utf-8"),
        ));
    }
}
