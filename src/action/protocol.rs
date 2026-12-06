//! Protocol v4 between the guest's client (`guest/omvm-action`) and the host. A normal call
//! takes two connections, and every field is NUL-terminated.
//!
//! 1. Request: [`REQUEST_VERSION`], TOKEN, NAME, ARGC, ARGC arguments, `KEY=VALUE`
//!    context fields, an empty field and the length of stdin, then stdin. The host reads
//!    all of it, runs `actions/NAME`, sends its stdout and stderr mixed, and closes the
//!    connection once the script exits. A refused request gets a message instead.
//! 2. Status query: [`STATUS_VERSION`] and TOKEN. The host answers with the exit status
//!    (255 for a refusal) and a newline, or with nothing for an unknown TOKEN, and closes
//!    the connection.
//!
//! Cancellation uses a separate connection with [`CANCEL_VERSION`] and TOKEN.
//!
//! The client chooses TOKEN, with ASCII letters, digits, - and _. It never shuts down its
//! side of a connection, as libkrun may not pass a shutdown on to the host; the host
//! learns where a request ends from its lengths.
use crate::{Result, err, name};
use std::ffi::OsString;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::OsStringExt;

pub const REQUEST_VERSION: &str = "omvm-action/4";
pub const STATUS_VERSION: &str = "omvm-action-status/4";
pub const CANCEL_VERSION: &str = "omvm-action-cancel/4";
/// The context the guest may set; the rest is dropped. The host sets `OMVM_VM`.
pub const CONTEXT: [&str; 8] = [
    "OMVM_PWD",
    "OMVM_UID",
    "OMVM_GID",
    "OMVM_GIT_ROOT",
    "OMVM_GIT_BRANCH",
    "OMVM_GIT_HEAD",
    "OMVM_GIT_REMOTE",
    "OMVM_GIT_REMOTE_URL",
];
/// The header and stdin together.
pub const MAX_REQUEST: usize = 1 << 20;

/// The first message on a connection.
#[derive(Debug, PartialEq)]
pub enum Header {
    /// A request; its stdin follows.
    Action(Request),
    /// A status query.
    Status { token: String },
    /// An out-of-band request to cancel by token.
    Cancel { token: String },
}

#[derive(Debug, PartialEq)]
pub struct Request {
    /// Pairs the request with its status query.
    pub token: String,
    /// The script, `actions/NAME`.
    pub name: String,
    pub args: Vec<OsString>,
    /// The known `KEY=VALUE` pairs among those sent.
    pub context: Vec<(&'static str, OsString)>,
    /// The length of the stdin that follows.
    pub input_len: usize,
}

/// Reads a header, leaving the rest of `input` unread. `budget` limits the request.
pub fn read_header(input: &mut impl BufRead, budget: &mut usize) -> Result<Header> {
    let version = String::from_utf8(read_field(input, budget)?).unwrap_or_default();
    if ![REQUEST_VERSION, STATUS_VERSION, CANCEL_VERSION].contains(&version.as_str()) {
        return Err(err(format!(
            "unsupported request; expected {REQUEST_VERSION}"
        )));
    }
    let token = String::from_utf8(read_field(input, budget)?).unwrap_or_default();
    name::check("token", &token)?;
    Ok(match version.as_str() {
        STATUS_VERSION => Header::Status { token },
        CANCEL_VERSION => Header::Cancel { token },
        _ => Header::Action(read_request(input, budget, token)?),
    })
}

/// Answers a status query.
pub fn write_status(mut output: impl Write, code: i32) -> io::Result<()> {
    writeln!(output, "{code}")
}

/// Reads the rest of a request with `token`.
fn read_request(input: &mut impl BufRead, budget: &mut usize, token: String) -> Result<Request> {
    let mut field = || read_field(input, budget);
    let name = String::from_utf8(field()?).unwrap_or_default();
    name::check("action", &name)?;
    let argc: usize = String::from_utf8(field()?)?.parse()?;
    let args = (0..argc)
        .map(|_| field().map(OsString::from_vec))
        .collect::<Result<_>>()?;
    let mut context = vec![];
    loop {
        let pair = field()?;
        if pair.is_empty() {
            break;
        }
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            continue;
        };
        if let Some(key) = CONTEXT
            .into_iter()
            .find(|key| key.as_bytes() == &pair[..eq])
        {
            context.push((key, OsString::from_vec(pair[eq + 1..].to_vec())));
        }
    }
    let input_len: usize = String::from_utf8(field()?)?.parse()?;
    if input_len > *budget {
        return Err(too_large());
    }
    Ok(Request {
        token,
        name,
        args,
        context,
        input_len,
    })
}

