//! Parsing tagged IMAP command lines: `<tag> <COMMAND> [args]`.
//!
//! A deliberately small subset of RFC 3501 / 9051. Like the SMTP parser it
//! borrows from the line instead of allocating.

use super::sequence::SequenceSet;
use crate::store::Addressing;

#[derive(Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub tag: &'a str,
    pub command: Command<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command<'a> {
    Capability,
    Noop,
    Logout,
    Login {
        user: &'a str,
        password: &'a str,
    },
    /// `SELECT` (read-write) and `EXAMINE` (read-only) open a mailbox.
    Select {
        mailbox: &'a str,
        read_only: bool,
    },
    List {
        pattern: &'a str,
    },
    Fetch {
        set: SequenceSet,
        items: Vec<FetchItem>,
        by: Addressing,
    },
    /// Non-standard (the `X` prefix marks experimental commands in IMAP):
    /// server memory statistics for the benchmark.
    XStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchItem {
    Flags,
    Uid,
    /// `RFC822.SIZE`: the message size in bytes.
    Size,
    /// Message bytes sent as a literal. `label` is the name echoed back in
    /// the response (e.g. `BODY.PEEK[]` is answered as `BODY[]`).
    Content {
        part: Part,
        label: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Full,
    Header,
}

/// A line we can't run. `tag` is `*` if we couldn't even read a tag.
#[derive(Debug, PartialEq, Eq)]
pub struct ParseError<'a> {
    pub tag: &'a str,
    pub message: &'static str,
}

pub fn parse(line: &str) -> Result<Request<'_>, ParseError<'_>> {
    let mut args = Args(line);
    let Some(tag) = args
        .atom()
        .filter(|t| !t.starts_with('*') && !t.starts_with('+'))
    else {
        return Err(ParseError {
            tag: "*",
            message: "Missing tag",
        });
    };
    let bad = |message| ParseError { tag, message };
    let name = args.atom().ok_or(bad("Missing command"))?;
    let is = |s: &str| name.eq_ignore_ascii_case(s);

    let command = if is("CAPABILITY") {
        Command::Capability
    } else if is("NOOP") {
        Command::Noop
    } else if is("LOGOUT") {
        Command::Logout
    } else if is("LOGIN") {
        let user = args.string().map_err(bad)?;
        let password = args.string().map_err(bad)?;
        Command::Login { user, password }
    } else if is("SELECT") || is("EXAMINE") {
        Command::Select {
            mailbox: args.string().map_err(bad)?,
            read_only: is("EXAMINE"),
        }
    } else if is("LIST") {
        let _reference = args.string().map_err(bad)?;
        Command::List {
            pattern: args.string().map_err(bad)?,
        }
    } else if is("FETCH") {
        fetch(&mut args, Addressing::Sequence).map_err(bad)?
    } else if is("UID") {
        match args.atom() {
            Some(sub) if sub.eq_ignore_ascii_case("FETCH") => {
                fetch(&mut args, Addressing::Uid).map_err(bad)?
            }
            _ => return Err(bad("Only UID FETCH is supported")),
        }
    } else if is("XSTATS") {
        Command::XStats
    } else {
        return Err(bad("Unsupported command"));
    };

    if !args.0.trim().is_empty() {
        return Err(bad("Unexpected extra arguments"));
    }
    Ok(Request { tag, command })
}

/// `FETCH <set> <item>` or `FETCH <set> (<item> <item> ...)`
fn fetch<'a>(args: &mut Args<'a>, by: Addressing) -> Result<Command<'a>, &'static str> {
    let set = args
        .atom()
        .and_then(SequenceSet::parse)
        .ok_or("Invalid sequence set")?;
    let rest = std::mem::take(&mut args.0).trim();
    let list = match rest.strip_prefix('(') {
        Some(inner) => inner.strip_suffix(')').ok_or("Unbalanced parentheses")?,
        None => rest,
    };
    let mut items = Vec::with_capacity(list.split_ascii_whitespace().count() + 1);
    for word in list.split_ascii_whitespace() {
        items.push(fetch_item(word).ok_or("Unsupported FETCH item")?);
    }
    if items.is_empty() {
        return Err("Missing FETCH items");
    }
    // UID FETCH responses must always include the UID (RFC 3501 6.4.8).
    if by == Addressing::Uid && !items.contains(&FetchItem::Uid) {
        items.insert(0, FetchItem::Uid);
    }
    Ok(Command::Fetch { set, items, by })
}

