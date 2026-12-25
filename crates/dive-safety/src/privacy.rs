//! Privacy window filtering (PLAN.md §6.3).
//!
//! Windows whose title or process name matches a configured regex blacklist
//! (password managers, private browsing hints, ...) must never be captured
//! and streamed to cloud models.

use crate::error::SafetyError;

use regex::Regex;

/// Default privacy window patterns (PLAN.md §7.1 `privacy_window_patterns`).
pub const DEFAULT_PRIVACY_WINDOW_PATTERNS: &[&str] =
    &["(?i)1password", "(?i)bitwarden", "(?i)keepass"];

/// Which window field matched a privacy pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrivacyMatchField {
    Title,
    ProcessName,
}

/// One privacy blacklist hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacyMatch {
    /// The pattern that matched.
    pub pattern: String,
    /// The field the pattern matched.
    pub field: PrivacyMatchField,
}

/// Compiled privacy window blacklist.
#[derive(Debug, Clone)]
pub struct PrivacyFilter {
    patterns: Vec<(String, Regex)>,
}

impl PrivacyFilter {
    /// Compile a blacklist from configured patterns.
    ///
    /// Pure-whitespace entries are ignored; an invalid regex fails with
    /// [`SafetyError::InvalidPattern`] carrying the original pattern text
    /// and the compiler's reason.
    pub fn from_patterns<S: AsRef<str>>(patterns: &[S]) -> Result<Self, SafetyError> {
        let mut compiled = Vec::new();
        for pattern in patterns {
            let text = pattern.as_ref().trim();
            if text.is_empty() {
                continue;
            }
            match Regex::new(text) {
                Ok(regex) => compiled.push((text.to_owned(), regex)),
                Err(error) => {
                    return Err(SafetyError::InvalidPattern {
                        pattern: text.to_owned(),
                        message: error.to_string(),
                    })
                }
            }
        }
        Ok(Self { patterns: compiled })
    }

    /// Build the filter from [`DEFAULT_PRIVACY_WINDOW_PATTERNS`].
    pub fn default_filter() -> Result<Self, SafetyError> {
        Self::from_patterns(DEFAULT_PRIVACY_WINDOW_PATTERNS)
    }

    /// Whether no pattern is active.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Number of active patterns.
    pub fn pattern_count(&self) -> usize {
        self.patterns.len()
    }

    /// Check a foreground window; `None` means the window is allowed.
    ///
    /// Non-empty titles are checked first (a hit reports
    /// [`PrivacyMatchField::Title`]), then the process name — both the raw
    /// value and its `.exe`-stripped form — reporting
    /// [`PrivacyMatchField::ProcessName`].
    pub fn check(&self, window_title: &str, process_name: &str) -> Option<PrivacyMatch> {
        let title = window_title.trim();
        if !title.is_empty() {
            for (pattern, regex) in &self.patterns {
                if regex.is_match(title) {
                    return Some(PrivacyMatch {
                        pattern: pattern.clone(),
                        field: PrivacyMatchField::Title,
                    });
                }
            }
        }
        let process = process_name.trim();
        if !process.is_empty() {
            for (pattern, regex) in &self.patterns {
                if regex.is_match(process) || regex.is_match(strip_exe_suffix(process)) {
                    return Some(PrivacyMatch {
                        pattern: pattern.clone(),
                        field: PrivacyMatchField::ProcessName,
                    });
                }
            }
        }
        None
    }
}

