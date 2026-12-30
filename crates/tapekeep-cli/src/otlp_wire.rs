use serde_json::{Map, Value, json};

const MAX_DEPTH: usize = 40;
// why: an empty record is 2 bytes here and about 1 KB once decoded, so 16 MiB of them would take 9 GB
const MAX_ITEMS: usize = 100_000;
const LONGEST_CHUNK_LINE: usize = 16 * 1024;

type Fields = [(u64, &'static str, Shape)];

#[derive(Clone, Copy)]
enum Shape {
    Message(&'static &'static Fields),
    Each(&'static &'static Fields),
    Text,
    Id,
    Bytes,
    Flag,
    Whole,
    Nanos,
    Decimal,
}

static LOGS: &Fields = &[(1, "resourceLogs", Shape::Each(&RESOURCE_LOGS))];
static RESOURCE_LOGS: &Fields = &[
    (1, "resource", Shape::Message(&RESOURCE)),
    (2, "scopeLogs", Shape::Each(&SCOPE_LOGS)),
];
static SCOPE_LOGS: &Fields = &[
    (1, "scope", Shape::Message(&SCOPE)),
    (2, "logRecords", Shape::Each(&LOG_RECORD)),
];
static LOG_RECORD: &Fields = &[
    (1, "timeUnixNano", Shape::Nanos),
    (5, "body", Shape::Message(&ANY_VALUE)),
    (6, "attributes", Shape::Each(&KEY_VALUE)),
    (9, "traceId", Shape::Id),
    (10, "spanId", Shape::Id),
    (11, "observedTimeUnixNano", Shape::Nanos),
    (12, "eventName", Shape::Text),
];
static SPANS: &Fields = &[(1, "resourceSpans", Shape::Each(&RESOURCE_SPANS))];
static RESOURCE_SPANS: &Fields = &[
    (1, "resource", Shape::Message(&RESOURCE)),
    (2, "scopeSpans", Shape::Each(&SCOPE_SPANS)),
];
static SCOPE_SPANS: &Fields = &[
    (1, "scope", Shape::Message(&SCOPE)),
    (2, "spans", Shape::Each(&SPAN)),
];
static SPAN: &Fields = &[
    (1, "traceId", Shape::Id),
    (2, "spanId", Shape::Id),
    (4, "parentSpanId", Shape::Id),
    (5, "name", Shape::Text),
    (6, "kind", Shape::Whole),
    (7, "startTimeUnixNano", Shape::Nanos),
    (8, "endTimeUnixNano", Shape::Nanos),
    (9, "attributes", Shape::Each(&KEY_VALUE)),
    (11, "events", Shape::Each(&SPAN_EVENT)),
    (15, "status", Shape::Message(&STATUS)),
];
static SPAN_EVENT: &Fields = &[
    (1, "timeUnixNano", Shape::Nanos),
    (2, "name", Shape::Text),
    (3, "attributes", Shape::Each(&KEY_VALUE)),
];
static STATUS: &Fields = &[(2, "message", Shape::Text), (3, "code", Shape::Whole)];
static RESOURCE: &Fields = &[(1, "attributes", Shape::Each(&KEY_VALUE))];
static SCOPE: &Fields = &[(1, "name", Shape::Text), (2, "version", Shape::Text)];
static KEY_VALUE: &Fields = &[
    (1, "key", Shape::Text),
    (2, "value", Shape::Message(&ANY_VALUE)),
];
static VALUES: &Fields = &[(1, "values", Shape::Each(&ANY_VALUE))];
static KEY_VALUES: &Fields = &[(1, "values", Shape::Each(&KEY_VALUE))];
static ANY_VALUE: &Fields = &[
    (1, "stringValue", Shape::Text),
    (2, "boolValue", Shape::Flag),
    (3, "intValue", Shape::Whole),
    (4, "doubleValue", Shape::Decimal),
    (5, "arrayValue", Shape::Message(&VALUES)),
    (6, "kvlistValue", Shape::Message(&KEY_VALUES)),
    (7, "bytesValue", Shape::Bytes),
];

#[derive(Debug, PartialEq)]
pub enum Unreadable {
    Damaged,
    TooManyItems,
}

pub fn decode_logs(body: &[u8]) -> Result<Value, Unreadable> {
    decode(body, LOGS)
}

pub fn decode_traces(body: &[u8]) -> Result<Value, Unreadable> {
    decode(body, SPANS)
}

fn decode(body: &[u8], fields: &Fields) -> Result<Value, Unreadable> {
    let mut items_left = MAX_ITEMS + 1;
    message(body, fields, 0, &mut items_left).ok_or(match items_left {
        0 => Unreadable::TooManyItems,
        _ => Unreadable::Damaged,
    })
}

enum Raw<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn message(
    mut rest: &[u8],
    fields: &Fields,
    depth: usize,
    items_left: &mut usize,
) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut out = Map::new();
    for (_, name, shape) in fields {
        if matches!(shape, Shape::Each(_)) {
            out.insert((*name).into(), json!([]));
        }
    }
    while !rest.is_empty() {
        let tag = varint(&mut rest)?;
        let raw = match tag & 7 {
            0 => Raw::Number(varint(&mut rest)?),
            1 => Raw::Number(u64::from_le_bytes(split(&mut rest, 8)?.try_into().ok()?)),
            2 => {
                let len = usize::try_from(varint(&mut rest)?).ok()?;
                Raw::Bytes(split(&mut rest, len)?)
            }
            5 => Raw::Number(u32::from_le_bytes(split(&mut rest, 4)?.try_into().ok()?).into()),
            _ => return None,
        };
        let Some((_, name, shape)) = fields.iter().find(|(n, ..)| *n == tag >> 3) else {
            continue;
        };
        let value = match (shape, raw) {
            (Shape::Message(inner), Raw::Bytes(b)) => message(b, inner, depth + 1, items_left)?,
            (Shape::Each(inner), Raw::Bytes(b)) => {
                *items_left -= 1;
                if *items_left == 0 {
                    return None;
                }
                let item = message(b, inner, depth + 1, items_left)?;
                out.get_mut(*name)?.as_array_mut()?.push(item);
                continue;
            }
            (Shape::Text, Raw::Bytes(b)) => String::from_utf8_lossy(b).into(),
            (Shape::Id, Raw::Bytes(b)) => {
                let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
                hex.into()
            }
            (Shape::Bytes, Raw::Bytes(b)) => format!("[{} bytes]", b.len()).into(),
            (Shape::Flag, Raw::Number(n)) => (n != 0).into(),
            (Shape::Whole, Raw::Number(n)) => n.cast_signed().into(),
            (Shape::Nanos, Raw::Number(n)) => n.to_string().into(),
            (Shape::Decimal, Raw::Number(n)) => f64::from_bits(n).into(),
            _ => return None,
        };
        out.insert((*name).into(), value);
    }
    Some(Value::Object(out))
}

fn split<'a>(rest: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, tail) = rest.split_at_checked(len)?;
    *rest = tail;
    Some(head)
}

