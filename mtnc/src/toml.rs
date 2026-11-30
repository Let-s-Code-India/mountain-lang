//! The TOML subset used by `mountain.toml` (Document 15 §8.7), written by hand (no crate).
//!
//! Supported: comments, `[table]` headers (one bare or quoted name, no dots), `key = value` with bare or
//! quoted keys, basic strings (`"..."` with escapes) and literal strings (`'...'`), decimal integers (with `_`
//! separators), booleans, arrays (of any supported values, multi-line allowed) and single-line inline tables.
//! Everything else (floats, dates, multi-line strings, dotted keys, `[[arrays of tables]]`, ...) is an error
//! that says what to change. Every error carries a 1-based line and column. The parser never panics and never
//! loops: it walks the input once, nesting is limited, and every `parse_*` call either consumes input or fails.

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<Spanned>),
    Table(Vec<Entry>),
}

impl Value {
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Str(_) => "a string",
            Value::Int(_) => "an integer",
            Value::Bool(_) => "a boolean",
            Value::Array(_) => "an array",
            Value::Table(_) => "an inline table",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Spanned {
    pub value: Value,
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub key: String,
    pub key_line: usize,
    pub key_col: usize,
    pub value: Spanned,
}

/// One `[table]` (the entries before the first header belong to the table named `""`).
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub name: String,
    pub line: usize,
    pub col: usize,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub tables: Vec<Table>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TomlError {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl TomlError {
    pub fn render(&self, file: &str) -> String {
        format!("{}:{}:{}: {}", file, self.line, self.col, self.message)
    }
}

impl fmt::Display for TomlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.message)
    }
}

/// Largest file accepted (a manifest is a few hundred bytes; this only stops absurd inputs).
pub const MAX_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 16;

/// Parses raw bytes: rejects invalid UTF-8 (with the line and column of the first bad byte) and oversized input.
pub fn parse_bytes(bytes: &[u8]) -> Result<Document, TomlError> {
    if bytes.len() > MAX_BYTES {
        return Err(TomlError { line: 1, col: 1, message: format!("the file is larger than {} bytes; a manifest should be tiny", MAX_BYTES) });
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => parse(s),
        Err(e) => {
            let good = &bytes[..e.valid_up_to()];
            let line = good.iter().filter(|b| **b == b'\n').count() + 1;
            let col = good.iter().rev().take_while(|b| **b != b'\n').count() + 1;
            Err(TomlError { line, col, message: "the file is not valid UTF-8 text".to_string() })
        }
    }
}

pub fn parse(src: &str) -> Result<Document, TomlError> {
    if src.len() > MAX_BYTES {
        return Err(TomlError { line: 1, col: 1, message: format!("the file is larger than {} bytes; a manifest should be tiny", MAX_BYTES) });
    }
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut p = P { c: src.chars().collect(), i: 0, line: 1, col: 1 };
    p.document()
}

struct P {
    c: Vec<char>,
    i: usize,
    line: usize,
    col: usize,
}

type R<T> = Result<T, TomlError>;

fn describe(c: Option<char>) -> String {
    match c {
        None => "the end of the file".to_string(),
        Some('\n') => "the end of the line".to_string(),
        Some('\r') => "a carriage return (`\\r`) that is not followed by a line feed".to_string(),
        Some(c) if c.is_control() => format!("a control character (U+{:04X})", c as u32),
        Some(c) => format!("`{}`", c),
    }
}

