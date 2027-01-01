//! DNS wire format shared by the UDP and TCP transports.

use crate::wire::{be16, be32};
use std::fmt::Write;

pub(super) const DNS_HEADER_LEN: usize = 12;
/// A structurally valid standard DNS query and its question.
#[derive(Clone, Copy)]
pub struct Query<'a> {
    bytes: &'a [u8],
    question: &'a [u8],
}

/// An owned query for storage across I/O operations.
pub struct OwnedQuery {
    bytes: Vec<u8>,
    question_len: usize,
}

/// A validated DNS header and question, without the query's EDNS options.
pub struct OwnedQuestion(Box<[u8]>);

impl OwnedQuestion {
    pub fn matches_response(&self, response: &[u8]) -> bool {
        response_matches(&self.0, response)
    }
}

impl<'a> Query<'a> {
    /// Validates one standard wire query.
    pub fn parse(msg: &'a [u8]) -> Option<Self> {
        if msg.len() < DNS_HEADER_LEN
            || u16_at(msg, 2) & 0xf800 != 0
            || u16_at(msg, 4) != 1
            || u16_at(msg, 6) != 0
            || u16_at(msg, 8) != 0
        {
            return None;
        }
        // Compression is not valid in a query QNAME.
        let end = read_name(msg, DNS_HEADER_LEN, false, |_| {})? + 4;
        let question = msg.get(..end)?;
        match u16_at(msg, 10) {
            0 if end == msg.len() => Some(Self {
                bytes: msg,
                question,
            }),
            1 if msg.get(end) == Some(&0) && be16(msg, end + 1) == Some(41) => {
                let length = usize::from(be16(msg, end + 9)?);
                let mut option = end + 11;
                if option + length != msg.len() {
                    return None;
                }
                // An OPT pseudo-record carries code/length/value tuples.
                while option < msg.len() {
                    option += 4 + usize::from(be16(msg, option + 2)?);
                }
                (option == msg.len()).then_some(Self {
                    bytes: msg,
                    question,
                })
            }
            _ => None,
        }
    }

    pub fn bytes(self) -> &'a [u8] {
        self.bytes
    }

    pub fn to_owned_question(self) -> OwnedQuestion {
        OwnedQuestion(self.question.into())
    }

    pub fn matches_response(self, response: &[u8]) -> bool {
        response_matches(self.question, response)
    }

    pub(super) fn question_len(self) -> usize {
        self.question.len()
    }

    pub fn id(self) -> u16 {
        u16_at(self.bytes, 0)
    }

    pub fn name(self) -> (&'a [u8], u16, u16) {
        let end = self.question.len() - 4;
        (
            &self.question[DNS_HEADER_LEN..end],
            u16_at(self.question, end),
            u16_at(self.question, end + 2),
        )
    }

    pub fn udp_limit(self) -> usize {
        let size = be16(self.bytes, self.question.len() + 3).unwrap_or(512);
        usize::from(size).clamp(512, crate::wire::MAX_UDP_PAYLOAD)
    }

    pub fn to_owned(self) -> OwnedQuery {
        OwnedQuery {
            bytes: self.bytes.to_vec(),
            question_len: self.question.len(),
        }
    }
}

