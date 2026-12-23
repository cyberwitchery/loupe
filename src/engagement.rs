//! The engagement file: what is examined, by which model, and where target content may be sent.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::mcp;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    name: String,
    target: PathBuf,
    allowed_hosts: Vec<String>,
    model: Model,
    exec: Option<Exec>,
    #[serde(default)]
    mcp: BTreeMap<String, mcp::Config>,
}

/// Lets the model run commands in a container. Without it there is no exec tool.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exec {
    /// A local docker image with a shell and whatever tools the engagement needs.
    pub image: String,
    /// Seconds a command may run.
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// A docker runtime such as gvisor's runsc, for a stronger boundary than docker's default.
    pub runtime: Option<String>,
    /// Docker networks the container may reach, with a note per network that goes to the model. loupe does not create
    /// them; an internal network keeps the container to the local environment.
    #[serde(default)]
    pub networks: BTreeMap<String, String>,
}

fn default_timeout() -> u64 {
    600
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub provider: ProviderKind,
    pub url: Url,
    pub name: String,
    /// Context window in tokens, prompt and answer together.
    #[serde(default)]
    pub context: usize,
    /// The environment variable that holds the api key.
    #[serde(default)]
    pub key_env: String,
    /// How much the model thinks. Without it, the model's own default applies.
    pub effort: Option<Effort>,
    /// Tokens a session may use. Cached ones count a tenth, about as they are priced.
    pub session_tokens: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Ollama,
    Anthropic,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Model {
    /// Fills in what the file leaves out, and refuses what the provider has no use for.
    fn settle(&mut self) -> Result<()> {
        let context = match self.provider {
            ProviderKind::Ollama => {
                ensure!(
                    self.key_env.is_empty() && self.effort.is_none(),
                    "ollama takes no model.key_env or model.effort"
                );
                32_768
            }
            ProviderKind::Anthropic => {
                if self.key_env.is_empty() {
                    self.key_env = "ANTHROPIC_API_KEY".into();
                }
                let local = matches!(self.url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
                ensure!(self.url.scheme() == "https" || local, "model.url must be https, since the api key goes there");
                self.session_tokens.get_or_insert(1_000_000);
                200_000
            }
        };
        ensure!(self.session_tokens != Some(0), "model.session_tokens must be more than 0");
        if self.context == 0 {
            self.context = context;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Engagement {
    pub name: String,
    /// Canonical path of the code under examination.
    pub target: PathBuf,
    /// Directory of the engagement file; logs go below it.
    pub dir: PathBuf,
    pub model: Model,
    pub exec: Option<Exec>,
    pub mcp: BTreeMap<String, mcp::Config>,
}

impl Engagement {
    pub fn load(path: &Path) -> Result<Self> {
        let path = path.canonicalize().with_context(|| format!("cannot open {}", path.display()))?;
        let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut file: File = toml::from_str(&text).with_context(|| format!("{} is not valid", path.display()))?;
        let dir = path.parent().context("engagement file has no directory")?.to_path_buf();
        let target = dir.join(&file.target);
        let target = target.canonicalize().with_context(|| format!("cannot open target {}", target.display()))?;

        ensure!(target.is_dir(), "target {} is not a directory", target.display());
        // Otherwise the target could supply its own policy, and the model could read the logs.
        ensure!(!dir.starts_with(&target), "keep the engagement file outside the target");
        ensure!(
            !file.name.is_empty() && file.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "engagement name may only contain letters, digits, - and _"
        );
        file.model.settle()?;
        ensure!(file.model.context >= 4096, "model.context must be at least 4096");
        ensure!(matches!(file.model.url.scheme(), "http" | "https"), "model.url must be http or https");
        let host = file.model.url.host_str().context("model.url has no host")?;
        if !file.allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
            bail!("{host} is not in allowed_hosts, so target content may not be sent there");
        }
        Ok(Self { name: file.name, target, dir, model: file.model, exec: file.exec, mcp: file.mcp })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(allowed: &str, target: &str, file: &str) -> Result<Engagement> {
        load_model(allowed, target, file, "provider = \"ollama\"\nurl = \"http://10.0.0.1:11434\"")
    }

    fn load_model(allowed: &str, target: &str, file: &str, model: &str) -> Result<Engagement> {
        let tmp = tempfile::tempdir()?;
        std::fs::create_dir(tmp.path().join("code"))?;
        let path = tmp.path().join(file);
        std::fs::write(
            &path,
            format!(
                "name = \"acme\"\ntarget = \"{target}\"\nallowed_hosts = [{allowed}]\n\
                 [model]\n{model}\nname = \"m\"\n"
            ),
        )?;
        Engagement::load(&path)
    }

    #[test]
    fn target_is_relative_to_the_file() {
        let e = load("\"10.0.0.1\"", "code", "e.toml").unwrap();
        assert!(e.target.ends_with("code"));
        assert_eq!(e.model.context, 32_768);
    }

    #[test]
    fn an_api_key_needs_https() {
        let load = |url: &str| {
            load_model("\"10.0.0.1\"", "code", "e.toml", &format!("provider = \"anthropic\"\nurl = \"{url}\""))
        };
        let e = load("http://10.0.0.1").unwrap_err();
        assert!(e.to_string().contains("must be https"), "{e}");
        let model = load("https://10.0.0.1").unwrap().model;
        assert_eq!((model.key_env.as_str(), model.context), ("ANTHROPIC_API_KEY", 200_000));
        assert_eq!(model.session_tokens, Some(1_000_000));
    }

    #[test]
    fn refuses_a_host_that_is_not_allowed() {
        let e = load("\"localhost\"", "code", "e.toml").unwrap_err();
        assert!(e.to_string().contains("not in allowed_hosts"), "{e}");
    }

    #[test]
    fn refuses_an_engagement_file_inside_the_target() {
        let e = load("\"10.0.0.1\"", ".", "code/e.toml").unwrap_err();
        assert!(e.to_string().contains("outside the target"), "{e}");
    }

    #[test]
    fn exec_takes_networks_with_a_note() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("code")).unwrap();
        let path = tmp.path().join("e.toml");
        std::fs::write(
            &path,
            "name = \"acme\"\ntarget = \"code\"\nallowed_hosts = [\"10.0.0.1\"]\n\
             [model]\nprovider = \"ollama\"\nurl = \"http://10.0.0.1:11434\"\nname = \"m\"\n\
             [exec]\nimage = \"loupe\"\n[exec.networks]\nplayground = \"the app on :8080\"\n",
        )
        .unwrap();
        let networks = Engagement::load(&path).unwrap().exec.unwrap().networks;
        assert_eq!(networks.get("playground").map(String::as_str), Some("the app on :8080"));
        // Without the section there are no networks, and commands get none.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("code")).unwrap();
        let path = tmp.path().join("e.toml");
        std::fs::write(
            &path,
            "name = \"acme\"\ntarget = \"code\"\nallowed_hosts = [\"10.0.0.1\"]\n\
             [model]\nprovider = \"ollama\"\nurl = \"http://10.0.0.1:11434\"\nname = \"m\"\n[exec]\nimage = \"loupe\"\n",
        )
        .unwrap();
        assert!(Engagement::load(&path).unwrap().exec.unwrap().networks.is_empty());
    }
}
