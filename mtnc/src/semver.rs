//! Versions and version requirements (Document 15 §8.8), written by hand (no crate).
//!
//! `MAJOR.MINOR.PATCH`, numeric comparison, no pre-release or build tags in 1.0.
//! Requirement forms (comma-separated parts, all of which must hold):
//! * `1.2.0` (caret default): `>=1.2.0, <2.0.0`; for `0.x.y` (x > 0) it is `>=0.x.y, <0.(x+1).0`, and for `0.0.y`
//!   it is `>=0.0.y, <0.0.(y+1)` (Cargo's rule; ruling 2026-11-30)
//! * `=1.2.0` exact, `>=1.2`, `>1.2`, `<=1.2`, `<1.2` comparisons
//! A version with fewer than three numbers (`2.0`, `1`) is padded with zeros.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_number(part: &str, what: &str, whole: &str) -> Result<u64, String> {
    if part.is_empty() {
        return Err(format!("`{}` has an empty {} number", whole, what));
    }
    if !part.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("`{}`: the {} number `{}` is not made of digits only", whole, what, part));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(format!("`{}`: the {} number `{}` has leading zeros", whole, what, part));
    }
    part.parse::<u64>().map_err(|_| format!("`{}`: the {} number `{}` is too large", whole, what, part))
}

/// `1.2.3` exactly (three numbers).
impl Version {
    pub fn new(major: u64, minor: u64, patch: u64) -> Version {
        Version { major, minor, patch }
    }

    pub fn parse(s: &str) -> Result<Version, String> {
        let t = s.trim();
        let v = Self::parse_partial(t)?;
        if t.split('.').count() != 3 {
            return Err(format!("`{}` is not a full version; write MAJOR.MINOR.PATCH, for example 1.2.0", t));
        }
        Ok(v)
    }

