//! Talos installer images: parsing, the version tag, the schematic

use std::fmt;

use super::path::Version;

/// The schematic of an image without extensions (Image Factory's empty
/// schematic), which is what `ghcr.io/siderolabs/installer` runs
pub const DEFAULT_SCHEMATIC: &str =
    "376567988ad370138ad8b2698212367b8edcb69b5fd68c80be1f2ec7d603b4ba";

/// An installer image reference, `registry/repository:tag`
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstallImage {
    /// e.g. `factory.talos.dev`, `ghcr.io`; `docker.io` when the
    /// reference names none
    pub registry: String,
    /// e.g. `installer/<schematic>`, `siderolabs/installer`
    pub repository: String,
    pub tag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    Empty,
    /// `@sha256:` pins the content; swapping the tag would ignore it
    Digest,
    NoTag,
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ImageError::Empty => "no install image",
            ImageError::Digest => "digest-pinned images aren't supported: name the version by tag",
            ImageError::NoTag => "the install image has no version tag",
        })
    }
}

impl InstallImage {
    pub fn parse(text: &str) -> Result<Self, ImageError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(ImageError::Empty);
        }
        if text.contains('@') {
            return Err(ImageError::Digest);
        }
        let (registry, rest) = match text.split_once('/') {
            // A first part with a dot or port, or localhost, is a registry
            Some((first, rest))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (first, rest)
            }
            _ => ("docker.io", text),
        };
        // The tag follows the last `:` of the last path segment (a registry
        // port is in `registry`, already split off)
        let (repository, tag) = rest.rsplit_once(':').ok_or(ImageError::NoTag)?;
        if tag.is_empty() || tag.contains('/') || repository.is_empty() {
            return Err(ImageError::NoTag);
        }
        Ok(InstallImage {
            registry: registry.to_string(),
            repository: repository.to_string(),
            tag: tag.to_string(),
        })
    }

    /// The Talos version the tag names
    pub fn version(&self) -> Option<Version> {
        Version::parse(&self.tag)
    }

    /// The same image at another version
    pub fn with_tag(&self, tag: &str) -> Self {
        InstallImage {
            tag: tag.to_string(),
            ..self.clone()
        }
    }

    /// Image Factory schematic ID, the repository's 64-hex segment
    /// (`installer/<id>`, `metal-installer-secureboot/<id>`); `None` for
    /// images that don't carry one
    pub fn schematic(&self) -> Option<&str> {
        self.repository
            .split('/')
            .find(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    /// The schematic a node booted from this image runs: its own, or the
    /// default one for plain installers
    pub fn effective_schematic(&self) -> &str {
        self.schematic().unwrap_or(DEFAULT_SCHEMATIC)
    }
}

/// A registry's `WWW-Authenticate: Bearer realm=…,service=…,scope=…`
/// challenge, for the anonymous token a public image needs (ghcr.io,
/// Docker Hub)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BearerChallenge {
    pub realm: String,
    pub service: Option<String>,
    pub scope: Option<String>,
}

impl BearerChallenge {
    pub fn parse(header: &str) -> Option<Self> {
        let rest = header
            .trim()
            .strip_prefix("Bearer ")
            .or_else(|| header.trim().strip_prefix("bearer "))?;
        let mut realm = None;
        let mut service = None;
        let mut scope = None;
        // key="value" pairs; values may hold commas (scopes), so split on
        // the quotes rather than on commas
        let mut text = rest;
        while let Some((key, after)) = text.split_once("=\"") {
            let (value, next) = after.split_once('"')?;
            match key.trim().trim_start_matches(',').trim() {
                "realm" => realm = Some(value.to_string()),
                "service" => service = Some(value.to_string()),
                "scope" => scope = Some(value.to_string()),
                _ => {}
            }
            text = next;
        }
        Some(BearerChallenge {
            realm: realm?,
            service,
            scope,
        })
    }
}

impl InstallImage {
    /// The host to talk the registry API to (Docker Hub's API isn't at
    /// `docker.io`)
    pub fn api_host(&self) -> &str {
        if self.registry == "docker.io" {
            "registry-1.docker.io"
        } else {
            &self.registry
        }
    }

    /// `https://<host>/v2/<repository>/manifests/<tag>`
    pub fn manifest_url(&self) -> String {
        format!(
            "https://{}/v2/{}/manifests/{}",
            self.api_host(),
            self.repository,
            self.tag
        )
    }
}

/// What an Image Factory schematic puts into an image
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schematic {
    /// e.g. `siderolabs/zfs`
    pub extensions: Vec<String>,
    pub kernel_args: Vec<String>,
}

impl Schematic {
    /// The YAML Image Factory serves at `/schematics/<id>`
    pub fn parse(yaml: &str) -> Option<Self> {
        let doc: serde_json::Value = serde_saphyr::from_str(yaml).ok()?;
        let list = |path: &str| -> Vec<String> {
            doc.pointer(path)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        };
        doc.get("customization")?;
        Some(Schematic {
            extensions: list("/customization/systemExtensions/officialExtensions"),
            kernel_args: list("/customization/extraKernelArgs"),
        })
    }