impl OwnedQuery {
    pub fn as_query(&self) -> Query<'_> {
        Query {
            bytes: &self.bytes,
            question: &self.bytes[..self.question_len],
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Checks that a structurally bounded response echoes one query's ID and question.
fn response_matches(question: &[u8], response: &[u8]) -> bool {
    if response.len() < question.len()
        || u16_at(response, 2) & 0xf800 != 0x8000
        || question[..2] != response[..2]
        || u16_at(response, 4) != 1
    {
        return false;
    }
    // The question is uncompressed and lengths are unchanged by DNS case folding.
    let name_end = question.len() - 4;
    if !question[DNS_HEADER_LEN..name_end].eq_ignore_ascii_case(&response[DNS_HEADER_LEN..name_end])
        || question[name_end..] != response[name_end..question.len()]
    {
        return false;
    }

    let mut pos = question.len();
    let record_count = usize::from(u16_at(response, 6))
        + usize::from(u16_at(response, 8))
        + usize::from(u16_at(response, 10));
    for _ in 0..record_count {
        let Some(end) = read_name(response, pos, true, |_| {})
            .and_then(|name_end| record_end(response, name_end))
        else {
            return false;
        };
        pos = end;
    }
    pos == response.len()
}

fn record_end(msg: &[u8], name_end: usize) -> Option<usize> {
    let length = usize::from(be16(msg, name_end + 8)?);
    let end = name_end.checked_add(10 + length)?;
    (end <= msg.len()).then_some(end)
}

/// Returns the offsets of the TTL fields of a response that `response_matches` accepted, and
/// their minimum. The OPT pseudo-record has no TTL. In a negative response, the SOA record's
/// TTL is lowered to its MINIMUM field (RFC 2308 section 5); without an SOA record, the
/// response must not be cached.
pub(super) fn record_ttls(query: Query<'_>, response: &mut [u8]) -> Option<(Vec<usize>, u32)> {
    let question_len = query.question.len();
    let answers = usize::from(u16_at(response, 6));
    let authority = answers + usize::from(u16_at(response, 8));
    let records = authority + usize::from(u16_at(response, 10));
    let (name, qtype, qclass) = query.name();
    let mut target = name.to_vec();
    let mut owner = Vec::new();
    let mut answered = false;
    let nxdomain = response[3] & 0x0f == 3;
    let mut has_soa = false;
    let mut pos = question_len;
    let mut offsets = Vec::new();
    let mut min = u32::MAX;
    for index in 0..records {
        let name_end = expanded_name(response, pos, &mut owner)?;
        let kind = be16(response, name_end)?;
        let data_end = record_end(response, name_end)?;
        // Follow the answer chain in wire order. A CNAME alone answers a
        // CNAME query, but not an address query (RFC 2308 section 2.2).
        if index < answers
            && !answered
            && !nxdomain
            && owner.eq_ignore_ascii_case(&target)
            && (qclass == 255 || be16(response, name_end + 2)? == qclass)
        {
            if kind == qtype || qtype == 255 {
                answered = true;
            } else if kind == 5 && expanded_name(response, name_end + 10, &mut target)? != data_end
            {
                return None;
            }
        }
        if kind != 41 {
            let ttl_at = name_end + 4;
            let mut ttl = be32(response, ttl_at)?;
            if !answered && kind == 6 && (answers..authority).contains(&index) {
                if data_end - name_end < 10 + 22 {
                    return None;
                }
                ttl = ttl.min(be32(response, data_end - 4)?);
                response[ttl_at..ttl_at + 4].copy_from_slice(&ttl.to_be_bytes());
                has_soa = true;
            }
            offsets.push(ttl_at);
            min = min.min(ttl);
        }
        pos = data_end;
    }
    (!offsets.is_empty() && (has_soa || answered)).then_some((offsets, min))
}

pub struct Record {
    /// In wire form.
    pub name: Vec<u8>,
    pub kind: u16,
    pub class: u16,
    pub ttl: u32,
    pub data: Vec<u8>,
}

/// Copy RD, set RA, and return only the question with TC if the answers do not fit.
pub fn response(query: Query<'_>, rcode: u8, answers: &[Record], limit: usize) -> Vec<u8> {
    let question = query.question;
    let (name, _, _) = query.name();
    let mut out = question.to_vec();
    out[2] = 0x80 | (question[2] & 0x01);
    out[3] = 0x80 | rcode;
    out[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
    out[8..12].fill(0);
    for record in answers {
        let owner = if record.name.eq_ignore_ascii_case(name) {
            &[0xc0, DNS_HEADER_LEN as u8][..]
        } else {
            &record.name
        };
        if out.len() + owner.len() + 10 + record.data.len() > limit.min(u16::MAX as usize) {
            out.truncate(question.len());
            out[2] |= 0x02;
            out[6..8].fill(0);
            break;
        }
        out.extend_from_slice(owner);
        out.extend_from_slice(&record.kind.to_be_bytes());
        out.extend_from_slice(&record.class.to_be_bytes());
        out.extend_from_slice(&record.ttl.to_be_bytes());
        out.extend_from_slice(&(record.data.len() as u16).to_be_bytes());
        out.extend_from_slice(&record.data);
    }
    out
}

/// The presentation form of an uncompressed wire name, such as "example.com.", with `\.`,
/// `\\` and `\DDD` escapes.
pub fn presentation(mut name: &[u8]) -> String {
    let mut out = String::new();
    while let Some((&len, rest)) = name.split_first()
        && len != 0
    {
        let Some((label, next)) = rest.split_at_checked(usize::from(len)) else {
            break;
        };
        for &byte in label {
            match byte {
                b'.' | b'\\' => {
                    out.push('\\');
                    out.push(char::from(byte));
                }
                0x21..=0x7e => out.push(char::from(byte)),
                _ => write!(out, "\\{byte:03}").unwrap(),
            }
        }
        out.push('.');
        name = next;
    }
    if out.is_empty() {
        out.push('.');
    }
    out
}

/// The wire form of a presentation name.
pub fn wire_name(name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if name == "." {
        out.push(0);
        return Some(out);
    }
    let mut label = Vec::new();
    let mut bytes = name.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'.' => end_label(&mut label, &mut out)?,
            b'\\' => {
                let next = bytes.next()?;
                if next.is_ascii_digit() {
                    let digits = [next, bytes.next()?, bytes.next()?];
                    label.push(std::str::from_utf8(&digits).ok()?.parse().ok()?);
                } else {
                    label.push(next);
                }
            }
            _ => label.push(byte),
        }
    }
    if !label.is_empty() {
        end_label(&mut label, &mut out)?;
    }
    out.push(0);
    (out.len() <= 255).then_some(out)
}

fn end_label(label: &mut Vec<u8>, out: &mut Vec<u8>) -> Option<()> {
    let len = u8::try_from(label.len())
        .ok()
        .filter(|len| (1..=63).contains(len))?;
    out.push(len);
    out.append(label);
    Some(())
}

fn expanded_name(msg: &[u8], pos: usize, name: &mut Vec<u8>) -> Option<usize> {
    name.clear();
    read_name(msg, pos, true, |label| name.extend_from_slice(label))
}

/// Returns the encoded end while visiting each label of the expanded name.
fn read_name(
    msg: &[u8],
    mut pos: usize,
    allow_compression: bool,
    mut label: impl FnMut(&[u8]),
) -> Option<usize> {
    let mut expanded_len = 1usize;
    let mut encoded_end = None;
    loop {
        let length = usize::from(*msg.get(pos)?);
        if allow_compression && length & 0xc0 == 0xc0 {
            let pointer_end = pos.checked_add(2)?;
            let target = (length & 0x3f) * 256 + usize::from(*msg.get(pos + 1)?);
            if target >= pos || pointer_end > msg.len() {
                return None;
            }
            encoded_end.get_or_insert(pointer_end);
            pos = target;
            continue;
        }
        if length & 0xc0 != 0 {
            return None;
        }
        pos = pos.checked_add(1)?;
        if length == 0 {
            label(&[0]);
            return Some(encoded_end.unwrap_or(pos));
        }
        expanded_len = expanded_len.checked_add(length + 1)?;
        if expanded_len > 255 {
            return None;
        }
        pos = pos.checked_add(length)?;
        label(msg.get(pos - length - 1..pos)?);
    }
}

fn u16_at(msg: &[u8], pos: usize) -> u16 {
    u16::from_be_bytes([msg[pos], msg[pos + 1]])
}

#[cfg(test)]
mod tests {
    use super::Query;

