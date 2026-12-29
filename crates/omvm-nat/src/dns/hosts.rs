//! Local A and AAAA answers for the host's name and from the host's /etc/hosts.

use super::wire::{self, Record};
use super::{A, AAAA, IN};
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;

/// A version of /etc/hosts: its device, inode, size and modification time.
type Version = (u64, u64, u64, i64, i64);

/// The response to an A or AAAA query for the host's name or a name in /etc/hosts. A name
/// without an address of the asked family gets an empty answer, as from the host's resolver.
pub(super) fn answer(question: &[u8], gateway: Ipv4Addr) -> Option<Vec<u8>> {
    answer_from(question, |name| {
        if name.eq_ignore_ascii_case("host.omvm.internal.") {
            Some(vec![gateway.into()])
        } else {
            lookup(name)
        }
    })
}

fn lookup(name: &str) -> Option<Vec<IpAddr>> {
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
    addresses(&hosts.as_ref()?.1, name)
}

fn answer_from(
    question: &[u8],
    lookup: impl FnOnce(&str) -> Option<Vec<IpAddr>>,
) -> Option<Vec<u8>> {
    let (name, kind, class) = wire::query_name(question);
    if class != IN || !matches!(kind, A | AAAA) {
        return None;
    }
    let answers = lookup(&wire::presentation(name))?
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
        let resolve = |q: &[u8]| answer_from(q, |name| addresses(HOSTS, name));
        let question = query(b"\x05build\x07example\x00", A);
        let response = resolve(&question).unwrap();
        assert!(wire::response_matches(&question, &response));
        assert_eq!(&response[2..8], &[0x81, 0x80, 0, 1, 0, 1]);
        assert_eq!(&response[response.len() - 4..], &[192, 0, 2, 7]);

        let response = resolve(&query(b"\x09localhost\x00", AAAA)).unwrap();
        assert_eq!(
            response[response.len() - 16..],
            std::net::Ipv6Addr::LOCALHOST.octets()
        );

        let empty = resolve(&query(b"\x05build\x00", AAAA)).unwrap();
        assert_eq!(&empty[6..8], &[0, 0]);

        assert!(resolve(&query(b"\x09commented\x00", A)).is_none());
        assert!(resolve(&query(b"\x05build\x00", 15)).is_none());
    }

    #[test]
    fn the_host_name_is_the_gateway() {
        let gateway = Ipv4Addr::new(10, 0, 2, 2);
        let name = b"\x04Host\x04omvm\x08internal\x00";
        let response = answer(&query(name, A), gateway).unwrap();
        assert_eq!(&response[6..8], &[0, 1]);
        assert_eq!(&response[response.len() - 4..], &gateway.octets());
        let empty = answer(&query(name, AAAA), gateway).unwrap();
        assert_eq!(&empty[6..8], &[0, 0]);
        assert!(answer(&query(name, 15), gateway).is_none_or(|r| r[6..8] == [0, 0]));
    }
}
