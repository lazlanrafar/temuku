//! Finds values that nobody may read in text that an app wrote. It works on bytes and knows nothing of who asks.
//!
//! What it must never do is show that a guess was partly right: whoever can make an app write a line could then find out
//! a value letter by letter. So only whole values are looked for, and the end of a line that was cut goes away unread.
use std::collections::HashMap;

/// Shorter ones are words like `true` or `3000`, which would turn the text into holes. See `short` for those of them
/// that are hidden all the same.
const SHORTEST: usize = 6;
/// A secret of 1 or 2 letters stands everywhere.
const SHORTEST_WORD: usize = 3;
/// The deployer cuts a longer line into pieces.
pub const LONG_LINE: usize = 8 * 1024;

#[derive(Default)]
pub struct Hidden {
    values: Vec<Value>,
    /// Short secrets, hidden only where they stand alone.
    words: Vec<(Vec<u8>, String)>,
}

struct Value {
    text: Vec<u8>,
    key: String,
    form: Form,
}

#[derive(PartialEq)]
enum Form {
    Plain,
    Hex,
    /// The middle of the value in base64: what stands around it belongs to it.
    Base64,
}

/// The last word of these names says that the value is a secret: `DB_PASSWORD`, `api-key`, but not `TOKEN_TTL`.
const SECRET_NAMES: [&str; 14] =
    ["password", "passwd", "passphrase", "pass", "pwd", "pw", "secret", "token", "key", "apikey", "pin", "salt", "credential", "credentials"];
/// What a setting with such a name can hold that is no secret.
const COMMON: [&str; 10] = ["true", "false", "none", "null", "nil", "yes", "off", "auto", "test", "local"];

fn names_a_secret(name: &str) -> bool {
    let last = name.trim_end().rsplit(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default().to_ascii_lowercase();
    SECRET_NAMES.contains(&last.as_str())
}

/// A line of the deployer or the hub in place of others.
pub fn is_gap(line: &str) -> bool {
    line.starts_with('[') && (line.ends_with(" lines are missing here]") || line.ends_with(" lines left out, the app writes too much]"))
}

/// What a person would read: without colours and other control characters.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
            while chars.next_if(|c| !('@'..='~').contains(c)).is_some() {}
            chars.next();
        } else if c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The letters that the value always has in base64 when `before` bytes (modulo 3) stand in front of it.
fn base64(value: &[u8], before: usize) -> Vec<u8> {
    let bit = |n: usize| n / 8 >= before && value[n / 8 - before] >> (7 - n % 8) & 1 == 1;
    let letters = (before * 8).div_ceil(6)..(before + value.len()) * 8 / 6;
    letters.map(|at| BASE64[(0..6).fold(0, |sum, n| sum * 2 + usize::from(bit(at * 6 + n)))]).collect()
}

impl Hidden {
    /// The values of both.
    pub fn and(mut self, other: Hidden) -> Hidden {
        self.values.extend(other.values);
        self.words.extend(other.words);
        self
    }

    /// An env value.
    pub fn value(&mut self, key: &str, value: &str) {
        let whole = self.piece(key, value);
        self.hex(key, &whole);
        if names_a_secret(key) {
            self.short(key, &whole);
        }
        for before in 0..3 {
            let text = base64(whole.as_bytes(), before);
            if text.len() >= SHORTEST && whole.chars().count() >= SHORTEST {
                let web: Vec<u8> = text.iter().map(|b| match b { b'+' => b'-', b'/' => b'_', b => *b }).collect();
                if web != text {
                    self.values.push(Value { text: web, key: key.into(), form: Form::Base64 });
                }
                self.values.push(Value { text, key: key.into(), form: Form::Base64 });
            }
        }
        // The password of an address is what a program shows alone.
        if let Some(password) = value.split_once("://").and_then(|(_, rest)| rest.split(['/', '?', '#']).next()?.rsplit_once('@')?.0.split_once(':')) {
            for password in [password.1, &String::from_utf8_lossy(&decoded(password.1.as_bytes()).text)] {
                let password = self.piece(key, password);
                self.hex(key, &password);
                self.short(key, &password);
            }
        }
        if value.trim().contains('\n') {
            self.lines(key, value);
        }
    }

    /// The content of a file: programs show a line of it or the value in a line, not the whole.
    pub fn file(&mut self, path: &str, content: &str) {
        self.piece(path, content);
        self.lines(path, content);
    }

