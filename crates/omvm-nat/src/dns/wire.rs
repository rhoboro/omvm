//! DNS wire format shared by the UDP and TCP transports.

use crate::wire::{be16, be32};

const DNS_HEADER_LEN: usize = 12;

/// Validate one standard wire query and return the ID and question for reply matching.
pub(super) fn question(msg: &[u8]) -> Option<&[u8]> {
    if msg.len() < DNS_HEADER_LEN
        || u16_at(msg, 2) & 0xf800 != 0
        || u16_at(msg, 4) != 1
        || u16_at(msg, 6) != 0
        || u16_at(msg, 8) != 0
    {
        return None;
    }
    let end = qname_end(msg, DNS_HEADER_LEN)? + 4;
    let question = msg.get(..end)?;
    match u16_at(msg, 10) {
        0 if end == msg.len() => Some(question),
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
            (option == msg.len()).then_some(question)
        }
        _ => None,
    }
}

/// Checks that a structurally bounded response echoes one query's ID and question.
pub(super) fn response_matches(question: &[u8], response: &[u8]) -> bool {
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
        let Some(name_end) = compressed_name_end(response, pos) else {
            return false;
        };
        let Some(fixed_end) = name_end.checked_add(10) else {
            return false;
        };
        let Some(rdlength) = be16(response, name_end + 8).map(usize::from) else {
            return false;
        };
        let Some(record_end) = fixed_end.checked_add(rdlength) else {
            return false;
        };
        if record_end > response.len() {
            return false;
        }
        pos = record_end;
    }
    pos == response.len()
}

/// Returns the offsets of the TTL fields of a response that `response_matches` accepted, and
/// their minimum. The OPT pseudo-record has no TTL. In a negative response, the SOA record's
/// TTL is lowered to its MINIMUM field (RFC 2308 section 5); without an SOA record, the
/// response must not be cached.
pub(super) fn record_ttls(question_len: usize, response: &mut [u8]) -> Option<(Vec<usize>, u32)> {
    let answers = usize::from(u16_at(response, 6));
    let authority = answers + usize::from(u16_at(response, 8));
    let records = authority + usize::from(u16_at(response, 10));
    let (name, qtype, qclass) = query_name(&response[..question_len]);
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
        let data_end = name_end + 10 + usize::from(be16(response, name_end + 8)?);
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

/// The name, type and class of a question that `question` returned.
pub(super) fn query_name(question: &[u8]) -> (&[u8], u16, u16) {
    let end = question.len() - 4;
    (
        &question[DNS_HEADER_LEN..end],
        u16_at(question, end),
        u16_at(question, end + 2),
    )
}

/// The largest UDP response that the sender of `query` accepts (RFC 6891 section 6.2.5).
#[cfg(any(target_os = "macos", test))]
pub(super) fn udp_limit(query: &[u8], question_len: usize) -> usize {
    be16(query, question_len + 3).map_or(512, |size| usize::from(size).max(512))
}

pub(super) struct Record {
    /// In wire form.
    pub(super) name: Vec<u8>,
    pub(super) kind: u16,
    pub(super) class: u16,
    pub(super) ttl: u32,
    pub(super) data: Vec<u8>,
}

/// A response to the query whose question is `question`, copying RD and setting RA.
pub(super) fn response(question: &[u8], rcode: u8, answers: &[Record]) -> Vec<u8> {
    let name = &question[DNS_HEADER_LEN..question.len() - 4];
    let mut out = question.to_vec();
    out[2] = 0x80 | (question[2] & 0x01);
    out[3] = 0x80 | rcode;
    out[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
    out[8..12].fill(0);
    for record in answers {
        if record.name.eq_ignore_ascii_case(name) {
            out.extend_from_slice(&[0xc0, DNS_HEADER_LEN as u8]);
        } else {
            out.extend_from_slice(&record.name);
        }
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
pub(super) fn presentation(mut name: &[u8]) -> String {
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
                _ => out.push_str(&format!("\\{byte:03}")),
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
#[cfg(any(target_os = "macos", test))]
pub(super) fn wire_name(name: &str) -> Option<Vec<u8>> {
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

#[cfg(any(target_os = "macos", test))]
fn end_label(label: &mut Vec<u8>, out: &mut Vec<u8>) -> Option<()> {
    let len = u8::try_from(label.len())
        .ok()
        .filter(|len| (1..=63).contains(len))?;
    out.push(len);
    out.append(label);
    Some(())
}

fn qname_end(msg: &[u8], mut pos: usize) -> Option<usize> {
    let mut wire_len = 1usize; // Include the terminating root label.
    loop {
        let length = usize::from(*msg.get(pos)?);
        pos = pos.checked_add(1)?;
        if length == 0 {
            return Some(pos);
        }
        // Compression and reserved label encodings are not valid in a query QNAME.
        if length > 63 {
            return None;
        }
        wire_len = wire_len.checked_add(length + 1)?;
        if wire_len > 255 {
            return None;
        }
        pos = pos.checked_add(length)?;
        msg.get(pos - length..pos)?;
    }
}

/// Returns the end of an encoded name, accepting bounded backward DNS compression pointers.
fn compressed_name_end(msg: &[u8], pos: usize) -> Option<usize> {
    read_name(msg, pos, |_| {})
}

fn expanded_name(msg: &[u8], pos: usize, name: &mut Vec<u8>) -> Option<usize> {
    name.clear();
    read_name(msg, pos, |label| name.extend_from_slice(label))
}

fn read_name(msg: &[u8], mut pos: usize, mut label: impl FnMut(&[u8])) -> Option<usize> {
    let mut expanded_len = 1usize;
    let mut encoded_end = None;
    loop {
        let length = usize::from(*msg.get(pos)?);
        if length & 0xc0 == 0xc0 {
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
    use super::question;

    fn query(msg: &[u8]) -> bool {
        question(msg).is_some()
    }

    fn response_matches(query: &[u8], response: &[u8]) -> bool {
        super::response_matches(question(query).unwrap(), response)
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
    fn local_responses_compress_the_question_name_and_honor_edns_size() {
        let query = basic_query();
        let question = super::question(&query).unwrap();
        let (name, kind, class) = super::query_name(question);
        let record = super::Record {
            name: name.to_vec(),
            kind,
            class,
            ttl: 7,
            data: vec![192, 0, 2, 1],
        };
        let response = super::response(question, 0, &[record]);
        assert!(response_matches(&query, &response));
        assert_eq!(response[question.len()..question.len() + 2], [0xc0, 12]);
        assert_eq!(super::udp_limit(&query, question.len()), 512);
    }
}
