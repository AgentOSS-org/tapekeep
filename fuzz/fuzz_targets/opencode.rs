#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| tapekeep_fuzz::opencode(data));