    fn lines(&mut self, key: &str, text: &str) {
        for line in text.lines() {
            self.piece(key, line);
            if let Some((name, value)) = line.split_once([':', '=']) {
                let marks = |c: char| c.is_whitespace() || "\"',;".contains(c);
                let value = self.piece(key, value.trim_matches(marks));
                if names_a_secret(name.trim_matches(marks)) {
                    self.short(key, &value);
                }
            }
        }
    }

    fn piece(&mut self, key: &str, text: &str) -> String {
        let text = clean(text.trim());
        if text.chars().count() >= SHORTEST {
            self.values.push(Value { text: text.clone().into(), key: key.into(), form: Form::Plain });
        }
        text
    }

    /// As `xxd -p` and most programs write it, in small or capital letters.
    fn hex(&mut self, key: &str, text: &str) {
        if text.chars().count() >= SHORTEST {
            let lower: String = text.bytes().map(|b| format!("{b:02x}")).collect();
            let upper = lower.to_ascii_uppercase();
            self.values.extend([lower, upper].map(|text| Value { text: text.into(), key: key.into(), form: Form::Hex }));
        }
    }

    /// A secret of 3 to 5 letters: one whose name says so, or the password of an address. Never a number, which is a port
    /// or a limit far more often than a PIN, and never a word such as `true`. Only its plain, URL and escaped forms.
    fn short(&mut self, key: &str, text: &str) {
        let number = text.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        if (SHORTEST_WORD..SHORTEST).contains(&text.chars().count()) && !number && !COMMON.contains(&text.to_ascii_lowercase().as_str()) {
            self.words.push((text.into(), key.into()));
        }
    }

    /// One text, like a message.
    pub fn text(&self, text: &str) -> String {
        self.log(&[text.replace(['\n', '\r'], " ")], false).join(" ")
    }

    /// The same lines without the values. `cut` says that something is missing before the first one.
    pub fn log(&self, lines: &[String], cut: bool) -> Vec<String> {
        // Before colours go away: the deployer counted them too when it cut.
        let long: Vec<bool> = lines.iter().map(|line| line.len() >= LONG_LINE).collect();
        let lines: Vec<String> = lines.iter().map(|line| clean(line)).collect();
        // Without line breaks, so that a value is found where it was broken into pieces.
        let all = lines.concat().into_bytes();
        let ends: Vec<usize> = lines.iter().scan(0, |end, line| { *end += line.len(); Some(*end) }).collect();
        let mut holes: Vec<(usize, usize, &str)> = Vec::new();
        let mut texts = vec![plain(&all), decoded(&all), unescaped(plain(&all)), unescaped(decoded(&all))];
        // JSON can hold the & of an entity as \u0026.
        if texts[2].text.contains(&b'&') {
            texts.extend([entities(plain(&all)), entities(unescaped(plain(&all)))]);
        }
        for text in texts {
            self.find(&text, &ends, &mut holes);
            self.find_words(&text, &ends, &mut holes);
        }
        // Six letters for one, as in \u0041. Its hex form is shorter than that.
        let lengths = self.values.iter().filter(|v| v.form != Form::Hex).map(|v| v.text.len());
        let longest = lengths.chain(self.words.iter().map(|w| w.0.len())).max().unwrap_or(0) * 6;
        let gap = |line: Option<&String>| line.is_some_and(|line| is_gap(line));
        let mut start = 0;
        for (n, line) in lines.iter().enumerate() {
            let end = start + line.len();
            if longest > 0 && long[n] && (n + 1 == lines.len() || gap(lines.get(n + 1))) {
                holes.push((end - longest.min(line.len()), end, ""));
            }
            let cut = if n == 0 { cut } else { gap(lines.get(n - 1)) };
            if longest > 0 && cut {
                holes.push((start, start + longest.min(line.len()), ""));
            }
            start = end;
        }
        holes.sort_by_key(|(from, to, _)| (*from, std::cmp::Reverse(*to)));
        write(&lines, &all, &holes)
    }

