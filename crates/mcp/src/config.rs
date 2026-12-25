//! Which server to read from, found where the app finds it.

use std::path::{Path, PathBuf};

use messages_core::config::{ServerConfig, load_config};
use messages_core::petrel::{is_petrel, split_link};

/// The files that can hold `server_url`, the last one winning, in the order nd's settings
/// layers have them.
const SETTINGS: [&str; 3] = ["config.toml", "fspec.toml", "config.local.toml"];

/// `~/Library/Application Support/messages` on macOS, next to `config.json` elsewhere.
fn settings_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        return home.join("Library/Application Support/messages");
    }
    messages_core::config::config_dir()
}

fn settings_url(dir: &Path) -> Option<String> {
    SETTINGS.iter().rev().find_map(|name| {
        let table: toml::Table = std::fs::read_to_string(dir.join(name)).ok()?.parse().ok()?;
        filled(table.get("server_url")?.as_str()?)
    })
}

fn filled(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().as_deref().and_then(filled)
}

fn combine(
    stored: Option<ServerConfig>,
    url: Option<String>,
    password: Option<String>,
) -> Result<ServerConfig, String> {
    let (stored_url, stored_password) =
        stored.map_or((None, None), |server| (filled(&server.url), filled(&server.password)));
    // The secret of one kind of server is none of the other's business.
    let petrel = |url: &Option<String>| url.as_deref().is_some_and(is_petrel);
    let stored_password = stored_password.filter(|_| url.is_none() || petrel(&url) == petrel(&stored_url));
    let url = url
        .or(stored_url)
        .ok_or("No server address: set server_url in the config.toml of Messages, or MESSAGES_SERVER_URL.")?;
    if let Some(server) = split_link(&url) {
        return Ok(server);
    }
    let password = password
        .or(stored_password)
        .ok_or("No server password: it goes in ~/.config/messages/config.json, or MESSAGES_SERVER_PASSWORD.")?;
    Ok(ServerConfig { url, password })
}

pub async fn server() -> Result<ServerConfig, String> {
    // Off the async threads: a home directory on a disk that hangs would stop the timeouts too.
    let url = match env("MESSAGES_SERVER_URL") {
        Some(url) => Some(url),
        None => {
            tokio::task::spawn_blocking(|| settings_url(&settings_dir())).await.map_err(|error| error.to_string())?
        }
    };
    combine(load_config().await.server, url, env("MESSAGES_SERVER_PASSWORD"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(url: &str, password: &str) -> ServerConfig {
        ServerConfig { url: url.into(), password: password.into() }
    }

    #[test]
    fn the_settings_name_the_server_and_config_json_has_the_password() {
        assert_eq!(
            combine(Some(server("http://old", "pw")), Some("http://new".into()), None),
            Ok(server("http://new", "pw"))
        );
        assert_eq!(
            combine(Some(server("http://old", "pw")), None, Some("other".into())),
            Ok(server("http://old", "other"))
        );
        assert_eq!(combine(Some(server("", "pw")), Some("http://new".into()), None), Ok(server("http://new", "pw")));
        assert!(
            combine(Some(server("", "pw")), Some("petrel://mac.example:7337".into()), None)
                .unwrap_err()
                .contains("password")
        );
        assert!(combine(Some(server("http://old", "")), None, None).unwrap_err().contains("password"));
        assert!(combine(None, None, Some("pw".into())).unwrap_err().contains("address"));
    }

    #[test]
    fn a_pairing_link_needs_no_password() {
        let secret = format!("t0ken.{}", "ab".repeat(32));
        let kept = || server("petrel://mac.example:7337", &secret);
        assert_eq!(
            combine(Some(server("http://old", "pw")), Some(format!("petrel://mac.example:7337/#{secret}")), None),
            Ok(kept())
        );
        assert_eq!(combine(Some(kept()), Some("petrel://mac.example:7337".into()), None), Ok(kept()));
        assert!(combine(Some(kept()), Some("http://mac:1234".into()), None).unwrap_err().contains("password"));
    }

    #[test]
    fn the_last_settings_file_wins() {
        let dir = std::env::temp_dir().join(format!("messages-mcp-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(settings_url(&dir), None);
        std::fs::write(dir.join("config.toml"), "server_url = \"http://a\"\ntray = true\n").unwrap();
        assert_eq!(settings_url(&dir).as_deref(), Some("http://a"));
        std::fs::write(dir.join("fspec.toml"), "server_url = \"http://b\"\n").unwrap();
        assert_eq!(settings_url(&dir).as_deref(), Some("http://b"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
