//! Where an agent run's job may connect to (ADR-0001 D8, card_497ae4d54439).
//!
//! The job's container has no route out but the egress proxy of
//! [`rg_process::egress`], and the proxy connects only to the hosts on the
//! run's allowlist. This module writes that list, for both runners alike:
//!
//! - the instance itself, at the address the job is told to use
//!   (`PLOMBIR_SERVER_URL`): git, MCP and the API all go through it;
//! - the model API of the bot's preset;
//! - the package registries an agent installs its tools and the project's
//!   dependencies from ([`REGISTRIES`]);
//! - whatever the bot's owner adds on the profile.
//!
//! > The allowed hosts stay channels — a model API takes whatever is sent to
//! > it, a registry takes a package. The list takes away every other address.
//!
//! The proxy runs from the instance's own image, at this server's version
//! unless `[agents] egress_proxy_image` names another ([`proxy_image`]).

use std::sync::OnceLock;

pub use rg_process::egress::EgressPolicy;

use super::profile::{Preset, SavedProfile};

/// The package registries every run may reach: npm (which the presets install
/// their CLI from), PyPI, crates.io and the Go module proxy.
pub const REGISTRIES: &[&str] = &[
    "registry.npmjs.org",
    "pypi.org",
    "files.pythonhosted.org",
    "crates.io",
    "index.crates.io",
    "static.crates.io",
    "proxy.golang.org",
    "sum.golang.org",
];

/// The model API a preset's CLI talks to. A custom profile names its own on
/// the profile.
pub fn model_api(preset: Preset) -> &'static [&'static str] {
    match preset {
        Preset::ClaudeCode => &["api.anthropic.com"],
        Preset::Codex => &["api.openai.com"],
        Preset::Custom => &[],
    }
}

/// The allowlist entry of the instance at `server_url`: its host, with the
/// port when it is not the scheme's. `None` for a URL without a host.
fn instance_entry(server_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(server_url).ok()?;
    // An IPv6 host comes back in brackets, the way an entry writes it.
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// The instance's part of a run's allowlist for `preset`: itself, the model
/// API, the registries. What every run of such a bot may reach, before the
/// profile adds anything.
pub fn instance_allowlist(preset: Preset, server_url: Option<&str>) -> Vec<String> {
    let mut allow: Vec<String> = server_url.and_then(instance_entry).into_iter().collect();
    allow.extend(model_api(preset).iter().map(|host| host.to_string()));
    allow.extend(REGISTRIES.iter().map(|host| host.to_string()));
    allow
}

/// The network policy of a run of `saved`'s bot whose job reaches the
/// instance at `server_url`.
pub fn policy(preset: Preset, server_url: &str, saved: &SavedProfile) -> EgressPolicy {
    let mut allow = instance_allowlist(preset, Some(server_url));
    for entry in saved.egress_allow() {
        if !allow.contains(&entry) {
            allow.push(entry);
        }
    }
    EgressPolicy {
        allow,
        proxy_image: proxy_image(),
    }
}

static PROXY_IMAGE: OnceLock<String> = OnceLock::new();

/// The proxy image when the configuration names none: the instance's own
/// image at this build's version.
pub fn default_proxy_image() -> String {
    format!(
        "{}:{}",
        rg_process::egress::IMAGE_REPOSITORY,
        env!("CARGO_PKG_VERSION")
    )
}

/// Use `image` for every run's proxy from now on, from `[agents]
/// egress_proxy_image`. Set once, when the server starts; a second call is
/// refused rather than changing the image under runs already handed out.
pub fn set_proxy_image(image: String) -> anyhow::Result<()> {
    rg_process::image_reference::validate_image_reference(&image)
        .map_err(|why| anyhow::anyhow!("[agents].egress_proxy_image: {why}"))?;
    PROXY_IMAGE
        .set(image)
        .map_err(|_| anyhow::anyhow!("the egress proxy image is already set"))
}

/// The image every run's proxy starts from.
pub fn proxy_image() -> String {
    match PROXY_IMAGE.get() {
        Some(image) => image.clone(),
        None => default_proxy_image(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instance_is_on_the_list_at_the_address_the_job_uses() {
        assert_eq!(
            instance_entry("https://git.example.test").as_deref(),
            Some("git.example.test")
        );
        assert_eq!(
            instance_entry("http://git.example.test:3000/").as_deref(),
            Some("git.example.test:3000")
        );
        assert_eq!(
            instance_entry("http://10.1.2.3:8080").as_deref(),
            Some("10.1.2.3:8080")
        );
        assert_eq!(
            instance_entry("http://[2001:db8::7]:8080").as_deref(),
            Some("[2001:db8::7]:8080")
        );
        assert_eq!(instance_entry("not a url"), None);
    }

    #[test]
    fn every_preset_reaches_its_model_and_the_registries_and_nothing_else() {
        for preset in Preset::ALL {
            let allow = instance_allowlist(preset, Some("https://git.example.test:8443"));
            let parsed = rg_process::egress::AllowList::parse(&allow).expect("valid entries");
            assert!(parsed.admits("git.example.test", 8443), "{preset:?}");
            assert!(parsed.admits("registry.npmjs.org", 443), "{preset:?}");
            for host in model_api(preset) {
                assert!(parsed.admits(host, 443), "{preset:?} {host}");
            }
            for stranger in ["github.com", "evil.test", "pastebin.com"] {
                assert!(!parsed.admits(stranger, 443), "{preset:?} {stranger}");
            }
        }
        assert!(
            !rg_process::egress::AllowList::parse(&instance_allowlist(Preset::Codex, None))
                .unwrap()
                .admits("api.anthropic.com", 443)
        );
    }

    #[test]
    fn the_default_proxy_image_is_this_release_of_the_instance() {
        let image = default_proxy_image();
        assert_eq!(
            image,
            format!(
                "ghcr.io/nettechnologys/plombir-git:{}",
                env!("CARGO_PKG_VERSION")
            )
        );
        rg_process::image_reference::validate_image_reference(&image).unwrap();
    }
}
