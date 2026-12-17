//! Load available LLM providers and models from `ante catalog`.

use std::{path::Path, process::Command};

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEntry {
    pub id: String,
    pub display_name: String,
    pub models: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawCatalog {
    #[serde(default)]
    providers: Vec<RawProvider>,
}

#[derive(Debug, Deserialize)]
struct RawProvider {
    id: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    preferred_models: Vec<RawModel>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    id: String,
}

/// Run `ante catalog` and parse its JSON output. Returns an empty list if the
/// command is unavailable or fails.
pub fn load_providers(executable: Option<&Path>) -> Vec<ProviderEntry> {
    let bin = executable.map(|p| p.as_os_str()).unwrap_or_else(|| "ante".as_ref());
    let Ok(output) = Command::new(bin).arg("catalog").output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return Vec::new();
    };
    parse_catalog_json(&text).unwrap_or_default()
}

pub fn parse_catalog_json(json_str: &str) -> Result<Vec<ProviderEntry>, serde_json::Error> {
    let raw: RawCatalog = serde_json::from_str(json_str)?;
    Ok(raw
        .providers
        .into_iter()
        .map(|p| ProviderEntry {
            display_name: if p.display_name.is_empty() { p.id.clone() } else { p.display_name },
            id: p.id,
            models: p.preferred_models.into_iter().map(|m| m.id).collect(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_providers_and_models() {
        let sample = r#"{
            "providers": [
                {
                    "id": "openai",
                    "display_name": "OpenAI",
                    "preferred_models": [
                        { "id": "gpt-6.3-astra" },
                        { "id": "gpt-6.2-sol" }
                    ]
                },
                {
                    "id": "custom",
                    "preferred_models": []
                }
            ]
        }"#;
        let providers = parse_catalog_json(sample).unwrap();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].id, "openai");
        assert_eq!(providers[0].display_name, "OpenAI");
        assert_eq!(providers[0].models, vec!["gpt-6.3-astra", "gpt-6.2-sol"]);
        assert_eq!(providers[1].display_name, "custom");
        assert!(providers[1].models.is_empty());
    }
}