impl P {
    fn peek(&self) -> Option<char> {
        self.c.get(self.i).copied()
    }
    fn peek2(&self) -> Option<char> {
        self.c.get(self.i + 1).copied()
    }
    fn err<T>(&self, message: impl Into<String>) -> R<T> {
        Err(TomlError { line: self.line, col: self.col, message: message.into() })
    }
    fn err_at<T>(&self, line: usize, col: usize, message: impl Into<String>) -> R<T> {
        Err(TomlError { line, col, message: message.into() })
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.i += 1;
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }
    /// Spaces and tabs only.
    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(' ') | Some('\t')) {
            self.bump();
        }
    }
    fn skip_comment(&mut self) -> R<()> {
        if self.peek() == Some('#') {
            while let Some(c) = self.peek() {
                if c == '\n' || (c == '\r' && self.peek2() == Some('\n')) {
                    break;
                }
                if c.is_control() && c != '\t' {
                    return self.err(format!("a comment may not contain {}", describe(Some(c))));
                }
                self.bump();
            }
        }
        Ok(())
    }
    /// A line end: `\n`, `\r\n` or the end of the file. A lone `\r` is an error.
    fn eat_newline(&mut self) -> R<bool> {
        match self.peek() {
            Some('\n') => {
                self.bump();
                Ok(true)
            }
            Some('\r') => {
                if self.peek2() == Some('\n') {
                    self.i += 1; // the \r (no column change)
                    self.bump();
                    Ok(true)
                } else {
                    self.err("a carriage return (`\\r`) must be followed by a line feed")
                }
            }
            None => Ok(false),
            _ => Ok(false),
        }
    }
    fn at_line_end(&self) -> bool {
        matches!(self.peek(), None | Some('\n')) || (self.peek() == Some('\r') && self.peek2() == Some('\n'))
    }
    fn expect_line_end(&mut self, after: &str) -> R<()> {
        self.skip_blanks();
        self.skip_comment()?;
        if self.at_line_end() {
            self.eat_newline()?;
            Ok(())
        } else {
            self.err(format!("unexpected {} after {}; put each entry on its own line", describe(self.peek()), after))
        }
    }

    fn document(&mut self) -> R<Document> {
        let mut tables = vec![Table { name: String::new(), line: 1, col: 1, entries: Vec::new() }];
        loop {
            self.skip_blanks();
            self.skip_comment()?;
            if self.at_line_end() {
                if self.peek().is_none() {
                    break;
                }
                self.eat_newline()?;
                continue;
            }
            match self.peek() {
                Some('[') => {
                    let (line, col) = (self.line, self.col);
                    self.bump();
                    if self.peek() == Some('[') {
                        return self.err("`[[array of tables]]` is not supported in mountain.toml");
                    }
                    self.skip_blanks();
                    let name = self.key("a table name")?;
                    self.skip_blanks();
                    match self.peek() {
                        Some(']') => {
                            self.bump();
                        }
                        Some('.') => return self.err(format!("dotted table names like `[{}.x]` are not supported; use one of the tables `[package]`, `[dependencies]`, `[targets]`", name)),
                        other => return self.err(format!("expected `]` to close the table header, found {}", describe(other))),
                    }
                    self.expect_line_end("the table header")?;
                    if let Some(first) = tables.iter().find(|t| t.name == name && !t.name.is_empty()) {
                        return self.err_at(line, col, format!("the table `[{}]` is defined twice (first on line {}); merge the two", name, first.line));
                    }
                    tables.push(Table { name, line, col, entries: Vec::new() });
                }
                Some(_) => {
                    let (kl, kc) = (self.line, self.col);
                    let key = self.key("a key")?;
                    self.skip_blanks();
                    match self.peek() {
                        Some('=') => {
                            self.bump();
                        }
                        Some('.') => return self.err(format!("dotted keys like `{}.x = ...` are not supported; use an inline table `{} = {{ x = ... }}`", key, key)),
                        other => return self.err(format!("expected `=` after the key `{}`, found {}", key, describe(other))),
                    }
                    self.skip_blanks();
                    let value = self.value(0)?;
                    self.expect_line_end("the value")?;
                    let table = tables.last_mut().unwrap();
                    if let Some(prev) = table.entries.iter().find(|e| e.key == key) {
                        let first = prev.key_line;
                        return self.err_at(kl, kc, format!("duplicate key `{}` (first defined on line {})", key, first));
                    }
                    table.entries.push(Entry { key, key_line: kl, key_col: kc, value });
                }
                None => break,
            }
        }
        Ok(Document { tables })
    }

    fn key(&mut self, what: &str) -> R<String> {
        match self.peek() {
            Some('"') => {
                let s = self.basic_string()?;
                if s.is_empty() {
                    return self.err("a quoted key may not be empty");
                }
                Ok(s)
            }
            Some('\'') => {
                let s = self.literal_string()?;
                if s.is_empty() {
                    return self.err("a quoted key may not be empty");
                }
                Ok(s)
            }
            Some(c) if is_bare(c) => {
                let mut s = String::new();
                while let Some(c) = self.peek() {
                    if is_bare(c) {
                        s.push(c);
                        self.bump();
                    } else {
                        break;
                    }
                }
                Ok(s)
            }
            other => self.err(format!("expected {}, found {}", what, describe(other))),
        }
    }

    fn value(&mut self, depth: usize) -> R<Spanned> {
        let (line, col) = (self.line, self.col);
        if depth > MAX_DEPTH {
            return self.err("arrays and inline tables are nested too deeply");
        }
        let v = match self.peek() {
            Some('"') => {
                if self.c.get(self.i + 1) == Some(&'"') && self.c.get(self.i + 2) == Some(&'"') {
                    return self.err("multi-line strings (`\"\"\"`) are not supported; write the string on one line");
                }
                Value::Str(self.basic_string()?)
            }
            Some('\'') => {
                if self.c.get(self.i + 1) == Some(&'\'') && self.c.get(self.i + 2) == Some(&'\'') {
                    return self.err("multi-line strings (`'''`) are not supported; write the string on one line");
                }
                Value::Str(self.literal_string()?)
            }
            Some('[') => self.array(depth)?,
            Some('{') => self.inline_table(depth)?,
            Some(c) if c.is_ascii_digit() || c == '+' || c == '-' => Value::Int(self.integer()?),
            Some(c) if c.is_ascii_alphabetic() => {
                let mut word = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        word.push(c);
                        self.bump();
                    } else {
                        break;
                    }
                }
                match word.as_str() {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ => return self.err_at(line, col, format!("`{}` is not a value; strings need quotes (`\"{}\"`), booleans are `true` or `false`", word, word)),
                }
            }
            other => return self.err(format!("expected a value (a string, number, `true`/`false`, array or inline table), found {}", describe(other))),
        };
        Ok(Spanned { value: v, line, col })
    }

    fn integer(&mut self) -> R<i64> {
        let (line, col) = (self.line, self.col);
        let mut neg = false;
        if self.peek() == Some('+') || self.peek() == Some('-') {
            neg = self.peek() == Some('-');
            self.bump();
        }
        let mut digits = String::new();
        let mut last_underscore = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                digits.push(c);
                last_underscore = false;
                self.bump();
            } else if c == '_' && !digits.is_empty() && !last_underscore {
                last_underscore = true;
                self.bump();
            } else {
                break;
            }
        }
        if digits.is_empty() {
            return self.err_at(line, col, "expected digits after the sign");
        }
        if last_underscore {
            return self.err_at(line, col, "a number may not end with `_`");
        }
        if matches!(self.peek(), Some('.') | Some('e') | Some('E')) {
            return self.err_at(line, col, "floating-point numbers are not supported in mountain.toml");
        }
        if matches!(self.peek(), Some(':') | Some('T')) || (self.peek() == Some('-') && digits.len() == 4) {
            return self.err_at(line, col, "dates and times are not supported in mountain.toml");
        }
        if digits.len() > 1 && digits.starts_with('0') {
            return self.err_at(line, col, "a number may not have leading zeros");
        }
        if let Some(c) = self.peek() {
            if c.is_ascii_alphabetic() {
                return self.err(format!("unexpected `{}` in a number (hexadecimal, octal and binary numbers are not supported)", c));
            }
        }
        let magnitude: Result<i64, _> = if neg { format!("-{}", digits).parse() } else { digits.parse() };
        match magnitude {
            Ok(n) => Ok(n),
            Err(_) => self.err_at(line, col, "this integer is too large (the limit is 64 bits)"),
        }
    }

    fn basic_string(&mut self) -> R<String> {
        let (sl, sc) = (self.line, self.col);
        self.bump(); // opening quote
        let mut s = String::new();
        loop {
            match self.peek() {
                None => return self.err_at(sl, sc, "this string is never closed (missing `\"`)"),
                Some('\n') => return self.err_at(sl, sc, "this string is never closed (missing `\"` before the end of the line)"),
                Some('\r') if self.peek2() == Some('\n') => return self.err_at(sl, sc, "this string is never closed (missing `\"` before the end of the line)"),
                Some('"') => {
                    self.bump();
                    return Ok(s);
                }
                Some('\\') => {
                    let (el, ec) = (self.line, self.col);
                    self.bump();
                    let e = match self.bump() {
                        Some(e) => e,
                        None => return self.err_at(sl, sc, "this string is never closed (missing `\"`)"),
                    };
                    match e {
                        'b' => s.push('\u{8}'),
                        't' => s.push('\t'),
                        'n' => s.push('\n'),
                        'f' => s.push('\u{c}'),
                        'r' => s.push('\r'),
                        '"' => s.push('"'),
                        '\\' => s.push('\\'),
                        'u' | 'U' => {
                            let n = if e == 'u' { 4 } else { 8 };
                            let mut v: u32 = 0;
                            for _ in 0..n {
                                match self.peek().and_then(|c| c.to_digit(16)) {
                                    Some(d) => {
                                        v = v.wrapping_mul(16).wrapping_add(d);
                                        self.bump();
                                    }
                                    None => return self.err_at(el, ec, format!("`\\{}` must be followed by {} hexadecimal digits", e, n)),
                                }
                            }
                            match char::from_u32(v) {
                                Some(ch) => s.push(ch),
                                None => return self.err_at(el, ec, format!("`\\{}` does not name a valid character (U+{:X})", e, v)),
                            }
                        }
                        other => return self.err_at(el, ec, format!("unknown escape `\\{}` in a string; the escapes are \\b \\t \\n \\f \\r \\\" \\\\ \\uXXXX \\UXXXXXXXX", other)),
                    }
                }
                Some(c) if c.is_control() && c != '\t' => return self.err(format!("a string may not contain {}; use an escape such as `\\n`", describe(Some(c)))),
                Some(c) => {
                    s.push(c);
                    self.bump();
                }
            }
        }
    }

    fn literal_string(&mut self) -> R<String> {
        let (sl, sc) = (self.line, self.col);
        self.bump();
        let mut s = String::new();
        loop {
            match self.peek() {
                None | Some('\n') => return self.err_at(sl, sc, "this string is never closed (missing `'`)"),
                Some('\r') if self.peek2() == Some('\n') => return self.err_at(sl, sc, "this string is never closed (missing `'`)"),
                Some('\'') => {
                    self.bump();
                    return Ok(s);
                }
                Some(c) if c.is_control() && c != '\t' => return self.err(format!("a string may not contain {}", describe(Some(c)))),
                Some(c) => {
                    s.push(c);
                    self.bump();
                }
            }
        }
    }

    /// Blanks, comments and line breaks (inside an array).
    fn skip_all_space(&mut self) -> R<()> {
        loop {
            self.skip_blanks();
            self.skip_comment()?;
            if self.at_line_end() && self.peek().is_some() {
                self.eat_newline()?;
            } else if self.peek() == Some('\r') {
                return self.err("a carriage return (`\\r`) must be followed by a line feed");
            } else {
                return Ok(());
            }
        }
    }

    fn array(&mut self, depth: usize) -> R<Value> {
        let (sl, sc) = (self.line, self.col);
        self.bump(); // [
        let mut items = Vec::new();
        loop {
            self.skip_all_space()?;
            match self.peek() {
                None => return self.err_at(sl, sc, "this array is never closed (missing `]`)"),
                Some(']') => {
                    self.bump();
                    return Ok(Value::Array(items));
                }
                Some(',') => return self.err("expected a value before `,`"),
                _ => {}
            }
            let v = self.value(depth + 1)?;
            items.push(v);
            self.skip_all_space()?;
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {}
                None => return self.err_at(sl, sc, "this array is never closed (missing `]`)"),
                other => return self.err(format!("expected `,` or `]` in the array, found {}", describe(other))),
            }
        }
    }

    fn inline_table(&mut self, depth: usize) -> R<Value> {
        let (sl, sc) = (self.line, self.col);
        self.bump(); // {
        let mut entries: Vec<Entry> = Vec::new();
        self.skip_blanks();
        if self.peek() == Some('}') {
            self.bump();
            return Ok(Value::Table(entries));
        }
        loop {
            self.skip_blanks();
            if self.at_line_end() {
                return self.err_at(sl, sc, "this inline table is not closed on its line (inline tables must be written on one line, ending with `}`)");
            }
            let (kl, kc) = (self.line, self.col);
            let key = self.key("a key")?;
            self.skip_blanks();
            match self.peek() {
                Some('=') => {
                    self.bump();
                }
                other => return self.err(format!("expected `=` after the key `{}`, found {}", key, describe(other))),
            }
            self.skip_blanks();
            let value = self.value(depth + 1)?;
            if let Some(prev) = entries.iter().find(|e| e.key == key) {
                let _ = prev;
                return self.err_at(kl, kc, format!("duplicate key `{}` in the inline table", key));
            }
            entries.push(Entry { key, key_line: kl, key_col: kc, value });
            self.skip_blanks();
            match self.peek() {
                Some(',') => {
                    self.bump();
                    self.skip_blanks();
                    if self.peek() == Some('}') {
                        return self.err("a trailing comma is not allowed in an inline table");
                    }
                }
                Some('}') => {
                    self.bump();
                    return Ok(Value::Table(entries));
                }
                None | Some('\n') | Some('\r') => return self.err_at(sl, sc, "this inline table is not closed on its line (inline tables must be written on one line, ending with `}`)"),
                other => return self.err(format!("expected `,` or `}}` in the inline table, found {}", describe(other))),
            }
        }
    }
}

