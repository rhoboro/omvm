//! Relays the guest's SSH agent requests to the host's agent. Only listing keys and
//! signing pass: the agent takes the relay for a local client, which may otherwise change
//! its keys or have it run a PKCS#11 helper on the host.
use crate::Result;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

const REQUEST_IDENTITIES: u8 = 11;
const SIGN_REQUEST: u8 = 13;
const EXTENSION: u8 = 27;
/// Tells the agent which server a signature is for, which keys with destination
/// constraints need.
const SESSION_BIND: &[u8] = b"session-bind@openssh.com";
/// `SSH_AGENT_FAILURE`, framed.
const FAILURE: [u8; 5] = [0, 0, 0, 1, 5];
/// OpenSSH's own limit.
const MAX_MESSAGE: usize = 256 * 1024;
/// So that the guest cannot exhaust the host's threads or the agent's connections.
const MAX_CONNECTIONS: usize = 64;

/// Serves the guest's connections on `socket` in the background.
pub fn serve(socket: &Path, agent: PathBuf) -> Result<()> {
    let listener = UnixListener::bind(socket)?;
    thread::Builder::new()
        .name("omvm-agent".into())
        .spawn(move || {
            // Each connection holds a clone until it ends.
            let agent = Arc::new(agent);
            for guest in crate::sys::incoming(&listener) {
                if Arc::strong_count(&agent) > MAX_CONNECTIONS {
                    continue;
                }
                let agent = agent.clone();
                if let Err(e) = thread::Builder::new()
                    .name("omvm-agent-client".into())
                    .spawn(move || {
                        let _ = UnixStream::connect(agent.as_path())
                            .and_then(|agent| relay(&guest, &agent));
                    })
                {
                    let _ = writeln!(io::stderr(), "SSH agent connection: {e}");
                }
            }
        })?;
    Ok(())
}

/// Answers one request after another until either side closes. Waits for the agent without
/// a limit: the user may have to confirm a signature.
fn relay(mut guest: &UnixStream, mut agent: &UnixStream) -> io::Result<()> {
    loop {
        let request = read_message(guest)?;
        if allowed(&request[4..]) {
            agent.write_all(&request)?;
            guest.write_all(&read_message(agent)?)?;
        } else {
            guest.write_all(&FAILURE)?;
        }
    }
}

fn allowed(request: &[u8]) -> bool {
    match request {
        [REQUEST_IDENTITIES | SIGN_REQUEST, ..] => true,
        [EXTENSION, body @ ..] => body
            .strip_prefix(&(SESSION_BIND.len() as u32).to_be_bytes())
            .is_some_and(|name| name.starts_with(SESSION_BIND)),
        _ => false,
    }
}

/// A message with its length prefix.
fn read_message(mut from: impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    from.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_MESSAGE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut message = vec![0; 4 + len];
    message[..4].copy_from_slice(&header);
    from.read_exact(&mut message[4..])?;
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut message = (body.len() as u32 + 1).to_be_bytes().to_vec();
        message.push(kind);
        message.extend(body);
        message
    }

    fn extension(name: &[u8]) -> Vec<u8> {
        let mut body = (name.len() as u32).to_be_bytes().to_vec();
        body.extend(name);
        body.extend(b"data");
        message(EXTENSION, &body)
    }

    #[test]
    fn only_listing_and_signing_reach_the_agent() {
        let (mut guest, relay_guest) = UnixStream::pair().unwrap();
        let (relay_agent, agent) = UnixStream::pair().unwrap();
        thread::spawn(move || relay(&relay_guest, &relay_agent));
        // Answers each request with itself.
        thread::spawn(move || {
            while let Ok(request) = read_message(&agent) {
                (&agent).write_all(&request).unwrap();
            }
        });
        let mut exchange = |request: &[u8]| {
            guest.write_all(request).unwrap();
            read_message(&guest).unwrap()
        };
        for request in [
            message(REQUEST_IDENTITIES, b""),
            message(SIGN_REQUEST, b"key and data"),
            extension(SESSION_BIND),
        ] {
            assert_eq!(exchange(&request), request);
        }
        // Add, remove, remove all, add PKCS#11, lock, add constrained, add PKCS#11 constrained.
        for kind in [17, 18, 19, 20, 22, 25, 26] {
            assert_eq!(exchange(&message(kind, b"body")), FAILURE);
        }
        assert_eq!(exchange(&extension(b"other@example.com")), FAILURE);
        assert_eq!(
            exchange(&extension(b"session-bind@openssh.com.extra")),
            FAILURE
        );
        assert_eq!(exchange(&[0; 4]), FAILURE);
        guest.write_all(&u32::MAX.to_be_bytes()).unwrap();
        assert_eq!(guest.read(&mut [0]).unwrap(), 0);
    }
}
