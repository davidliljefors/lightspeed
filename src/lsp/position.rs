//! URIs and positions: LSP speaks `file://` URIs and UTF-16 columns, the index speaks paths and byte offsets.

use crate::pp::vfs::normalize_path;
use crate::base::source::LineIndex;

pub fn uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let r = rest.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16);
    let mut bytes = Vec::with_capacity(r.len() + 2);
    let mut i = 0;
    while i < r.len() {
        if r[i] == b'%' && i + 2 < r.len() && let (Some(h), Some(l)) = (hex(r[i + 1]), hex(r[i + 2])) {
            bytes.push((h * 16 + l) as u8);
            i += 3;
        } else {
            bytes.push(r[i]);
            i += 1;
        }
    }
    let mut p = String::from_utf8(bytes).ok()?;
    if let Some(h) = p.get(..9)
        && h.eq_ignore_ascii_case("localhost")
        && (p.len() == 9 || p.as_bytes()[9] == b'/')
    {
        p.drain(..9);
    }
    // A non-empty authority (`file://server/share/..`) is a UNC path; `file://C:/..` is a drive.
    let b = p.as_bytes();
    if !b.is_empty() && b[0] != b'/' && !(b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') {
        p.insert_str(0, "//");
    }
    let b = p.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        p.remove(0);
    }
    normalize_path(&mut p);
    Some(p)
}

pub fn path_to_uri(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 12);
    out.push_str("file://");
    let unc = path.len() > 2 && path.starts_with(['/', '\\']) && path[1..].starts_with(['/', '\\']) && !path[2..].starts_with(['/', '\\']);
    let path = if unc { &path[2..] } else { path };
    if !unc && !path.starts_with('/') {
        out.push('/');
    }
    for &b in path.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => out.push(b as char),
            b'\\' => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Byte offset -> LSP (line, UTF-16 column).
pub fn offset_to_position(text: &str, li: &LineIndex, mut off: u32) -> (u32, u32) {
    off = off.min(text.len() as u32);
    while !text.is_char_boundary(off as usize) {
        off -= 1;
    }
    let line = li.line_of(off);
    let start = li.line_start(line).unwrap_or(0) as usize;
    let col: usize = text[start..off as usize].chars().map(char::len_utf16).sum();
    (line as u32, col as u32)
}

/// LSP (line, UTF-16 column) -> byte offset, clamped to the line's end.
pub fn position_to_offset(text: &str, li: &LineIndex, line: u32, col: u32) -> u32 {
    let Some(start) = li.line_start(line as usize) else { return text.len() as u32 };
    let mut units = 0u32;
    for (i, c) in text[start as usize..].char_indices() {
        if c == '\r' || c == '\n' || units >= col {
            return start + i as u32;
        }
        units += c.len_utf16() as u32;
    }
    text.len() as u32
}

/// An LSP range as `(start line, start column, end line, end column)`, columns in UTF-16 units.
pub type Range = (u32, u32, u32, u32);

pub fn range_of(r: &serde_json::Value) -> Option<Range> {
    let n = |v: &serde_json::Value| v.as_u64().map(|x| x.min(u64::from(u32::MAX)) as u32);
    Some((n(&r["start"]["line"])?, n(&r["start"]["character"])?, n(&r["end"]["line"])?, n(&r["end"]["character"])?))
}

/// Byte offset of (line, UTF-16 column) found by scanning the text, so no line index has to be kept
/// in step with edits. A column past the end of its line (before `\n` or `\r\n`) stops at the line end.
fn scan_offset(text: &str, line: u32, col: u32) -> usize {
    let bytes = text.as_bytes();
    let mut start = 0;
    for _ in 0..line {
        match memchr::memchr(b'\n', &bytes[start..]) {
            Some(i) => start += i + 1,
            None => return text.len(),
        }
    }
    let end = memchr::memchr(b'\n', &bytes[start..]).map_or(text.len(), |i| start + i);
    let end = if end > start && bytes[end - 1] == b'\r' { end - 1 } else { end };
    let mut units = 0u32;
    for (i, c) in text[start..end].char_indices() {
        if units >= col {
            return start + i;
        }
        units += c.len_utf16() as u32;
    }
    end
}

