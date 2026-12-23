pub const MIN_PASSWORD_BYTES: usize = 10;

pub fn is_valid_handle(handle: &str) -> bool {
    let is_allowed =
        |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-');
    (2..=32).contains(&handle.len()) && handle.bytes().all(is_allowed)
}
