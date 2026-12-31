use std::cmp::Ordering;
use std::fmt;

use opvs_core::config::UpdateChannel;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Numeric(u64),
    AlphaNum(String),
}

impl PreIdent {
    fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        if raw.bytes().all(|b| b.is_ascii_digit()) {
            // По SemVer 2.0.0 числовые идентификаторы не могут иметь ведущий ноль (кроме самого "0")
            if raw.len() > 1 && raw.starts_with('0') {
                return None;
            }
            return raw.parse::<u64>().ok().map(Self::Numeric);
        }
        Some(Self::AlphaNum(raw.to_string()))
    }
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNum(_)) => Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Семантическая версия по спецификации SemVer 2.0.0 (`vX.Y.Z[-pre][+build]`).
/// Метаданные сборки (`+build`) валидируются, но по стандарту не участвуют в сравнении.
#[derive(Debug, Clone, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreIdent>,
    raw_pre: Option<String>,
}

fn parse_core_num(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn is_valid_build_meta(raw: &str) -> bool {
    !raw.is_empty()
        && raw.split('.').all(|seg| {
            !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let no_prefix = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);

        let (without_build, build_part) = match no_prefix.split_once('+') {
            Some((left, right)) => (left, Some(right)),
            None => (no_prefix, None),
        };
        if let Some(build) = build_part {
            if !is_valid_build_meta(build) {
                return None;
            }
        }

        let (core, pre_part) = match without_build.split_once('-') {
            Some((left, right)) => (left, Some(right)),
            None => (without_build, None),
        };

        let mut parts = core.split('.');
        let major = parse_core_num(parts.next()?)?;
        let minor = parse_core_num(parts.next()?)?;
        let patch = parse_core_num(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }

        let mut pre = Vec::new();
        let raw_pre = if let Some(raw_p) = pre_part {
            if raw_p.is_empty() {
                return None;
            }
            for seg in raw_p.split('.') {
                pre.push(PreIdent::parse(seg)?);
            }
            Some(raw_p.to_string())
        } else {
            None
        };

        Some(Self {
            major,
            minor,
            patch,
            pre,
            raw_pre,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    /// Проверяет, проходит ли релиз с данной версией и флагом GitHub `prerelease` выбранный канал.
    pub fn allowed_for_channel(&self, channel: UpdateChannel, gh_prerelease: bool) -> bool {
        match channel {
            UpdateChannel::Stable => !self.is_prerelease() && !gh_prerelease,
            UpdateChannel::Prerelease => true,
        }
    }
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(ref pre) = self.raw_pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// Возвращает `true`, если `candidate` строго новее `current` (строгий SemVer 2.0.0).
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (SemVer::parse(current), SemVer::parse(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

fn parse_loose_numeric_version(raw: &str) -> Option<Vec<u64>> {
    let trimmed = raw.trim();
    let no_prefix = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = no_prefix
        .split(['-', '+'])
        .next()
        .unwrap_or(no_prefix)
        .trim();
    let mut parts = Vec::new();
    for seg in core.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse::<u64>().ok()?);
    }
    if parts.len() < 2 {
        return None;
    }
    Some(parts)
}

fn compare_loose_numeric(a: &[u64], b: &[u64]) -> Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    Ordering::Equal
}

/// Возвращает `true`, если версия элемента Каталога `candidate` строго новее `current`.
/// Использует SemVer 2.0.0, а для CalVer с ведущими нулями (например `yt-dlp` `2026.03.05`)
/// откатывается на числовое сравнение сегментов.
pub fn is_newer_catalog_version(current: &str, candidate: &str) -> bool {
    if let (Some(cur), Some(cand)) = (SemVer::parse(current), SemVer::parse(candidate)) {
        return cand > cur;
    }
    match (
        parse_loose_numeric_version(current),
        parse_loose_numeric_version(candidate),
    ) {
        (Some(cur), Some(cand)) => compare_loose_numeric(&cand, &cur) == Ordering::Greater,
        _ => false,
    }
}

/// Возвращает `true`, если текущая версия OPVS удовлетворяет `min_required`.
pub fn meets_min_version(current: &str, min_required: &str) -> bool {
    let trimmed = min_required.trim();
    if trimmed.is_empty() {
        return true;
    }
    match (SemVer::parse(current), SemVer::parse(trimmed)) {
        (Some(cur), Some(min)) => cur >= min,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_follows_spec_including_prereleases_and_build_meta() {
        let ordered = [
            "0.9.0-alpha",
            "0.9.0-alpha.1",
            "0.9.0-alpha.beta",
            "0.9.0-beta",
            "0.9.0-beta.2",
            "0.9.0-beta.11",
            "0.9.0-dev",
            "0.9.0-rc.1",
            "0.9.0-rc.2",
            "0.9.0-rc.10",
            "0.9.0",
            "1.0.0-alpha.1",
            "v1.0.0",
            "V1.0.1",
            "1.2.0",
            "2.0.0",
        ];
        let parsed: Vec<SemVer> = ordered.iter().map(|s| SemVer::parse(s).expect(s)).collect();
        for pair in parsed.windows(2) {
            assert!(pair[0] < pair[1], "expected {} < {}", pair[0], pair[1]);
        }

        // Build metadata не влияет на равенство
        let a = SemVer::parse("1.0.0+20261224").unwrap();
        let b = SemVer::parse("v1.0.0+git.abcdef").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.to_string(), "1.0.0");
    }

    #[test]
    fn semver_rejects_malformed_strings() {
        for bad in [
            "",
            "1.0",
            "1.0.0.0",
            "01.0.0",
            "1.02.0",
            "1.0.0-",
            "1.0.0-01",
            "1.0.0-alpha..1",
            "1.0.0+",
            "1.0.0+bad space",
            "vNext",
        ] {
            assert!(SemVer::parse(bad).is_none(), "should reject {bad:?}");
        }
    }

    #[test]
    fn channel_filter_and_version_helpers_work() {
        let dev = SemVer::parse("0.9.0-dev").unwrap();
        let rc = SemVer::parse("1.0.0-rc.1").unwrap();
        let stable = SemVer::parse("1.0.0").unwrap();

        assert!(!dev.allowed_for_channel(UpdateChannel::Stable, false));
        assert!(!rc.allowed_for_channel(UpdateChannel::Stable, false));
        assert!(!stable.allowed_for_channel(UpdateChannel::Stable, true));
        assert!(stable.allowed_for_channel(UpdateChannel::Stable, false));

        assert!(dev.allowed_for_channel(UpdateChannel::Prerelease, true));
        assert!(rc.allowed_for_channel(UpdateChannel::Prerelease, true));
        assert!(stable.allowed_for_channel(UpdateChannel::Prerelease, false));

        assert!(is_newer_version("0.9.0-dev", "v0.9.0"));
        assert!(is_newer_version("0.9.0-dev", "v0.9.0-rc.1"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0-rc.1"));

        assert!(meets_min_version("0.9.0-dev", ""));
        assert!(meets_min_version("0.9.0-dev", "0.9.0-dev"));
        assert!(!meets_min_version("0.9.0-dev", "0.9.0"));
        assert!(meets_min_version("1.0.0", "0.9.0-dev"));

        // CalVer с ведущими нулями (yt-dlp YYYY.MM.DD) и обычный SemVer в Каталоге
        assert!(is_newer_catalog_version("2026.03.05", "2026.03.12"));
        assert!(is_newer_catalog_version("2026.03.05", "2026.12.0"));
        assert!(!is_newer_catalog_version("2026.12.0", "2026.03.05"));
        assert!(!is_newer_catalog_version("2026.03.05", "2026.03.05"));
        assert!(is_newer_catalog_version("1.0.0-rc.1", "1.0.0"));
    }
}