/// Applies one incremental `contentChanges` entry in place.
pub fn apply_change(text: &mut String, (sl, sc, el, ec): Range, new: &str) {
    let a = scan_offset(text, sl, sc);
    let b = scan_offset(text, el, ec).max(a);
    text.replace_range(a..b, new);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(text: &str, r: Range, new: &str) -> String {
        let mut t = text.to_owned();
        apply_change(&mut t, r, new);
        t
    }

    #[test]
    fn incremental_changes_match_positions() {
        assert_eq!(edit("abc\ndef\n", (0, 1, 0, 2), "XY"), "aXYc\ndef\n");
        assert_eq!(edit("abc\ndef\n", (0, 3, 1, 0), ""), "abcdef\n");
        assert_eq!(edit("abc\ndef\n", (2, 0, 2, 0), "tail"), "abc\ndef\ntail");
        assert_eq!(edit("abc", (0, 3, 0, 3), "!"), "abc!");
    }

    #[test]
    fn columns_are_utf16_and_clamp_before_the_line_break() {
        // U+1F600 is two UTF-16 units and four bytes.
        assert_eq!(edit("a\u{1F600}b\n", (0, 3, 0, 4), "X"), "a\u{1F600}X\n");
        assert_eq!(edit("ab\r\ncd\r\n", (0, 99, 0, 99), "!"), "ab!\r\ncd\r\n");
        assert_eq!(edit("ab\ncd", (5, 0, 9, 9), "!"), "ab\ncd!");
    }

    #[test]
    fn position_to_offset_clamps_before_cr_on_crlf() {
        let t = "int x;\r\nint y;\r\n";
        let li = LineIndex::new(t);
        assert_eq!(position_to_offset(t, &li, 0, 99), 6);
        assert_eq!(position_to_offset(t, &li, 1, 99), 14);
    }

    #[test]
    fn uri_decoding_never_slices_inside_a_codepoint_and_handles_drive_roots() {
        assert_eq!(uri_to_path("file:///C:/%a\u{00E4}.cpp").as_deref(), Some("C:/%a\u{00E4}.cpp"));
        assert_eq!(uri_to_path("file:///C:/%\u{20AC}.cpp").as_deref(), Some("C:/%\u{20AC}.cpp"));
        assert_eq!(uri_to_path("file:///x/%4").as_deref(), Some("/x/%4"));
        assert_eq!(uri_to_path("file:///x/%zz%41").as_deref(), Some("/x/%zzA"));
        assert_eq!(uri_to_path("file:///C:/").as_deref(), Some("C:/"));
        assert_eq!(uri_to_path("file:///C:/sub/..").as_deref(), Some("C:/"));
        assert_eq!(uri_to_path("file://LOCALHOST/C:/a.cpp").as_deref(), Some("C:/a.cpp"));
        assert_eq!(uri_to_path("file://localhostx/share/a.cpp").as_deref(), Some("//localhostx/share/a.cpp"));
        assert_eq!(uri_to_path("file://c%3A/a.cpp").as_deref(), Some("c:/a.cpp"));
        assert_eq!(uri_to_path("file:///C:/a/b.cpp").as_deref(), Some("C:/a/b.cpp"));
    }

    #[test]
    fn unc_uri_and_normalize_path_roundtrip() {
        assert_eq!(uri_to_path("file://server/share/dir/a.cpp").as_deref(), Some("//server/share/dir/a.cpp"));
        assert_eq!(uri_to_path("file:////server/share/dir/a.cpp").as_deref(), Some("//server/share/dir/a.cpp"));
        assert_eq!(uri_to_path("file://localhost/C:/a.cpp").as_deref(), Some("C:/a.cpp"));
        assert_eq!(uri_to_path("file:///C%3A/a%20b.cpp").as_deref(), Some("C:/a b.cpp"));
        assert_eq!(uri_to_path("file:///home/a.cpp").as_deref(), Some("/home/a.cpp"));
        assert_eq!(path_to_uri("//server/share/dir/a.cpp"), "file://server/share/dir/a.cpp");
        assert_eq!(path_to_uri("\\\\server\\share\\a b.cpp"), "file://server/share/a%20b.cpp");
        assert_eq!(path_to_uri("C:/a.cpp"), "file:///C:/a.cpp");
        assert_eq!(path_to_uri("/home/a.cpp"), "file:///home/a.cpp");
        let mut p = String::from("\\\\server\\share\\dir\\..\\dir\\a.cpp");
        normalize_path(&mut p);
        assert_eq!(p, "//server/share/dir/a.cpp");
        for (src, want) in [
            ("//server/share//dir//a.cpp", "//server/share/dir/a.cpp"),
            ("//server/share/../../a.cpp", "//server/share/a.cpp"),
            ("\\\\?\\UNC\\server\\share\\a.cpp", "//server/share/a.cpp"),
            ("\\\\?\\C:\\dir\\a.cpp", "C:/dir/a.cpp"),
            ("//?/C:/dir/a.cpp", "C:/dir/a.cpp"),
            ("//?/UNC/server/share/a.cpp", "//server/share/a.cpp"),
            ("//?/unc/server/share/../a.cpp", "//server/share/a.cpp"),
            ("C:/", "C:/"),
            ("C:\\", "C:/"),
            ("C:/sub/..", "C:/"),
            ("C:/a//b/./c", "C:/a/b/c"),
            ("a/../..", ".."),
            ("/a/..", "/"),
            ("//server/share/a.cpp", "//server/share/a.cpp"),
        ] {
            let mut p = src.to_owned();
            normalize_path(&mut p);
            assert_eq!(p, want, "{src}");
        }
    }
}
