use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use lol_html::html_content::{Element, TextChunk};
use lol_html::{
    end_tag, rewrite_str, ElementContentHandlers, HtmlRewriter, RewriteStrSettings, Selector,
    Settings,
};
use regex::{Regex, RegexBuilder};

use super::matcher::{
    domain_list_matches, find_unescaped_slash, for_each_host_suffix, for_each_wildcard_label,
    wildcard_index_label, DomainMatcher,
};

const MAX_HTML_FILTER_BYTES: usize = 12 * 1024 * 1024;
const MAX_CAPTURED_TEXT_BYTES: usize = 256 * 1024;
const REGEX_SIZE_LIMIT: usize = 256 * 1024;
const REGEX_DFA_SIZE_LIMIT: usize = 256 * 1024;
const MAX_MATCHED_PREVIEWS: usize = 4;

#[derive(Debug)]
enum TextPredicate {
    Substring(String),
    Regex(Regex),
}

impl TextPredicate {
    fn matches(&self, text: &str) -> bool {
        match self {
            Self::Substring(needle) => text.contains(needle.as_str()),
            Self::Regex(re) => re.is_match(text),
        }
    }
}

#[derive(Debug, Default)]
struct ContentFilter {
    predicates: Vec<TextPredicate>,
    min_length: Option<usize>,
    max_length: Option<usize>,
}

impl ContentFilter {
    fn is_empty(&self) -> bool {
        self.predicates.is_empty() && self.min_length.is_none() && self.max_length.is_none()
    }

    fn matches(&self, text: &str, total_len: usize) -> bool {
        if let Some(min_len) = self.min_length {
            if total_len < min_len {
                return false;
            }
        }
        if let Some(max_len) = self.max_length {
            if total_len > max_len {
                return false;
            }
        }
        self.predicates.iter().all(|p| p.matches(text))
    }
}

#[derive(Debug)]
struct HtmlRule {
    /// Нормализованный исходный спецификатор после `$$` / `##^` (для точечных исключений).
    raw_spec: String,
    preview: String,
    css_selector: String,
    include_domains: Vec<DomainMatcher>,
    exclude_domains: Vec<DomainMatcher>,
    content: ContentFilter,
}

impl HtmlRule {
    fn matches_host(&self, host: &str) -> bool {
        domain_list_matches(host, &self.include_domains, &self.exclude_domains)
    }
}

#[derive(Debug)]
struct HtmlException {
    /// `None` означает глобальное отключение HTML-фильтрации на домене (`$@$*`, `$@$`, `#@^`).
    raw_spec: Option<String>,
    include_domains: Vec<DomainMatcher>,
    exclude_domains: Vec<DomainMatcher>,
}

impl HtmlException {
    fn matches_host(&self, host: &str) -> bool {
        domain_list_matches(host, &self.include_domains, &self.exclude_domains)
    }
}

/// Движок HTML-фильтрации AdGuard (`$$` / `$@$`) и uBlock Origin (`##^` / `#@^`)
/// поверх потокового `lol_html`.
///
/// Принимает только доменно-ограниченные правила (включая TLD-маски `site.*`),
/// отклоняя бесдоменные правила и неподдерживаемые псевдоклассы вроде `:not(` / `:has(`,
/// чтобы HTML-фильтрация никогда не ломала сторонние сайты и видеоплееры.
#[derive(Debug, Default)]
pub struct HtmlFilterEngine {
    rules: Vec<HtmlRule>,
    rules_by_domain: HashMap<String, Vec<usize>>,
    rules_by_wildcard_label: HashMap<String, Vec<usize>>,
    exceptions: Vec<HtmlException>,
    exceptions_by_domain: HashMap<String, Vec<usize>>,
    exceptions_by_wildcard_label: HashMap<String, Vec<usize>>,
    global_exceptions: Vec<usize>,
}

