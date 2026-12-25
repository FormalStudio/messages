//! What the user sets: `config.toml` in the app's config directory, `MESSAGES_*` environment
//! variables over it, and `programs.messages.settings` from Nix (the module is generated from
//! this struct, see `nix/settings-options.nix`). Secrets stay out of it: the server password,
//! the agent token and the API keys live in `config.json` or come from the environment, so a
//! Nix store path never holds them.

use messages_core::agent::AgentConfig;
use messages_core::config::{Config, ServerConfig};
use messages_core::petrel::{is_petrel, split_link};
use nd::prelude::*;
use nd_settings::{Options, Settings, SettingsHandle};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const AGENT_TOKEN_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Settings, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MessagesSettings {
    /// The BlueBubbles server on your Mac, for example `http://192.168.1.20:1234`, or a Petrel
    /// one, for example `petrel://192.168.1.20:7337`. The password, or the part of the pairing
    /// link after `/#`, comes from `config.json` or `MESSAGES_SERVER_PASSWORD`.
    pub server_url: String,
    /// Show a notification for messages that arrive while Messages is in the background.
    pub notifications: bool,
    /// Keep an item in the menu bar or tray with the unread count.
    pub tray: bool,
    /// Run on the built-in fixtures instead of a server.
    #[settings(reload = "restart")]
    pub demo: bool,
    /// The Mac agent for Find My and shared pins, for example `http://192.168.1.20:1236`. Its
    /// token comes from `agent_token_file`, `config.json` or `MESSAGES_AGENT_TOKEN`.
    pub agent_url: String,
    /// A file that holds the Mac agent's token, for a secret manager that writes it. It wins over
    /// the other two.
    pub agent_token_file: String,
    /// CanaryLLM model for summaries, translations and transcripts, as `provider/model`. Empty
    /// uses the default.
    pub assistant_model: String,
    /// Language translations go into. Empty follows the system language.
    pub translate_to: String,
}

impl Default for MessagesSettings {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            notifications: true,
            tray: true,
            demo: false,
            agent_url: String::new(),
            agent_token_file: String::new(),
            assistant_model: String::new(),
            translate_to: String::new(),
        }
    }
}

impl MessagesSettings {
    /// The core's config with these settings over what `config.json` and the environment hold.
    /// A server needs both halves: the address from here, the password from the file or env.
    /// So does the agent, and without a token it stays off for the reason that comes second.
    pub fn apply_to(&self, mut config: Config) -> (Config, Option<String>) {
        config.demo |= self.demo;
        config.notifications = self.notifications;
        let url = self.server_url.trim().trim_end_matches('/');
        if let Some(server) = split_link(url) {
            config.server = Some(server);
        } else if !url.is_empty() {
            // The secret of one kind of server is none of the other's business.
            let stored = config.server.take().filter(|server| is_petrel(&server.url) == is_petrel(url));
            let password = stored.map(|server| server.password).unwrap_or_default();
            config.server = Some(ServerConfig { url: url.to_owned(), password });
        }
        let agent = self.agent_url.trim().trim_end_matches('/');
        let stored = config.agent.take();
        let url = if agent.is_empty() { stored.as_ref().map_or("", |agent| &agent.url) } else { agent };
        let mut problem = None;
        if !url.is_empty() {
            let token = self.agent_token().unwrap_or_else(|| {
                let token = stored.as_ref().map(|agent| agent.token.clone()).filter(|token| !token.is_empty());
                token.ok_or_else(|| "no token is set for it".to_owned())
            });
            match token {
                Ok(token) => config.agent = Some(AgentConfig { url: url.to_owned(), token }),
                Err(error) => {
                    tracing::warn!("the Mac agent is off: {}", messages_core::private::scrub(&error));
                    problem = Some(format!("The Mac agent is off: {error}."));
                }
            }
        }
        if let Some(llm) = config.canaryllm.as_mut() {
            if !self.assistant_model.is_empty() {
                llm.model = Some(self.assistant_model.clone());
            }
            if !self.translate_to.is_empty() {
                llm.language = Some(self.translate_to.clone());
            }
        }
        (config, problem)
    }

