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
#![forbid(unsafe_code)]

mod tokens;
use omvm_sansio_model::{Result, err, name};
use std::ffi::OsString;
use std::mem;
use std::os::unix::ffi::OsStringExt;
pub use tokens::Tokens;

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

#[derive(Debug, Default, PartialEq)]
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

/// Decodes one header, leaving stdin unread but counting it against the limit.
#[derive(Default)]
pub struct Decoder {
    used: usize,
    field: Vec<u8>,
    next: Field,
    request: Request,
}

#[derive(Default)]
enum Field {
    #[default]
    Version,
    Token(&'static str),
    Name,
    Argc,
    Argument(usize),
    Context,
    Length,
}

impl Decoder {
    /// Advances `input` over header bytes only. Supply more bytes on `None`.
    pub fn decode(&mut self, input: &mut &[u8]) -> Result<Option<Header>> {
        while self.used < MAX_REQUEST {
            let Some((&byte, rest)) = input.split_first() else {
                return Ok(None);
            };
            *input = rest;
            self.used += 1;
            if byte != 0 {
                self.field.push(byte);
            } else if let Some(header) = self.finish_field()? {
                return Ok(Some(header));
            }
        }
        Err(too_large())
    }

    fn finish_field(&mut self) -> Result<Option<Header>> {
        use Field::*;
        let field = mem::take(&mut self.field);
        let request = &mut self.request;
        self.next = match self.next {
            Version => {
                let version = [REQUEST_VERSION, STATUS_VERSION, CANCEL_VERSION]
                    .into_iter()
                    .find(|v| v.as_bytes() == field)
                    .ok_or_else(|| {
                        err(format!("unsupported request; expected {REQUEST_VERSION}"))
                    })?;
                Token(version)
            }
            Token(version) => {
                let token = String::from_utf8(field).unwrap_or_default();
                name::check("token", &token)?;
                match version {
                    STATUS_VERSION => return Ok(Some(Header::Status { token })),
                    CANCEL_VERSION => return Ok(Some(Header::Cancel { token })),
                    _ => request.token = token,
                }
                Name
            }
            Name => {
                request.name = String::from_utf8(field).unwrap_or_default();
                name::check("action", &request.name)?;
                Argc
            }
            Argc => match String::from_utf8(field)?.parse()? {
                0 => Context,
                n => Argument(n),
            },
            Argument(n) => {
                request.args.push(OsString::from_vec(field));
                if n == 1 { Context } else { Argument(n - 1) }
            }
            Context if field.is_empty() => Length,
            Context => {
                if let Some(eq) = field.iter().position(|&b| b == b'=')
                    && let Some(key) = CONTEXT.into_iter().find(|k| k.as_bytes() == &field[..eq])
                {
                    request
                        .context
                        .push((key, OsString::from_vec(field[eq + 1..].to_vec())));
                }
                Context
            }
            Length => {
                request.input_len = String::from_utf8(field)?.parse()?;
                if request.input_len > MAX_REQUEST - self.used {
                    return Err(too_large());
                }
                return Ok(Some(Header::Action(mem::take(request))));
            }
        };
        Ok(None)
    }
}

fn too_large() -> Box<dyn std::error::Error> {
    err(format!("request exceeds {} MiB", MAX_REQUEST >> 20))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(mut bytes: &[u8]) -> Result<Header> {
        Decoder::default()
            .decode(&mut bytes)?
            .ok_or_else(|| err("incomplete header"))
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
        let Header::Action(request) = parse(b"omvm-action/4\0t-1\0pr\x000\0\x000\0").unwrap()
        else {
            panic!("not a request");
        };
        assert_eq!(
            (request.token.as_str(), request.name.as_str()),
            ("t-1", "pr")
        );
    }

    #[test]
    fn requests_keep_arguments_and_known_context_only() {
        let mut input = &b"omvm-action/4\0t\0pr\x002\0a b\0\0OMVM_PWD=/x=y\0PATH=/evil\0junk\0\
OMVM_UID=\0\x005\0stdin"[..];
        let Some(Header::Action(request)) = Decoder::default().decode(&mut input).unwrap() else {
            panic!()
        };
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
    fn every_split_leaves_the_body_unread() {
        let header = b"omvm-action/4\0t\0pr\x001\0arg\xff\0OMVM_PWD=/\0\x005\0";
        let bytes = [header.as_slice(), b"a\0b\nc"].concat();
        let expected = parse(header).unwrap();
        for i in 0..header.len() {
            let mut decoder = Decoder::default();
            let (mut first, mut rest) = bytes.split_at(i);
            assert_eq!(decoder.decode(&mut first).unwrap(), None);
            assert!(first.is_empty());
            assert_eq!(decoder.decode(&mut rest).unwrap().unwrap(), expected);
            assert_eq!(rest, b"a\0b\nc");
        }
    }

    #[test]
    fn delimiters_and_body_share_the_limit() {
        let mut header = b"omvm-action/4\0t\0pr\x001\0".to_vec();
        header.resize(MAX_REQUEST - 4, b'a');
        header.extend_from_slice(b"\0\x000\0");
        let mut decoder = Decoder::default();
        for mut chunk in header[..MAX_REQUEST - 1].chunks(17) {
            assert_eq!(decoder.decode(&mut chunk).unwrap(), None);
        }
        assert!(decoder.decode(&mut &b"\0"[..]).unwrap().is_some());
        header[MAX_REQUEST - 2] = b'1';
        assert!(parse(&header).unwrap_err().to_string().contains("exceeds"));
        header[MAX_REQUEST - 1] = b'0';
        assert!(parse(&header).unwrap_err().to_string().contains("exceeds"));
    }
}