fn fetch_item(word: &str) -> Option<FetchItem> {
    let upper = |s: &str| word.eq_ignore_ascii_case(s);
    let content = |part, label| Some(FetchItem::Content { part, label });
    if upper("FLAGS") {
        Some(FetchItem::Flags)
    } else if upper("UID") {
        Some(FetchItem::Uid)
    } else if upper("RFC822.SIZE") {
        Some(FetchItem::Size)
    } else if upper("RFC822") {
        content(Part::Full, "RFC822")
    } else if upper("BODY[]") || upper("BODY.PEEK[]") {
        content(Part::Full, "BODY[]")
    } else if upper("RFC822.HEADER") {
        content(Part::Header, "RFC822.HEADER")
    } else if upper("BODY[HEADER]") || upper("BODY.PEEK[HEADER]") {
        content(Part::Header, "BODY[HEADER]")
    } else {
        None
    }
}

/// A cursor over the not-yet-parsed rest of the line.
struct Args<'a>(&'a str);

impl<'a> Args<'a> {
    /// Next space-separated word.
    fn atom(&mut self) -> Option<&'a str> {
        let rest = self.0.trim_start();
        if rest.is_empty() {
            return None;
        }
        let end = rest.find(' ').unwrap_or(rest.len());
        let (word, tail) = rest.split_at(end);
        self.0 = tail;
        Some(word)
    }

    /// An atom or a "quoted string". Escapes inside quotes and `{n}`
    /// literals aren't supported: clients only need them for unusual
    /// passwords or mailbox names.
    fn string(&mut self) -> Result<&'a str, &'static str> {
        let rest = self.0.trim_start();
        if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted.find('"').ok_or("Unterminated quoted string")?;
            let value = &quoted[..end];
            if value.contains('\\') {
                return Err("Escapes in quoted strings are not supported");
            }
            self.0 = &quoted[end + 1..];
            Ok(value)
        } else if rest.starts_with('{') {
            Err("Literals are not supported")
        } else {
            self.atom().ok_or("Missing argument")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(line: &str) -> Command<'_> {
        parse(line).unwrap().command
    }

    #[test]
    fn parses_simple_commands() {
        assert_eq!(
            parse("a1 CAPABILITY").unwrap(),
            Request {
                tag: "a1",
                command: Command::Capability
            }
        );
        assert_eq!(command("x noop"), Command::Noop);
        assert_eq!(command("x LOGOUT"), Command::Logout);
    }

    #[test]
    fn parses_login_with_atoms_and_quotes() {
        assert_eq!(
            command("a LOGIN utsav secret"),
            Command::Login {
                user: "utsav",
                password: "secret"
            }
        );
        assert_eq!(
            command(r#"a LOGIN "utsav" "two words""#),
            Command::Login {
                user: "utsav",
                password: "two words"
            }
        );
    }

    #[test]
    fn parses_select_and_examine() {
        assert_eq!(
            command("a SELECT INBOX"),
            Command::Select {
                mailbox: "INBOX",
                read_only: false
            }
        );
        assert_eq!(
            command(r#"a examine "inbox""#),
            Command::Select {
                mailbox: "inbox",
                read_only: true
            }
        );
    }

    #[test]
    fn parses_fetch_items() {
        let Command::Fetch { items, by, .. } =
            command("a FETCH 1:* (FLAGS RFC822.SIZE BODY.PEEK[])")
        else {
            panic!("not a fetch");
        };
        assert_eq!(by, Addressing::Sequence);
        assert_eq!(
            items,
            [
                FetchItem::Flags,
                FetchItem::Size,
                FetchItem::Content {
                    part: Part::Full,
                    label: "BODY[]"
                }
            ]
        );
    }

    #[test]
    fn uid_fetch_always_includes_uid() {
        let Command::Fetch { items, by, .. } = command("a UID FETCH 1:* FLAGS") else {
            panic!("not a fetch");
        };
        assert_eq!(by, Addressing::Uid);
        assert_eq!(items, [FetchItem::Uid, FetchItem::Flags]);
    }

    #[test]
    fn reports_errors_with_the_tag() {
        assert_eq!(
            parse("a1 SEARCH ALL").unwrap_err(),
            ParseError {
                tag: "a1",
                message: "Unsupported command"
            }
        );
        assert_eq!(
            parse("a2 FETCH 0 FLAGS").unwrap_err().message,
            "Invalid sequence set"
        );
        assert_eq!(
            parse("a3 FETCH 1 ENVELOPE").unwrap_err().message,
            "Unsupported FETCH item"
        );
        assert_eq!(
            parse("a4 NOOP extra").unwrap_err().message,
            "Unexpected extra arguments"
        );
        assert_eq!(parse("").unwrap_err().tag, "*");
    }
}
