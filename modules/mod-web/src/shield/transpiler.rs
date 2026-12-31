/// Статистика трансляции AdGuard-правил в нативный синтаксис uBlock Origin для `adblock-rust`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranspileStats {
    pub scriptlets: usize,
    pub extended_css: usize,
    pub style_rules: usize,
}

impl TranspileStats {
    pub fn total(self) -> usize {
        self.scriptlets + self.extended_css + self.style_rules
    }

    pub fn add_assign(&mut self, other: Self) {
        self.scriptlets += other.scriptlets;
        self.extended_css += other.extended_css;
        self.style_rules += other.style_rules;
    }
}

/// Переводит фильтр-лист со смешанным синтаксисом (uBO + AdGuard Russian/Base + EasyList/RuAdList)
/// в чистый синтаксис uBlock Origin, полностью понимаемый `adblock-rust 0.13` (`css-validation`):
/// - `#%#//scriptlet('name', 'arg1', ...)` -> `##+js(name, arg1, ...)` (и `#@%#` -> `#@#+js(...)`);
/// - `#?#selector:contains(x)` -> `##selector:has-text(x)` (и `#@#?` -> `#@#`);
/// - `#$#selector { prop: val; }` -> `##selector:style(prop: val;)` (и `remove: true;` -> `:remove()`);
/// - `#$?#selector:has-text(x) { ... }` -> `##selector:has-text(x):style(...)`.
pub fn transpile_adguard_to_ubo(raw: &str) -> (String, TranspileStats) {
    let mut out = String::with_capacity(raw.len());
    let mut stats = TranspileStats::default();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('!')
            || trimmed.starts_with('[')
            || !trimmed.contains('#')
        {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        if let Some(converted) = try_transpile_scriptlet(trimmed) {
            stats.scriptlets += 1;
            out.push_str(&converted);
            out.push('\n');
            continue;
        }

        if let Some(converted) = try_transpile_style_rule(trimmed) {
            stats.style_rules += 1;
            out.push_str(&converted);
            out.push('\n');
            continue;
        }

        if let Some(converted) = try_transpile_extended_css(trimmed) {
            stats.extended_css += 1;
            out.push_str(&converted);
            out.push('\n');
            continue;
        }

        // Сырые AdGuard JS-правила (`#%#var x = ...` без `//scriptlet(`) `adblock-rust` не исполняет
        if trimmed.contains("#%#") || trimmed.contains("#@%#") {
            continue;
        }

        out.push_str(line);
        out.push('\n');
    }

    (out, stats)
}

fn is_valid_cosmetic_domain_prefix(domains: &str) -> bool {
    let d = domains.trim();
    if d.is_empty() {
        return true;
    }
    // Пропускаем специфичные модификаторы AdGuard `[$path=...]` / `[$app=...]`
    if d.starts_with('[') || d.contains(' ') {
        return false;
    }
    true
}

fn try_transpile_scriptlet(line: &str) -> Option<String> {
    let (domains, is_exception, body) = if let Some((d, b)) = line.split_once("#@%#") {
        (d, true, b.trim())
    } else if let Some((d, b)) = line.split_once("#%#") {
        (d, false, b.trim())
    } else {
        return None;
    };

    if !is_valid_cosmetic_domain_prefix(domains) {
        return None;
    }

    let inner = body.strip_prefix("//scriptlet(")?.strip_suffix(')')?;
    let args = parse_js_string_args(inner)?;
    if args.is_empty() {
        return None;
    }

    let raw_name = args[0].trim();
    if raw_name.is_empty() {
        return None;
    }
    let name = canonicalize_adguard_scriptlet_name(raw_name);

    let is_set_const = matches!(
        name,
        "set-constant" | "set" | "ubo-set-constant.js" | "ubo-set.js"
    );

    let mut formatted = Vec::with_capacity(args.len());
    formatted.push(name.to_string());
    for (idx, arg) in args.iter().enumerate().skip(1) {
        if is_set_const && idx == 2 && arg.is_empty() {
            formatted.push("''".to_string());
        } else {
            formatted.push(escape_ubo_scriptlet_arg(arg));
        }
    }

    let sep = if is_exception { "#@#+" } else { "##+" };
    Some(format!("{domains}{sep}js({})", formatted.join(", ")))
}

fn canonicalize_adguard_scriptlet_name(name: &str) -> &str {
    match name {
        "prevent-fetch" => "no-fetch-if",
        "prevent-xhr" => "no-xhr-if",
        "prevent-setTimeout" => "no-setTimeout-if",
        "prevent-setInterval" => "no-setInterval-if",
        "prevent-window-open" => "no-window-open-if",
        "prevent-addEventListener" => "addEventListener-defuser",
        "prevent-eval-if" => "noeval-if",
        "trusted-set-constant" => "set-constant",
        other => other,
    }
}

fn escape_ubo_scriptlet_arg(arg: &str) -> String {
    if !arg.contains(',') {
        return arg.to_string();
    }
    arg.replace(',', r"\,")
}

