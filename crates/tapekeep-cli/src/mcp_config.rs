use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tapekeep_schema::{E_INTERNAL, E_USAGE};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, value};
use url::Url;

use crate::onboarding::CliError;

const DEFAULT_TOKEN_ENV: &str = "TAPEKEEP_TOKEN";
const SERVER_NAME: &str = "tapekeep";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpClient {
    ClaudeCode,
    Codex,
    Cursor,
    OpenCode,
    GeminiCli,
    Antigravity,
}

impl McpClient {
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude-code" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "cursor" => Ok(Self::Cursor),
            "opencode" => Ok(Self::OpenCode),
            "gemini-cli" => Ok(Self::GeminiCli),
            "antigravity" => Ok(Self::Antigravity),
            other => Err(CliError::new(
                E_USAGE,
                format!("unsupported MCP client '{other}'"),
                "Use one of: claude-code, codex, cursor, opencode, gemini-cli, antigravity.",
            )),
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
            Self::OpenCode => "OpenCode",
            Self::GeminiCli => "Gemini CLI",
            Self::Antigravity => "Antigravity",
        }
    }

    pub fn config_path(self, home: &Path, env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
        let dir = |var: &str, fallback: &str| {
            env(var)
                .filter(|v| !v.is_empty())
                .map_or_else(|| home.join(fallback), PathBuf::from)
        };
        match self {
            Self::ClaudeCode => dir("CLAUDE_CONFIG_DIR", "").join(".claude.json"),
            Self::Codex => dir("CODEX_HOME", ".codex").join("config.toml"),
            Self::Cursor => home.join(".cursor/mcp.json"),
            Self::OpenCode => dir("XDG_CONFIG_HOME", ".config").join("opencode/opencode.json"),
            Self::GeminiCli => dir("GEMINI_CLI_HOME", "").join(".gemini/settings.json"),
            Self::Antigravity => home.join(".gemini/config/mcp_config.json"),
        }
    }

    fn servers_key(self) -> &'static str {
        match self {
            Self::Codex => "mcp_servers",
            Self::OpenCode => "mcp",
            Self::ClaudeCode | Self::Cursor | Self::GeminiCli | Self::Antigravity => "mcpServers",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenSource {
    Saved,
    Env(String),
}

impl TokenSource {
    pub fn choose(
        requested_env: Option<String>,
        target: &Url,
        saved_server: Option<&str>,
        has_saved_read_token: bool,
    ) -> Self {
        match requested_env {
            Some(name) => Self::Env(name),
            None if has_saved_read_token
                && saved_server.is_some_and(|s| same_server(s, target)) =>
            {
                Self::Saved
            }
            None => Self::Env(DEFAULT_TOKEN_ENV.into()),
        }
    }
}

pub(crate) fn same_server(saved: &str, target: &Url) -> bool {
    let Ok(saved) = Url::parse(saved.trim()) else {
        return false;
    };
    let host = |u: &Url| match u.host_str() {
        Some("localhost" | "127.0.0.1" | "[::1]") => Some("loopback".to_string()),
        other => other.map(str::to_string),
    };
    saved.scheme() == target.scheme()
        && host(&saved) == host(target)
        && saved.port_or_known_default() == target.port_or_known_default()
        && saved.path().trim_end_matches('/') == target.path().trim_end_matches('/')
}

pub struct McpEntry {
    client: McpClient,
    entry: Value,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Written {
    Unchanged,
    Updated { backup: Option<PathBuf> },
}

impl McpEntry {
    pub fn new(
        client: McpClient,
        exe: &str,
        url: &str,
        config_dir: Option<&Path>,
        token: &TokenSource,
    ) -> Result<Self, CliError> {
        let mut args = vec![json!("mcp"), json!("--url"), json!(url)];
        if let Some(dir) = config_dir {
            args.extend([json!("--config-dir"), json!(dir)]);
        }
        let mut entry = Map::new();
        if client == McpClient::OpenCode {
            args.insert(0, json!(exe));
            entry.insert("type".into(), json!("local"));
            entry.insert("command".into(), Value::Array(args));
        } else {
            entry.insert("command".into(), json!(exe));
            entry.insert("args".into(), Value::Array(args));
        }
        if let TokenSource::Env(name) = token {
            let (key, val) = match client {
                McpClient::ClaudeCode | McpClient::GeminiCli => {
                    ("env", json!({ DEFAULT_TOKEN_ENV: format!("${{{name}}}") }))
                }
                McpClient::Cursor => (
                    "env",
                    json!({ DEFAULT_TOKEN_ENV: format!("${{env:{name}}}") }),
                ),
                McpClient::OpenCode => (
                    "environment",
                    json!({ DEFAULT_TOKEN_ENV: format!("{{env:{name}}}") }),
                ),
                McpClient::Codex | McpClient::Antigravity if name != DEFAULT_TOKEN_ENV => {
                    return Err(CliError::new(
                        E_USAGE,
                        format!(
                            "{} cannot rename an environment variable, so --token-env {name} would not reach tapekeep",
                            client.display_name()
                        ),
                        "Save the token with `tapekeep login --read-token <tk_rd_...>` and leave out --token-env, or use the name TAPEKEEP_TOKEN.",
                    ));
                }
                McpClient::Codex => ("env_vars", json!([name])),
                McpClient::Antigravity => return Ok(Self::from_map(client, entry)),
            };
            entry.insert(key.into(), val);
        }
        Ok(Self::from_map(client, entry))
    }

    fn from_map(client: McpClient, entry: Map<String, Value>) -> Self {
        Self {
            client,
            entry: Value::Object(entry),
        }
    }

    pub fn as_json(&self) -> Value {
        json!({ self.client.servers_key(): { SERVER_NAME: self.entry } })
    }

    pub fn snippet(&self) -> Result<String, CliError> {
        self.merge("", Path::new("snippet"))
    }

    fn merge(&self, current: &str, target: &Path) -> Result<String, CliError> {
        if self.client == McpClient::Codex {
            self.merge_toml(current, target)
        } else {
            self.merge_json(current, target)
        }
    }

    fn merge_json(&self, current: &str, target: &Path) -> Result<String, CliError> {
        let mut root = if current.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(current).map_err(|_| not_editable(target))?
        };
        let servers = root
            .as_object_mut()
            .map(|o| o.entry(self.client.servers_key()).or_insert(json!({})))
            .and_then(Value::as_object_mut)
            .ok_or_else(|| not_editable(target))?;
        servers.insert(SERVER_NAME.into(), self.entry.clone());
        serde_json::to_string_pretty(&root)
            .map(|s| s + "\n")
            .map_err(|e| {
                CliError::new(
                    E_INTERNAL,
                    format!("serialize {}: {e}", target.display()),
                    "Run without --write and paste the entry in by hand.",
                )
            })
    }

    fn merge_toml(&self, current: &str, target: &Path) -> Result<String, CliError> {
        let mut doc: DocumentMut = current.parse().map_err(|_| not_editable(target))?;
        let mut parent = Table::new();
        parent.set_implicit(true);
        let servers = doc
            .entry(self.client.servers_key())
            .or_insert(Item::Table(parent));
        let table: Table = self
            .entry
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.as_str(), value(toml_value(v))))
            .collect();
        match servers {
            Item::Table(t) => {
                t.insert(SERVER_NAME, Item::Table(table));
            }
            Item::Value(toml_edit::Value::InlineTable(t)) => {
                t.insert(
                    SERVER_NAME,
                    toml_edit::Value::InlineTable(table.into_inline_table()),
                );
            }
            _ => return Err(not_editable(target)),
        }
        Ok(doc.to_string())
    }

    pub fn write(&self, target: &Path) -> Result<Written, CliError> {
        // why: renaming onto a dotfile symlink would replace the link and strand the real file
        let target = &fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let current = match fs::read_to_string(target) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(io_error("read", target, &e)),
        };
        let merged = self.merge(current.as_deref().unwrap_or_default(), target)?;
        if current.as_deref() == Some(merged.as_str()) {
            return Ok(Written::Unchanged);
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| io_error("create folder", parent, &e))?;
        }
        let backup = current
            .is_some()
            .then(|| back_up_once(target))
            .transpose()?;
        let tmp = sibling(target, &format!(".tapekeep-{}.tmp", std::process::id()));
        replace_file(&tmp, target, &merged).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            io_error("write", target, &e)
        })?;
        Ok(Written::Updated { backup })
    }
}

