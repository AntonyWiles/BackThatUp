//! Turning the source's raw names into names Windows can open.
//!
//! The rules, applied in order:
//!
//! 1. Bytes that are not valid UTF-8 decode lossily: each bad sequence
//!    becomes U+FFFD (`�`), which marks the name as changed.
//! 2. Characters exFAT forbids (U+0000..=U+001F and `" * / : < > ? \ |`)
//!    become `_`.
//! 3. Trailing dots and spaces (which Windows strips when opening a path)
//!    each become `_`; so `.` and `..` become `_` and `__`, and an empty
//!    name becomes `_`.
//! 4. A DOS device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`,
//!    `LPT0`-`LPT9`, any case, with or without an extension) gets `_` after
//!    its stem: `aux.c` becomes `aux_.c`.
//! 5. A name over 255 UTF-16 units is cut, keeping its extension, and `~`
//!    marks the cut: `<start of stem>~.ext`.
//! 6. Names that are equal after exFAT's up-casing (Linux allows `Case` and
//!    `case` side by side) or after the steps above get ` (2)`, ` (3)`, ...
//!    before the extension. Names that needed no change are placed first, so
//!    a clash renames the changed name rather than an untouched one.

use std::collections::HashSet;

use crate::upcase::upcase;

/// The most UTF-16 units an exFAT name can have.
pub(crate) const MAX_UNITS: usize = 255;
/// An extension longer than this is treated as part of the stem when cutting.
const MAX_EXT_UNITS: usize = 16;

/// Characters exFAT does not allow in a name.
fn forbidden(c: char) -> bool {
    (c as u32) < 0x20 || matches!(c, '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|')
}

fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Rules 1-4: one name on its own. Returns the fixed name and whether it
/// differs from the raw bytes.
pub(crate) fn fix(raw: &[u8]) -> (String, bool) {
    let (mut s, mut changed) = match std::str::from_utf8(raw) {
        Ok(s) => (s.to_owned(), false),
        Err(_) => (String::from_utf8_lossy(raw).into_owned(), true),
    };
    if s.chars().any(forbidden) {
        s = s.chars().map(|c| if forbidden(c) { '_' } else { c }).collect();
        changed = true;
    }
    let keep = s.trim_end_matches(['.', ' ']).len();
    if keep < s.len() {
        let n = s.len() - keep;
        s.truncate(keep);
        s.extend(std::iter::repeat_n('_', n));
        changed = true;
    }
    if s.is_empty() {
        s.push('_');
        changed = true;
    }
    let stem_end = s.find('.').unwrap_or(s.len());
    if is_device(&s[..stem_end]) {
        s.insert(stem_end, '_');
        changed = true;
    }
    (s, changed)
}

fn is_device(stem: &str) -> bool {
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            let b = stem.as_bytes();
            b.len() == 4 && (b.starts_with(b"COM") || b.starts_with(b"LPT")) && b[3].is_ascii_digit()
        }
    }
}

/// Where the extension starts: the last dot, if it is not the first
/// character and the extension is short enough to keep whole.
fn ext_start(s: &str) -> usize {
    match s.rfind('.') {
        Some(i) if i > 0 && units(&s[i..]) <= MAX_EXT_UNITS => i,
        _ => s.len(),
    }
}

/// Rules 5 and 6: the `n`th try at a name (1 = the fixed name itself, cut to
/// length if needed; 2 and up add ` (n)`).
pub(crate) fn candidate(name: &str, n: u32) -> String {
    if n <= 1 && units(name) <= MAX_UNITS {
        return name.to_owned();
    }
    let e = ext_start(name);
    let (stem, ext) = name.split_at(e);
    let tag = if n > 1 { format!(" ({n})") } else { String::new() };
    let room = MAX_UNITS - units(ext) - units(&tag);
    let mut out = String::with_capacity(name.len() + tag.len());
    if units(stem) <= room {
        out.push_str(stem);
    } else {
        // Leave one unit for the cut mark; never split a surrogate pair.
        let mut used = 0;
        for c in stem.chars() {
            if used + c.len_utf16() > room - 1 {
                break;
            }
            used += c.len_utf16();
            out.push(c);
        }
        out.push('~');
    }
    out.push_str(&tag);
    out.push_str(ext);
    out
}

/// The key two names clash on: their up-cased UTF-16 units.
pub(crate) fn key(name: &str) -> Vec<u16> {
    name.encode_utf16().map(upcase).collect()
}

