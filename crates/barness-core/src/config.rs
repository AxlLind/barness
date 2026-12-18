use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{path}: {source}")]
    Syntax {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("sandbox folder {0} must be absolute or start with ~/")]
    RelativeFolder(PathBuf),
    #[error("sandbox memory {0:?} must be a number followed by M or G, such as \"8G\"")]
    Memory(String),
    #[error("sandbox max_command_seconds must be at least 1")]
    NoCommandTime,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub system_prompt: String,
    pub model: ModelConfig,
    pub sandbox: SandboxConfig,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    pub base_url: String,
    pub name: String,
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub read_only: Vec<PathBuf>,
    pub path: Vec<PathBuf>,
    pub memory: String,
    pub max_command_seconds: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            system_prompt: include_str!("system_prompt.md").into(),
            model: ModelConfig::default(),
            sandbox: SandboxConfig::default(),
        }
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8000/v1".into(),
            name: "qwen3.5-4b".into(),
            temperature: None,
        }
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            read_only: Vec::new(),
            path: Vec::new(),
            memory: "8G".into(),
            max_command_seconds: 3600,
        }
    }
}

impl Config {
    pub fn load(home: &Path) -> Result<Self, ConfigError> {
        let directory = home.join(".config/barness");
        let path = directory.join("config.toml");
        let mut config = match read_optional(&path)? {
            Some(text) => Self::parse(&text, &path, home)?,
            None => Self::default(),
        };
        if let Some(instructions) = read_optional(&directory.join("AGENTS.md"))? {
            config.system_prompt.push_str(&format!(
                "\n\n<user_instructions>\nThese are the user's own rules for every project. \
                 Follow them.\n\n{instructions}\n</user_instructions>\n"
            ));
        }
        Ok(config)
    }

    fn parse(text: &str, path: &Path, home: &Path) -> Result<Self, ConfigError> {
        let mut config: Self = toml::from_str(text).map_err(|source| ConfigError::Syntax {
            path: path.into(),
            source,
        })?;
        let SandboxConfig {
            read_only,
            path: folders,
            memory,
            max_command_seconds,
        } = &mut config.sandbox;
        for folder in read_only.iter_mut().chain(folders) {
            if let Ok(inside_home) = folder.strip_prefix("~") {
                *folder = home.join(inside_home);
            }
            if !folder.is_absolute() {
                return Err(ConfigError::RelativeFolder(folder.clone()));
            }
        }
        let amount = memory.strip_suffix(['M', 'G']).unwrap_or_default();
        if !amount.parse::<u32>().is_ok_and(|amount| amount > 0) {
            return Err(ConfigError::Memory(memory.clone()));
        }
        if *max_command_seconds == 0 {
            return Err(ConfigError::NoCommandTime);
        }
        Ok(config)
    }
}

fn read_optional(path: &Path) -> Result<Option<String>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Read {
            path: path.into(),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, Path::new("config.toml"), Path::new("/home/me"))
    }

    #[test]
    fn everything_is_optional() {
        assert_eq!(parse("").unwrap(), Config::default());
        let config = parse("[model]\nname = \"other\"").unwrap();
        assert_eq!(config.model.name, "other");
        assert_eq!(config.model.base_url, ModelConfig::default().base_url);
        let missing = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(missing.path()).unwrap(), Config::default());
    }

    #[test]
    fn global_instructions_are_added_to_the_system_prompt() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".config/barness");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("AGENTS.md"), "use tabs").unwrap();
        let prompt = Config::load(home.path()).unwrap().system_prompt;
        assert!(prompt.starts_with(&Config::default().system_prompt));
        assert!(prompt.contains("use tabs"));

        fs::write(directory.join("config.toml"), "system_prompt = \"mine\"").unwrap();
        let prompt = Config::load(home.path()).unwrap().system_prompt;
        assert!(prompt.starts_with("mine") && prompt.contains("use tabs"));
    }

    #[test]
    fn home_is_expanded_in_folders() {
        let config = parse("[sandbox]\nread_only = [\"~/.tool\", \"/opt\"]").unwrap();
        assert_eq!(
            config.sandbox.read_only,
            [Path::new("/home/me/.tool"), Path::new("/opt")]
        );
    }

    #[test]
    fn mistakes_are_reported() {
        for (text, expected) in [
            ("[model]\nnaem = \"x\"", "naem"),
            ("[sandbox]\npath = [\"bin\"]", "bin"),
            ("[sandbox]\nmemory = \"lots\"", "lots"),
            ("[sandbox]\nmemory = \"0G\"", "0G"),
            ("[sandbox]\nmax_command_seconds = 0", "max_command_seconds"),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
}
