use tapekeep_schema::zstd_decompress_bounded;

pub const CONSOLE_INDEX_HTML: &str = include_str!("../dist/index.html");
pub const CONSOLE_CSS: &str = include_str!("../dist/assets/console.css");
pub const CONSOLE_JS_ZST_B64: &str = include_str!("../dist/assets/console.js.zst.b64");
pub const CONSOLE_TOKENS_CSS: &str = include_str!("../dist/assets/tokens.css");
pub const CONSOLE_THEME_INIT_JS: &str = include_str!("../dist/assets/theme-init.js");
pub const CONSOLE_MARK_LIGHT_SVG: &[u8] = include_bytes!("../assets/brand/mark.svg");
pub const CONSOLE_MARK_DARK_SVG: &[u8] = include_bytes!("../assets/brand/mark-dark.svg");
pub const CONSOLE_FAVICON_SVG: &[u8] = include_bytes!("../assets/brand/favicon.svg");
pub const CONSOLE_FAVICON_ICO: &[u8] = include_bytes!("../assets/brand/favicon.ico");
pub const CONSOLE_CONSTELLATION_SVG: &[u8] =
    include_bytes!("../assets/brand/hero-constellation.svg");
pub const CONSOLE_FONT_SANS_400: &[u8] =
    include_bytes!("../assets/fonts/ibm-plex-sans-latin-400-normal.woff2");
pub const CONSOLE_FONT_SANS_500: &[u8] =
    include_bytes!("../assets/fonts/ibm-plex-sans-latin-500-normal.woff2");
pub const CONSOLE_FONT_MONO_400: &[u8] =
    include_bytes!("../assets/fonts/ibm-plex-mono-latin-400-normal.woff2");
pub const CONSOLE_FONT_MONO_500: &[u8] =
    include_bytes!("../assets/fonts/ibm-plex-mono-latin-500-normal.woff2");

pub const CONSOLE_STRICT_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'; object-src 'none'";

fn decode_b64_ascii(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => panic!("invalid base64 byte in embedded console bundle"),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

pub fn decode_console_js() -> Vec<u8> {
    let compressed = decode_b64_ascii(CONSOLE_JS_ZST_B64);
    zstd_decompress_bounded(&compressed, 2 * 1024 * 1024, 32)
        .unwrap_or_else(|err| panic!("embedded console.js.zst.b64 must decompress cleanly: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_console_shell_has_zero_inline_scripts_or_styles() {
        assert!(CONSOLE_INDEX_HTML.contains("Tapekeep"));
        assert!(CONSOLE_INDEX_HTML.contains("/assets/console.js"));
        assert!(CONSOLE_INDEX_HTML.contains("/assets/tokens.css"));
        assert!(!CONSOLE_INDEX_HTML.contains("onclick="));
        assert!(!CONSOLE_INDEX_HTML.contains("style="));
        assert!(!CONSOLE_CSS.is_empty());
        let js = decode_console_js();
        assert!(js.len() > 1024);
    }
}