fn varint(rest: &mut &[u8]) -> Option<u64> {
    let mut out = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = split(rest, 1)?[0];
        let bits = u64::from(byte & 0x7f);
        // why: the tenth byte has room for one more bit, and a number that needs more is damaged
        if bits << shift >> shift != bits {
            return None;
        }
        out |= bits << shift;
        if byte & 0x80 == 0 {
            return Some(out);
        }
    }
    None
}

fn put_varint(out: &mut Vec<u8>, mut n: u64) {
    while n > 0x7f {
        out.push(n.to_le_bytes()[0] | 0x80);
        n >>= 7;
    }
    out.push(n.to_le_bytes()[0]);
}

fn put_text(out: &mut Vec<u8>, field: u8, text: &[u8]) {
    out.push(field << 3 | 2);
    put_varint(out, text.len() as u64);
    out.extend_from_slice(text);
}

pub fn encode_partial_success(rejected: usize, note: &str) -> Vec<u8> {
    let mut inner = Vec::new();
    if rejected > 0 {
        inner.push(1 << 3);
        put_varint(&mut inner, rejected as u64);
    }
    if !note.is_empty() {
        put_text(&mut inner, 2, note.as_bytes());
    }
    let mut out = Vec::new();
    if !inner.is_empty() {
        put_text(&mut out, 1, &inner);
    }
    out
}

pub fn encode_status(error: &str) -> Vec<u8> {
    let mut out = Vec::new();
    put_text(&mut out, 2, error.as_bytes());
    out
}