/// Strip a trailing `.exe` suffix (case-insensitive) if present.
pub(crate) fn strip_exe_suffix(process_name: &str) -> &str {
    let bytes = process_name.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &process_name[..process_name.len() - 4]
    } else {
        process_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_filter_compiles_three_patterns() {
        let filter = PrivacyFilter::default_filter().expect("default filter compiles");
        assert_eq!(filter.pattern_count(), 3);
        assert!(!filter.is_empty());
    }

    #[test]
    fn default_patterns_match_password_manager_titles_case_insensitively() {
        let filter = PrivacyFilter::default_filter().expect("default filter compiles");
        for (title, expected_pattern) in [
            ("1Password - 7 个项目", "(?i)1password"),
            ("BITWARDEN Web Vault", "(?i)bitwarden"),
            ("我的 keepass 数据库", "(?i)keepass"),
        ] {
            let matched = filter
                .check(title, "explorer.exe")
                .expect("title must match");
            assert_eq!(matched.field, PrivacyMatchField::Title);
            assert_eq!(matched.pattern, expected_pattern);
        }
    }

    #[test]
    fn matches_process_names_with_and_without_exe_suffix() {
        let filter = PrivacyFilter::default_filter().expect("default filter compiles");
        for process in ["1password.exe", "KeePass.exe", "bitwarden"] {
            let matched = filter.check("任务栏", process).expect("process must match");
            assert_eq!(matched.field, PrivacyMatchField::ProcessName);
        }
        // A pattern anchored to the full name only matches after stripping `.exe`.
        let anchored = PrivacyFilter::from_patterns(&["(?i)^keepass$"]).expect("anchored compiles");
        let matched = anchored
            .check("设置", "KeePass.exe")
            .expect("stripped process must match");
        assert_eq!(matched.field, PrivacyMatchField::ProcessName);
    }

    #[test]
    fn normal_windows_are_allowed_through() {
        let filter = PrivacyFilter::default_filter().expect("default filter compiles");
        for (title, process) in [
            ("百度一下 - Microsoft Edge", "msedge.exe"),
            ("无标题 - 记事本", "Notepad.exe"),
            ("main.rs - project - Visual Studio Code", "Code.exe"),
            // Messaging apps are NOT privacy-blacklisted by the defaults.
            ("微信", "WeChat.exe"),
        ] {
            assert!(
                filter.check(title, process).is_none(),
                "{title} / {process} must not be blocked"
            );
        }
    }

    #[test]
    fn blank_patterns_are_ignored() {
        let empty = PrivacyFilter::from_patterns(&["", "   ", "\t"]).expect("blanks ignored");
        assert!(empty.is_empty());
        assert_eq!(empty.pattern_count(), 0);
        assert!(empty.check("1Password", "1password.exe").is_none());
        let mixed =
            PrivacyFilter::from_patterns(&["   ", "(?i)1password"]).expect("mixed compiles");
        assert_eq!(mixed.pattern_count(), 1);
        assert!(mixed.check("1Password", "explorer.exe").is_some());
    }

    #[test]
    fn invalid_pattern_returns_invalid_pattern_error() {
        let error =
            PrivacyFilter::from_patterns(&["(?i)1password", "[unclosed"]).expect_err("must fail");
        match error {
            SafetyError::InvalidPattern { pattern, message } => {
                assert_eq!(pattern, "[unclosed");
                assert!(!message.is_empty());
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn chinese_title_patterns_are_supported() {
        let filter =
            PrivacyFilter::from_patterns(&["隐私.*窗口"]).expect("chinese pattern compiles");
        let matched = filter
            .check("Firefox - 隐私浏览窗口", "firefox.exe")
            .expect("chinese title must match");
        assert_eq!(matched.field, PrivacyMatchField::Title);
        assert_eq!(matched.pattern, "隐私.*窗口");
        assert!(filter.check("普通窗口", "notepad.exe").is_none());
    }

    #[test]
    fn title_match_takes_precedence_over_process_match() {
        let filter = PrivacyFilter::default_filter().expect("default filter compiles");
        let matched = filter
            .check("1Password", "keepass.exe")
            .expect("must match");
        assert_eq!(matched.field, PrivacyMatchField::Title);
        assert_eq!(matched.pattern, "(?i)1password");
    }

    #[test]
    fn empty_inputs_never_match() {
        let filter = PrivacyFilter::default_filter().expect("default filter compiles");
        assert!(filter.check("", "").is_none());
        assert!(filter.check("   ", "  ").is_none());
    }
}
