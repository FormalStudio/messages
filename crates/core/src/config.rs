//! Reads and writes `$XDG_CONFIG_HOME/messages/config.json`, keeping keys it does not know.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::{AgentConfig, ChatPrefs};
use crate::gifs::GifFavorite;
use crate::petrel::split_link;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub url: String,
    pub password: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KlipyConfig {
    pub api_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanaryLlmConfig {
    pub api_key: String,
    /// Gateway model id, `provider/model`. Defaults to DEFAULT_CANARYLLM_MODEL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Target language for translation. Defaults to the system locale's language, then English.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub server: Option<ServerConfig>,
    /// Font family override. Defaults per platform in the theme.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    #[serde(default = "yes")]
    pub notifications: bool,
    /// Run against the built-in fixtures instead of a server.
    #[serde(default)]
    pub demo: bool,
    #[serde(default)]
    pub chats: HashMap<String, ChatPrefs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentConfig>,
    /// The composer's GIF button only shows when this is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub klipy: Option<KlipyConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gif_favorites: Option<HashMap<String, GifFavorite>>,
    /// How often each emoji was reacted with, which orders the quick row.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub reaction_counts: HashMap<String, u32>,
    /// Unset hides the summarize, translate and transcribe buttons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canaryllm: Option<CanaryLlmConfig>,
    /// Keys written by other versions, carried through a save untouched.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn yes() -> bool {
    true
}

impl Config {
    /// Takes `counts` over. They only ever grow, so of two saves that cross the higher one is right.
    pub fn keep_reaction_counts(&mut self, counts: HashMap<String, u32>) {
        for (glyph, count) in counts {
            let kept = self.reaction_counts.entry(glyph).or_default();
            *kept = count.max(*kept);
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: None,
            font: None,
            notifications: true,
            demo: false,
            chats: HashMap::new(),
            agent: None,
            klipy: None,
            gif_favorites: None,
            reaction_counts: HashMap::new(),
            canaryllm: None,
            extra: serde_json::Map::new(),
        }
    }
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// `$XDG_CONFIG_HOME/messages`, else `~/.config/messages` on every platform.
pub fn config_dir() -> PathBuf {
    env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config")).join("messages")
}

/// `$XDG_CACHE_HOME/messages`, else `~/Library/Caches/messages` on macOS and `~/.cache/messages` elsewhere.
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = env_dir("XDG_CACHE_HOME") {
        return dir.join("messages");
    }
    if cfg!(target_os = "macos") {
        home().join("Library").join("Caches").join("messages")
    } else {
        home().join(".cache").join("messages")
    }
}

pub fn attachments_dir() -> PathBuf {
    cache_dir().join("attachments")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

/// `<config_dir>/theme.json`, the matugen palette the desktop app polls.
pub fn theme_file() -> PathBuf {
    config_dir().join("theme.json")
}

/// What is on disk, and nothing else: the defaults where there is no file, and an error for one
/// that is there and cannot be read.
async fn read_stored_config(file: &Path) -> anyhow::Result<Config> {
    let bytes = match tokio::fs::read(file).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => anyhow::bail!("cannot read {}: {error}", file.display()),
    };
    // serde's own message can quote the value it stumbled on, and the password is one.
    serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::anyhow!("cannot parse {}, line {} column {}", file.display(), error.line(), error.column())
    })
}

/// A pairing link typed whole into the file.
fn whole_link(config: &mut Config) {
    if let Some(server) = &mut config.server
        && let Some(kept) = split_link(&server.url)
    {
        *server = kept;
    }
}

