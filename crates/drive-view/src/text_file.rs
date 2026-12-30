//! A text file as an editor shows it, and back: what the editor cannot show
//! is not lost by saving it.

/// A file's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFile {
    /// What is shown and edited, its lines ended by `\n`.
    pub text: String,
    /// Whether it is all there: not when the file is in some older encoding
    /// (or no text at all), where the characters that could not be read are
    /// `�` and saving would write those.
    pub exact: bool,
    /// Its lines end in `\r\n` in the file.
    crlf: bool,
}

impl TextFile {
    pub fn read(bytes: &[u8]) -> TextFile {
        let (text, exact) = match std::str::from_utf8(bytes) {
            Ok(t) => (t.to_string(), true),
            Err(_) => (String::from_utf8_lossy(bytes).into_owned(), false),
        };
        let breaks = text.matches('\n').count();
        let crlf = breaks > 0 && text.matches("\r\n").count() == breaks;
        let text = if crlf {
            text.replace("\r\n", "\n")
        } else {
            text
        };
        // An editor turns a lone `\r` into a line break: such a file (or one
        // with both kinds of ends) would not come back as it was.
        let exact = exact && !text.contains('\r');
        TextFile { text, exact, crlf }
    }

    /// The file with `text` in it now, its lines ended as before.
    #[must_use]
    pub fn with(&self, text: &str) -> Vec<u8> {
        let text = text.replace("\r\n", "\n");
        if self.crlf {
            text.replace('\n', "\r\n").into_bytes()
        } else {
            text.into_bytes()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_opened_and_saved_unchanged_is_the_same_file() {
        for bytes in [
            &b""[..],
            b"one line",
            b"one\ntwo\n",
            b"one\r\ntwo\r\n",
            "\u{feff}h\u{e9}llo\r\n".as_bytes(),
        ] {
            let f = TextFile::read(bytes);
            assert!(f.exact, "{bytes:?}");
            assert!(!f.text.contains('\r'), "{bytes:?}");
            assert_eq!(f.with(&f.text), bytes);
        }
    }

    #[test]
    fn a_file_the_editor_would_change_is_only_read() {
        // Latin-1, UTF-16, an old Mac's line ends, two kinds of ends.
        for bytes in [
            &b"caf\xe9"[..],
            b"\xff\xfea\0b\0",
            b"one\rtwo\r",
            b"one\r\ntwo\nthree",
        ] {
            let f = TextFile::read(bytes);
            assert!(!f.exact, "{bytes:?}");
            assert!(!f.text.is_empty());
        }
    }
}
