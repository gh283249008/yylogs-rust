use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecoderChannelConfig {
    pub schema_version: u32,
    pub base_url: String,
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChannelConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    pub manifest_url: String,
    pub blobs_base_url: String,
    pub public_key: String,
    pub check_interval_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadFormatLimits {
    pub schema_version: u32,
    pub expanded_file_bytes: u64,
    pub json_bytes: u64,
    pub jsonl_line_bytes: u64,
    pub expanded_package_bytes: u64,
    pub manifest_bytes: u64,
    pub file_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadClientConfig {
    pub schema_version: u32,
    pub origin: String,
    pub concurrency: usize,
    pub attempts: usize,
    pub request_timeout_ms: u64,
    pub poll_ms: u64,
}

impl DecoderChannelConfig {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

impl UpdateChannelConfig {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

impl UploadFormatLimits {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

impl UploadClientConfig {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}