    fn query(msg: &[u8]) -> bool {
        Query::parse(msg).is_some()
    }

    fn response_matches(query: &[u8], response: &[u8]) -> bool {
        Query::parse(query).unwrap().matches_response(response)
    }

    fn basic_query() -> Vec<u8> {
        let mut msg = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        msg.extend_from_slice(&[
            3, b'w', b'w', b'w', 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e',
        ]);
        msg.extend_from_slice(&[0, 0, 1, 0, 1]);
        msg
    }

    fn answer(query: &[u8]) -> Vec<u8> {
        let mut msg = query.to_vec();
        msg[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        msg[6..8].copy_from_slice(&1u16.to_be_bytes());
        // Owner name points to the uncompressed question name at offset 12.
        msg.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 1]);
        msg
    }

    #[test]
    fn response_matching_keeps_only_the_validated_question() {
        let mut bytes = basic_query();
        let reply = answer(&bytes);
        let len = bytes.len();
        bytes[11] = 1;
        bytes.extend_from_slice(&[0, 0, 41, 4, 0, 0, 0, 0, 0, 0, 0]);
        let query = Query::parse(&bytes).unwrap();
        let question = query.to_owned_question();
        assert_eq!(question.0.len(), len);
        for end in 0..len {
            assert!(Query::parse(&bytes[..end]).is_none());
            assert!(!query.matches_response(&reply[..end]));
            assert!(!question.matches_response(&reply[..end]));
        }
        assert!(query.matches_response(&reply));
        assert!(question.matches_response(&reply));
    }

    #[test]
    fn accepts_standard_query() {
        assert!(query(&basic_query()));
    }

    #[test]
    fn matches_response_with_case_insensitive_question_and_compressed_answer() {
        let query = basic_query();
        let mut response = answer(&query);
        response[13] = b'W';
        response[17] = b'E';
        assert!(response_matches(&query, &response));
    }

    #[test]
    fn rejects_mismatched_response_identity_or_question() {
        let query = basic_query();
        let response = answer(&query);
        let mut wrong_id = response.clone();
        wrong_id[0] ^= 1;
        assert!(!response_matches(&query, &wrong_id));

        let mut wrong_type = response.clone();
        wrong_type[query.len() - 4] = 28;
        assert!(!response_matches(&query, &wrong_type));

        let mut wrong_opcode = response;
        wrong_opcode[2] |= 0x08;
        assert!(!response_matches(&query, &wrong_opcode));
    }