impl HtmlFilterEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Пытается распарсить строку фильтр-листа как правило HTML-фильтрации
    /// (`$$`, `$@$`, `##^`, `#@^`). Возвращает `true`, если правило принято в индекс.
    pub fn add_rule_line(&mut self, line: &str) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('[') {
            return false;
        }

        let Some((domains_raw, kind, spec_raw)) = split_html_rule(trimmed) else {
            return false;
        };

        let Some((include_domains, exclude_domains)) = parse_domain_prefix(domains_raw) else {
            return false;
        };
        let spec_trimmed = spec_raw.trim();

        match kind {
            HtmlRuleKind::AdguardException | HtmlRuleKind::UboException => {
                let raw_spec = if spec_trimmed.is_empty() || spec_trimmed == "*" {
                    None
                } else {
                    Some(spec_trimmed.to_string())
                };
                let exc = HtmlException {
                    raw_spec,
                    include_domains,
                    exclude_domains,
                };
                let idx = self.exceptions.len();
                if exc.include_domains.is_empty() {
                    self.global_exceptions.push(idx);
                } else {
                    for dm in &exc.include_domains {
                        match dm {
                            DomainMatcher::Suffix(dom) => {
                                self.exceptions_by_domain
                                    .entry(dom.clone())
                                    .or_default()
                                    .push(idx);
                            }
                            DomainMatcher::WildcardTld(prefix) => {
                                let key = wildcard_index_label(prefix);
                                self.exceptions_by_wildcard_label
                                    .entry(key.to_string())
                                    .or_default()
                                    .push(idx);
                            }
                        }
                    }
                }
                self.exceptions.push(exc);
                true
            }
            HtmlRuleKind::AdguardRule | HtmlRuleKind::UboRule => {
                // Строгое требование: у HTML-правила обязан быть хотя бы один положительный домен.
                if include_domains.is_empty() {
                    return false;
                }
                if spec_trimmed.is_empty()
                    || spec_trimmed
                        .to_ascii_lowercase()
                        .starts_with("responseheader(")
                    || contains_unsupported_html_pseudo(spec_trimmed)
                {
                    return false;
                }

                let parsed = match kind {
                    HtmlRuleKind::AdguardRule => parse_adguard_html_spec(spec_trimmed),
                    HtmlRuleKind::UboRule => parse_ubo_html_spec(spec_trimmed),
                    _ => None,
                };
                let Some((css_selector, content)) = parsed else {
                    return false;
                };

                // Никогда не принимаем голые корневые теги (`*`, `html`, `head`, `body`).
                if is_bare_document_root(&css_selector) {
                    return false;
                }
                // Страховка: не принимаем голый тег (`script`, `div`, ...) без атрибутов и контента.
                if content.is_empty() && is_overbroad_bare_selector(&css_selector) {
                    return false;
                }
                // Голые структурные контейнеры (`div`, `section`, `main`, ...) с проверкой текста
                // без `max-length` слишком легко сносят родительскую обёртку на сайтах.
                if !content.is_empty()
                    && content.max_length.is_none()
                    && is_bare_structural_container(&css_selector)
                {
                    return false;
                }

                // Валидируем CSS-селектор сразу на этапе загрузки правил через `lol_html`.
                if css_selector.parse::<Selector>().is_err() {
                    return false;
                }

                let rule = HtmlRule {
                    raw_spec: spec_trimmed.to_string(),
                    preview: make_rule_preview(trimmed),
                    css_selector,
                    include_domains,
                    exclude_domains,
                    content,
                };
                let idx = self.rules.len();
                for dm in &rule.include_domains {
                    match dm {
                        DomainMatcher::Suffix(dom) => {
                            self.rules_by_domain
                                .entry(dom.clone())
                                .or_default()
                                .push(idx);
                        }
                        DomainMatcher::WildcardTld(prefix) => {
                            let key = wildcard_index_label(prefix);
                            self.rules_by_wildcard_label
                                .entry(key.to_string())
                                .or_default()
                                .push(idx);
                        }
                    }
                }
                self.rules.push(rule);
                true
            }
        }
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

    /// Быстрая проверка на стадии заголовков ответа: есть ли активные HTML-правила для хоста.
    pub fn has_matching_rules(&self, host: &str) -> bool {
        !self.active_rules_for(host).is_empty()
    }

    /// Применяет все активные HTML-правила к разжатому HTML-документу.
    /// Возвращает `Some((cleaned_html, removed_elements, matched_previews))`, только если удалён >= 1 элемент.
    pub fn apply(&self, host: &str, html: &str) -> Option<(String, usize, Vec<String>)> {
        if html.is_empty() || html.len() > MAX_HTML_FILTER_BYTES {
            return None;
        }

        let active = self.active_rules_for(host);
        if active.is_empty() {
            return None;
        }

        let mut unconditional_selectors: Vec<(&str, &str)> = Vec::new();
        let mut conditional_groups: Vec<(&str, Vec<&HtmlRule>)> = Vec::new();

        for rule in active {
            if rule.content.is_empty() {
                if !unconditional_selectors
                    .iter()
                    .any(|(sel, _)| *sel == rule.css_selector.as_str())
                {
                    unconditional_selectors
                        .push((rule.css_selector.as_str(), rule.preview.as_str()));
                }
            } else if let Some((_, group)) = conditional_groups
                .iter_mut()
                .find(|(sel, _)| *sel == rule.css_selector.as_str())
            {
                group.push(rule);
            } else {
                conditional_groups.push((rule.css_selector.as_str(), vec![rule]));
            }
        }

        let mut current: Option<String> = None;
        let mut total_removed = 0usize;
        let mut matched_previews: Vec<String> = Vec::new();

        // 1. Безусловные правила (селектор без проверки текстового содержимого) — один проход.
        if !unconditional_selectors.is_empty() {
            let input = current.as_deref().unwrap_or(html);
            if let Some((next, removed, previews)) =
                apply_unconditional_pass(input, &unconditional_selectors)
            {
                current = Some(next);
                total_removed += removed;
                push_unique_previews(&mut matched_previews, previews);
            }
        }

        // 2. Правила с проверкой контента (`tag-content`, `wildcard`, `:has-text`, `min/max-length`):
        // группируются по CSS-селектору (обычно 1 группа `script`), Pass 1 собирает текст и иерархию,
        // Pass 2 запускается только при попадании.
        for (selector_str, group) in conditional_groups {
            let input = current.as_deref().unwrap_or(html);
            if let Some((next, removed, previews)) =
                apply_content_group_pass(input, selector_str, &group)
            {
                current = Some(next);
                total_removed += removed;
                push_unique_previews(&mut matched_previews, previews);
            }
        }

        if total_removed == 0 {
            None
        } else {
            current.map(|out| (out, total_removed, matched_previews))
        }
    }

    fn active_rules_for<'a>(&'a self, host: &str) -> Vec<&'a HtmlRule> {
        if self.rules.is_empty() || host.is_empty() {
            return Vec::new();
        }

        let mut cand_indices = Vec::new();
        for_each_host_suffix(host, |suffix| {
            if let Some(list) = self.rules_by_domain.get(suffix) {
                cand_indices.extend_from_slice(list);
            }
        });
        if !self.rules_by_wildcard_label.is_empty() {
            for_each_wildcard_label(host, |label| {
                if let Some(list) = self.rules_by_wildcard_label.get(label) {
                    cand_indices.extend_from_slice(list);
                }
            });
        }
        if cand_indices.is_empty() {
            return Vec::new();
        }
        if cand_indices.len() > 1 {
            cand_indices.sort_unstable();
            cand_indices.dedup();
        }

        let mut matched_rules: Vec<&HtmlRule> = Vec::new();
        for idx in cand_indices {
            let rule = &self.rules[idx];
            if rule.matches_host(host) {
                matched_rules.push(rule);
            }
        }
        if matched_rules.is_empty() {
            return Vec::new();
        }

        // Проверяем исключения (`$@$`, `#@^`)
        if !self.exceptions.is_empty() {
            let mut exc_indices = Vec::new();
            for_each_host_suffix(host, |suffix| {
                if let Some(list) = self.exceptions_by_domain.get(suffix) {
                    exc_indices.extend_from_slice(list);
                }
            });
            if !self.exceptions_by_wildcard_label.is_empty() {
                for_each_wildcard_label(host, |label| {
                    if let Some(list) = self.exceptions_by_wildcard_label.get(label) {
                        exc_indices.extend_from_slice(list);
                    }
                });
            }
            exc_indices.extend_from_slice(&self.global_exceptions);

            let mut exact_excepted: HashSet<&str> = HashSet::new();
            for idx in exc_indices {
                let exc = &self.exceptions[idx];
                if !exc.matches_host(host) {
                    continue;
                }
                match exc.raw_spec.as_deref() {
                    None => return Vec::new(),
                    Some(spec) => {
                        exact_excepted.insert(spec);
                    }
                }
            }

            if !exact_excepted.is_empty() {
                matched_rules.retain(|r| !exact_excepted.contains(r.raw_spec.as_str()));
            }
        }

        matched_rules
    }
}