    /// The token in `agent_token_file`, None when no file is named. A file that is
    /// named and has none is an error: another token would be one nobody asked for.
    fn agent_token(&self) -> Option<Result<String, String>> {
        let file = self.agent_token_file.trim();
        (!file.is_empty()).then(|| read_secret(file).map_err(|error| format!("{file} {error}")))
    }
}

/// The file can be a link, as a secret manager leaves one. All that counts is what it opens.
fn read_secret(file: &str) -> Result<String, String> {
    let unreadable = |error: std::io::Error| format!("cannot be read ({error})");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Opening a pipe would wait for whoever writes to it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, rustix::fs::OFlags::NONBLOCK.bits() as i32);
    let mut opened = options.open(file).map_err(unreadable)?;
    let metadata = opened.metadata().map_err(unreadable)?;
    if !metadata.is_file() {
        return Err("is not a regular file".to_owned());
    }
    #[cfg(unix)]
    only_mine(&metadata, rustix::process::geteuid().as_raw())?;
    let mut secret = String::new();
    std::io::Read::read_to_string(&mut opened, &mut secret).map_err(unreadable)?;
    let secret = secret.trim();
    if secret.is_empty() { Err("is empty".to_owned()) } else { Ok(secret.to_owned()) }
}

#[cfg(unix)]
fn only_mine(file: &std::fs::Metadata, me: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if file.uid() != me {
        return Err("belongs to another user".to_owned());
    }
    if file.mode() & 0o077 != 0 {
        return Err("is open to others, make it private (chmod 600)".to_owned());
    }
    Ok(())
}

/// Why the Mac agent is off although it is set up, for the settings window.
#[derive(Default)]
pub struct AgentProblem(pub Option<String>);

pub fn agent_problem(cx: &App) -> Option<String> {
    cx.try_global::<AgentProblem>().and_then(|problem| problem.0.clone())
}

/// The settings every view reads, and the handle the settings form writes through.
pub struct SettingsSource(pub SettingsHandle<MessagesSettings>);

/// `MESSAGES_DEMO=1`, read before anything else so a demo run never takes the instance lock.
pub fn demo_requested() -> bool {
    std::env::var("MESSAGES_DEMO").is_ok_and(|v| v == "1" || v == "true")
}

pub fn options() -> Options {
    Options::new("messages")
}

/// Loads the settings (defaults when the files do not parse), offers them to the settings
/// form, and re-reads the files when they change on disk.
pub fn install(cx: &mut App) {
    let handle = match SettingsHandle::<MessagesSettings>::load(options()) {
        Ok(handle) => handle,
        Err(error) => {
            tracing::warn!("settings: {}", messages_core::private::scrub(error));
            let empty = tempdir_options();
            SettingsHandle::load(empty).expect("default settings load")
        }
    };
    nd::components::forms::settings::provide(cx, handle.clone());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let again = tx.clone();
    handle.on_event(move |_| {
        let _ = tx.send(());
    });
    let watch = handle.watch();
    watch_agent_token(handle.clone(), again);
    cx.set_global(SettingsSource(handle));
    cx.set_global(SettingsWatch(watch.ok()));
    crate::rt::pump(rx, |(), cx| crate::root::settings_changed(cx));
}

/// A secret manager can write the token after the app is up, or put another one in its place.
fn watch_agent_token(handle: SettingsHandle<MessagesSettings>, changed: tokio::sync::mpsc::UnboundedSender<()>) {
    crate::rt::detach(async move {
        let mut known = handle.get().agent_token();
        while !changed.is_closed() {
            tokio::time::sleep(AGENT_TOKEN_EVERY).await;
            let token = handle.get().agent_token();
            if token != known {
                known = token;
                let _ = changed.send(());
            }
        }
    });
}