fn too_large() -> Box<dyn std::error::Error> {
    err(format!("request exceeds {} MiB", MAX_REQUEST >> 20))
}

/// One NUL-terminated field, leaving subsequent fields and stdin in the reader.
fn read_field(input: &mut impl BufRead, budget: &mut usize) -> Result<Vec<u8>> {
    let mut field = vec![];
    let n = input.take(*budget as u64).read_until(0, &mut field)?;
    *budget -= n;
    if field.pop() == Some(0) {
        Ok(field)
    } else if *budget == 0 {
        Err(too_large())
    } else {
        Err(io::Error::from(io::ErrorKind::UnexpectedEof).into())
    }
}

/// The header of a request for `name` without arguments, context or stdin.
#[cfg(test)]
pub fn request_header(token: &str, name: &str) -> String {
    format!("{REQUEST_VERSION}\0{token}\0{name}\x000\0\x000\0")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    fn parse(bytes: &[u8]) -> Result<Header> {
        read_header(&mut &bytes[..], &mut { MAX_REQUEST })
    }

    #[test]
    fn headers_carry_a_token_and_a_request_or_a_status_query() {
        assert_eq!(
            parse(b"omvm-action-status/4\0t-1\0").unwrap(),
            Header::Status {
                token: "t-1".into()
            }
        );
        assert_eq!(
            parse(b"omvm-action-cancel/4\0t-1\0").unwrap(),
            Header::Cancel {
                token: "t-1".into()
            }
        );
        let Header::Action(request) = parse(request_header("t-1", "pr").as_bytes()).unwrap() else {
            panic!("not a request");
        };
        assert_eq!(
            (request.token.as_str(), request.name.as_str()),
            ("t-1", "pr")
        );
    }

    #[test]
    fn requests_keep_arguments_and_known_context_only() {
        let mut input = &b"pr\x002\0a b\0\0OMVM_PWD=/x=y\0PATH=/evil\0junk\0\
OMVM_UID=\0\x005\0stdin"[..];
        let mut budget = MAX_REQUEST;
        let request = read_request(&mut input, &mut budget, "t".into()).unwrap();
        assert_eq!(
            request,
            Request {
                token: "t".into(),
                name: "pr".into(),
                args: vec!["a b".into(), "".into()],
                context: vec![("OMVM_PWD", "/x=y".into()), ("OMVM_UID", "".into())],
                input_len: 5,
            }
        );
        assert_eq!(input, b"stdin");
    }

    #[test]
    fn invalid_requests() {
        for bad in [
            &b""[..],
            b"omvm-action/3\0pr\x000\0\0\x000\0",
            b"omvm-action/4\0\0pr\x000\0\0\x000\0",
            b"omvm-action/4\0a/b\0pr\x000\0\0\x000\0",
            b"omvm-action-status/4\0",
            b"omvm-action/4\0t\0../pr\x000\0\0\x000\0",
            b"omvm-action/4\0t\0pr\0x\0\0\x000\0",
            b"omvm-action/4\0t\0pr\x002\0a\0",
            b"omvm-action/4\0t\0pr\x000\0OMVM_PWD=/",
            b"omvm-action/4\0t\0pr\x000\0\0",
            b"omvm-action/4\0t\0pr\x000\0\0x\0",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let long = [
            b"omvm-action/4\0t\0pr\x001\0".as_slice(),
            &vec![b'a'; MAX_REQUEST],
        ]
        .concat();
        assert!(parse(&long).unwrap_err().to_string().contains("exceeds"));
        let stdin_too_long = format!("omvm-action/4\0t\0pr\x000\0\0{MAX_REQUEST}\0");
        let error = parse(stdin_too_long.as_bytes()).unwrap_err();
        assert!(error.to_string().contains("exceeds"), "{error}");
    }

    #[test]
    fn fields_keep_buffered_stdin_and_count_delimiters_in_the_budget() {
        let header = b"pr\x001\0argument\0\x005\0";
        let bytes = [header.as_slice(), b"a\0b\nc"].concat();
        for capacity in [3, 128] {
            let mut reader = BufReader::with_capacity(capacity, bytes.as_slice());
            let mut budget = bytes.len();
            let request = read_request(&mut reader, &mut budget, "t".into()).unwrap();
            assert_eq!(request.args, ["argument"]);
            assert_eq!(budget, request.input_len);
            let mut stdin = vec![0; request.input_len];
            reader.read_exact(&mut stdin).unwrap();
            assert_eq!(stdin, b"a\0b\nc");

            let mut reader = BufReader::with_capacity(capacity, bytes.as_slice());
            let error = read_request(&mut reader, &mut (header.len() - 1), "t".into()).unwrap_err();
            assert!(error.to_string().contains("exceeds"), "{error}");
        }
    }
}