fn toml_value(v: &Value) -> toml_edit::Value {
    match v {
        Value::Array(items) => items.iter().map(toml_value).collect::<Array>().into(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| (k.as_str(), toml_value(v)))
            .collect::<InlineTable>()
            .into(),
        Value::String(s) => s.as_str().into(),
        other => other.to_string().into(),
    }
}

fn sibling(target: &Path, suffix: &str) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn back_up_once(target: &Path) -> Result<PathBuf, CliError> {
    let backup = sibling(target, ".before-tapekeep.bak");
    if !backup.exists() {
        fs::copy(target, &backup).map_err(|e| io_error("back up to", &backup, &e))?;
    }
    Ok(backup)
}

fn replace_file(tmp: &Path, target: &Path, body: &str) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(tmp)?;
    file.write_all(body.as_bytes())?;
    if let Ok(meta) = fs::metadata(target) {
        file.set_permissions(meta.permissions())?;
    }
    file.sync_all()?;
    fs::rename(tmp, target)
}

fn io_error(doing: &str, path: &Path, e: &std::io::Error) -> CliError {
    CliError::new(
        E_INTERNAL,
        format!("{doing} {}: {e}", path.display()),
        "Check the permissions, or run without --write and paste the entry in by hand.",
    )
}

fn not_editable(target: &Path) -> CliError {
    CliError::new(
        E_INTERNAL,
        format!(
            "{} is not in a form tapekeep can edit safely; left unchanged",
            target.display()
        ),
        "Fix the file, or run without --write and paste the entry in by hand.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const ALL: [McpClient; 6] = [
        McpClient::ClaudeCode,
        McpClient::Codex,
        McpClient::Cursor,
        McpClient::OpenCode,
        McpClient::GeminiCli,
        McpClient::Antigravity,
    ];

    fn entry(client: McpClient, token: &TokenSource) -> McpEntry {
        McpEntry::new(client, "/bin/tapekeep", "https://t.example", None, token).unwrap()
    }

    fn env_token() -> TokenSource {
        TokenSource::Env(DEFAULT_TOKEN_ENV.into())
    }

    #[test]
    fn each_client_gets_the_file_and_shape_it_reads() {
        let home = Path::new("/h");
        let paths = ALL.map(|c| c.config_path(home, |_| None));
        let expected = [
            "/h/.claude.json",
            "/h/.codex/config.toml",
            "/h/.cursor/mcp.json",
            "/h/.config/opencode/opencode.json",
            "/h/.gemini/settings.json",
            "/h/.gemini/config/mcp_config.json",
        ];
        assert_eq!(paths, expected.map(PathBuf::from));

        let moved = |var: &str| Some(OsString::from(format!("/x/{var}")));
        assert_eq!(
            McpClient::Codex.config_path(home, moved),
            Path::new("/x/CODEX_HOME/config.toml")
        );
        assert_eq!(
            McpClient::GeminiCli.config_path(home, moved),
            Path::new("/x/GEMINI_CLI_HOME/.gemini/settings.json")
        );
        assert_eq!(
            McpClient::OpenCode.config_path(home, moved),
            Path::new("/x/XDG_CONFIG_HOME/opencode/opencode.json")
        );

        assert_eq!(
            entry(McpClient::OpenCode, &TokenSource::Saved).as_json(),
            json!({"mcp": {"tapekeep": {
                "type": "local",
                "command": ["/bin/tapekeep", "mcp", "--url", "https://t.example"],
            }}})
        );
        assert_eq!(
            entry(McpClient::Codex, &env_token()).snippet().unwrap(),
            "[mcp_servers.tapekeep]\nargs = [\"mcp\", \"--url\", \"https://t.example\"]\ncommand = \"/bin/tapekeep\"\nenv_vars = [\"TAPEKEEP_TOKEN\"]\n"
        );
    }

    #[test]
    fn token_variable_is_written_the_way_each_client_expands_it() {
        let token = TokenSource::Env("TEAM_TOKEN".into());
        let env = |c, key: &str| {
            entry(c, &token).entry[key]["TAPEKEEP_TOKEN"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(env(McpClient::ClaudeCode, "env"), "${TEAM_TOKEN}");
        assert_eq!(env(McpClient::GeminiCli, "env"), "${TEAM_TOKEN}");
        assert_eq!(env(McpClient::Cursor, "env"), "${env:TEAM_TOKEN}");
        assert_eq!(env(McpClient::OpenCode, "environment"), "{env:TEAM_TOKEN}");
        for client in [McpClient::Codex, McpClient::Antigravity] {
            assert!(McpEntry::new(client, "t", "https://t.example", None, &token).is_err());
        }
        assert!(
            entry(McpClient::Antigravity, &env_token())
                .entry
                .get("env")
                .is_none()
        );
    }

    #[test]
    fn saved_token_is_only_used_for_the_server_it_belongs_to() {
        let choose = |target: &str, saved, has| {
            TokenSource::choose(None, &Url::parse(target).unwrap(), saved, has)
        };
        let vault = Some("https://vault.example");
        assert_eq!(
            choose("https://vault.example:443/", vault, true),
            TokenSource::Saved
        );
        assert_eq!(
            choose("http://localhost:7620", Some("http://127.0.0.1:7620"), true),
            TokenSource::Saved
        );
        for (target, saved, has) in [
            ("https://other.example", vault, true),
            ("http://127.0.0.1:7620", vault, true),
            ("https://vault.example:8443", vault, true),
            ("https://vault.example", vault, false),
            ("https://vault.example", None, true),
        ] {
            assert_eq!(choose(target, saved, has), env_token(), "{target}");
        }
    }

    #[test]
    fn codex_file_keeps_comments_settings_and_other_servers() {
        let before = "# my notes\nmodel = \"o9\" # keep\n\n[mcp_servers.docs]\ncommand = \"docs\"\n\n[mcp_servers.docs.env]\nA = \"1\"\n\n[mcp_servers.tapekeep]\ncommand = \"old\"\n\n[mcp_servers.tapekeep.env]\nOLD = \"1\"\n\n[projects.\"/src\"]\ntrust_level = \"trusted\"\n";
        let after = entry(McpClient::Codex, &TokenSource::Saved)
            .merge(before, Path::new("c"))
            .unwrap();
        for kept in [
            "# my notes\nmodel = \"o9\" # keep\n",
            "[mcp_servers.docs]\ncommand = \"docs\"\n",
            "[mcp_servers.docs.env]\nA = \"1\"\n",
            "[projects.\"/src\"]\ntrust_level = \"trusted\"\n",
        ] {
            assert!(after.contains(kept), "{after}");
        }
        assert!(
            !after.contains("OLD") && !after.contains("\"old\""),
            "{after}"
        );
        assert_eq!(after.matches("[mcp_servers.tapekeep]").count(), 1);

        let inline = entry(McpClient::Codex, &TokenSource::Saved)
            .merge(
                "mcp_servers = { docs = { command = \"docs\" } }\n",
                Path::new("c"),
            )
            .unwrap();
        let doc: DocumentMut = inline.parse().unwrap();
        assert_eq!(doc["mcp_servers"]["docs"]["command"].as_str(), Some("docs"));
        assert_eq!(
            doc["mcp_servers"]["tapekeep"]["command"].as_str(),
            Some("/bin/tapekeep")
        );
    }

    #[test]
    fn first_backup_and_file_mode_survive_repeated_writes() {
        for client in ALL {
            let dir = tempdir().unwrap();
            let target = client.config_path(dir.path(), |_| None);
            let original = if client == McpClient::Codex {
                "model = \"o9\"\n".to_string()
            } else {
                json!({ client.servers_key(): { "docs": { "command": "docs" } } }).to_string()
            };
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, &original).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
            }

            let Written::Updated { backup } =
                entry(client, &TokenSource::Saved).write(&target).unwrap()
            else {
                panic!("first write must change the file");
            };
            let backup = backup.unwrap();
            assert_eq!(
                entry(client, &TokenSource::Saved).write(&target).unwrap(),
                Written::Unchanged
            );
            entry(client, &env_token()).write(&target).unwrap();
            assert_eq!(fs::read_to_string(&backup).unwrap(), original);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&target).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o640);
            }
            let left: Vec<_> = fs::read_dir(target.parent().unwrap()).unwrap().collect();
            assert_eq!(left.len(), 2, "{left:?}");
        }
    }

    #[test]
    fn files_that_cannot_be_edited_safely_stay_as_they_are() {
        for (client, body) in [
            (McpClient::ClaudeCode, r#"{"oauthAccount":"keep-me",}"#),
            (McpClient::OpenCode, "// note\n{\"mcp\": {}}"),
            (McpClient::Cursor, r#"{"mcpServers":[]}"#),
            (McpClient::Codex, "model = \n"),
            (McpClient::Codex, "mcp_servers = 3\n"),
        ] {
            let dir = tempdir().unwrap();
            let target = dir.path().join("config");
            fs::write(&target, body).unwrap();
            assert!(entry(client, &TokenSource::Saved).write(&target).is_err());
            assert_eq!(fs::read_to_string(&target).unwrap(), body);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_stays_a_symlink() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("dotfiles.json");
        let link = dir.path().join(".claude.json");
        fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        entry(McpClient::ClaudeCode, &TokenSource::Saved)
            .write(&link)
            .unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(fs::read_to_string(&real).unwrap().contains("tapekeep"));
    }
}
