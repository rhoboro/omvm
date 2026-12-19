//! Local A and AAAA answers from the host's /etc/hosts.

use super::wire::{self, Record};
use super::{A, AAAA, IN};
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;

/// A version of /etc/hosts: its device, inode, size and modification time.
type Version = (u64, u64, u64, i64, i64);

/// The response to an A or AAAA query for a name in /etc/hosts. A name without an address
/// of the asked family gets an empty answer, as from the host's resolver.
pub(super) fn answer(question: &[u8]) -> Option<Vec<u8>> {
    // The file is read again only when it changes, as seen in its identity, size and
    // modification time.
    static HOSTS: Mutex<Option<(Version, String)>> = Mutex::new(None);
    let meta = fs::metadata("/etc/hosts").ok()?;
    let version = (
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
    );
    let mut hosts = HOSTS.lock().ok()?;
    if hosts.as_ref().is_none_or(|(read, _)| *read != version) {
        *hosts = Some((version, fs::read_to_string("/etc/hosts").ok()?));
    }
    answer_from(&hosts.as_ref()?.1, question)
}

fn answer_from(hosts: &str, question: &[u8]) -> Option<Vec<u8>> {
    let (name, kind, class) = wire::query_name(question);
    if class != IN || !matches!(kind, A | AAAA) {
        return None;
    }
    let answers = addresses(hosts, &wire::presentation(name))?
        .into_iter()
        .filter_map(|address| match (address, kind) {
            (IpAddr::V4(v4), A) => Some(v4.octets().to_vec()),
            (IpAddr::V6(v6), AAAA) => Some(v6.octets().to_vec()),
            _ => None,
        })
        .map(|data| Record {
            name: name.to_vec(),
            kind,
            class,
            ttl: 0,
            data,
        })
        .collect::<Vec<_>>();
    Some(wire::response(question, 0, &answers))
}

/// The addresses of `name` in `hosts`, or None if it is not there.
fn addresses(hosts: &str, name: &str) -> Option<Vec<IpAddr>> {
    let name = name.strip_suffix('.').unwrap_or(name);
    let mut found = None;
    for line in hosts.lines() {
        let mut fields = line
            .split('#')
            .next()
            .unwrap_or_default()
            .split_whitespace();
        let Some(Ok(address)) = fields.next().map(str::parse::<IpAddr>) else {
            continue;
        };
        if fields.any(|alias| {
            alias
                .strip_suffix('.')
                .unwrap_or(alias)
                .eq_ignore_ascii_case(name)
        }) {
            found.get_or_insert_with(Vec::new).push(address);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTS: &str = "127.0.0.1 localhost\n\
        ::1 localhost # loopback\n\
        192.0.2.7 Build.Example build\n\
        # 192.0.2.8 commented\n";

    fn query(name: &[u8], kind: u16) -> Vec<u8> {
        let mut query = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        query.extend_from_slice(name);
        query.extend_from_slice(&kind.to_be_bytes());
        query.extend_from_slice(&IN.to_be_bytes());
        query
    }

    #[test]
    fn answers_a_and_aaaa_for_listed_names_and_nothing_else() {
        let response = answer_from(HOSTS, &query(b"\x05build\x07example\x00", A)).unwrap();
        assert!(wire::response_matches(
            &query(b"\x05build\x07example\x00", A),
            &response
        ));
        assert_eq!(&response[2..8], &[0x81, 0x80, 0, 1, 0, 1]);
        assert_eq!(&response[response.len() - 4..], &[192, 0, 2, 7]);

        let response = answer_from(HOSTS, &query(b"\x09localhost\x00", AAAA)).unwrap();
        assert_eq!(
            response[response.len() - 16..],
            std::net::Ipv6Addr::LOCALHOST.octets()
        );

        let empty = answer_from(HOSTS, &query(b"\x05build\x00", AAAA)).unwrap();
        assert_eq!(&empty[6..8], &[0, 0]);

        assert!(answer_from(HOSTS, &query(b"\x09commented\x00", A)).is_none());
        assert!(answer_from(HOSTS, &query(b"\x05build\x00", 15)).is_none());
    }
}
