#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ProtoValue<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Fixed,
}

// why: without the program's own schema only the field numbers are known, and damaged data ends the list
pub(crate) fn proto_values(mut rest: &[u8]) -> Vec<(u64, ProtoValue<'_>)> {
    let mut fields = Vec::new();
    while let Some(key) = varint(&mut rest) {
        let len = match key & 7 {
            0 => {
                let Some(number) = varint(&mut rest) else {
                    break;
                };
                fields.push((key >> 3, ProtoValue::Number(number)));
                continue;
            }
            1 => Some(8),
            2 => varint(&mut rest).and_then(|n| usize::try_from(n).ok()),
            5 => Some(4),
            _ => None,
        };
        let Some((value, tail)) = len.and_then(|n| rest.split_at_checked(n)) else {
            break;
        };
        let value = if key & 7 == 2 {
            ProtoValue::Bytes(value)
        } else {
            ProtoValue::Fixed
        };
        fields.push((key >> 3, value));
        rest = tail;
    }
    fields
}

pub(crate) fn proto_fields(data: &[u8]) -> Vec<(u64, &[u8])> {
    proto_values(data)
        .into_iter()
        .filter_map(|(field, value)| match value {
            ProtoValue::Bytes(bytes) => Some((field, bytes)),
            _ => None,
        })
        .collect()
}

fn varint(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, tail) = rest.split_first()?;
        *rest = tail;
        let bits = u64::from(byte & 0x7f);
        // why: the tenth byte has room for one more bit, and a number that needs more is damaged
        if bits << shift >> shift != bits {
            return None;
        }
        value |= bits << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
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
    fn proto_values_are_right_for_every_input_up_to_2_bytes() {
        assert_eq!(proto_values(&[]), []);
        for key in 0..=u8::MAX {
            assert_eq!(proto_values(&[key]), [], "{key:02x}");
            for next in 0..=u8::MAX {
                let field = u64::from(key >> 3);
                let expected = match (key & 7, next) {
                    _ if key > 0x7f => None,
                    (0, 0..=0x7f) => Some((field, ProtoValue::Number(next.into()))),
                    (2, 0) => Some((field, ProtoValue::Bytes(&[]))),
                    _ => None,
                };
                let input = [key, next];
                let found = proto_values(&input);
                assert_eq!(found, Vec::from_iter(expected), "{key:02x} {next:02x}");
            }
        }
    }

    #[test]
    fn a_number_larger_than_64_bits_ends_the_list() {
        let mut data = vec![0x08, 5, 0x10];
        data.extend([0x80; 9]);
        data.extend([2, 0x18, 7]);
        assert_eq!(proto_values(&data), [(1, ProtoValue::Number(5))]);
        data[12] = 1;
        let largest_bit = ProtoValue::Number(1 << 63);
        let all = [
            (1, ProtoValue::Number(5)),
            (2, largest_bit),
            (3, ProtoValue::Number(7)),
        ];
        assert_eq!(proto_values(&data), all);
    }

    #[test]
    fn a_length_beyond_the_end_ends_the_list() {
        let mut data = vec![0x08, 5, 0x12];
        data.extend([0xff; 9]);
        data.push(1);
        assert_eq!(proto_values(&data), [(1, ProtoValue::Number(5))]);
    }
}