fn apply_env(config: &mut Config, env: impl Fn(&str) -> Option<String>) {
    if let Some(url) = env("MESSAGES_SERVER_URL") {
        let given = split_link(&url).or_else(|| Some(ServerConfig { url, password: env("MESSAGES_SERVER_PASSWORD")? }));
        config.server = given.or(config.server.take());
    }
    if let Some(font) = env("MESSAGES_FONT") {
        config.font = Some(font);
    }
    if env("MESSAGES_DEMO").as_deref() == Some("1") {
        config.demo = true;
    }
    if let (Some(url), Some(token)) = (env("MESSAGES_AGENT_URL"), env("MESSAGES_AGENT_TOKEN")) {
        config.agent = Some(AgentConfig { url, token });
    }
    if let Some(api_key) = env("MESSAGES_KLIPY_KEY") {
        config.klipy = Some(KlipyConfig { api_key });
    }
    if let Some(api_key) = env("MESSAGES_CANARYLLM_KEY") {
        match &mut config.canaryllm {
            Some(canaryllm) => canaryllm.api_key = api_key,
            None => config.canaryllm = Some(CanaryLlmConfig { api_key, model: None, language: None }),
        }
    }
}

/// The file merged with the environment: MESSAGES_SERVER_URL + MESSAGES_SERVER_PASSWORD (a
/// Petrel pairing link is both),
/// MESSAGES_FONT, MESSAGES_DEMO=1, MESSAGES_AGENT_URL + MESSAGES_AGENT_TOKEN,
/// MESSAGES_KLIPY_KEY, MESSAGES_CANARYLLM_KEY. An unreadable file logs and loads defaults.
pub async fn load_config() -> Config {
    let mut config = read_stored_config(&config_file()).await.unwrap_or_else(|error| {
        tracing::warn!("config: {}", crate::private::scrub(error));
        Config::default()
    });
    whole_link(&mut config);
    apply_env(&mut config, env_value);
    config
}

/// Applies `update` to what is on disk (never to the env-merged config, so
/// overrides are never written back) and writes it with mode 0600 in a 0700 dir. A file that
/// cannot be read stays as it is, and the save fails.
pub async fn save_config(update: impl FnOnce(&mut Config) + Send) -> anyhow::Result<Config> {
    // Each save reads the file first, so two at once would lose the earlier one's change.
    static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _saving = SAVING.lock().await;
    save_config_at(&config_file(), update).await
}

async fn save_config_at(file: &Path, update: impl FnOnce(&mut Config) + Send) -> anyhow::Result<Config> {
    let mut config = read_stored_config(file).await?;
    update(&mut config);
    let mut bytes = serde_json::to_vec_pretty(&config)?;
    bytes.push(b'\n');
    let file = file.to_owned();
    tokio::task::spawn_blocking(move || write_private(&file, &bytes)).await??;
    Ok(config)
}

fn write_private(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = file.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
    }
    let temp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&temp)?;
    out.write_all(bytes)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&temp, file)?;
    #[cfg(unix)]
    if let Some(dir) = file.parent() {
        // The file is saved by now, only not yet proof against a power cut.
        if let Err(error) = std::fs::File::open(dir).and_then(|dir| dir.sync_all()) {
            tracing::warn!("config: saved, its folder not synced: {}", crate::private::scrub(error));
        }
    }
    Ok(())
}