/// Проверяет, является ли `Content-Type` HTML-документом.
pub fn is_html_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return false;
    };
    let mime = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime == "text/html" || mime == "application/xhtml+xml"
}

fn push_unique_previews(dst: &mut Vec<String>, src: Vec<String>) {
    for p in src {
        if dst.len() >= MAX_MATCHED_PREVIEWS {
            break;
        }
        if !dst.iter().any(|cur| cur == &p) {
            dst.push(p);
        }
    }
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

fn apply_unconditional_pass(
    html: &str,
    selectors: &[(&str, &str)],
) -> Option<(String, usize, Vec<String>)> {
    let parsed_selectors: Vec<(Selector, &str)> = selectors
        .iter()
        .filter_map(|&(s, preview)| s.parse::<Selector>().ok().map(|sel| (sel, preview)))
        .collect();
    if parsed_selectors.is_empty() {
        return None;
    }

    let removed = Rc::new(RefCell::new(0usize));
    let matched_previews = Rc::new(RefCell::new(Vec::<String>::new()));
    let mut settings = RewriteStrSettings::new().with_strict(false);
    for (sel, preview) in &parsed_selectors {
        let rem_cb = Rc::clone(&removed);
        let prev_cb = Rc::clone(&matched_previews);
        let preview_owned = (*preview).to_string();
        let handlers =
            ElementContentHandlers::default().element(move |el: &mut Element<'_, '_>| {
                el.remove();
                *rem_cb.borrow_mut() += 1;
                let mut list = prev_cb.borrow_mut();
                if list.len() < MAX_MATCHED_PREVIEWS && !list.iter().any(|p| p == &preview_owned) {
                    list.push(preview_owned.clone());
                }
                Ok(())
            });
        settings = settings.append_element_content_handler((Cow::Borrowed(sel), handlers));
    }

    let rewritten = rewrite_str(html, settings).ok()?;
    let count = *removed.borrow();
    if count == 0 {
        None
    } else {
        let previews = matched_previews.borrow().clone();
        Some((rewritten, count, previews))
    }
}

struct ActiveCapture {
    id: usize,
    parent_id: Option<usize>,
    text: String,
    total_len: usize,
}

struct FinishedCapture {
    id: usize,
    parent_id: Option<usize>,
    text: String,
    total_len: usize,
}

#[derive(Default)]
struct Pass1State {
    next_id: usize,
    stack: Vec<ActiveCapture>,
    finished: Vec<FinishedCapture>,
}

fn apply_content_group_pass(
    html: &str,
    selector_str: &str,
    rules: &[&HtmlRule],
) -> Option<(String, usize, Vec<String>)> {
    let selector: Selector = selector_str.parse().ok()?;
    let state = Rc::new(RefCell::new(Pass1State::default()));

    // Pass 1: нулевой буфер вывода — только собираем текст и иерархию элементов.
    {
        let st_el = Rc::clone(&state);
        let st_txt = Rc::clone(&state);

        let handlers = ElementContentHandlers::default()
            .element(move |el: &mut Element<'_, '_>| {
                let mut st = st_el.borrow_mut();
                let id = st.next_id;
                st.next_id += 1;
                let parent_id = st.stack.last().map(|p| p.id);

                if !el.can_have_content() {
                    st.finished.push(FinishedCapture {
                        id,
                        parent_id,
                        text: String::new(),
                        total_len: 0,
                    });
                    return Ok(());
                }

                st.stack.push(ActiveCapture {
                    id,
                    parent_id,
                    text: String::new(),
                    total_len: 0,
                });
                drop(st);

                let st_end = Rc::clone(&st_el);
                let _ = el.on_end_tag(end_tag!(move |_end| {
                    let mut st = st_end.borrow_mut();
                    if let Some(done) = st.stack.pop() {
                        st.finished.push(FinishedCapture {
                            id: done.id,
                            parent_id: done.parent_id,
                            text: done.text,
                            total_len: done.total_len,
                        });
                    }
                    Ok(())
                }));
                Ok(())
            })
            .text(move |chunk: &mut TextChunk<'_>| {
                let part = chunk.as_str();
                if part.is_empty() {
                    return Ok(());
                }
                let mut st = st_txt.borrow_mut();
                for active in &mut st.stack {
                    active.total_len = active.total_len.saturating_add(part.len());
                    if active.text.len() < MAX_CAPTURED_TEXT_BYTES {
                        let remain = MAX_CAPTURED_TEXT_BYTES - active.text.len();
                        if part.len() <= remain {
                            active.text.push_str(part);
                        } else {
                            let mut cut = remain;
                            while cut > 0 && !part.is_char_boundary(cut) {
                                cut -= 1;
                            }
                            active.text.push_str(&part[..cut]);
                        }
                    }
                }
                Ok(())
            });

        let settings = Settings::new()
            .with_strict(false)
            .append_element_content_handler((Cow::Borrowed(&selector), handlers));

        let mut rewriter = HtmlRewriter::new(settings, |_: &[u8]| {});
        rewriter.write(html.as_bytes()).ok()?;
        rewriter.end().ok()?;
    }

    // Разворачиваем незакрытые теги (если HTML битый в хвосте) и отбираем верхнеуровневые ID на удаление.
    let mut to_remove: HashSet<usize> = HashSet::new();
    let mut matched_previews: Vec<String> = Vec::new();
    {
        let mut st = state.borrow_mut();
        while let Some(unclosed) = st.stack.pop() {
            st.finished.push(FinishedCapture {
                id: unclosed.id,
                parent_id: unclosed.parent_id,
                text: unclosed.text,
                total_len: unclosed.total_len,
            });
        }

        let parent_map: HashMap<usize, Option<usize>> = st
            .finished
            .iter()
            .map(|item| (item.id, item.parent_id))
            .collect();

        let mut matched: HashMap<usize, &str> = HashMap::new();
        for item in &st.finished {
            if let Some(hit_rule) = rules
                .iter()
                .find(|r| r.content.matches(&item.text, item.total_len))
            {
                matched.insert(item.id, hit_rule.preview.as_str());
            }
        }

        // При вложенных одноимённых контейнерах (например, `div` внутри `div`) внешний узел
        // накапливает текст потомков. Удаляем строго самый глубокий совпавший элемент,
        // чтобы не снести родительскую обёртку вместе с видеоплеером.
        let mut has_matched_descendant: HashSet<usize> = HashSet::new();
        for &id in matched.keys() {
            let mut ancestor = parent_map.get(&id).copied().flatten();
            while let Some(pid) = ancestor {
                if !has_matched_descendant.insert(pid) {
                    break;
                }
                ancestor = parent_map.get(&pid).copied().flatten();
            }
        }

        for item in &st.finished {
            let Some(&preview) = matched.get(&item.id) else {
                continue;
            };
            if !has_matched_descendant.contains(&item.id) {
                to_remove.insert(item.id);
                if matched_previews.len() < MAX_MATCHED_PREVIEWS
                    && !matched_previews.iter().any(|p| p == preview)
                {
                    matched_previews.push(preview.to_string());
                }
            }
        }
    }

    if to_remove.is_empty() {
        return None;
    }

    // Pass 2: `lol_html` вызывает обработчик для каждого элемента в порядке документа даже
    // внутри уже удалённого родителя, поэтому счётчик всегда идёт строго +1.
    let counter = Rc::new(RefCell::new(0usize));
    let removed = Rc::new(RefCell::new(0usize));
    let targets = Rc::new(to_remove);

    let counter_cb = Rc::clone(&counter);
    let removed_cb = Rc::clone(&removed);
    let targets_cb = Rc::clone(&targets);

    let handlers = ElementContentHandlers::default().element(move |el: &mut Element<'_, '_>| {
        let id = *counter_cb.borrow();
        *counter_cb.borrow_mut() = id + 1;
        if targets_cb.contains(&id) {
            el.remove();
            *removed_cb.borrow_mut() += 1;
        }
        Ok(())
    });

    let settings = RewriteStrSettings::new()
        .with_strict(false)
        .append_element_content_handler((Cow::Borrowed(&selector), handlers));

    let rewritten = rewrite_str(html, settings).ok()?;
    let count = *removed.borrow();
    if count == 0 {
        None
    } else {
        Some((rewritten, count, matched_previews))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HtmlRuleKind {
    AdguardRule,
    AdguardException,
    UboRule,
    UboException,
}

fn split_html_rule(line: &str) -> Option<(&str, HtmlRuleKind, &str)> {
    const SEPS: &[(&str, HtmlRuleKind)] = &[
        ("$@$", HtmlRuleKind::AdguardException),
        ("$$", HtmlRuleKind::AdguardRule),
        ("#@^", HtmlRuleKind::UboException),
        ("##^", HtmlRuleKind::UboRule),
    ];

    // Ищем самый левый разделитель, чтобы не перепутать с `$$` внутри текста правила.
    let mut best: Option<(usize, usize, HtmlRuleKind)> = None;
    for &(sep, kind) in SEPS {
        if let Some(pos) = line.find(sep) {
            if best.is_none_or(|(best_pos, _, _)| pos < best_pos) {
                best = Some((pos, sep.len(), kind));
            }
        }
    }

    let (pos, len, kind) = best?;
    let domains_raw = line[..pos].trim();
    // Отсекаем сетевые правила вида `||site.com$replace=/a/$$/` и AdGuard-модификаторы `[$path=...]`
    if domains_raw.contains('/')
        || domains_raw.contains('$')
        || domains_raw.contains('|')
        || domains_raw.contains('[')
        || domains_raw.contains(']')
        || domains_raw.starts_with("@@")
    {
        return None;
    }

    Some((domains_raw, kind, &line[pos + len..]))
}

/// Парсит доменный префикс перед `$$` / `##^`.
/// При встрече неподдерживаемого домена (например, `/regex/` или `*foo*`) возвращает `None`,
/// чтобы правило было отклонено целиком, а не расширено до глобального.
fn parse_domain_prefix(raw: &str) -> Option<(Vec<DomainMatcher>, Vec<DomainMatcher>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some((Vec::new(), Vec::new()));
    }

    let mut inc = Vec::new();
    let mut exc = Vec::new();
    for item in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(neg) = item.strip_prefix('~') {
            let dm = DomainMatcher::parse(neg)?;
            exc.push(dm);
        } else {
            let dm = DomainMatcher::parse(item)?;
            inc.push(dm);
        }
    }
    Some((inc, exc))
}

