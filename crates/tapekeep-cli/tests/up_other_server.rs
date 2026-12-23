#[cfg(all(test, unix))]
mod up_other_server {
    use std::io::{self, Read, Write};
    use std::net::TcpListener;
    use std::process::{Command, Output};
    use std::thread;

    const DEMO: &str = r#"{"ok":true,"service":"tapekeepd","backend":"sqlite-wal-demo"}"#;
    const ARCHIVE: &str = r#"{"ok":true,"service":"tapekeepd","backend":"sqlite-wal"}"#;

    fn http(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn up_against(reply: String) -> io::Result<(Output, u16, usize)> {
        let home = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let _ = conn.read(&mut [0u8; 4096]);
                let _ = conn.write_all(reply.as_bytes());
            }
        });
        let out = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(["up", "--once", "--tapekeepd", "/nonexistent/tapekeepd"])
            .args(["--port", &port.to_string()])
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .output()?;
        let created = std::fs::read_dir(home.path())?.count();
        Ok((out, port, created))
    }

    #[test]
    fn up_stops_at_a_demo_before_it_creates_anything() {
        let (out, port, created) = up_against(http(DEMO)).unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert!(
            text.contains(&format!("demo is using port {port}")),
            "{text}"
        );
        assert!(text.contains("tapekeep up --port"), "{text}");
        assert_eq!(created, 0);
    }

    #[test]
    fn up_stops_at_a_program_that_is_not_tapekeepd() {
        for reply in [http("hello"), "SSH-2.0-OpenSSH\r\n".to_string()] {
            let (out, _, created) = up_against(reply).unwrap();
            let text = String::from_utf8_lossy(&out.stderr);
            assert!(text.contains("another program is already using"), "{text}");
            assert_eq!(created, 0);
        }
    }

    #[test]
    fn up_stops_at_a_server_that_only_answers_like_its_own() {
        for reply in [http(ARCHIVE), http(r#"{"ok":false,"error":"busy"}"#)] {
            let (out, port, created) = up_against(reply).unwrap();
            let text = String::from_utf8_lossy(&out.stderr);
            assert!(text.contains(&format!("using port {port}")), "{text}");
            assert!(text.contains("tapekeep up --port"), "{text}");
            assert_eq!(created, 0);
        }
    }
}
