//! Parsing SMTP command lines (RFC 5321, section 4.1).
//!
//! The parser borrows from the input line (`&'a str`) instead of
//! allocating Strings: most commands are inspected once and thrown away.

#[derive(Debug, PartialEq, Eq)]
pub enum Command<'a> {
    Helo(&'a str),
    Ehlo(&'a str),
    /// `MAIL FROM:<path> [SIZE=n]`. An empty path (`<>`) is legal (bounces).
    MailFrom {
        path: &'a str,
        size: Option<usize>,
    },
    RcptTo(&'a str),
    Data,
    Rset,
    Noop,
    Quit,
    /// A verb we don't know.
    Unknown,
    /// A known verb with bad arguments; the text goes into a 501 reply.
    Syntax(&'static str),
}

/// Parses one command line (without the trailing CRLF).
/// Verbs and the `FROM:`/`TO:` keywords are case-insensitive.
pub fn parse(line: &str) -> Command<'_> {
    let (verb, args) = line.split_once(' ').unwrap_or((line, ""));
    let args = args.trim();
    let is = |name: &str| verb.eq_ignore_ascii_case(name);

    if is("HELO") || is("EHLO") {
        if args.is_empty() {
            return Command::Syntax("Syntax: HELO/EHLO <hostname>");
        }
        return if is("HELO") {
            Command::Helo(args)
        } else {
            Command::Ehlo(args)
        };
    }
    if is("MAIL") {
        return match strip_prefix_ignore_case(args, "FROM:").and_then(split_path) {
            Some((path, params)) => match parse_size(params) {
                Ok(size) => Command::MailFrom { path, size },
                Err(msg) => Command::Syntax(msg),
            },
            None => Command::Syntax("Syntax: MAIL FROM:<address>"),
        };
    }
    if is("RCPT") {
        return match strip_prefix_ignore_case(args, "TO:").and_then(split_path) {
            Some((path, _params)) if !path.is_empty() => Command::RcptTo(path),
            _ => Command::Syntax("Syntax: RCPT TO:<address>"),
        };
    }
    // These take no arguments (NOOP may have one, which we ignore).
    if is("DATA") {
        Command::Data
    } else if is("RSET") {
        Command::Rset
    } else if is("NOOP") {
        Command::Noop
    } else if is("QUIT") {
        Command::Quit
    } else {
        Command::Unknown
    }
}

/// Splits `user@domain` and returns the local part if `domain` is ours.
pub fn local_part<'a>(address: &'a str, our_domain: &str) -> Option<&'a str> {
    let (local, domain) = address.rsplit_once('@')?;
    (!local.is_empty() && domain.eq_ignore_ascii_case(our_domain)).then_some(local)
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// `" <a@b> SIZE=10"` -> `("a@b", "SIZE=10")`
fn split_path(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start().strip_prefix('<')?;
    let (path, params) = s.split_once('>')?;
    Some((path, params.trim()))
}

/// Finds the optional `SIZE=n` parameter (RFC 1870) after MAIL FROM.
fn parse_size(params: &str) -> Result<Option<usize>, &'static str> {
    for param in params.split_ascii_whitespace() {
        if let Some(value) = strip_prefix_ignore_case(param, "SIZE=") {
            return value
                .parse()
                .map(Some)
                .map_err(|_| "Invalid SIZE parameter");
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_case_insensitively() {
        assert_eq!(parse("helo client"), Command::Helo("client"));
        assert_eq!(
            parse("EHLO client.example"),
            Command::Ehlo("client.example")
        );
        assert_eq!(parse("data"), Command::Data);
        assert_eq!(parse("QuIt"), Command::Quit);
        assert_eq!(parse("NOOP hello"), Command::Noop);
        assert_eq!(parse("VRFY bob"), Command::Unknown);
    }

    #[test]
    fn parses_mail_from() {
        assert_eq!(
            parse("MAIL FROM:<a@b.c>"),
            Command::MailFrom {
                path: "a@b.c",
                size: None
            }
        );
        assert_eq!(
            parse("mail from: <a@b.c> SIZE=1234"),
            Command::MailFrom {
                path: "a@b.c",
                size: Some(1234)
            }
        );
        assert_eq!(
            parse("MAIL FROM:<>"),
            Command::MailFrom {
                path: "",
                size: None
            }
        );
        assert!(matches!(parse("MAIL a@b.c"), Command::Syntax(_)));
        assert!(matches!(
            parse("MAIL FROM:<a@b> SIZE=big"),
            Command::Syntax(_)
        ));
    }

    #[test]
    fn parses_rcpt_to() {
        assert_eq!(
            parse("RCPT TO:<utsav@local>"),
            Command::RcptTo("utsav@local")
        );
        assert!(matches!(parse("RCPT TO:<>"), Command::Syntax(_)));
        assert!(matches!(parse("RCPT utsav@local"), Command::Syntax(_)));
    }

    #[test]
    fn extracts_local_part_for_our_domain_only() {
        assert_eq!(local_part("utsav@local", "local"), Some("utsav"));
        assert_eq!(local_part("Utsav@LOCAL", "local"), Some("Utsav"));
        assert_eq!(local_part("utsav@elsewhere.com", "local"), None);
        assert_eq!(local_part("@local", "local"), None);
        assert_eq!(local_part("no-at-sign", "local"), None);
    }
}