pub fn gunzip(body: &[u8], limit: usize) -> Result<Vec<u8>, &'static str> {
    const BROKEN: &str = "the gzip body is damaged or cut off";
    let mut rest = body;
    let head = split(&mut rest, 10).ok_or(BROKEN)?;
    if head[..3] != [0x1f, 0x8b, 8] {
        return Err(BROKEN);
    }
    let flags = head[3];
    if flags & 4 != 0 {
        let len = split(&mut rest, 2).ok_or(BROKEN)?;
        split(&mut rest, u16::from_le_bytes([len[0], len[1]]).into()).ok_or(BROKEN)?;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            let end = rest.iter().position(|b| *b == 0).ok_or(BROKEN)?;
            rest = &rest[end + 1..];
        }
    }
    if flags & 2 != 0 {
        split(&mut rest, 2).ok_or(BROKEN)?;
    }
    let (packed, trailer) = rest.split_last_chunk::<8>().ok_or(BROKEN)?;
    let out =
        miniz_oxide::inflate::decompress_to_vec_with_limit(packed, limit).map_err(|e| {
            match e.status {
                miniz_oxide::inflate::TINFLStatus::HasMoreOutput => "larger than 16 MiB unpacked",
                _ => BROKEN,
            }
        })?;
    let size = u32::try_from(out.len()).map_err(|_| BROKEN)?;
    if *trailer == (u64::from(size) << 32 | u64::from(crc32(&out))).to_le_bytes() {
        Ok(out)
    } else {
        Err(BROKEN)
    }
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut at = 0u32;
    while at < 256 {
        let mut crc = at;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ ((crc & 1) * 0xedb8_8320);
            bit += 1;
        }
        table[at as usize] = crc;
        at += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        CRC_TABLE[usize::from(crc.to_le_bytes()[0] ^ byte)] ^ crc >> 8
    })
}

#[derive(Default)]
pub struct Chunks {
    read: usize,
    pub joined: Vec<u8>,
}