    /// One, two or three numbers; missing ones are zero.
    pub fn parse_partial(s: &str) -> Result<Version, String> {
        let t = s.trim();
        if t.is_empty() {
            return Err("a version is empty; write MAJOR.MINOR.PATCH, for example 1.2.0".to_string());
        }
        if t.contains('-') || t.contains('+') {
            return Err(format!("`{}`: pre-release and build tags are not supported in 1.0; use MAJOR.MINOR.PATCH only", t));
        }
        if t.contains('*') || t.contains('x') || t.contains('X') {
            return Err(format!("`{}`: wildcards are not supported; write a version such as 1.2.0", t));
        }
        let parts: Vec<&str> = t.split('.').collect();
        if parts.len() > 3 {
            return Err(format!("`{}` has more than three numbers; write MAJOR.MINOR.PATCH", t));
        }
        let names = ["major", "minor", "patch"];
        let mut n = [0u64; 3];
        for (i, p) in parts.iter().enumerate() {
            n[i] = parse_number(p, names[i], t)?;
        }
        Ok(Version { major: n[0], minor: n[1], patch: n[2] })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparator {
    pub op: Op,
    pub version: Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionReq {
    pub comparators: Vec<Comparator>,
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self
            .comparators
            .iter()
            .map(|c| {
                let op = match c.op {
                    Op::Eq => "=",
                    Op::Gt => ">",
                    Op::Ge => ">=",
                    Op::Lt => "<",
                    Op::Le => "<=",
                };
                format!("{}{}", op, c.version)
            })
            .collect();
        write!(f, "{}", parts.join(", "))
    }
}

impl VersionReq {
    pub fn parse(s: &str) -> Result<VersionReq, String> {
        if s.trim().is_empty() {
            return Err("a version requirement is empty; write for example \"1.2.0\", \"=1.2.0\" or \">=1.0, <2.0\"".to_string());
        }
        let mut comparators = Vec::new();
        for raw in s.split(',') {
            let part = raw.trim();
            if part.is_empty() {
                return Err(format!("`{}` has an empty part between commas", s.trim()));
            }
            let (op, rest) = if let Some(r) = part.strip_prefix(">=") {
                (Some(Op::Ge), r)
            } else if let Some(r) = part.strip_prefix("<=") {
                (Some(Op::Le), r)
            } else if let Some(r) = part.strip_prefix('>') {
                (Some(Op::Gt), r)
            } else if let Some(r) = part.strip_prefix('<') {
                (Some(Op::Lt), r)
            } else if let Some(r) = part.strip_prefix('=') {
                (Some(Op::Eq), r)
            } else if part.starts_with('^') || part.starts_with('~') {
                return Err(format!("`{}`: `{}` is not supported; a plain version such as \"1.2.0\" already means \"compatible with 1.2.0\"", part, &part[..1]));
            } else {
                (None, part)
            };
            let rest = rest.trim();
            if rest.contains(char::is_whitespace) {
                return Err(format!("`{}`: separate requirements with a comma, for example \">=1.0, <2.0\"", part));
            }
            let v = Version::parse_partial(rest).map_err(|e| if e.contains(&format!("`{}`", rest)) { e } else { format!("in `{}`: {}", part, e) })?;
            match op {
                Some(op) => comparators.push(Comparator { op, version: v }),
                None => {
                    // caret default (§8.8)
                    comparators.push(Comparator { op: Op::Ge, version: v });
                    // Cargo's rule (ruling 2026-11-30): the left-most non-zero part is the one that may not change
                    let upper = if v.major > 0 {
                        Version::new(v.major + 1, 0, 0)
                    } else if v.minor > 0 {
                        Version::new(0, v.minor + 1, 0)
                    } else {
                        Version::new(0, 0, v.patch + 1)
                    };
                    comparators.push(Comparator { op: Op::Lt, version: upper });
                }
            }
        }
        let req = VersionReq { comparators };
        if let Some(why) = req.unsatisfiable() {
            return Err(format!("`{}` can never be satisfied: {}", s.trim(), why));
        }
        Ok(req)
    }

    pub fn matches(&self, v: &Version) -> bool {
        self.comparators.iter().all(|c| match c.op {
            Op::Eq => *v == c.version,
            Op::Gt => *v > c.version,
            Op::Ge => *v >= c.version,
            Op::Lt => *v < c.version,
            Op::Le => *v <= c.version,
        })
    }

    /// A simple emptiness check on the bounds (not a full solver): the largest lower bound against the
    /// smallest upper bound, plus exact versions.
    fn unsatisfiable(&self) -> Option<String> {
        // candidate versions: every bound itself, and the neighbours of each bound
        let mut cands: Vec<Version> = Vec::new();
        for c in &self.comparators {
            let v = c.version;
            cands.push(v);
            cands.push(Version::new(v.major, v.minor, v.patch + 1));
            if v.patch > 0 {
                cands.push(Version::new(v.major, v.minor, v.patch - 1));
            }
            cands.push(Version::new(v.major, v.minor + 1, 0));
            cands.push(Version::new(v.major + 1, 0, 0));
        }
        cands.push(Version::new(0, 0, 0));
        if cands.iter().any(|v| self.matches(v)) {
            None
        } else {
            Some("the lower and upper bounds exclude every version".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }
    fn req(s: &str) -> VersionReq {
        VersionReq::parse(s).unwrap_or_else(|e| panic!("{}: {}", s, e))
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(v("1.10.0") > v("1.9.0"));
        assert!(v("1.2.10") > v("1.2.9"));
        assert!(v("2.0.0") > v("1.99.99"));
        assert_eq!(v("1.2.3").to_string(), "1.2.3");
        assert_eq!(v("0.0.0"), Version::new(0, 0, 0));
    }

    #[test]
    fn version_parse_errors() {
        for bad in ["", "1", "1.2", "1.2.3.4", "a.b.c", "1.2.x", "01.2.3", "1.02.3", "1.2.3-beta", "1.2.3+b", "1..3", "-1.0.0", "1.2.99999999999999999999", " "] {
            assert!(Version::parse(bad).is_err(), "{:?} should fail", bad);
        }
        assert!(Version::parse("1.2.3-beta").unwrap_err().contains("pre-release"));
        assert!(Version::parse("1.2").unwrap_err().contains("MAJOR.MINOR.PATCH"));
        assert_eq!(Version::parse(" 1.2.3 ").unwrap(), Version::new(1, 2, 3));
    }

    #[test]
    fn requirement_table() {
        // (requirement, version, matches?)
        let cases: &[(&str, &str, bool)] = &[
            // caret default
            ("1.2.0", "1.2.0", true),
            ("1.2.0", "1.2.1", true),
            ("1.2.0", "1.9.9", true),
            ("1.2.0", "1.10.0", true),
            ("1.2.0", "1.1.9", false),
            ("1.2.0", "2.0.0", false),
            ("1.2.0", "0.9.0", false),
            ("1.2", "1.2.0", true),
            ("1", "1.9.0", true),
            ("1", "2.0.0", false),
            // 0.x rule
            ("0.3.1", "0.3.1", true),
            ("0.3.1", "0.3.9", true),
            ("0.3.1", "0.3.0", false),
            ("0.3.1", "0.4.0", false),
            ("0.3.1", "1.0.0", false),
            // 0.0.y (Cargo: >=0.0.y, <0.0.(y+1))
            ("0.0.3", "0.0.3", true),
            ("0.0.3", "0.0.4", false),
            ("0.0.3", "0.0.2", false),
            ("0.0.3", "0.1.0", false),
            ("0.0.0", "0.0.0", true),
            // exact
            ("=1.2.0", "1.2.0", true),
            ("=1.2.0", "1.2.1", false),
            ("= 1.2.0", "1.2.0", true),
            // ranges and comparisons
            (">=2.0, <2.5", "2.0.0", true),
            (">=2.0, <2.5", "2.4.9", true),
            (">=2.0, <2.5", "2.5.0", false),
            (">=2.0, <2.5", "1.9.9", false),
            (">1.0.0", "1.0.0", false),
            (">1.0.0", "1.0.1", true),
            ("<=1.0.0", "1.0.0", true),
            ("<=1.0.0", "1.0.1", false),
            ("<1.0.0", "0.9.9", true),
            ("<1.0.0", "1.0.0", false),
            (">=1.9.0", "1.10.0", true),
            (">=1.10.0", "1.9.0", false),
            (">=1.0.0,<2.0.0", "1.5.0", true),
            (">= 1.0.0 , < 2.0.0", "1.5.0", true),
            // mixed: explicit and default parts
            (">=1.0, 1.5.0", "1.6.0", true),
            (">=1.0, 1.5.0", "1.4.0", false),
        ];
        for (r, ver, want) in cases {
            assert_eq!(req(r).matches(&v(ver)), *want, "requirement {:?} against {}", r, ver);
        }
    }

    #[test]
    fn requirement_errors_have_the_exact_text() {
        let e = |s: &str| VersionReq::parse(s).unwrap_err();
        assert_eq!(e(""), "a version requirement is empty; write for example \"1.2.0\", \"=1.2.0\" or \">=1.0, <2.0\"");
        assert_eq!(e("1.2.0,"), "`1.2.0,` has an empty part between commas");
        assert!(e("^1.2.0").contains("`^` is not supported"));
        assert!(e("~1.2.0").contains("`~` is not supported"));
        assert!(e("*").contains("wildcards"));
        assert!(e("1.*").contains("wildcards"));
        assert!(e("1.2.0-beta").contains("pre-release"));
        assert!(e(">=1.0 <2.0").contains("separate requirements with a comma"));
        assert!(e("abc").contains("not made of digits"));
        assert!(e(">=").contains("empty"));
        assert!(e("1.2.3.4").contains("more than three numbers"));
        assert!(e(">=3.0, <2.0").contains("can never be satisfied"));
        assert!(e(">2.0.0, <2.0.1").contains("can never be satisfied") || VersionReq::parse(">2.0.0, <2.0.1").is_err());
        assert!(e("=1.0.0, =2.0.0").contains("can never be satisfied"));
    }

    #[test]
    fn display_is_canonical() {
        assert_eq!(req("1.2.0").to_string(), ">=1.2.0, <2.0.0");
        assert_eq!(req("0.3.1").to_string(), ">=0.3.1, <0.4.0");
        assert_eq!(req("=1.2").to_string(), "=1.2.0");
        assert_eq!(req(">=2.0, <2.5").to_string(), ">=2.0.0, <2.5.0");
    }
}
