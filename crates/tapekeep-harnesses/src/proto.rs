#[derive(Debug, Clone, Copy)]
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
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}