    fn find<'a>(&'a self, text: &Text, ends: &[usize], holes: &mut Vec<(usize, usize, &'a str)>) {
        let mut starts: HashMap<&[u8], Vec<&Value>> = HashMap::new();
        for value in &self.values {
            starts.entry(&value.text[..SHORTEST]).or_default().push(value);
        }
        starts.values_mut().for_each(|values| values.sort_by_key(|v| v.text.len()));
        // Up to where a word in base64 is hidden already. Each letter is looked at once, however often the value is in the word.
        let mut done = 0;
        for (at, start) in text.text.windows(SHORTEST).enumerate() {
            let Some(values) = starts.get(start) else { continue };
            // The longest one covers the others.
            // shortcut: a value of 60 KB that only repeats itself takes 2 s for 500 KB of itself, search for all at once when real ones do.
            let Some(value) = values.iter().rev().find(|v| text.text[at..].starts_with(&v.text)) else { continue };
            let (mut from, mut to) = (at, at + value.text.len());
            if to <= done {
                continue;
            }
            if value.form == Form::Base64 {
                // The whole word, in the lines that the value touches.
                let first = ends[..ends.partition_point(|end| *end <= text.at[from])].last().copied().unwrap_or(0);
                let last = ends[ends.partition_point(|end| *end <= text.at[to - 1])];
                let part = |n: usize| text.text[n].is_ascii_alphanumeric() || b"+/-_=".contains(&text.text[n]);
                while from > done && text.at[from - 1] >= first && part(from - 1) {
                    from -= 1;
                }
                while to < text.text.len() && text.at[to] < last && part(to) {
                    to += 1;
                }
                done = to;
            }
            holes.push((text.at[from], text.at[to], &value.key));
        }
    }

    /// The short secrets that stand alone: between spaces, signs or the ends of a line.
    fn find_words<'a>(&'a self, text: &Text, ends: &[usize], holes: &mut Vec<(usize, usize, &'a str)>) {
        let mut starts: HashMap<&[u8], Vec<&(Vec<u8>, String)>> = HashMap::new();
        for word in &self.words {
            starts.entry(&word.0[..SHORTEST_WORD]).or_default().push(word);
        }
        if starts.is_empty() {
            return;
        }
        let letter = |n: usize| text.text[n].is_ascii_alphanumeric() || text.text[n] == b'_' || !text.text[n].is_ascii();
        let line_end = |n: usize| ends.binary_search(&text.at[n]).is_ok();
        for (from, start) in text.text.windows(SHORTEST_WORD).enumerate() {
            let Some(words) = starts.get(start).filter(|_| from == 0 || line_end(from) || !letter(from - 1)) else { continue };
            for (word, key) in words {
                let to = from + word.len();
                if text.text[from..].starts_with(word) && (to == text.text.len() || line_end(to) || !letter(to)) {
                    holes.push((text.at[from], text.at[to], key));
                }
            }
        }
    }
}

/// A text and where each byte of it stood before it was decoded.
struct Text {
    text: Vec<u8>,
    at: Vec<usize>,
}

fn plain(text: &[u8]) -> Text {
    Text { text: text.into(), at: (0..=text.len()).collect() }
}

fn hex(digits: Option<&[u8]>) -> Option<u32> {
    u32::from_str_radix(std::str::from_utf8(digits?).ok()?, 16).ok()
}

/// As in an address: `%40` is `@`.
fn decoded(text: &[u8]) -> Text {
    replaced(plain(text), |rest| Some((3, vec![hex(rest.strip_prefix(b"%")?.get(..2))? as u8])))
}

/// As in HTML and XML: `&#64;`, `&#x40;` and `&amp;`.
fn entities(text: Text) -> Text {
    replaced(text, |rest| {
        let inner = rest.strip_prefix(b"&")?;
        let inner = &inner[..inner.iter().take(9).position(|b| *b == b';')?];
        let c = match inner {
            b"amp" => '&',
            b"lt" => '<',
            b"gt" => '>',
            b"quot" => '"',
            b"apos" => '\'',
            [b'#', b'x' | b'X', digits @ ..] => char::from_u32(hex(Some(digits))?)?,
            [b'#', digits @ ..] => char::from_u32(std::str::from_utf8(digits).ok()?.parse().ok()?)?,
            _ => return None,
        };
        Some((inner.len() + 2, c.to_string().into_bytes()))
    })
}