fn contains_unsupported_html_pseudo(spec: &str) -> bool {
    const UNSUPPORTED: &[&str] = &[
        ":not(",
        ":has(",
        ":upward(",
        ":xpath(",
        ":matches-",
        ":-abp-",
        ":watch-attr(",
        ":remove(",
        ":style(",
        ":others(",
    ];
    let low = spec.to_ascii_lowercase();
    UNSUPPORTED.iter().any(|tok| low.contains(tok))
}

/// Разбирает AdGuard-селектор вида `script[tag-content="adblock"][max-length="5000"][type="text/javascript"]`.
fn parse_adguard_html_spec(spec: &str) -> Option<(String, ContentFilter)> {
    let bytes = spec.as_bytes();
    let mut css = String::with_capacity(spec.len());
    let mut content = ContentFilter::default();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'[' {
            let ch = spec[i..].chars().next()?;
            css.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let close_idx = find_closing_bracket(spec, i)?;
        let inner = &spec[i + 1..close_idx];

        if let Some((attr_name, attr_val)) = parse_bracket_kv(inner) {
            match attr_name.to_ascii_lowercase().as_str() {
                "tag-content" => {
                    if attr_val.is_empty() {
                        return None;
                    }
                    content.predicates.push(TextPredicate::Substring(attr_val));
                }
                "wildcard" => {
                    let re = compile_wildcard_regex(&attr_val)?;
                    content.predicates.push(TextPredicate::Regex(re));
                }
                "min-length" => {
                    let n = attr_val.trim().parse::<usize>().ok()?;
                    content.min_length = Some(content.min_length.map_or(n, |cur| cur.max(n)));
                }
                "max-length" => {
                    let n = attr_val.trim().parse::<usize>().ok()?;
                    content.max_length = Some(content.max_length.map_or(n, |cur| cur.min(n)));
                }
                // Сложные родительские модификаторы AdGuard не поддерживаем — отбрасываем правило,
                // чтобы не снести лишние элементы.
                "parent-elements" | "parent-search-level" => return None,
                _ => {
                    // Обычный HTML-атрибут (`[src*="..."]`, `[id="ad"]`) остаётся в CSS-селекторе.
                    css.push_str(&spec[i..=close_idx]);
                }
            }
        } else {
            css.push_str(&spec[i..=close_idx]);
        }

        i = close_idx + 1;
    }

    let css_trimmed = css.trim();
    if css_trimmed.is_empty() {
        return None;
    }
    Some((css_trimmed.to_string(), content))
}

