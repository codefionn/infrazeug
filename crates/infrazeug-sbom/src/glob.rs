//! Case-insensitive glob matching with `*` (any run) and `?` (one char).

/// True when `text` matches `pattern`. No other metacharacters exist, so
/// `[`, `{` and `.` are literal.
pub fn matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let (mut pi, mut ti) = (0, 0);
    // Last `*` seen: pattern index after it, and the text index it currently covers up to.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) && p[pi] != '*' {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi + 1, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn literal_and_case() {
        assert!(matches("openssl", "OpenSSL"));
        assert!(!matches("openssl", "openssl1"));
        assert!(!matches("", "a"));
        assert!(matches("", ""));
    }

    #[test]
    fn star() {
        assert!(matches("openssl*", "openssl"));
        assert!(matches("openssl*", "openssl-dev"));
        assert!(matches("*ssl*", "libssl3"));
        assert!(matches("*", ""));
        assert!(matches("a*b*c", "aXXbYYc"));
        assert!(!matches("a*b*c", "aXXbYY"));
        assert!(matches("**", "x"));
        assert!(!matches("*.so", "libc.so.6"));
    }

    #[test]
    fn question() {
        assert!(matches("lib?sl", "libssl"));
        assert!(!matches("lib?sl", "libsl"));
        assert!(!matches("?", ""));
    }

    #[test]
    fn purl_with_special_chars() {
        assert!(matches(
            "pkg:deb/*/openssl@*",
            "pkg:deb/debian/openssl@3.0.11-1?arch=amd64"
        ));
        assert!(matches("*arch=amd64", "pkg:deb/debian/x@1?arch=amd64"));
    }
}