/// As in JSON and in what programs print for debugging: `\"`, `\n`, `\x40` and `&`.
fn unescaped(text: Text) -> Text {
    replaced(text, |rest| match rest.strip_prefix(b"\\")? {
        [b'n' | b'r', ..] => Some((2, vec![])),
        [b't', ..] => Some((2, vec![b'\t'])),
        [b'x', digits @ ..] if hex(digits.get(..2)).is_some() => Some((4, vec![hex(digits.get(..2))? as u8])),
        [b'u', digits @ ..] => char::from_u32(hex(digits.get(..4))?).map(|c| (6, c.to_string().into_bytes())),
        [c, ..] => Some((2, vec![*c])),
        [] => None,
    })
}

/// `with` gives the length of what it decodes at the start of the rest, and what that stands for.
fn replaced(old: Text, with: impl Fn(&[u8]) -> Option<(usize, Vec<u8>)>) -> Text {
    let mut new = Text { text: Vec::with_capacity(old.text.len()), at: Vec::with_capacity(old.at.len()) };
    let mut at = 0;
    while at < old.text.len() {
        let (length, bytes) = with(&old.text[at..]).unwrap_or_else(|| (1, vec![old.text[at]]));
        new.at.extend(bytes.iter().map(|_| old.at[at]));
        new.text.extend(bytes);
        at += length;
    }
    new.at.push(*old.at.last().unwrap_or(&0));
    new
}

