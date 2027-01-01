use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;
use futures::StreamExt;
use reqwest::Client;
use serde::de::DeserializeOwned;
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use url::Url;

const PRESENCE_ENDPOINT: &str = "fika/presence/get";

#[derive(Debug)]
pub enum ServerStatus {
    Accessible,
    HttpError {
        url: String,
        status: reqwest::StatusCode,
    },
    Unreachable {
        reason: String,
    },
}

#[derive(Clone)]
pub struct ServerClient {
    client: Client,
    backend_url: Url,
}

impl ServerClient {
    pub fn new(backend_url: Url) -> Result<Self> {
        let client = Client::builder()
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .build()
            .context("Failed to initialize HTTP client")?;

        Ok(Self {
            client,
            backend_url,
        })
    }

    pub fn backend_url(&self) -> &Url {
        &self.backend_url
    }

    pub async fn check_accessibility(&self) -> ServerStatus {
        let url = self.build_url(PRESENCE_ENDPOINT);
        let result = self
            .client
            .get(&url)
            .header("responsecompressed", "0")
            .send()
            .await;

        match result {
            Ok(resp) if resp.status().is_success() => ServerStatus::Accessible,
            Ok(resp) => ServerStatus::HttpError {
                url,
                status: resp.status(),
            },
            Err(err) => ServerStatus::Unreachable {
                reason: err.to_string(),
            },
        }
    }

    pub async fn get_json<T: DeserializeOwned>(&self, endpoint: &str) -> Result<T> {
        let url = self.build_url(endpoint);
        let resp = self
            .client
            .get(&url)
            .header("responsecompressed", "0")
            .send()
            .await
            .with_context(|| format!("Request to '{url}' failed"))?
            .error_for_status()
            .with_context(|| format!("Server returned error for '{url}'"))?;

        let body = resp
            .bytes()
            .await
            .with_context(|| format!("Failed reading response body from '{url}'"))?;

        let json_bytes = if body.first() == Some(&0x78) {
            let mut decoder = ZlibDecoder::new(body.as_ref());
            let mut out = Vec::new();
            decoder
                .read_to_end(&mut out)
                .context("Failed to decompress zlib response from server")?;
            out
        } else {
            body.to_vec()
        };

        let parsed = serde_json::from_slice(&json_bytes)
            .with_context(|| format!("Failed to deserialize JSON from '{url}'"))?;
        Ok(parsed)
    }

    /// Streams a file from `endpoint_prefix + relative_file` into `<dest>.part`,
    /// verifies size and CRC32 (when provided), and atomically moves it to `dest`.
    pub async fn download_file<F>(
        &self,
        endpoint_prefix: &str,
        relative_file: &str,
        destination_path: &Path,
        expected_size: Option<u64>,
        expected_crc: Option<u32>,
        mut on_progress: F,
    ) -> Result<()>
    where
        F: FnMut(u64),
    {
        if let Some(parent) = destination_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Failed to create directory '{}'", parent.display()))?;
        }

        // Write to a sibling temp file and move on success, so an interrupted download can never be
        // mistaken for a complete bundle.
        let mut temp_os = destination_path.as_os_str().to_os_string();
        temp_os.push(".part");
        let temp_path = std::path::PathBuf::from(temp_os);

        let url = self.build_encoded_file_url(endpoint_prefix, relative_file);

        let download_result = async {
            let resp = self
                .client
                .get(&url)
                .send()
                .await
                .with_context(|| format!("GET '{url}' failed"))?
                .error_for_status()
                .with_context(|| format!("Server returned error for '{url}'"))?;

            let mut file = tokio::fs::File::create(&temp_path)
                .await
                .with_context(|| format!("Failed to create '{}'", temp_path.display()))?;

            let mut stream = resp.bytes_stream();
            let mut hasher = crc32fast::Hasher::new();
            let mut written: u64 = 0;

            while let Some(chunk) = stream.next().await {
                let chunk = chunk.with_context(|| format!("Error reading stream from '{url}'"))?;
                file.write_all(&chunk)
                    .await
                    .with_context(|| format!("Error writing to '{}'", temp_path.display()))?;
                hasher.update(&chunk);
                written += chunk.len() as u64;
                on_progress(written);
            }

            file.flush().await?;
            drop(file);

            if let Some(expected) = expected_size
                && written != expected
            {
                bail!("Size mismatch: expected {expected} byte(s), downloaded {written} byte(s)");
            }

            if let Some(expected) = expected_crc
                && expected != 0
            {
                let actual = hasher.finalize();
                if actual != expected {
                    bail!("CRC32 mismatch: expected {expected:08X}, got {actual:08X}");
                }
            }

            // Atomically replace destination
            if tokio::fs::rename(&temp_path, destination_path).await.is_err() {
                let _ = tokio::fs::remove_file(destination_path).await;
                tokio::fs::rename(&temp_path, destination_path)
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to move '{}' to '{}'",
                            temp_path.display(),
                            destination_path.display()
                        )
                    })?;
            }

            Ok(())
        }
        .await;

        if download_result.is_err() {
            let _ = tokio::fs::remove_file(&temp_path).await;
        }

        download_result
    }

    pub fn build_url(&self, endpoint: &str) -> String {
        let base = self.backend_url.as_str().trim_end_matches('/');
        let ep = endpoint.trim_start_matches('/');
        format!("{base}/{ep}")
    }

    pub fn build_encoded_file_url(&self, endpoint_prefix: &str, relative_file: &str) -> String {
        let mut url = self.backend_url.clone();
        let mut encoded = false;
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty();
            for seg in endpoint_prefix.split('/').filter(|s| !s.is_empty()) {
                segments.push(seg);
            }
            for seg in relative_file.split(['/', '\\']).filter(|s| !s.is_empty()) {
                segments.push(seg);
            }
            encoded = true;
        }
        if encoded {
            return url.to_string();
        }

        // Fallback if URL cannot be a base
        let normalized = relative_file.replace('\\', "/");
        self.build_url(&format!("{endpoint_prefix}{normalized}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_spaces_and_normalizes_backslashes_in_bundle_urls() {
        let client = ServerClient::new(Url::parse("https://127.0.0.1:6969").unwrap()).unwrap();
        let url = client.build_encoded_file_url("files/bundle/", r"my mod\weapon pack\ak 47.bundle");
        assert_eq!(
            url,
            "https://127.0.0.1:6969/files/bundle/my%20mod/weapon%20pack/ak%2047.bundle"
        );
    }

    #[test]
    fn builds_clean_endpoint_urls_without_double_slashes() {
        let client = ServerClient::new(Url::parse("https://127.0.0.1:6969/").unwrap()).unwrap();
        assert_eq!(
            client.build_url("/fika/presence/get"),
            "https://127.0.0.1:6969/fika/presence/get"
        );
    }
}