    /// Extensions `self` has and `next` doesn't
    pub fn dropped_by<'a>(&'a self, next: &Schematic) -> Vec<&'a str> {
        self.extensions
            .iter()
            .filter(|e| !next.extensions.contains(e))
            .map(String::as_str)
            .collect()
    }

    /// What moving from `self` to `next` adds: extensions, and whether the
    /// kernel arguments change
    pub fn added_by<'a>(&self, next: &'a Schematic) -> Vec<&'a str> {
        next.extensions
            .iter()
            .filter(|e| !self.extensions.contains(e))
            .map(String::as_str)
            .collect()
    }
}

/// Where to ask what a schematic holds: the image's own factory, else
/// Sidero's
pub fn factory_url(image: &InstallImage, schematic: &str) -> String {
    let host = if image.schematic().is_some() {
        image.registry.as_str()
    } else {
        "factory.talos.dev"
    };
    format!("https://{host}/schematics/{schematic}")
}

impl fmt::Display for InstallImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}:{}", self.registry, self.repository, self.tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "ce4c980550dd2ab1b17bbf2b08801c7eb59418eafe8f279833297925d67c7515";

    #[test]
    fn parses_factory_images() {
        let image =
            InstallImage::parse(&format!("factory.talos.dev/installer/{ID}:v1.14.6")).unwrap();
        assert_eq!(image.registry, "factory.talos.dev");
        assert_eq!(image.schematic(), Some(ID));
        assert_eq!(image.version().unwrap().to_string(), "v1.14.6");
        let secure = InstallImage::parse(&format!(
            "factory.talos.dev/metal-installer-secureboot/{ID}:v1.14.6"
        ))
        .unwrap();
        assert_eq!(secure.schematic(), Some(ID));
    }

    #[test]
    fn parses_plain_and_custom_registries() {
        let plain = InstallImage::parse("ghcr.io/siderolabs/installer:v1.14.6").unwrap();
        assert_eq!(plain.schematic(), None);
        assert_eq!(plain.effective_schematic(), DEFAULT_SCHEMATIC);
        let port =
            InstallImage::parse("registry.example.com:5000/talos/installer:v1.14.6").unwrap();
        assert_eq!(port.registry, "registry.example.com:5000");
        assert_eq!(port.repository, "talos/installer");
        assert_eq!(
            port.to_string(),
            "registry.example.com:5000/talos/installer:v1.14.6"
        );
        let hub = InstallImage::parse("acme/installer:v1.14.6").unwrap();
        assert_eq!(hub.registry, "docker.io");
    }

    #[test]
    fn swaps_the_tag() {
        let image =
            InstallImage::parse(&format!("factory.talos.dev/installer/{ID}:v1.13.4")).unwrap();
        assert_eq!(
            image.with_tag("v1.14.6").to_string(),
            format!("factory.talos.dev/installer/{ID}:v1.14.6")
        );
    }

    #[test]
    fn refuses_what_cant_be_tag_swapped() {
        assert_eq!(
            InstallImage::parse("ghcr.io/siderolabs/installer@sha256:abcd"),
            Err(ImageError::Digest)
        );
        assert_eq!(
            InstallImage::parse("registry.example.com:5000/talos/installer"),
            Err(ImageError::NoTag)
        );
        assert_eq!(InstallImage::parse("  "), Err(ImageError::Empty));
    }
    #[test]
    fn parses_bearer_challenges() {
        let c = BearerChallenge::parse(
            r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:siderolabs/installer:pull""#,
        )
        .unwrap();
        assert_eq!(c.realm, "https://ghcr.io/token");
        assert_eq!(c.service.as_deref(), Some("ghcr.io"));
        assert_eq!(
            c.scope.as_deref(),
            Some("repository:siderolabs/installer:pull")
        );
        assert!(BearerChallenge::parse("Basic realm=\"x\"").is_none());
        let hub = InstallImage::parse("acme/installer:v1.14.6").unwrap();
        assert_eq!(
            hub.manifest_url(),
            "https://registry-1.docker.io/v2/acme/installer/manifests/v1.14.6"
        );
    }
    #[test]
    fn compares_schematics() {
        let running = Schematic::parse(
            "customization:\n    extraKernelArgs:\n        - console=tty0\n    systemExtensions:\n        officialExtensions:\n            - siderolabs/mdadm\n            - siderolabs/zfs\n",
        )
        .unwrap();
        let next = Schematic::parse(
            "customization:\n    systemExtensions:\n        officialExtensions:\n            - siderolabs/zfs\n            - siderolabs/drbd\n",
        )
        .unwrap();
        assert_eq!(running.dropped_by(&next), ["siderolabs/mdadm"]);
        assert_eq!(running.added_by(&next), ["siderolabs/drbd"]);
        assert_eq!(running.kernel_args, ["console=tty0"]);
        assert!(Schematic::parse("not: a schematic\n").is_none());
        let image =
            InstallImage::parse(&format!("factory.talos.dev/installer/{ID}:v1.14.6")).unwrap();
        assert_eq!(
            factory_url(&image, ID),
            format!("https://factory.talos.dev/schematics/{ID}")
        );
    }
}