/// Разбирает uBO HTML-правило вида `script:has-text(adblock):min-text-length(50)` или `div.ad`.
fn parse_ubo_html_spec(spec: &str) -> Option<(String, ContentFilter)> {
    let mut css = String::with_capacity(spec.len());
    let mut content = ContentFilter::default();
    let mut i = 0usize;

    while i < spec.len() {
        let rest = &spec[i..];

        if let Some((op_len, op_kind)) = match_ubo_pseudo_prefix(rest) {
            let arg_start = i + op_len;
            let close_paren = find_matching_paren(spec, arg_start)?;
            let arg = &spec[arg_start..close_paren];

            match op_kind {
                UboHtmlOp::HasText => {
                    let pred = parse_has_text_arg(arg)?;
                    content.predicates.push(pred);
                }
                UboHtmlOp::MinTextLength => {
                    let n = arg.trim().parse::<usize>().ok()?;
                    content.min_length = Some(content.min_length.map_or(n, |cur| cur.max(n)));
                }
            }

            i = close_paren + 1;
            continue;
        }

        let ch = rest.chars().next()?;
        css.push(ch);
        i += ch.len_utf8();
    }

    let css_trimmed = css.trim();
    if css_trimmed.is_empty() {
        return None;
    }
    Some((css_trimmed.to_string(), content))
}

