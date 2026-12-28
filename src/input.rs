//! Keep indexing and candidate verification on the same decoded byte stream.
use std::io::{self, Read};

use encoding_rs_io::DecodeReaderBytesBuilder;
use memchr::{memchr, memrchr};

pub fn decode(reader: impl Read) -> impl Read {
    DecodeReaderBytesBuilder::new()
        .utf8_passthru(true)
        .strip_bom(true)
        .build(reader)
}

// Like rg's recursive reader, deliver complete lines from each fill. A fill
// containing a NUL is discarded, even if some of its lines precede the NUL.
// The decoder can return the initial BOM probe separately from the next read.
pub fn visit_lines(
    reader: impl Read,
    buffer: &mut Vec<u8>,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> io::Result<Option<usize>> {
    let mut reader = decode(reader);
    buffer.resize(64 * 1024, 0);
    let mut offset = 0;
    let mut used = 0;
    loop {
        if used == buffer.len() {
            // Match the growth of rg's line buffer for oversized lines.
            buffer.resize(used * 3, 0);
        }
        let count = match reader.read(&mut buffer[used..]) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            if used != 0 {
                visit(&buffer[..used]);
            }
            return Ok(None);
        }
        let new = &buffer[used..used + count];
        if let Some(pos) = memchr(0, new) {
            return Ok(Some(offset + used + pos));
        }
        let Some(last) = memrchr(b'\n', new) else {
            used += count;
            continue;
        };
        let end = used + last + 1;
        if !visit(&buffer[..end]) {
            return Ok(None);
        }
        offset += end;
        buffer.copy_within(end..used + count, 0);
        used = used + count - end;
    }
}