/// Final names for one directory's entries, in the same order as `raw`.
pub(crate) fn assign<'a>(raw: impl Iterator<Item = &'a [u8]>) -> Vec<String> {
    let fixed: Vec<(String, bool)> = raw.map(fix).collect();
    let mut taken: HashSet<Vec<u16>> = HashSet::with_capacity(fixed.len());
    let mut out: Vec<Option<String>> = vec![None; fixed.len()];
    for (i, (name, changed)) in fixed.iter().enumerate() {
        if !changed && units(name) <= MAX_UNITS && taken.insert(key(name)) {
            out[i] = Some(name.clone());
        }
    }
    for (i, (name, _)) in fixed.iter().enumerate() {
        if out[i].is_some() {
            continue;
        }
        let mut n = 1;
        loop {
            let c = candidate(name, n);
            if taken.insert(key(&c)) {
                out[i] = Some(c);
                break;
            }
            n += 1;
        }
    }
    out.into_iter().map(|n| n.unwrap_or_default()).collect()
}

/// A volume label: forbidden characters become `_`, cut to 11 units.
pub(crate) fn label(s: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(11);
    for c in s.chars() {
        let c = if forbidden(c) { '_' } else { c };
        let mut b = [0u16; 2];
        let u = c.encode_utf16(&mut b);
        if out.len() + u.len() > 11 {
            break;
        }
        out.extend_from_slice(u);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(raw: &[&[u8]]) -> Vec<String> {
        assign(raw.iter().copied())
    }

    #[test]
    fn single_names() {
        assert_eq!(fix(b"plain.txt"), ("plain.txt".into(), false));
        assert_eq!(fix(b"a:b?c*d"), ("a_b_c_d".into(), true));
        assert_eq!(fix(b"tab\there"), ("tab_here".into(), true));
        assert_eq!(fix(b"back\\slash|pipe\"<>"), ("back_slash_pipe___".into(), true));
        assert_eq!(fix(b"ends. ."), ("ends___".into(), true));
        assert_eq!(fix(b"."), ("_".into(), true));
        assert_eq!(fix(b".."), ("__".into(), true));
        assert_eq!(fix(b""), ("_".into(), true));
        assert_eq!(fix(b".hidden"), (".hidden".into(), false));
        assert_eq!(fix(b"bad\xFF\xFEname"), ("bad\u{FFFD}\u{FFFD}name".into(), true));
        assert_eq!(fix(b"aux.c"), ("aux_.c".into(), true));
        assert_eq!(fix(b"NUL"), ("NUL_".into(), true));
        assert_eq!(fix(b"com7.tar.gz"), ("com7_.tar.gz".into(), true));
        assert_eq!(fix(b"console"), ("console".into(), false));
        assert_eq!(fix(b"com10"), ("com10".into(), false));
        assert_eq!(fix("héllo wörld".as_bytes()), ("héllo wörld".into(), false));
    }

    #[test]
    fn case_clashes_get_numbered() {
        let got = names(&[b"Case.txt", b"case.txt", b"CASE.TXT", b"other"]);
        assert_eq!(got, ["Case.txt", "case (2).txt", "CASE (3).TXT", "other"]);
        // Up-casing goes beyond ASCII.
        let got = names(&["Ärger".as_bytes(), "ärger".as_bytes()]);
        assert_eq!(got, ["Ärger", "ärger (2)"]);
    }

    #[test]
    fn untouched_names_win_clashes() {
        // "a:b" becomes "a_b", which is already taken by a real "a_b".
        let got = names(&[b"a:b", b"a_b", b"a_b (2)"]);
        assert_eq!(got, ["a_b (3)", "a_b", "a_b (2)"]);
        let got = names(&[b".", b"_"]);
        assert_eq!(got, ["_ (2)", "_"]);
    }

    #[test]
    fn long_names_are_cut() {
        let long = format!("{}.txt", "x".repeat(300));
        let got = names(&[long.as_bytes(), long.as_bytes()]);
        assert_eq!(units(&got[0]), 255);
        assert!(got[0].ends_with("x~.txt"));
        assert_eq!(units(&got[1]), 255);
        assert!(got[1].ends_with("x~ (2).txt"));
        // Surrogate pairs are never split.
        let emoji = "😀".repeat(200);
        let got = names(&[emoji.as_bytes()]);
        assert!(units(&got[0]) <= 255);
        assert!(got[0].ends_with("😀~"));
        // A long "extension" is just part of the name.
        let odd = format!("a.{}", "y".repeat(300));
        let got = names(&[odd.as_bytes()]);
        assert_eq!(units(&got[0]), 255);
        assert!(got[0].ends_with("y~"));
        // Exactly 255 is fine as it is.
        let fits = "z".repeat(255);
        assert_eq!(names(&[fits.as_bytes()]), [fits]);
    }

    #[test]
    fn labels() {
        assert_eq!(String::from_utf16(&label("Linux root fs")).unwrap(), "Linux root ");
        assert_eq!(String::from_utf16(&label("a:b")).unwrap(), "a_b");
        let l = label("1234567890😀");
        assert_eq!(l.len(), 10);
    }
}