    #[test]
    fn rejects_malformed_response_sections_and_compression() {
        let query = basic_query();
        let mut truncated = answer(&query);
        truncated.truncate(truncated.len() - 1);
        assert!(!response_matches(&query, &truncated));

        let mut forward_pointer = answer(&query);
        forward_pointer[query.len()] = 0xc0;
        forward_pointer[query.len() + 1] = 0xff;
        assert!(!response_matches(&query, &forward_pointer));

        let mut trailing = answer(&query);
        trailing.push(0);
        assert!(!response_matches(&query, &trailing));
    }

    #[test]
    fn accepts_edns_dnssec_flags_and_well_formed_options() {
        let mut msg = basic_query();
        msg[10..12].copy_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&[0, 0, 41, 0x04, 0xd0, 0, 0x80, 0, 0, 0, 8]);
        // An opaque EDNS option payload (including bytes usable by DNSSEC options).
        msg.extend_from_slice(&[0, 12, 0, 4, 1, 2, 3, 4]);
        assert!(query(&msg));
    }

    #[test]
    fn rejects_non_queries_and_unexpected_sections() {
        let mut msg = basic_query();
        msg[2] |= 0x80; // QR
        assert!(!query(&msg));

        let mut msg = basic_query();
        msg[6] = 1; // Answer section
        assert!(!query(&msg));

        let mut msg = basic_query();
        msg[11] = 1; // Additional section without a record
        assert!(!query(&msg));
    }

    #[test]
    fn rejects_compression_reserved_labels_and_bad_lengths() {
        let mut msg = basic_query();
        msg[12] = 0xc0;
        assert!(!query(&msg));

        // Even a backward pointer to a zero byte must not stand in for the root.
        msg.truncate(12);
        msg.extend_from_slice(&[0xc0, 3, 0, 1, 0, 1]);
        assert!(!query(&msg));

        let mut msg = basic_query();
        msg[12] = 0x40;
        assert!(!query(&msg));

        let mut msg = basic_query();
        msg[12] = 63;
        msg.truncate(20);
        assert!(!query(&msg));
    }

    #[test]
    fn rejects_trailing_bytes_and_malformed_edns_options() {
        let mut msg = basic_query();
        msg.push(0);
        assert!(!query(&msg));

        let mut msg = basic_query();
        msg[11] = 1;
        msg.extend_from_slice(&[0, 0, 41, 0x04, 0xd0, 0, 0x80, 0, 0, 0, 3, 0, 12, 0]);
        assert!(!query(&msg));
    }

    #[test]
    fn names_convert_between_wire_and_presentation_forms() {
        for (wire, text) in [
            (&b"\x07example\x03com\x00"[..], "example.com."),
            (b"\x03a.b\x02\\\x01\x00", "a\\.b.\\\\\\001."),
            (b"\x00", "."),
        ] {
            assert_eq!(super::presentation(wire), text);
            assert_eq!(super::wire_name(text).unwrap(), wire);
        }
        assert_eq!(
            super::wire_name("example.com").unwrap(),
            b"\x07example\x03com\x00"
        );
        assert!(super::wire_name("a..b").is_none());
        assert!(super::wire_name(&"a".repeat(64)).is_none());
    }

    #[test]
    fn edns_size_fits_in_a_udp_datagram() {
        for (size, limit) in [
            (0u16, 512),
            (1232, 1232),
            (u16::MAX, crate::wire::MAX_UDP_PAYLOAD),
        ] {
            let mut bytes = basic_query();
            bytes[11] = 1;
            bytes.extend_from_slice(&[0, 0, 41]);
            bytes.extend_from_slice(&size.to_be_bytes());
            bytes.extend_from_slice(&[0; 6]);
            assert_eq!(Query::parse(&bytes).unwrap().udp_limit(), limit);
        }
    }

    #[test]
    fn local_responses_compress_the_question_name_and_honor_edns_size() {
        let bytes = basic_query();
        let query = Query::parse(&bytes).unwrap();
        let (name, kind, class) = query.name();
        let record = super::Record {
            name: name.to_vec(),
            kind,
            class,
            ttl: 7,
            data: vec![192, 0, 2, 1],
        };
        let answers = [record];
        let limit = query.question_len() + 16;
        let truncated = super::response(query, 0, &answers, limit - 1);
        assert!(query.matches_response(&truncated));
        assert_eq!(truncated[2] & 2, 2);
        assert_eq!(&truncated[6..8], &[0, 0]);
        let response = super::response(query, 0, &answers, limit);
        assert_eq!(response.len(), limit);
        assert!(query.matches_response(&response));
        assert_eq!(
            response[query.question_len()..query.question_len() + 2],
            [0xc0, 12]
        );
        assert_eq!(query.udp_limit(), 512);
    }
}
