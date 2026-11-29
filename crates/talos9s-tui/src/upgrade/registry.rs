//! Does an installer image exist? A manifest GET against its registry,
//! with the anonymous token public registries ask for. Bounded; never
//! downloads the image, only its manifest (a few KiB, not read).
//!
//! GET rather than HEAD: Image Factory doesn't answer HEAD for
//! `metal-installer` images (the request hangs), GET it does.

use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use talos9s_core::upgrade::image::{BearerChallenge, InstallImage, Schematic};

/// For the whole check of one image (token and manifest); Image Factory
/// builds an image on its first request, which takes a while
pub const TIMEOUT: Duration = Duration::from_secs(30);

const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.docker.distribution.manifest.v2+json";

type HttpsClient = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Empty<Bytes>,
>;

/// `Ok(true)` when the registry has the tag, `Ok(false)` when it says it
/// doesn't (404), `Err` when it couldn't be asked
pub async fn exists(image: &InstallImage) -> Result<bool, String> {
    tokio::time::timeout(TIMEOUT, check(image))
        .await
        .map_err(|_| {
            let secs = TIMEOUT.as_secs();
            // The first request for a version makes Image Factory build it,
            // which takes minutes: the next read finds it
            if image.schematic().is_some() {
                format!(
                    "no answer within {secs}s; Image Factory builds an image on its first request, so read again in a minute or two"
                )
            } else {
                format!("no answer within {secs}s")
            }
        })?
}

async fn check(image: &InstallImage) -> Result<bool, String> {
    let client = client()?;
    let url = image.manifest_url();
    let response = manifest(&client, &url, None).await?;
    let response = if response.status() == hyper::StatusCode::UNAUTHORIZED {
        let challenge = response
            .headers()
            .get(hyper::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .and_then(BearerChallenge::parse)
            .ok_or_else(|| "the registry wants credentials".to_string())?;
        let token = token(&client, &challenge).await?;
        manifest(&client, &url, Some(&token)).await?
    } else {
        response
    };
    match response.status().as_u16() {
        200..=299 => Ok(true),
        404 => Ok(false),
        401 | 403 => Err("the registry wants credentials".to_string()),
        code => Err(format!("the registry answered {code}")),
    }
}

/// What a schematic holds, from Image Factory (`url` from
/// `image::factory_url`)
pub async fn schematic(url: &str) -> Result<Schematic, String> {
    let fetch = async {
        let client = client()?;
        let request = hyper::Request::get(url)
            .header("user-agent", format!("talos9s/{}", crate::update::VERSION))
            .body(Empty::new())
            .map_err(|e| e.to_string())?;
        let response = client.request(request).await.map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(format!("Image Factory answered {}", response.status()));
        }
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|e| e.to_string())?
            .to_bytes();
        let text = String::from_utf8_lossy(&body);
        Schematic::parse(&text)
            .ok_or_else(|| "Image Factory's answer isn't a schematic".to_string())
    };
    tokio::time::timeout(TIMEOUT, fetch)
        .await
        .map_err(|_| format!("no answer within {}s", TIMEOUT.as_secs()))?
}

fn client() -> Result<HttpsClient, String> {
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| e.to_string())?
        .https_only()
        .enable_http1()
        .build();
    Ok(
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build(https),
    )
}

/// The manifest request; the caller looks at the status only, and the
/// body is dropped unread with the response
async fn manifest(
    client: &HttpsClient,
    url: &str,
    token: Option<&str>,
) -> Result<hyper::Response<hyper::body::Incoming>, String> {
    let mut request = hyper::Request::get(url)
        .header("user-agent", format!("talos9s/{}", crate::update::VERSION))
        .header("accept", ACCEPT);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let request = request.body(Empty::new()).map_err(|e| e.to_string())?;
    client.request(request).await.map_err(|e| e.to_string())
}

/// An anonymous pull token for the challenge's scope
async fn token(client: &HttpsClient, challenge: &BearerChallenge) -> Result<String, String> {
    let mut url = challenge.realm.clone();
    let mut sep = if url.contains('?') { '&' } else { '?' };
    for (key, value) in [("service", &challenge.service), ("scope", &challenge.scope)] {
        if let Some(value) = value {
            url.push(sep);
            url.push_str(key);
            url.push('=');
            url.push_str(&encode(value));
            sep = '&';
        }
    }
    if !url.starts_with("https://") {
        return Err("the registry's token service isn't HTTPS".to_string());
    }
    let request = hyper::Request::get(&url)
        .header("user-agent", format!("talos9s/{}", crate::update::VERSION))
        .body(Empty::new())
        .map_err(|e| e.to_string())?;
    let response = client.request(request).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("the token service answered {}", response.status()));
    }
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    json.get("token")
        .or_else(|| json.get("access_token"))
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .ok_or_else(|| "no token in the answer".to_string())
}

/// Percent-encode a query value (scopes hold `:` and `/`)
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_scopes() {
        assert_eq!(
            encode("repository:siderolabs/installer:pull"),
            "repository%3Asiderolabs%2Finstaller%3Apull"
        );
    }

    /// Against the real registries: `cargo test live_registry -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn live_registry() {
        let plain = InstallImage::parse("ghcr.io/siderolabs/installer:v1.11.0").unwrap();
        assert_eq!(exists(&plain).await, Ok(true));
        let missing = InstallImage::parse("ghcr.io/siderolabs/installer:v0.0.1").unwrap();
        assert_eq!(exists(&missing).await, Ok(false));
        let factory = InstallImage::parse(
            "factory.talos.dev/installer/376567988ad370138ad8b2698212367b8edcb69b5fd68c80be1f2ec7d603b4ba:v1.11.0",
        )
        .unwrap();
        assert_eq!(exists(&factory).await, Ok(true));
    }
}