impl Chunks {
    // why: `None` is damage, and `Some(false)` waits for more, so a sender with damaged chunks hears of it at once
    pub fn take(&mut self, body: &[u8]) -> Option<bool> {
        loop {
            let rest = &body[self.read..];
            let end = rest.windows(2).position(|w| w == b"\r\n");
            let line = &rest[..end.unwrap_or(rest.len())];
            let digits = line.split(|b| *b == b';').next()?.trim_ascii();
            if line.len() > LONGEST_CHUNK_LINE || !digits.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let Some(end) = end else {
                return Some(false);
            };
            let size = usize::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
            let rest = &rest[end + 2..];
            if size == 0 {
                let whole = rest.starts_with(b"\r\n") || rest.windows(4).any(|w| w == b"\r\n\r\n");
                return (whole || rest.len() <= LONGEST_CHUNK_LINE).then_some(whole);
            }
            let Some((data, after)) = rest.split_at_checked(size) else {
                return Some(false);
            };
            if !after.starts_with(b"\r\n") {
                return b"\r\n".starts_with(after).then_some(false);
            }
            self.joined.extend_from_slice(data);
            self.read = body.len() - after.len() + 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected(bytes: &[u8]) -> Option<u64> {
        let last = bytes.iter().take(10).position(|b| b & 0x80 == 0)?;
        let digits = bytes[..=last].iter().rev();
        let number = digits.fold(0u128, |n, b| n << 7 | u128::from(b & 0x7f));
        u64::try_from(number).ok()
    }

    #[test]
    fn varint_is_right_for_every_continuation_pattern_up_to_11_bytes() {
        let fills: [fn(usize) -> u8; 6] = [
            |_| 0,
            |_| 1,
            |_| 2,
            |_| 0x7f,
            |at| [0x55, 0x2a][at % 2],
            |at| if at == 9 { 1 } else { 0x7f },
        ];
        for len in 0..=11 {
            for pattern in 0u16..1 << len {
                for fill in fills {
                    let goes_on = |at: usize| u8::from(pattern >> at & 1 == 1) << 7;
                    let bytes: Vec<u8> = (0..len).map(|at| fill(at) | goes_on(at)).collect();
                    let mut rest = &bytes[..];
                    let number = varint(&mut rest);
                    assert_eq!(number, expected(&bytes), "{bytes:02x?}");
                    let read = bytes.len() - rest.len();
                    assert!(read <= 10, "{bytes:02x?}");
                    assert_eq!(rest, &bytes[read..], "{bytes:02x?}");
                    if number.is_some() {
                        let last = bytes.iter().position(|b| b & 0x80 == 0);
                        assert_eq!(Some(read - 1), last, "{bytes:02x?}");
                    }
                }
            }
        }
    }

    #[test]
    fn messages_are_right_for_every_input_up_to_2_bytes() {
        let damaged = Err(&Unreadable::Damaged);
        let nothing = json!({"resourceLogs": []});
        let one_empty = json!({"resourceLogs": [{"scopeLogs": []}]});
        assert_eq!(decode_logs(&[]).as_ref(), Ok(&nothing));
        for key in 0..=u8::MAX {
            assert_eq!(decode_logs(&[key]).as_ref(), damaged, "{key:02x}");
            for next in 0..=u8::MAX {
                let expected = match (key >> 3, key & 7, next) {
                    _ if key > 0x7f => damaged,
                    (1, 2, 0) => Ok(&one_empty),
                    (1, ..) => damaged,
                    (_, 0, 0..=0x7f) | (_, 2, 0) => Ok(&nothing),
                    _ => damaged,
                };
                let found = decode_logs(&[key, next]);
                assert_eq!(found.as_ref(), expected, "{key:02x} {next:02x}");
            }
        }
    }

    #[test]
    fn a_number_larger_than_64_bits_is_refused() {
        let mut body = vec![0x10];
        body.extend([0x80; 9]);
        body.push(1);
        assert!(decode_logs(&body).is_ok());
        body[10] = 2;
        assert_eq!(decode_logs(&body), Err(Unreadable::Damaged));
    }

    #[test]
    fn a_length_beyond_the_end_is_refused() {
        let mut body = vec![0x0a];
        body.extend([0xff; 9]);
        body.push(1);
        assert_eq!(decode_logs(&body), Err(Unreadable::Damaged));
    }

    #[test]
    fn a_request_stops_at_the_most_items_it_may_have() {
        let full = [0x0a, 0].repeat(MAX_ITEMS);
        assert!(decode_logs(&full).is_ok());
        let one_more = [&full[..], &[0x0a, 0]].concat();
        assert_eq!(decode_logs(&one_more), Err(Unreadable::TooManyItems));
        assert_eq!(decode_traces(&one_more), Err(Unreadable::TooManyItems));
        let cut = [&full[..], &[0x0a]].concat();
        assert_eq!(decode_logs(&cut), Err(Unreadable::Damaged));

        let mut inner = Vec::new();
        put_text(&mut inner, 2, &[0x12, 0].repeat(MAX_ITEMS / 2));
        let mut nested = Vec::new();
        put_text(&mut nested, 1, &inner);
        assert!(decode_logs(&nested).is_ok());
        assert_eq!(
            decode_logs(&nested.repeat(2)),
            Err(Unreadable::TooManyItems)
        );
    }

    #[test]
    fn a_gzip_body_must_match_its_checksum_and_size() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let text = b"hello hello hello";
        let mut packed = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0];
        packed.extend(miniz_oxide::deflate::compress_to_vec(text, 6));
        let trailer = packed.len();
        packed.extend(crc32(text).to_le_bytes());
        packed.extend(17u32.to_le_bytes());
        assert_eq!(gunzip(&packed, 17).as_deref(), Ok(&text[..]));
        for at in trailer..packed.len() {
            let mut wrong = packed.clone();
            wrong[at] ^= 1;
            assert!(gunzip(&wrong, 17).is_err(), "byte {at}");
        }
        for len in 0..packed.len() {
            assert!(gunzip(&packed[..len], 17).is_err(), "cut to {len}");
        }
    }

    #[test]
    fn chunks_are_the_same_however_they_arrive() {
        let body = b"2;a=b\r\n{\"\r\n00A\r\n0123456789\r\n0\r\nX: y\r\n\r\n";
        for step in 1..=body.len() {
            let mut chunks = Chunks::default();
            for end in (step..body.len()).step_by(step) {
                assert_eq!(chunks.take(&body[..end]), Some(false), "{step} {end}");
            }
            assert_eq!(chunks.take(body), Some(true), "{step}");
            assert_eq!(chunks.joined, b"{\"0123456789");
        }
    }

    #[test]
    fn broken_chunks_are_noticed_at_once() {
        for body in [
            &b"zz"[..],
            b"zz\r\n{}\r\n0\r\n\r\n",
            b"\r\n",
            b"-1\r\n",
            b"+2\r\n{}\r\n",
            b"0x2\r\n{}\r\n",
            b"2\r\n{}x",
            b"2\r\n{}\rx",
            b"2\r\n{}\r\nz",
            b"11111111111111111\r\n",
            &[b'0'; LONGEST_CHUNK_LINE + 1],
        ] {
            let text = String::from_utf8_lossy(body);
            assert_eq!(Chunks::default().take(body), None, "{text}");
        }
    }
}