/// Разбирает список строковых аргументов JS вида `'prevent-fetch', '/ads|vast/', 'method:GET'`
/// с поддержкой одинарных/двойных кавычек и backslash-экранирования.
fn parse_js_string_args(inner: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut chars = inner.chars().peekable();

    loop {
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        let Some(&quote) = chars.peek() else {
            break;
        };
        if quote != '\'' && quote != '"' {
            return None;
        }
        chars.next();

        let mut cur = String::new();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '\\' {
                {
                    let esc = chars.next()?;
                    match esc {
                        '\'' | '"' | '\\' => cur.push(esc),
                        'n' => cur.push('\n'),
                        'r' => cur.push('\r'),
                        't' => cur.push('\t'),
                        other => {
                            // Сохраняем regex-экранирование вроде `\.`, `\d`, `\s`, `\/`
                            cur.push('\\');
                            cur.push(other);
                        }
                    }
                }
            } else if c == quote {
                closed = true;
                break;
            } else {
                cur.push(c);
            }
        }
        if !closed {
            return None;
        }
        args.push(cur);

        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        match chars.peek() {
            Some(',') => {
                chars.next();
            }
            None => break,
            Some(_) => return None,
        }
    }

    Some(args)
}

fn try_transpile_style_rule(line: &str) -> Option<String> {
    let (domains, is_exception, body) = if let Some((d, b)) = line.split_once("#@$?#") {
        (d, true, b.trim())
    } else if let Some((d, b)) = line.split_once("#$?#") {
        (d, false, b.trim())
    } else if let Some((d, b)) = line.split_once("#@$#") {
        (d, true, b.trim())
    } else if let Some((d, b)) = line.split_once("#$#") {
        (d, false, b.trim())
    } else {
        return None;
    };

    if !is_valid_cosmetic_domain_prefix(domains) || body.starts_with('@') {
        return None;
    }

    let open = body.find('{')?;
    let close = body.rfind('}')?;
    if open >= close || !body[close + 1..].trim().is_empty() {
        return None;
    }
    let selector_raw = body[..open].trim();
    let style_raw = body[open + 1..close].trim();
    if selector_raw.is_empty() || style_raw.is_empty() || style_raw.contains('{') {
        return None;
    }

    let selector = normalize_extended_pseudos(selector_raw);
    let sep = if is_exception { "#@#" } else { "##" };

    let compact_style: String = style_raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if compact_style == "remove:true" || compact_style == "remove:true;" {
        return Some(format!("{domains}{sep}{selector}:remove()"));
    }

    Some(format!("{domains}{sep}{selector}:style({style_raw})"))
}

fn try_transpile_extended_css(line: &str) -> Option<String> {
    let (domains, is_exception, selector_raw) = if let Some((d, b)) = line.split_once("#@#?") {
        (d, true, b.trim())
    } else if let Some((d, b)) = line.split_once("#?#") {
        (d, false, b.trim())
    } else {
        return None;
    };

    if !is_valid_cosmetic_domain_prefix(domains) || selector_raw.is_empty() {
        return None;
    }

    let selector = normalize_extended_pseudos(selector_raw);
    let sep = if is_exception { "#@#" } else { "##" };
    Some(format!("{domains}{sep}{selector}"))
}

fn normalize_extended_pseudos(selector: &str) -> String {
    let mut s = selector.to_string();
    if s.contains(":-abp-contains(") {
        s = s.replace(":-abp-contains(", ":has-text(");
    }
    if s.contains(":contains(") {
        s = s.replace(":contains(", ":has-text(");
    }
    if s.contains(":-abp-has(") {
        s = s.replace(":-abp-has(", ":has(");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transpiles_adguard_scriptlets_with_regex_and_escapes() {
        let input = "\
kodikplayer.com#%#//scriptlet('prevent-fetch', '/vast|ads\\.xml/')
example.com,foo.org#@%#//scriptlet('set-constant', 'adConfig.enabled', 'false')
site.ru#%#//scriptlet('set-constant', 'bannerHtml', '')
site.ru#%#window.rawJsShouldBeDropped = 1;
||doubleclick.net^
";
        let (out, stats) = transpile_adguard_to_ubo(input);
        assert_eq!(stats.scriptlets, 3);
        assert!(out.contains("kodikplayer.com##+js(no-fetch-if, /vast|ads\\.xml/)"));
        assert!(out.contains("example.com,foo.org#@#+js(set-constant, adConfig.enabled, false)"));
        assert!(out.contains("site.ru##+js(set-constant, bannerHtml, '')"));
        assert!(!out.contains("rawJsShouldBeDropped"));
        assert!(out.contains("||doubleclick.net^"));
    }

    #[test]
    fn transpiles_adguard_extended_css_and_style_rules() {
        let input = "\
animejoya.ru#?#div.card:contains(Реклама)
ru.yummyani.me#?#.wrap:-abp-has(a[href*=\"bet\"])
cdnvideohub.com#$#body { overflow: auto !important; }
cdnvideohub.com#$?#.promo:contains(Casino) { remove: true; }
";
        let (out, stats) = transpile_adguard_to_ubo(input);
        assert_eq!(stats.extended_css, 2);
        assert_eq!(stats.style_rules, 2);
        assert!(out.contains("animejoya.ru##div.card:has-text(Реклама)"));
        assert!(out.contains("ru.yummyani.me##.wrap:has(a[href*=\"bet\"])"));
        assert!(out.contains("cdnvideohub.com##body:style(overflow: auto !important;)"));
        assert!(out.contains("cdnvideohub.com##.promo:has-text(Casino):remove()"));
    }
}
