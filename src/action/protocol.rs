use crate::Result;
use omvm_sansio_action::{Decoder, Header};
use std::io::{self, BufRead};

pub fn read_header(input: &mut impl BufRead) -> Result<Header> {
    let mut decoder = Decoder::default();
    loop {
        let mut bytes = match input.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if bytes.is_empty() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        let len = bytes.len();
        let header = decoder.decode(&mut bytes)?;
        let used = len - bytes.len();
        input.consume(used);
        if let Some(header) = header {
            return Ok(header);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Read};

    #[test]
    fn header_leaves_buffered_stdin_unread() {
        let bytes = b"omvm-action/4\0t\0pr\x001\0argument\0\x005\0a\0b\nc";
        for capacity in [3, 128] {
            let mut reader = BufReader::with_capacity(capacity, bytes.as_slice());
            let Header::Action(request) = read_header(&mut reader).unwrap() else {
                panic!()
            };
            assert_eq!(request.args, ["argument"]);
            let mut stdin = vec![0; request.input_len];
            reader.read_exact(&mut stdin).unwrap();
            assert_eq!(stdin, b"a\0b\nc");
        }
    }
}