#[derive(Clone, Copy)]
enum UboHtmlOp {
    HasText,
    MinTextLength,
}

fn match_ubo_pseudo_prefix(rest: &str) -> Option<(usize, UboHtmlOp)> {
    const OPS: &[(&str, UboHtmlOp)] = &[
        (":has-text(", UboHtmlOp::HasText),
        (":contains(", UboHtmlOp::HasText),
        (":min-text-length(", UboHtmlOp::MinTextLength),
    ];
    let bytes = rest.as_bytes();
    for &(prefix, op) in OPS {
        let p = prefix.as_bytes();
        if bytes
            .get(..p.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(p))
        {
            return Some((p.len(), op));
        }
    }
    None
}

fn parse_has_text_arg(arg: &str) -> Option<TextPredicate> {
    if arg.is_empty() {
        return None;
    }
    if let Some(after_open) = arg.strip_prefix('/') {
        if let Some(close_rel) = find_unescaped_slash(after_open, 0) {
            let pattern = after_open[..close_rel].replace(r"\/", "/");
            if pattern.is_empty() {
                return None;
            }
            let flags = &after_open[close_rel + 1..];
            let mut ci = false;
            let mut ml = false;
            let mut dot_nl = false;
            for ch in flags.chars() {
                match ch {
                    'i' | 'I' => ci = true,
                    'm' | 'M' => ml = true,
                    's' | 'S' => dot_nl = true,
                    'g' | 'G' | 'u' | 'U' => {}
                    _ => return None,
                }
            }
            let re = RegexBuilder::new(&pattern)
                .case_insensitive(ci)
                .multi_line(ml)
                .dot_matches_new_line(dot_nl)
                .size_limit(REGEX_SIZE_LIMIT)
                .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
                .build()
                .ok()?;
            return Some(TextPredicate::Regex(re));
        }
    }
    Some(TextPredicate::Substring(arg.to_string()))
}

