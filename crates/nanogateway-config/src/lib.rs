mod deep_merge;
mod literal_or_regex;

pub use literal_or_regex::LiteralOrRegex;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const DEFAULT_CONFIG_TOML: &str = include_str!("../builtin/defaults.toml");

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,
}

// SAFETY: `DEFAULT_CONFIG_TOML` is a static string embedded at compile time; validated by `test_builtin_defaults_valid`.
#[expect(clippy::expect_used)]
fn default_config() -> Config {
    toml::from_str(DEFAULT_CONFIG_TOML)
        .expect("Please open a bug report on GitHub: builtin `defaults.toml` is invalid")
}

// SAFETY: `DEFAULT_CONFIG_TOML` is a static string embedded at compile time; validated by `test_builtin_defaults_valid`.
#[expect(clippy::expect_used)]
fn default_config_value() -> toml::Value {
    toml::from_str(DEFAULT_CONFIG_TOML)
        .expect("Please open a bug report on GitHub: builtin `defaults.toml` is invalid")
}

impl Default for Config {
    fn default() -> Self {
        default_config()
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub hostname: String,
    #[serde(default = "default_allowlist")]
    pub model_allowlist: Vec<LiteralOrRegex>,
    #[serde(default)]
    pub model_denylist: Vec<LiteralOrRegex>,
    #[serde(default = "default_allowlist")]
    pub route_allowlist: Vec<LiteralOrRegex>,
    #[serde(default)]
    pub route_denylist: Vec<LiteralOrRegex>,
    #[serde(default = "default_use_tls")]
    pub use_tls: bool,
    #[serde(default = "default_allowlist")]
    pub workspace_allowlist: Vec<LiteralOrRegex>,
    #[serde(default)]
    pub workspace_denylist: Vec<LiteralOrRegex>,
}

fn default_allowlist() -> Vec<LiteralOrRegex> {
    vec![LiteralOrRegex::Regex(".*".to_owned())]
}

fn default_use_tls() -> bool {
    true
}

impl Config {
    pub fn from_file(path: &std::path::Path) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::ReadFile(path.to_path_buf(), e))?;
        let override_val: toml::Value =
            toml::from_str(&contents).map_err(|e| ConfigError::ParseToml(path.to_path_buf(), e))?;

        let mut base = default_config_value();
        deep_merge::deep_merge(&mut base, override_val);

        let config: Config = base
            .try_into()
            .map_err(|e| ConfigError::ParseToml(path.to_path_buf(), e))?;
        Ok(config)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file {0}: {1}")]
    ReadFile(std::path::PathBuf, std::io::Error),
    #[error("failed to parse config file {0}: {1}")]
    ParseToml(std::path::PathBuf, toml::de::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_builtin_defaults_valid() {
        let _config: Config = default_config();
        let _value: toml::Value = default_config_value();
    }

    #[test]
    fn test_config_from_file_good() {
        let file_toml = r#"
            [providers.openai]
            model_denylist = ["gpt-6", "gpt-5-preview"]

            [providers.anthropic]
            hostname = "api.anthropic.com"
            model_allowlist = ["claude-sonnet-4-20250514"]

            [providers.custom]
            hostname = "localhost:3000"
            model_allowlist = ["my-model"]
            model_denylist = ["my-model-deprecated"]
        "#;

        let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
        tmp.write_all(file_toml.as_bytes())
            .expect("write temp file");

        let config = Config::from_file(tmp.path()).expect("parse config");

        // OpenAI: hostname and allowlist kept from defaults, denylist overridden
        let openai = &config.providers["openai"];
        assert_eq!(openai.hostname, "api.openai.com");
        assert_eq!(
            openai.model_allowlist,
            vec![LiteralOrRegex::Regex(".*".into())]
        );
        assert_eq!(
            openai.model_denylist,
            vec![
                LiteralOrRegex::Literal("gpt-6".into()),
                LiteralOrRegex::Literal("gpt-5-preview".into())
            ]
        );

        // Anthropic: new provider, hostname set, allowlist set, denylist defaults to empty
        let anthropic = &config.providers["anthropic"];
        assert_eq!(anthropic.hostname, "api.anthropic.com");
        assert_eq!(
            anthropic.model_allowlist,
            vec![LiteralOrRegex::Literal("claude-sonnet-4-20250514".into())]
        );
        assert!(anthropic.model_denylist.is_empty());

        // Custom: new provider, all fields explicitly set
        let custom = &config.providers["custom"];
        assert_eq!(custom.hostname, "localhost:3000");
        assert_eq!(
            custom.model_allowlist,
            vec![LiteralOrRegex::Literal("my-model".into())]
        );
        assert_eq!(
            custom.model_denylist,
            vec![LiteralOrRegex::Literal("my-model-deprecated".into())]
        );

        // Total provider count: 3 (openai default + 2 new)
        assert_eq!(config.providers.len(), 3);
    }

    fn write_temp_config(content: &str) -> tempfile::NamedTempFile {
        let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
        tmp.write_all(content.as_bytes()).expect("write temp file");
        tmp
    }

    #[test]
    fn test_config_from_file_good_with_regex_patterns() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            model_allowlist = ["regex::^gpt-4.*", "gpt-3.5-turbo"]
            model_denylist = ["regex::.*-preview$"]
            "#,
        );

        let config = Config::from_file(tmp.path()).expect("parse config");
        let openai = &config.providers["openai"];
        assert_eq!(
            openai.model_allowlist,
            vec![
                LiteralOrRegex::Regex("^gpt-4.*".into()),
                LiteralOrRegex::Literal("gpt-3.5-turbo".into()),
            ]
        );
        assert_eq!(
            openai.model_denylist,
            vec![LiteralOrRegex::Regex(".*-preview$".into())]
        );
    }

    #[test]
    fn test_config_from_file_bad_missing_hostname() {
        let tmp = write_temp_config(
            r#"
            [providers.new_provider]
            model_allowlist = ["my-model"]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("hostname"),
            "expected error about missing hostname, got: {err}"
        );
    }

    #[test]
    fn test_config_from_file_bad_invalid_toml() {
        let tmp = write_temp_config("this is not [valid toml");
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_wrong_type_hostname() {
        let tmp = write_temp_config(
            r#"
            [providers.bad]
            hostname = 12345
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_wrong_type_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            model_allowlist = "not-an-array"
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_nonexistent_file() {
        let path = std::path::Path::new("/tmp/nonexistent_nanogateway_config.toml");
        let err = Config::from_file(path).unwrap_err();
        assert!(matches!(err, ConfigError::ReadFile(..)));
    }

    #[test]
    fn test_config_from_file_bad_unknown_field() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            not_a_real_field = "surprise"
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_unknown_top_level_field() {
        let tmp = write_temp_config(
            r#"
            [provider.openai]
            hostname = "api.openai.com"
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }
}
