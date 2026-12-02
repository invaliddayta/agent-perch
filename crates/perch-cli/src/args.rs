//! Tiny argument helpers (no clap): the TS commands use `indexOf`-style flag removal and
//! `node:util` `parseArgs` (strict, `--k v` and `--k=v`), both reproduced here.

/// Remove `key value` from `a` (first occurrence) and return the value, like the TS `flag()` helper.
/// A trailing key without a value is removed and yields `None`.
pub fn take_flag(a: &mut Vec<String>, key: &str) -> Option<String> {
    let i = a.iter().position(|x| x == key)?;
    let v = a.get(i + 1).cloned();
    a.drain(i..(i + 2).min(a.len()));
    v
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub positional: Vec<String>,
    values: Vec<(String, String)>,
    flags: Vec<String>,
}

impl Parsed {
    pub fn value(&self, k: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
    pub fn flag(&self, k: &str) -> bool {
        self.flags.iter().any(|f| f == k)
    }
}

/// Strict parse: `with_value` options take `--k v` or `--k=v`; `bools` take no value; anything else
/// starting with `-` is an error (message wording as `node:util` `parseArgs`). `--` ends options.
pub fn parse(argv: &[String], with_value: &[&str], bools: &[&str]) -> Result<Parsed, String> {
    let mut p = Parsed::default();
    let mut i = 0;
    let mut only_pos = false;
    while i < argv.len() {
        let a = &argv[i];
        i += 1;
        if only_pos || !a.starts_with('-') || a == "-" {
            p.positional.push(a.clone());
            continue;
        }
        if a == "--" {
            only_pos = true;
            continue;
        }
        let (k, inline) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (a.as_str(), None),
        };
        if with_value.contains(&k) {
            let v = match inline {
                Some(v) => v,
                None => match argv.get(i) {
                    Some(v) if !v.starts_with('-') => {
                        i += 1;
                        v.clone()
                    }
                    _ => return Err(format!("Option '{k} <value>' argument missing")),
                },
            };
            p.values.push((k.to_string(), v));
        } else if bools.contains(&k) {
            if inline.is_some() {
                return Err(format!("Option '{k}' does not take an argument"));
            }
            p.flags.push(k.to_string());
        } else {
            return Err(format!("Unknown option '{k}'"));
        }
    }
    Ok(p)
}

/// `String(Number(s)) === s` for integers: a canonical decimal integer (no sign, no leading zeros).
pub fn canonical_int(s: &str) -> Option<i64> {
    let n: i64 = s.parse().ok()?;
    (n.to_string() == s).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn take_flag_like_ts() {
        let mut a = v(&["w", "--node", "lap", "b.md", "--model"]);
        assert_eq!(take_flag(&mut a, "--node").as_deref(), Some("lap"));
        assert_eq!(take_flag(&mut a, "--model"), None);
        assert_eq!(a, v(&["w", "b.md"]));
        assert_eq!(take_flag(&mut a, "--thinking"), None);
    }

    #[test]
    fn strict_parse() {
        let p = parse(
            &v(&["gs", "--from=2026-01-01", "--to", "2026-01-02", "--csv"]),
            &["--from", "--to"],
            &["--csv"],
        )
        .unwrap();
        assert_eq!(p.positional, v(&["gs"]));
        assert_eq!(p.value("--from"), Some("2026-01-01"));
        assert_eq!(p.value("--to"), Some("2026-01-02"));
        assert!(p.flag("--csv"));
        assert!(
            parse(&v(&["--bogus"]), &[], &[])
                .unwrap_err()
                .contains("Unknown option '--bogus'")
        );
        assert!(parse(&v(&["--from"]), &["--from"], &[]).is_err());
        assert!(parse(&v(&["--csv=1"]), &[], &["--csv"]).is_err());
    }

    #[test]
    fn canonical() {
        assert_eq!(canonical_int("3"), Some(3));
        assert_eq!(canonical_int("03"), None);
        assert_eq!(canonical_int("+3"), None);
        assert_eq!(canonical_int(""), None);
        assert_eq!(canonical_int("-1"), Some(-1));
    }
}