fn compile_wildcard_regex(wildcard: &str) -> Option<Regex> {
    if wildcard.is_empty() {
        return None;
    }
    let mut expr = String::with_capacity(wildcard.len() * 2 + 8);
    for ch in wildcard.chars() {
        if ch == '*' {
            expr.push_str(".*");
        } else {
            if matches!(
                ch,
                '\\' | '.' | '+' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
            ) {
                expr.push('\\');
            }
            expr.push(ch);
        }
    }
    RegexBuilder::new(&expr)
        .dot_matches_new_line(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .ok()
}

fn find_closing_bracket(s: &str, open_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = open_idx + 1;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                // В AdGuard внутри `"..."` кавычка часто экранируется удвоением `""`
                if i + 1 < bytes.len() && bytes[i + 1] == q {
                    i += 2;
                    continue;
                }
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_bracket_kv(inner: &str) -> Option<(&str, String)> {
    let eq = inner.find('=')?;
    let key = inner[..eq].trim();
    // Если перед `=` стоит оператор CSS (`*=`, `^=`, `$=`, `~=`, `|=`), это обычный CSS-атрибут.
    if key.ends_with(['*', '^', '$', '~', '|']) {
        return None;
    }
    let raw_val = inner[eq + 1..].trim();
    let val = if (raw_val.starts_with('"') && raw_val.ends_with('"') && raw_val.len() >= 2)
        || (raw_val.starts_with('\'') && raw_val.ends_with('\'') && raw_val.len() >= 2)
    {
        let q = raw_val.as_bytes()[0] as char;
        let inner_val = &raw_val[1..raw_val.len() - 1];
        unescape_adguard_quoted(inner_val, q)
    } else {
        raw_val.to_string()
    };
    Some((key, val))
}

fn unescape_adguard_quoted(s: &str, quote: char) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == quote && chars.peek() == Some(&quote) {
            chars.next();
            out.push(quote);
        } else if ch == '\\' {
            if let Some(next) = chars.next() {
                if next == quote || next == '\\' {
                    out.push(next);
                } else {
                    out.push('\\');
                    out.push(next);
                }
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn find_matching_paren(s: &str, start_after_open: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start_after_open;
    let mut depth = 1usize;
    let mut in_regex = bytes.get(start_after_open) == Some(&b'/');
    if in_regex {
        i += 1;
    }

    while i < bytes.len() {
        let b = bytes[i];
        if in_regex {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'/' {
                in_regex = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn is_bare_document_root(sel: &str) -> bool {
    let low = sel.trim().to_ascii_lowercase();
    matches!(low.as_str(), "*" | "html" | "head" | "body")
}

fn is_bare_structural_container(sel: &str) -> bool {
    let low = sel.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "div" | "section" | "main" | "article" | "aside" | "header" | "footer" | "nav"
    )
}

fn is_overbroad_bare_selector(sel: &str) -> bool {
    let low = sel.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "*" | "html"
            | "head"
            | "body"
            | "script"
            | "style"
            | "div"
            | "section"
            | "main"
            | "article"
            | "aside"
            | "header"
            | "footer"
            | "nav"
            | "span"
            | "a"
            | "p"
            | "iframe"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adguard_and_ubo_html_rules_strip_inline_ad_scripts_and_keep_clean_ones() {
        let mut eng = HtmlFilterEngine::new();
        assert!(eng.add_rule_line(
            r#"cinema.test$$script[tag-content="window.adblockDetect"][max-length="200"]"#
        ));
        assert!(eng
            .add_rule_line(r#"cinema.test##^script:has-text(/vast_url\s*=\s*['"]https?:\/\//i)"#));
        assert!(eng.add_rule_line(r#"cinema.test$$div[id="preroll-banner"]"#));
        // Голый тег без ограничений, корневые теги и голый div/section без max-length отбрасываются
        assert!(!eng.add_rule_line("cinema.test$$script"));
        assert!(!eng.add_rule_line(r#"cinema.test$$div[tag-content="Casino"]"#));
        assert!(!eng.add_rule_line(r#"cinema.test$$section[tag-content="Casino"]"#));
        assert!(!eng.add_rule_line(r#"cinema.test$$body[tag-content="Casino"][max-length="50"]"#));
        // Неподдерживаемый parent-elements должен отбрасываться
        assert!(!eng.add_rule_line(r#"cinema.test$$div[parent-elements="body"]"#));

        let html = r#"<!doctype html><html><head>
<script>window.adblockDetect = true;</script>
<script>const player = { ok: true };</script>
<script>var vast_url = "https://ads.test/vast.xml";</script>
</head><body>
<div id="preroll-banner">Casino</div>
<div id="player">Movie</div>
</body></html>"#;

        assert!(eng.has_matching_rules("cinema.test"));
        assert!(!eng.has_matching_rules("other.test"));

        let (clean, removed, previews) = eng
            .apply("cinema.test", html)
            .expect("должен вырезать 2 скрипта и 1 баннер");
        assert_eq!(removed, 3);
        assert_eq!(previews.len(), 3);
        assert!(!clean.contains("adblockDetect"));
        assert!(!clean.contains("vast_url"));
        assert!(!clean.contains("preroll-banner"));
        assert!(clean.contains("const player = { ok: true };"));
        assert!(clean.contains(r#"<div id="player">Movie</div>"#));
    }

    #[test]
    fn html_filter_handles_nested_elements_wildcard_and_exceptions() {
        let mut eng = HtmlFilterEngine::new();
        assert!(!eng.add_rule_line(r#"nest.test$$div[wildcard="*SPONSOR*BLOCK*"]"#));
        assert!(
            eng.add_rule_line(r#"nest.test$$div[wildcard="*SPONSOR*BLOCK*"][max-length="200"]"#)
        );
        assert!(eng.add_rule_line(r#"exc.test$$script[tag-content="keep_me"]"#));
        assert!(eng.add_rule_line(r#"exc.test$$script[tag-content="drop_me"]"#));
        assert!(eng.add_rule_line(r#"exc.test$@$script[tag-content="keep_me"]"#));
        assert!(eng.add_rule_line(r#"alloff.test$$script[tag-content="drop_me"]"#));
        assert!(eng.add_rule_line("alloff.test$@$*"));

        // Вложенные <div>: удаляется самый глубокий совпавший узел, чтобы обёртка и плеер внутри уцелели
        let nested_html = r#"<div id="app"><div id="player">Movie</div><div class="ad">SPONSOR A BLOCK</div></div><div>clean</div><div>SPONSOR B BLOCK</div>"#;
        let (clean_nested, rem_nested, _) = eng
            .apply("nest.test", nested_html)
            .expect("должен удалить оба рекламных div-блока");
        assert_eq!(rem_nested, 2);
        assert_eq!(
            clean_nested,
            r#"<div id="app"><div id="player">Movie</div></div><div>clean</div>"#
        );

        // Точечное исключение `$@$` защищает keep_me, но удаляет drop_me
        let exc_html = "<script>keep_me()</script><script>drop_me()</script>";
        let (clean_exc, rem_exc, _) = eng.apply("exc.test", exc_html).unwrap();
        assert_eq!(rem_exc, 1);
        assert_eq!(clean_exc, "<script>keep_me()</script>");

        // Глобальное `$@$*` полностью выключает HTML-фильтрацию на домене
        assert!(!eng.has_matching_rules("alloff.test"));
        assert!(eng.apply("alloff.test", exc_html).is_none());
    }

    #[test]
    fn html_filter_rejects_generic_and_unsupported_rules_and_isolates_wildcard_domains() {
        let mut eng = HtmlFilterEngine::new();
        // Бесдоменные, только с отрицанием и с неподдерживаемыми псевдоклассами/модификаторами отклоняются
        assert!(!eng.add_rule_line(r#"$$script[tag-content="adblock"]"#));
        assert!(!eng.add_rule_line(r#"~safe.test$$script[tag-content="adblock"]"#));
        assert!(!eng.add_rule_line(r#"##^script:has-text(adblock)"#));
        assert!(!eng.add_rule_line(r#"site.test##^script:not(:has-text(player))"#));
        assert!(!eng.add_rule_line(r#"site.test##^div:has(span.ad)"#));
        assert!(!eng.add_rule_line(r#"[$path=/watch]site.test$$script[tag-content="adblock"]"#));
        assert!(!eng.add_rule_line(r#"/^kinogo\./$$script[tag-content="adblock"]"#));

        // Wildcard TLD (`kinogo.*`) принимается, но изолируется строго на `kinogo.*`
        assert!(eng.add_rule_line(r#"kinogo.*$$script[tag-content="adblockDetect"]"#));
        assert_eq!(eng.rule_count(), 1);

        assert!(eng.has_matching_rules("s1.kinogo.biz"));
        assert!(!eng.has_matching_rules("youtube.com"));
        assert!(!eng.has_matching_rules("open.spotify.com"));
        assert!(!eng.has_matching_rules("kodikplayer.com"));

        let html = "<script>adblockDetect()</script><script>play()</script>";
        let (clean, rem, previews) = eng.apply("s1.kinogo.biz", html).unwrap();
        assert_eq!(rem, 1);
        assert_eq!(clean, "<script>play()</script>");
        assert!(previews[0].contains("kinogo.*"));

        // Исключение по wildcard-домену отключает правило на `kinogo.*`
        assert!(eng.add_rule_line("kinogo.*$@$*"));
        assert!(!eng.has_matching_rules("s1.kinogo.biz"));
    }
}
