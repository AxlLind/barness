use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{path}, line {line}: {problem}")]
    Syntax {
        path: PathBuf,
        line: usize,
        problem: String,
    },
    #[error("sandbox folder {0} must be absolute or start with ~/")]
    RelativeFolder(PathBuf),
    #[error("sandbox memory {0:?} must be a number followed by M or G, such as \"8G\"")]
    Memory(String),
    #[error("default_model is {0:?}, but config.toml has no [[models]] with that name")]
    NoDefaultModel(String),
    #[error("model name {0:?} must be a single word")]
    ModelName(String),
    #[error("there are two models named {0:?}")]
    RepeatedModel(String),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub system_prompt: String,
    #[serde(skip)]
    pub user_instructions: Option<String>,
    pub default_model: String,
    pub models: Vec<ModelConfig>,
    pub sandbox: SandboxConfig,
}

#[derive(Clone, PartialEq, Deserialize)]
pub struct ApiKey(pub String);

impl fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("ApiKey(hidden)")
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub name: String,
    pub id: Option<String>,
    pub base_url: String,
    pub api_key: Option<ApiKey>,
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub read_only: Vec<PathBuf>,
    pub path: Vec<PathBuf>,
    pub memory: String,
}

impl Default for Config {
    fn default() -> Self {
        let model = ModelConfig::default();
        Self {
            system_prompt: include_str!("system_prompt.md").into(),
            user_instructions: None,
            default_model: model.name.clone(),
            models: vec![model],
            sandbox: SandboxConfig::default(),
        }
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            name: "qwen3.5-9b".into(),
            id: None,
            base_url: "http://127.0.0.1:8000/v1".into(),
            api_key: None,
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
        config.user_instructions = read_optional(&directory.join("AGENTS.md"))?;
        Ok(config)
    }

    fn parse(text: &str, path: &Path, home: &Path) -> Result<Self, ConfigError> {
        let mut config: Self = toml::from_str(text).map_err(|error| {
            let position = error.span().map_or(0, |span| span.start);
            ConfigError::Syntax {
                path: path.into(),
                line: text[..position].matches('\n').count() + 1,
                problem: error.message().into(),
            }
        })?;
        let SandboxConfig {
            read_only,
            path: folders,
            memory,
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
        check_models(&config.models, &config.default_model)?;
        Ok(config)
    }
}

fn check_models(models: &[ModelConfig], default: &str) -> Result<(), ConfigError> {
    let mut names = HashSet::new();
    for ModelConfig { name, .. } in models {
        if name.is_empty() || name.contains(char::is_whitespace) {
            return Err(ConfigError::ModelName(name.clone()));
        }
        if !names.insert(name.as_str()) {
            return Err(ConfigError::RepeatedModel(name.clone()));
        }
    }
    if !names.contains(default) {
        return Err(ConfigError::NoDefaultModel(default.into()));
    }
    Ok(())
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
        let missing = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(missing.path()).unwrap(), Config::default());
    }

    #[test]
    fn global_instructions_are_kept_apart_from_the_system_prompt() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".config/barness");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("AGENTS.md"), "use tabs").unwrap();
        let config = Config::load(home.path()).unwrap();
        assert_eq!(config.system_prompt, Config::default().system_prompt);
        assert_eq!(config.user_instructions.as_deref(), Some("use tabs"));

        fs::write(directory.join("config.toml"), "system_prompt = \"mine\"").unwrap();
        let config = Config::load(home.path()).unwrap();
        assert_eq!(config.system_prompt, "mine");
        assert_eq!(config.user_instructions.as_deref(), Some("use tabs"));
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
    fn several_models_can_be_listed() {
        let config = parse(
            "default_model = \"large\"\n\
             [[models]]\nname = \"small\"\nbase_url = \"http://a\"\n\
             [[models]]\nname = \"large\"\nid = \"org/large\"\nbase_url = \"http://b\"\napi_key = \"k\"",
        )
        .unwrap();
        assert_eq!(config.default_model, "large");
        let [small, large] = config.models.as_slice() else {
            panic!("{:?}", config.models);
        };
        assert_eq!((small.name.as_str(), &small.id), ("small", &None));
        assert_eq!(large.id.as_deref(), Some("org/large"));
        assert_eq!(large.api_key, Some(ApiKey("k".into())));
    }

    #[test]
    fn api_keys_are_never_shown() {
        for line in [
            "api_key = \"sk-SECRET",
            "api_key = sk-SECRET",
            "api_key = [\"sk-SECRET\"]",
            "api_kee = \"sk-SECRET\"",
        ] {
            let text = format!("[[models]]\nname = \"x\"\nbase_url = \"u\"\n{line}\n");
            let error = parse(&text).unwrap_err();
            let shown = format!("{error} {error:?}");
            assert!(!shown.contains("SECRET"), "{shown}");
            assert!(shown.contains("line 4"), "{shown}");
        }
        assert!(!format!("{:?}", ApiKey("sk-SECRET".into())).contains("SECRET"));
    }

    #[test]
    fn mistakes_are_reported() {
        let model = |name: &str| format!("[[models]]\nname = {name:?}\nbase_url = \"u\"\n");
        for (text, expected) in [
            (model("x"), "default_model is \"qwen3.5-9b\""),
            (model("two words"), "two words"),
            (model("x").repeat(2), "two models named \"x\""),
            (model("x") + "naem = 1", "naem"),
        ] {
            let error = parse(&text).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        for (text, expected) in [
            ("[sandbox]\npath = [\"bin\"]", "bin"),
            ("[sandbox]\nmemory = \"lots\"", "lots"),
            ("[sandbox]\nmemory = \"0G\"", "0G"),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
}