struct SettingsWatch(#[allow(dead_code)] Option<nd_settings::WatchGuard>);

/// Settings in a directory nothing else uses, for when the real files are broken.
fn tempdir_options() -> Options {
    let dir = std::env::temp_dir().join(format!("messages-settings-{}", std::process::id()));
    Options::new("messages").paths(nd_settings::Paths::in_dir(&dir))
}

pub fn get(cx: &App) -> std::sync::Arc<MessagesSettings> {
    match cx.try_global::<SettingsSource>() {
        Some(source) => source.0.get(),
        None => std::sync::Arc::new(MessagesSettings::default()),
    }
}

pub fn handle(cx: &App) -> Option<SettingsHandle<MessagesSettings>> {
    cx.try_global::<SettingsSource>().map(|s| s.0.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_fill_in_the_config_without_dropping_secrets() {
        let mut config = Config {
            server: Some(ServerConfig { url: "http://old:1".into(), password: "pw".into() }),
            ..Config::default()
        };
        config.canaryllm =
            Some(messages_core::config::CanaryLlmConfig { api_key: "k".into(), model: None, language: None });
        let settings = MessagesSettings {
            server_url: "http://mac:1234/".into(),
            notifications: false,
            assistant_model: "openai/gpt-5".into(),
            ..MessagesSettings::default()
        };
        let (config, _) = settings.apply_to(config);
        assert_eq!(config.server, Some(ServerConfig { url: "http://mac:1234".into(), password: "pw".into() }));
        assert!(!config.notifications);
        assert_eq!(config.canaryllm.and_then(|c| c.model).as_deref(), Some("openai/gpt-5"));
    }

    #[test]
    fn a_pairing_link_brings_its_secret_and_no_other_server_gets_it() {
        let secret = format!("t0ken.{}", "ab".repeat(32));
        let server = |url: &str, password: &str| Some(ServerConfig { url: url.into(), password: password.into() });
        let applied = |url: &str, stored| {
            let settings = MessagesSettings { server_url: url.into(), ..MessagesSettings::default() };
            settings.apply_to(Config { server: stored, ..Config::default() }).0.server
        };
        let linked = server("petrel://mac.example:7337", &secret);
        assert_eq!(applied(&format!("petrel://mac.example:7337/#{secret}"), server("http://old:1", "pw")), linked);
        assert_eq!(applied("petrel://mac.example:7337", linked.clone()), linked);
        assert_eq!(applied("http://mac:1234", linked), server("http://mac:1234", ""));
        assert_eq!(
            applied("petrel://mac.example:7337", server("http://old:1", "pw")),
            server("petrel://mac.example:7337", "")
        );
    }

    #[test]
    fn the_agent_token_comes_from_its_file_when_there_is_one() {
        let file = std::env::temp_dir().join(format!("messages-agent-token-{}", std::process::id()));
        let settings = MessagesSettings {
            agent_url: "http://mac:1236/".into(),
            agent_token_file: file.to_string_lossy().into_owned(),
            ..MessagesSettings::default()
        };
        let stored = || Config {
            agent: Some(AgentConfig { url: "http://old:1".into(), token: "stored".into() }),
            ..Config::default()
        };
        let agent = |url: &str, token: &str| (Some(AgentConfig { url: url.into(), token: token.into() }), None);
        let applied = |settings: &MessagesSettings, config| {
            let (config, problem) = settings.apply_to(config);
            (config.agent, problem)
        };
        let off = |settings: &MessagesSettings, why: &str| {
            let (agent, problem) = applied(settings, stored());
            assert_eq!(agent, None, "{why}");
            assert!(problem.as_ref().is_some_and(|problem| problem.contains(why)), "{problem:?}");
        };
        off(&settings, "cannot be read");
        write_secret(&file, "\n");
        off(&settings, "is empty");
        write_secret(&file, "from-the-file\n");
        assert_eq!(applied(&settings, stored()), agent("http://mac:1236", "from-the-file"));
        assert_eq!(applied(&settings, Config::default()), agent("http://mac:1236", "from-the-file"));
        let elsewhere = MessagesSettings { agent_url: String::new(), ..settings.clone() };
        assert_eq!(applied(&elsewhere, stored()), agent("http://old:1", "from-the-file"));
        assert_eq!(applied(&elsewhere, Config::default()), (None, None));
        std::fs::remove_file(&file).ok();

        let inline = MessagesSettings { agent_token_file: String::new(), ..settings };
        assert_eq!(applied(&inline, stored()), agent("http://mac:1236", "stored"));
        let (agent, problem) = applied(&inline, Config::default());
        assert!(agent.is_none() && problem.is_some());
    }

    fn write_secret(file: &std::path::Path, secret: &str) {
        std::fs::remove_file(file).ok();
        std::fs::write(file, secret).expect("write token");
        set_mode(file, 0o600);
    }

    fn set_mode(file: &std::path::Path, mode: u32) {
        #[cfg(unix)]
        std::fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(mode)).expect("set the mode");
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_is_a_file_of_mine_that_nobody_else_reads() {
        let dir = std::env::temp_dir().join(format!("messages-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("make a directory");
        let (file, link, pipe) = (dir.join("secret"), dir.join("link"), dir.join("pipe"));
        let read = |file: &std::path::Path| read_secret(&file.to_string_lossy());
        write_secret(&file, "secret\n");
        std::os::unix::fs::symlink(&file, &link).expect("link to it");
        for path in [&file, &link] {
            assert_eq!(read(path), Ok("secret".to_owned()));
            for mode in [0o644, 0o640, 0o660, 0o602] {
                set_mode(&file, mode);
                assert!(read(path).is_err_and(|error| error.contains("open to others")), "{mode:o}");
            }
            set_mode(&file, 0o400);
            assert_eq!(read(path), Ok("secret".to_owned()));
        }
        let (metadata, me) = (std::fs::metadata(&file).expect("stat"), rustix::process::geteuid().as_raw());
        assert_eq!(only_mine(&metadata, me), Ok(()));
        assert!(only_mine(&metadata, me + 1).is_err_and(|error| error.contains("another user")));

        assert!(read_secret("/dev/null").is_err_and(|error| error.contains("regular file")));
        assert!(read(&dir).is_err_and(|error| error.contains("regular file")));
        let made = std::process::Command::new("mkfifo").arg("-m").arg("600").arg(&pipe).status().expect("run mkfifo");
        assert!(made.success());
        assert!(read(&pipe).is_err_and(|error| error.contains("regular file")));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The committed schema and the Nix options generated from it match this struct. Run with
    /// `MESSAGES_WRITE_SCHEMA=1` to rewrite both after changing a field.
    #[test]
    fn nix_options_are_generated_from_the_settings() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../nix");
        let schema = nd_settings::schema_json::<MessagesSettings>();
        let schema_text = format!("{}\n", serde_json::to_string_pretty(&schema).expect("schema serializes"));
        let module = nd_settings::nix::options_module(&schema);
        if std::env::var_os("MESSAGES_WRITE_SCHEMA").is_some() {
            std::fs::write(root.join("settings.schema.json"), &schema_text).expect("write schema");
            std::fs::write(root.join("settings-options.nix"), &module).expect("write options");
        }
        let on_disk = std::fs::read_to_string(root.join("settings.schema.json")).unwrap_or_default();
        assert_eq!(on_disk, schema_text, "nix/settings.schema.json is stale: MESSAGES_WRITE_SCHEMA=1 cargo test");
        let on_disk = std::fs::read_to_string(root.join("settings-options.nix")).unwrap_or_default();
        assert_eq!(on_disk, module, "nix/settings-options.nix is stale: MESSAGES_WRITE_SCHEMA=1 cargo test");
    }

    /// `fspec.star` at the repo root, the fspec module, comes from the same schema. Run with
    /// `MESSAGES_WRITE_SCHEMA=1` to rewrite it.
    #[test]
    fn fspec_module_is_generated_from_the_settings() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fspec.star");
        let app = nd_settings::fspec::App::new("messages", "https://github.com/FormalStudio/messages")
            .display_name("Messages");
        let module = nd_settings::fspec::star_module(&app, &nd_settings::schema_json::<MessagesSettings>());
        if std::env::var_os("MESSAGES_WRITE_SCHEMA").is_some() {
            std::fs::write(&path, &module).expect("write fspec.star");
        }
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(on_disk, module, "fspec.star is stale: MESSAGES_WRITE_SCHEMA=1 cargo test");
    }
}