pub async fn ensure_cache_dirs() -> anyhow::Result<()> {
    tokio::fs::create_dir_all(attachments_dir()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_overrides_the_file() {
        let mut config = Config::default();
        let env = |name: &str| -> Option<String> {
            match name {
                "MESSAGES_SERVER_URL" => Some("http://mac:1234".into()),
                "MESSAGES_SERVER_PASSWORD" => Some("pw".into()),
                "MESSAGES_DEMO" => Some("1".into()),
                "MESSAGES_CANARYLLM_KEY" => Some("key".into()),
                _ => None,
            }
        };
        config.canaryllm = Some(CanaryLlmConfig { api_key: "old".into(), model: Some("m".into()), language: None });
        apply_env(&mut config, env);
        assert_eq!(config.server, Some(ServerConfig { url: "http://mac:1234".into(), password: "pw".into() }));
        assert!(config.demo);
        assert_eq!(
            config.canaryllm.as_ref().map(|c| (c.api_key.as_str(), c.model.as_deref())),
            Some(("key", Some("m")))
        );
        assert!(config.agent.is_none());
    }

    #[test]
    fn a_pairing_link_in_the_environment_is_url_and_password() {
        let secret = format!("t0ken.{}", "ab".repeat(32));
        let mut config = Config::default();
        apply_env(&mut config, |name| {
            (name == "MESSAGES_SERVER_URL").then(|| format!("petrel://mac.example:7337/#{secret}"))
        });
        let linked = Some(ServerConfig { url: "petrel://mac.example:7337".into(), password: secret });
        assert_eq!(config.server, linked);
        apply_env(&mut config, |name| (name == "MESSAGES_SERVER_URL").then(|| "http://mac:1234".into()));
        assert_eq!(config.server, linked);
        config.server = linked
            .as_ref()
            .map(|kept| ServerConfig { url: format!("{}/#{}", kept.url, kept.password), password: String::new() });
        whole_link(&mut config);
        assert_eq!(config.server, linked);
    }

    #[tokio::test]
    async fn reaction_counts_are_there_after_a_restart_and_never_go_down() {
        let dir = std::env::temp_dir().join(format!("messages-reactions-{}-{}", std::process::id(), fastrand::u64(..)));
        let file = dir.join("config.json");
        let counts = |likes: u32, fires: u32| HashMap::from([("👍".to_owned(), likes), ("🔥".to_owned(), fires)]);
        save_config_at(&file, |config| config.keep_reaction_counts(counts(3, 1))).await.unwrap();
        save_config_at(&file, |config| config.keep_reaction_counts(counts(2, 2))).await.unwrap();
        assert_eq!(read_stored_config(&file).await.unwrap().reaction_counts, counts(3, 2));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn saves_into_the_file_as_it_is_and_keeps_unknown_keys() {
        let dir = std::env::temp_dir().join(format!("messages-config-{}-{}", std::process::id(), fastrand::u64(..)));
        let file = dir.join("config.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, br#"{"server":{"url":"u","password":"p"},"notifications":false,"future":{"x":1}}"#)
            .unwrap();
        let saved = save_config_at(&file, |config| config.font = Some("Inter".into())).await.unwrap();
        assert_eq!(saved.font.as_deref(), Some("Inter"));
        let text = std::fs::read_to_string(&file).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["future"]["x"], 1);
        assert_eq!(value["notifications"], false);
        assert_eq!(value["server"]["url"], "u");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_that_cannot_be_synced_does_not_fail_the_save() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("messages-unsynced-{}-{}", std::process::id(), fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let mode = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        // Files can be made and renamed in it, and it cannot be opened, except by root.
        mode(0o300);
        let saved = save_config_at(&dir.join("config.json"), |config| config.font = Some("Inter".into())).await;
        mode(0o700);
        assert_eq!(saved.unwrap().font.as_deref(), Some("Inter"));
        assert_eq!(read_stored_config(&dir.join("config.json")).await.unwrap().font.as_deref(), Some("Inter"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_is_never_written_over() {
        let dir = std::env::temp_dir().join(format!("messages-broken-{}-{}", std::process::id(), fastrand::u64(..)));
        let file = dir.join("config.json");
        std::fs::create_dir_all(&dir).unwrap();
        for broken in [&br#"{"server":{"url":"u","password":"hunter2"},"#[..], br#"{"server":"hunter2"}"#, b""] {
            std::fs::write(&file, broken).unwrap();
            let error =
                save_config_at(&file, |config| config.font = Some("Inter".into())).await.unwrap_err().to_string();
            assert!(error.contains("config.json") && !error.contains("hunter2"), "{error}");
            assert_eq!(std::fs::read(&file).unwrap(), broken);
        }
        // Not a file at all, so reading it fails for another reason than that there is none.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(save_config_at(&file, |_| {}).await.is_err());
        assert!(file.is_dir());
        std::fs::remove_dir_all(&dir).ok();
    }
}