fn is_bare(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> Document {
        parse(s).unwrap_or_else(|e| panic!("{:?}: {}", s, e))
    }
    fn err(s: &str) -> TomlError {
        parse(s).expect_err(s)
    }
    fn get<'a>(d: &'a Document, t: &str, k: &str) -> &'a Value {
        &d.tables.iter().find(|x| x.name == t).unwrap().entries.iter().find(|e| e.key == k).unwrap().value.value
    }

    #[test]
    fn scalars_tables_and_comments() {
        let d = ok("# top\n[package] # c\nname = \"a-b\"   # c\nn = 42\nneg = -7\nbig = 1_000\nok = true\nno = false\nlit = 'C:\\x'\n\n[targets]\nnative = true\n");
        assert_eq!(get(&d, "package", "name"), &Value::Str("a-b".into()));
        assert_eq!(get(&d, "package", "n"), &Value::Int(42));
        assert_eq!(get(&d, "package", "neg"), &Value::Int(-7));
        assert_eq!(get(&d, "package", "big"), &Value::Int(1000));
        assert_eq!(get(&d, "package", "ok"), &Value::Bool(true));
        assert_eq!(get(&d, "package", "lit"), &Value::Str("C:\\x".into()));
        assert_eq!(get(&d, "targets", "native"), &Value::Bool(true));
    }

    #[test]
    fn escapes() {
        let d = ok("[p]\ns = \"a\\tb\\n\\\"q\\\" \\\\ \\u00e9 \\U0001F600 \\b\\f\\r\"\n");
        assert_eq!(get(&d, "p", "s"), &Value::Str("a\tb\n\"q\" \\ é 😀 \u{8}\u{c}\r".into()));
    }

    #[test]
    fn arrays_and_inline_tables() {
        let d = ok("[d]\na = [\"x\", \"y\",]\nb = [\n  \"p\", # c\n  \"q\"\n]\nc = { path = \"../x\", version = \"1.0.0\" }\ne = {}\nf = []\n");
        match get(&d, "d", "a") {
            Value::Array(v) => assert_eq!(v.len(), 2),
            o => panic!("{:?}", o),
        }
        match get(&d, "d", "b") {
            Value::Array(v) => assert_eq!(v.len(), 2),
            o => panic!("{:?}", o),
        }
        match get(&d, "d", "c") {
            Value::Table(v) => assert_eq!(v.len(), 2),
            o => panic!("{:?}", o),
        }
    }

    #[test]
    fn crlf_bom_and_tabs() {
        let d = ok("\u{feff}[package]\r\n\tname\t=\t\"a\"\r\n# c\r\n[targets]\r\nnative = true\r\n");
        assert_eq!(get(&d, "package", "name"), &Value::Str("a".into()));
    }

    #[test]
    fn error_positions() {
        let e = err("[package]\nname = \"a\"\nversion = 1.5\n");
        assert_eq!((e.line, e.col), (3, 11));
        assert!(e.message.contains("floating-point"), "{}", e);
        let e = err("[package]\nname = \"a\nx = 1\n");
        assert_eq!((e.line, e.col), (2, 8));
        assert!(e.message.contains("never closed"));
        let e = err("[package]\nname = \"a\"\nname = \"b\"\n");
        assert_eq!((e.line, e.col), (3, 1));
        assert!(e.message.contains("duplicate key `name` (first defined on line 2)"));
        let e = err("[a]\n[b]\n[a]\n");
        assert_eq!((e.line, e.col), (3, 1));
        assert!(e.message.contains("defined twice (first on line 1)"));
    }

    #[test]
    fn unsupported_forms_say_so() {
        assert!(err("[a.b]\n").message.contains("dotted table names"));
        assert!(err("[[a]]\n").message.contains("array of tables"));
        assert!(err("a.b = 1\n").message.contains("dotted keys"));
        assert!(err("a = \"\"\"x\"\"\"\n").message.contains("multi-line"));
        assert!(err("a = 1979-05-27\n").message.contains("dates"));
        assert!(err("a = 0x10\n").message.contains("hexadecimal"));
        assert!(err("a = 01\n").message.contains("leading zeros"));
        assert!(err("a = yes\n").message.contains("not a value"));
        assert!(err("a = {\n x = 1 }\n").message.contains("one line"));
        assert!(err("a = { x = 1, }\n").message.contains("trailing comma"));
        assert!(err("a = [1, 2\n").message.contains("never closed"));
        assert!(err("a = 1 2\n").message.contains("unexpected"));
        assert!(err("a = \"\\q\"\n").message.contains("unknown escape"));
        assert!(err("a = \"\\u12\"\n").message.contains("hexadecimal"));
        assert!(err("a = \"\\uD800\"\n").message.contains("valid character"));
        assert!(err("a = 99999999999999999999\n").message.contains("too large"));
        assert!(err("a = 1\rb = 2\n").message.contains("carriage return"));
    }

    #[test]
    fn robustness_never_panics_or_loops() {
        // truncations of a valid file at every byte boundary
        let full = "[package]\nname = \"x\"\nversion = \"0.1.0\"\nauthors = [\"A\", \"B\"]\n[dependencies]\nd = { path = \"../d\", version = \"1.2.0\" }\n";
        let chars: Vec<char> = full.chars().collect();
        for n in 0..=chars.len() {
            let s: String = chars[..n].iter().collect();
            let _ = parse(&s);
        }
        // deep nesting, long lines, garbage
        let deep = format!("a = {}{}\n", "[".repeat(5000), "]".repeat(5000));
        assert!(parse(&deep).is_err());
        let long = format!("a = \"{}\"\n", "x".repeat(500_000));
        assert!(parse(&long).is_ok());
        let long_key = format!("{} = 1\n", "k".repeat(300_000));
        assert!(parse(&long_key).is_ok());
        let mut seed = 12345u64;
        for _ in 0..300 {
            let mut bytes = Vec::new();
            for _ in 0..64 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                bytes.push((seed >> 33) as u8);
            }
            let _ = parse_bytes(&bytes);
        }
        assert!(parse_bytes(&[0xff, 0xfe, 0x00]).is_err());
        let e = parse_bytes(b"a = 1\nb = \xff\n").unwrap_err();
        assert_eq!((e.line, e.col), (2, 5));
        assert!(parse_bytes(&vec![b'a'; MAX_BYTES + 1]).is_err());
    }
}