/// The lines with a word in place of every hole. A hole that reaches into the next line is a hole in both.
fn write(lines: &[String], all: &[u8], holes: &[(usize, usize, &str)]) -> Vec<String> {
    let (mut out, mut start, mut next) = (Vec::with_capacity(lines.len()), 0, 0);
    // What is hidden up to now, and why.
    let (mut until, mut key) = (0, "");
    for line in lines {
        let end = start + line.len();
        let mut text = Vec::new();
        let mut at = start;
        let word = |text: &mut Vec<u8>, key: &str| match key {
            "" => text.extend(b"[cut]"),
            key => text.extend(format!("[hidden: {key}]").bytes()),
        };
        if until > at && at < end {
            word(&mut text, key);
            at = until.min(end);
        }
        while next < holes.len() && holes[next].0 < end {
            let (from, to, name) = holes[next];
            next += 1;
            if to <= until {
                continue;
            }
            if from >= at && from >= until {
                text.extend(&all[at..from]);
                word(&mut text, name);
                key = name;
            }
            until = to;
            at = until.min(end);
        }
        text.extend(&all[at..end]);
        out.push(String::from_utf8_lossy(&text).into_owned());
        start = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden(values: &[(&str, &str)]) -> Hidden {
        let mut hidden = Hidden::default();
        values.iter().for_each(|(key, value)| hidden.value(key, value));
        hidden
    }

    fn log(hidden: &Hidden, lines: &[&str]) -> Vec<String> {
        hidden.log(&lines.iter().map(|l| l.to_string()).collect::<Vec<_>>(), false)
    }

    const PW: &str = "p@ss w\"rd/ü+42";

    #[test]
    fn whole_values_go_in_every_form() {
        let h = hidden(&[("PW", PW), ("SHORT", "12345"), ("TOKEN", "tok-abcdef")]);
        assert_eq!(h.text(&format!("a {PW} b 12345 tok-abcdef")), "a [hidden: PW] b 12345 [hidden: TOKEN]");
        assert_eq!(h.text("x=p%40ss%20w%22rd%2F%C3%BC%2B42&y"), "x=[hidden: PW]&y");
        assert_eq!(h.text("x=p%40ss%20w%22rd/%c3%bc%2b42&y"), "x=[hidden: PW]&y");
        assert_eq!(h.text(r#"{"pw":"p@ss w\"rd\/ü+42"}"#), r#"{"pw":"[hidden: PW]"}"#);
        assert_eq!(h.text("\u{1b}[31mtok-\u{1b}[0mabcdef\u{1b}[0m."), "[hidden: TOKEN].");
        assert_eq!(h.text("dXNlcjpwQHNzIHcicmQvw7wrNDI= cEBzcyB3InJkL8O8KzQy"), "[hidden: PW] [hidden: PW]");
    }

    #[test]
    fn hex_and_html_are_read() {
        let h = hidden(&[("PW", PW), ("URL", "postgres://app:hunter2-secret@db/x")]);
        assert_eq!(h.text("a 704073732077227264"), "a 704073732077227264", "a part looks like any text");
        assert_eq!(h.text("a 7040737320772272642fc3bc2b3432 b 7040737320772272642FC3BC2B3432"), "a [hidden: PW] b [hidden: PW]");
        assert_eq!(h.text("68756e746572322d736563726574"), "[hidden: URL]", "the password of an address");
        assert_eq!(h.text("<b>p@ss w&quot;rd/&#252;+42</b> p&#x40;ss w&#34;rd/\u{fc}&#43;42"), "<b>[hidden: PW]</b> [hidden: PW]");
        assert_eq!(h.text(r#"{"html":"p\u0026#64;ss w\u0026quot;rd/ü+42"}"#), r#"{"html":"[hidden: PW]"}"#);
        assert_eq!(h.text(r"b'p\x40ss w\x22rd/\xc3\xbc+42'"), "b'[hidden: PW]'");
        assert_eq!(h.text("a & b &amp; c &#; &#xZZ; &#99999999; &"), "a & b &amp; c &#; &#xZZ; &#99999999; &");
    }

    #[test]
    fn a_short_secret_goes_where_it_stands_alone() {
        let mut h = hidden(&[("DB_PASSWORD", "abcd"), ("PIN", "4821"), ("API_KEY", "true"), ("MODE", "prod"), ("TOKEN_TTL", "30min"), ("URL", "redis://:x9!z@cache:6379"), ("SALT", "ab")]);
        h.file("/etc/app.yml", "mode: slow\nadmin-token: 'q7w'\n");
        assert_eq!(h.text("pw=abcd, abcd. (abcd) \"abcd\""), "pw=[hidden: DB_PASSWORD], [hidden: DB_PASSWORD]. ([hidden: DB_PASSWORD]) \"[hidden: DB_PASSWORD]\"");
        for text in ["abcde xabcd abcd_1 éabcd", "pin 4821 true prod 30min ab localhost:3000 slow"] {
            assert_eq!(h.text(text), text);
        }
        assert_eq!(h.text("x9!z x9%21z q7w"), "[hidden: URL] [hidden: URL] [hidden: /etc/app.yml]");
        assert_eq!(log(&h, &["say abcd", "next", "abcd"]), ["say [hidden: DB_PASSWORD]", "next", "[hidden: DB_PASSWORD]"], "a line ends a word");
    }

    #[test]
    fn base64_is_found_at_every_place() {
        let secret = "hunter2-very-secret";
        let h = hidden(&[("PW", secret)]);
        // printf 'hunter2-very-secret' | base64, then with "u:", "us:" and "use:" in front and "!" behind.
        for text in ["aHVudGVyMi12ZXJ5LXNlY3JldA==", "dTpodW50ZXIyLXZlcnktc2VjcmV0IQ==", "dXM6aHVudGVyMi12ZXJ5LXNlY3JldCE=", "dXNlOmh1bnRlcjItdmVyeS1zZWNyZXQh"] {
            assert_eq!(h.text(&format!("Basic {text} end")), "Basic [hidden: PW] end", "{text}");
        }
    }

    #[test]
    fn values_over_several_lines() {
        let h = hidden(&[("PW", "hunter2-very-secret"), ("KEY", "-----BEGIN-----\nabcdefgh\nijklmnop\n-----END-----\n")]);
        assert_eq!(log(&h, &["a hunter2-", "very-sec", "ret b", "c"]), ["a [hidden: PW]", "[hidden: PW]", "[hidden: PW] b", "c"]);
        assert_eq!(log(&h, &["x abcdefgh", "12:00 ijklmnop"]), ["x [hidden: KEY]", "12:00 [hidden: KEY]"]);
        assert_eq!(h.text(r"key: -----BEGIN-----\nabcdefgh\nijklmnop\n-----END-----\n"), "key: [hidden: KEY]");
        assert_eq!(log(&h, &[]), [""; 0]);
    }

    #[test]
    fn values_that_overlap_leave_nothing() {
        let h = hidden(&[("A", "abcdefgh"), ("B", "efghijkl"), ("C", "abcdef")]);
        assert_eq!(h.text("1abcdefghijkl2abcdefgh3"), "1[hidden: A]2[hidden: A]3");
    }

    #[test]
    fn files_and_addresses() {
        let mut h = hidden(&[("URL", "postgres://app:s3cr%40t-pw@db:5432/shop")]);
        h.file("/etc/app.yml", "port: 80\npassword: \"open-sesame\",\n");
        assert_eq!(h.text("login s3cr%40t-pw or s3cr@t-pw failed"), "login [hidden: URL] or [hidden: URL] failed");
        assert_eq!(h.text("pw open-sesame, port 80"), "pw [hidden: /etc/app.yml], port 80");
    }

    /// Somebody who can make the app write a line must not learn that the start of a value was right.
    #[test]
    fn a_part_of_a_value_looks_like_any_text() {
        let h = hidden(&[("PW", "hunter2-very-secret")]);
        let (right, wrong) = ("login hunter2-ver", "login hunter3-ver");
        assert_eq!(log(&h, &[right, wrong, "ery-secret"]), [right, wrong, "ery-secret"]);
        let long = |end: &str| "x".repeat(LONG_LINE) + end;
        let cut = |end: &str, after: &[&str]| log(&h, &[&[long(end).as_str()], after].concat());
        for after in [&[][..], &["[3 lines are missing here]", "ery-secret and more that is long enough to be read again, so that it can be compared"]] {
            let (right, wrong) = (cut("hunter2-ver", after), cut("hunter3-ver", after));
            assert_eq!(right, wrong);
            assert!(right[0].ends_with("[cut]") && !right[0].contains("hunter"), "{right:?}");
            assert!(after.is_empty() || right[2].starts_with("[cut]") && !right[2].contains("secret and"), "{right:?}");
        }
        // Nothing is missing here, so the value is found.
        assert_eq!(cut("hunter2-ver", &["y-secret."])[1], "[hidden: PW].");
    }

    /// What this thread worked. A clock would also count the other programs of a busy computer.
    fn cpu_time() -> std::time::Duration {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: it only writes into `t`.
        assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) }, 0);
        std::time::Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
    }

    #[test]
    fn large_logs_are_quick() {
        let mut h = Hidden::default();
        for n in 0..300 {
            h.value(&format!("K{n}"), &format!("postgres://app:password-{n}-{}@db/{n}", "z".repeat(50)));
        }
        let lines: Vec<String> = (0..500).map(|n| format!("{n} postgres://app:password-{n}-{}", "line ".repeat(200))).collect();
        let began = cpu_time();
        assert_eq!(h.log(&lines, false).len(), 500);
        // About 2 s in a debug build.
        assert!((cpu_time() - began).as_secs() < 20, "{:?}", cpu_time() - began);
    }

    /// Before, every find in a long word looked at the whole word again: 12 s for this in a release build.
    #[test]
    fn a_word_full_of_values_takes_linear_time() {
        let h = hidden(&[("PW", "hunter2-very-secret-x")]);
        let word = "aHVudGVyMi12ZXJ5LXNlY3JldC14".repeat(20_000);
        let began = cpu_time();
        assert_eq!(log(&h, &[&format!("a {word} b"), "end"]), ["a [hidden: PW] b", "end"]);
        let pieces: Vec<String> = word.as_bytes().chunks(1000).map(|c| String::from_utf8_lossy(c).into_owned()).collect();
        assert!(h.log(&pieces, false).iter().all(|line| line == "[hidden: PW]"));
        assert!((cpu_time() - began).as_secs() < 20, "{:?}", cpu_time() - began);
    }

    #[test]
    fn a_colour_does_not_hide_a_cut() {
        let h = hidden(&[("PW", "hunter2-very-secret")]);
        let line = format!("\u{1b}[31m{}hunter2-ver", "x".repeat(LONG_LINE - 16));
        assert_eq!(line.len(), LONG_LINE);
        let seen = log(&h, &[&line]);
        assert!(seen[0].ends_with("[cut]") && !seen[0].contains("hunter2"), "{}", &seen[0][seen[0].len() - 40..]);
    }

    /// Six letters for one, and the log begins in the middle of them.
    #[test]
    fn the_rest_of_a_value_in_its_longest_form_is_cut() {
        let secret = "hunter2-very-secret";
        let written: String = secret.bytes().map(|b| format!("\\u{b:04x}")).collect();
        let h = hidden(&[("PW", secret)]);
        for from in 1..written.len() {
            assert_eq!(h.log(&[format!("{} end", &written[from..])], true)[0].find("\\u"), None, "{from}");
        }
    }
}
