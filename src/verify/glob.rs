pub const DEFAULT_IGNORE_GLOBS: &[&str] =
    &["**/__pycache__/**", "__pycache__/**", "**/.pytest_cache/**", ".pytest_cache/**", "**/.DS_Store", ".DS_Store"];

#[derive(Clone, Debug, Default)]
pub struct ScopeIgnores {
    patterns: Vec<String>,
}

impl ScopeIgnores {
    pub fn none() -> Self {
        Self { patterns: Vec::new() }
    }

    pub fn new(extra: &[String], no_default_ignores: bool) -> Result<Self, String> {
        for pattern in extra {
            validate_ignore_glob(pattern)?;
        }
        let mut patterns = Vec::new();
        if !no_default_ignores {
            patterns.extend(DEFAULT_IGNORE_GLOBS.iter().map(|s| (*s).to_owned()));
        }
        patterns.extend(extra.iter().cloned());
        Ok(Self { patterns })
    }

    pub fn matches(&self, path: &str) -> bool {
        self.patterns.iter().any(|pattern| glob_match(pattern, path))
    }
}

pub fn validate_ignore_glob(pattern: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Err("--ignore-glob cannot be empty".into());
    }
    if pattern.contains('\0') {
        return Err("--ignore-glob cannot contain NUL bytes".into());
    }
    if pattern.split('/').any(|segment| segment == ".git") {
        return Err("--ignore-glob cannot target .git".into());
    }
    Ok(())
}

pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    let (p_len, s_len) = (pat.len(), segs.len());
    let mut dp = vec![vec![false; s_len + 1]; p_len + 1];
    dp[p_len][s_len] = true;
    for pi in (0..p_len).rev() {
        if pat[pi] == "**" {
            let is_trailing = pi + 1 == p_len;
            for si in (0..=s_len).rev() {
                let zero = !is_trailing && dp[pi + 1][si];
                let more = si < s_len && (dp[pi][si + 1] || dp[pi + 1][si + 1]);
                dp[pi][si] = zero || more;
            }
        } else {
            for si in 0..s_len {
                if match_segment(pat[pi], segs[si]) {
                    dp[pi][si] = dp[pi + 1][si + 1];
                }
            }
        }
    }
    dp[0][0]
}

fn match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_handles_double_star_single_star_and_question_mark() {
        assert!(glob_match("**/__pycache__/**", "a/b/__pycache__/x.pyc"));
        assert!(glob_match("**/__pycache__/**", "__pycache__/x.pyc"));
        assert!(glob_match("**/__pycache__/**", "a/__pycache__/nested/y.pyc"));
        assert!(!glob_match("__pycache__/**", "__pycache__"));
        assert!(glob_match("__pycache__/**", "__pycache__/x.pyc"));
        assert!(glob_match("**/.DS_Store", ".DS_Store"));
        assert!(glob_match("**/.DS_Store", "sub/dir/.DS_Store"));
        assert!(!glob_match("**/.DS_Store", "sub/.DS_Store.bak"));
        assert!(glob_match("*.tmp", "scratch.tmp"));
        assert!(!glob_match("*.tmp", "dir/scratch.tmp"));
        assert!(glob_match("a/**/b", "a/b"));
        assert!(glob_match("a/**/b", "a/x/y/b"));
        assert!(glob_match("file?.txt", "file1.txt"));
        assert!(!glob_match("file?.txt", "file12.txt"));
        assert!(glob_match("**", "any/path/here.txt"));
    }

    #[test]
    fn validate_ignore_glob_rejects_empty_nul_and_git_patterns() {
        assert!(validate_ignore_glob("").is_err());
        assert!(validate_ignore_glob("foo\0bar").is_err());
        assert!(validate_ignore_glob(".git").is_err());
        assert!(validate_ignore_glob(".git/**").is_err());
        assert!(validate_ignore_glob("**/.git/**").is_err());
        assert!(validate_ignore_glob("sub/.git/config").is_err());
        assert!(validate_ignore_glob("*.tmp").is_ok());
        assert!(validate_ignore_glob("**/.gitignore").is_ok());
    }
}
