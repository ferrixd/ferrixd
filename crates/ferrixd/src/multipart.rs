//! The one file of a `multipart/form-data` upload.
//!
//! `/upload` takes the bytes of a file as the request's body. Obby sends a
//! browser form instead (see [`crate::web`]). This reads just that: the
//! first part with a file name, as browsers write it.

use memchr::memmem;

/// Room a form needs beside its files: boundaries, names and headers.
pub const MAX_FRAMING: usize = 16 * 1024;
/// The longest boundary (RFC 2046).
const MAX_BOUNDARY: usize = 70;

/// A file from a form.
#[derive(Debug, PartialEq, Eq)]
pub struct File {
    /// Its name, as the client gave it.
    pub name: String,
    /// Its type; `application/octet-stream` without one.
    pub mime: String,
    /// Its content.
    pub data: Vec<u8>,
}

/// The first file in `body`, a form with the header `content_type`. `None`
/// if this is no form, it is cut off, or no file is in it.
#[must_use]
pub fn file(content_type: &str, mut body: Vec<u8>) -> Option<File> {
    let delimiter = format!("\r\n--{}", boundary(content_type)?);
    let find = memmem::Finder::new(&delimiter);
    // Where the next boundary is, from `from` on. Text of a file can start
    // like one: only a line end or `--` makes it a boundary.
    let next = |body: &[u8], from: usize| {
        find.find_iter(body.get(from..)?)
            .map(|at| from + at)
            .find(|at| {
                let rest = &body[at + delimiter.len()..];
                rest.starts_with(b"\r\n") || rest.starts_with(b"--")
            })
    };
    // The first boundary may stand at the very start, without a line end.
    let mut at = if body.starts_with(&delimiter.as_bytes()[2..]) {
        delimiter.len() - 2
    } else {
        next(&body, 0)? + delimiter.len()
    };
    loop {
        // `--` after a boundary ends the form.
        let part = body.get(at..)?.strip_prefix(b"\r\n")?;
        let start = at + 2;
        // The blank line may follow the boundary directly (no headers).
        let head_len = memmem::find(part.get(..part.len().min(MAX_FRAMING))?, b"\r\n\r\n")?;
        let head = std::str::from_utf8(&part[..head_len]).ok()?;
        let data = start + head_len + 4;
        let end = next(&body, data)?;
        if let Some(name) = header(head, "content-disposition").and_then(file_name) {
            let mime = header(head, "content-type")
                .unwrap_or("application/octet-stream")
                .to_owned();
            body.truncate(end);
            body.drain(..data);
            return Some(File {
                name,
                mime,
                data: body,
            });
        }
        at = end + delimiter.len();
    }
}

/// The boundary a `Content-Type` names.
fn boundary(content_type: &str) -> Option<&str> {
    let mut parts = content_type.split(';').map(str::trim);
    if !parts.next()?.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    let value = parts.find_map(|p| {
        let (key, value) = p.split_once('=')?;
        key.eq_ignore_ascii_case("boundary").then_some(value)
    })?;
    let value = value.trim_matches('"');
    (!value.is_empty() && value.len() <= MAX_BOUNDARY).then_some(value)
}

/// The value of the header `name` in a part's head.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// The file name in a part's `Content-Disposition`. Browsers write a quote
/// in it as `%22`.
fn file_name(disposition: &str) -> Option<String> {
    let (_, rest) = disposition.split_once("filename=\"")?;
    let (name, _) = rest.split_once('"')?;
    Some(name.replace("%22", "\""))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const TYPE: &str = "multipart/form-data; boundary=----Form7";

    fn form(body: &str) -> Option<File> {
        file(TYPE, body.replace('\n', "\r\n").into_bytes())
    }

    #[test]
    fn the_first_file_of_a_form_is_read() {
        let got = form(
            "------Form7\nContent-Disposition: form-data; name=\"note\"\n\nhi\n\
             ------Form7\nContent-Disposition: form-data; name=\"file\"; filename=\"a;b %22c%22.png\"\n\
             Content-Type: image/png\n\n\u{0}PNG\n--x\n\n\
             ------Form7\nContent-Disposition: form-data; name=\"image\"; filename=\"second.png\"\n\nno\n\
             ------Form7--\n",
        )
        .unwrap();
        assert_eq!(got.name, "a;b \"c\".png");
        assert_eq!(got.mime, "image/png");
        assert_eq!(got.data, b"\0PNG\r\n--x\r\n");
    }

    #[test]
    fn a_line_that_starts_like_a_boundary_belongs_to_the_file() {
        let got = form(
            "------Form7\nContent-Disposition: form-data; name=\"f\"; filename=\"e\"\n\n\
             a\n------Form7x\nb\n------Form7--",
        )
        .unwrap();
        assert_eq!(got.data, b"a\r\n------Form7x\r\nb");
    }

    #[test]
    fn an_empty_file_and_one_without_a_type_are_files() {
        let got =
            form("------Form7\nContent-Disposition: form-data; name=\"f\"; filename=\"e\"\n\n\n------Form7--")
                .unwrap();
        assert_eq!(
            (got.data.len(), got.mime.as_str()),
            (0, "application/octet-stream")
        );
    }

    #[test]
    fn what_is_no_whole_form_with_a_file_is_refused() {
        let part =
            "------Form7\nContent-Disposition: form-data; name=\"f\"; filename=\"e\"\n\ndata";
        assert!(form(part).is_none(), "cut off");
        assert!(form("").is_none());
        assert!(form("------Form7--\n").is_none(), "empty form");
        assert!(
            form("------Form7\nContent-Disposition: form-data; name=\"n\"\n\nv\n------Form7--")
                .is_none()
        );
        assert!(file("image/png", part.into()).is_none());
        assert!(file("multipart/form-data", part.into()).is_none());
        assert!(file("multipart/form-data; boundary=", part.into()).is_none());
    }
}
