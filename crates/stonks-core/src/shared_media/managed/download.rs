use std::time::Duration;

use futures_util::{pin_mut, Stream, StreamExt};
use reqwest::{redirect::Policy, Client, StatusCode, Url};
use ring::digest::{Context, Digest, SHA256};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::catalog;

#[derive(Clone, Copy)]
pub(super) enum Length {
    AtMost(u64),
    Exact(u64),
}

impl Length {
    fn limit(self) -> u64 {
        match self {
            Self::AtMost(limit) | Self::Exact(limit) => limit,
        }
    }

    fn accepts(self, size: u64) -> bool {
        match self {
            Self::AtMost(limit) => size <= limit,
            Self::Exact(expected) => size == expected,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Asset<'a> {
    Registry(&'a str),
    Upstream(&'a Url),
}

impl<'a> Asset<'a> {
    pub(super) fn label(self) -> &'a str {
        match self {
            Self::Registry(name) => name,
            Self::Upstream(url) => url.as_str(),
        }
    }
}

pub(super) trait Source {
    async fn stream(
        &self,
        asset: Asset<'_>,
        length: Length,
    ) -> Result<impl Stream<Item = Result<impl AsRef<[u8]>, String>>, String>;
}

pub(super) struct Registry(Client);

impl Registry {
    pub(super) fn new() -> Result<Self, String> {
        Client::builder()
            .https_only(true)
            // Keep the signed size and digest tied to the response bytes even if
            // another app dependency enables transparent decompression in reqwest.
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() <= 3 && allowed_redirect(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("Unexpected Shared Media release redirect")
                }
            }))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(15 * 60))
            .build()
            .map(Self)
            .map_err(|error| format!("Could not initialize Shared Media downloads: {error}"))
    }
}

pub(super) fn allowed_redirect(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
        )
}

impl Source for Registry {
    async fn stream(
        &self,
        asset: Asset<'_>,
        length: Length,
    ) -> Result<impl Stream<Item = Result<impl AsRef<[u8]>, String>>, String> {
        let request = match asset {
            Asset::Registry(name) => self.0.get(catalog::asset_url(name)),
            Asset::Upstream(url) => self.0.get(url.clone()),
        };
        let label = asset.label();
        let response = request
            .send()
            .await
            .map_err(|error| format!("Could not download {label}: {}", error.without_url()))?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::NOT_FOUND if matches!(asset, Asset::Registry(_)) => {
                return Err(format!(
                    "Shared Media release catalog or asset is not provisioned: {label} (tag {}).",
                    catalog::TAG
                ));
            }
            status => return Err(format!("Could not download {label}: HTTP {status}.")),
        }
        if response
            .content_length()
            .is_some_and(|size| !length.accepts(size))
        {
            return Err(format!("Invalid download length for {label}."));
        }
        Ok(response
            .bytes_stream()
            .map(|chunk| chunk.map_err(|error| error.without_url().to_string())))
    }
}

pub(super) async fn copy(
    source: &impl Source,
    asset: Asset<'_>,
    length: Length,
    mut output: impl AsyncWrite + Unpin,
) -> Result<Digest, String> {
    let stream = source.stream(asset, length).await?;
    let asset = asset.label();
    pin_mut!(stream);
    let mut digest = Context::new(&SHA256);
    let mut size = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("Could not read {asset}: {error}"))?;
        let bytes = chunk.as_ref();
        // Enforce the bound even for chunked responses or an incorrect Content-Length.
        if bytes.len() as u64 > length.limit() - size {
            return Err(format!("Download exceeds the allowed size for {asset}."));
        }
        size += bytes.len() as u64;
        digest.update(bytes);
        output
            .write_all(bytes)
            .await
            .map_err(|error| format!("Could not stage {asset}: {error}"))?;
    }
    if !length.accepts(size) {
        return Err(format!("Incomplete download for {asset}."));
    }
    output
        .flush()
        .await
        .map_err(|error| format!("Could not stage {asset}: {error}"))?;
    Ok(digest.finish())
}
