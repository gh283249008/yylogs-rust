use anyhow::{anyhow, bail, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use yysls_config::channels::DecoderChannelConfig;
use yysls_config::client_build::{ClientBuildCatalog, ClientBuildProfile, RpcHandlerType, StateOffsets};
use yysls_config::crypto::{is_sha256_hex, parse_hex_rva, sha256_hex, verify_ed25519_spki_pem};
use yysls_config::schema_profiles::{RemoteVerifiedSchema, SchemaProfilesCatalog};

const MAX_CACHE_BYTES: u64 = 64 * 1024;
const MAX_REMOTE_PROFILE_BYTES: usize = 3 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedDecoderEnvelope {
    pub payload: String,
    pub signature: String,
    #[serde(default)]
    pub dictionary: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DecoderPayloadSchema {
    pub id: String,
    pub count: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DecoderPayload {
    pub format: u32,
    #[serde(rename = "decoderABI")]
    pub decoder_abi: String,
    pub id: String,
    pub image_sha256: String,
    pub descriptors: Vec<String>,
    pub state_offsets: StateOffsets,
    #[serde(default)]
    pub rpc_handler_type: Option<RpcHandlerType>,
    pub schema: DecoderPayloadSchema,
}

#[derive(Debug, Clone)]
pub struct VerifiedRemoteDecoder {
    pub profile: ClientBuildProfile,
    pub schema: RemoteVerifiedSchema,
    pub envelope: SignedDecoderEnvelope,
}

pub fn verify_remote_decoder_envelope(
    envelope: &SignedDecoderEnvelope,
    expected_image_sha256: &str,
    descriptor_hashes: &[String],
    schemas: &SchemaProfilesCatalog,
    resources_root: &Path,
    public_key_pem: &str,
) -> Result<VerifiedRemoteDecoder> {
    if !is_sha256_hex(expected_image_sha256) || envelope.payload.len() > 8192 {
        bail!("解码配置签名无效");
    }
    verify_ed25519_spki_pem(
        public_key_pem,
        envelope.payload.as_bytes(),
        &envelope.signature,
    )
    .map_err(|_| anyhow!("解码配置签名无效"))?;

    let p: DecoderPayload = serde_json::from_str(&envelope.payload)?;
    if p.format != 1
        || !matches!(p.decoder_abi.as_str(), "yysls-034" | "yysls-034-typed")
        || p.image_sha256 != expected_image_sha256
        || p.id.is_empty()
        || p.id.len() > 80
        || p.descriptors != descriptor_hashes
    {
        bail!("解码配置与客户端或协议不符");
    }
    if p.decoder_abi == "yysls-034-typed" {
        let rht = p
            .rpc_handler_type
            .as_ref()
            .ok_or_else(|| anyhow!("无效的连接对象类型配置"))?;
        if rht.expected == 0 {
            bail!("无效的连接对象类型配置");
        }
        rht.registered_rva_u64()?;
    } else if p.rpc_handler_type.is_some() {
        bail!("连接对象类型需要新版读取器");
    }
    p.state_offsets.lua_root_rva_u64()?;
    p.state_offsets.wrapper_vtable_rva_u64()?;
    p.state_offsets.rc4_vtable_rva_u64()?;
    if !is_sha256_hex(&p.schema.sha256) || p.schema.count == 0 || p.schema.count > 100_000 {
        bail!("字段字典配置无效");
    }

    let dictionary_bytes = if let Some(local) = schemas.profiles.get(&p.schema.id) {
        if local.count != p.schema.count || local.sha256 != p.schema.sha256 {
            bail!("字段字典不匹配");
        }
        std::fs::read(resources_root.join(&local.file))?
    } else if let Some(b64) = &envelope.dictionary {
        if b64.len() > MAX_REMOTE_PROFILE_BYTES {
            bail!("字段字典过大");
        }
        base64::engine::general_purpose::STANDARD.decode(b64.as_bytes())?
    } else {
        bail!("字段字典不匹配");
    };

    if sha256_hex(&dictionary_bytes) != p.schema.sha256 {
        bail!("字段字典哈希不匹配");
    }

    Ok(VerifiedRemoteDecoder {
        profile: ClientBuildProfile {
            id: p.id,
            image_sha256: p.image_sha256.clone(),
            build: None,
            state_offsets: p.state_offsets,
            code_guards: Vec::new(),
            rpc_handler_type: p.rpc_handler_type,
        },
        schema: RemoteVerifiedSchema {
            client_build_sha256: p.image_sha256,
            id: p.schema.id,
            count: p.schema.count,
            sha256: p.schema.sha256,
            dictionary_bytes,
        },
        envelope: envelope.clone(),
    })
}

pub fn validate_adapted_profile(
    profile: &ClientBuildProfile,
    expected_sha: &str,
) -> Result<ClientBuildProfile> {
    if !is_sha256_hex(expected_sha) {
        bail!("客户端指纹无效");
    }
    if profile.id.is_empty()
        || profile.id.len() > 80
        || !profile
            .id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        bail!("本地自动适配配置标识无效");
    }
    if profile.image_sha256 != expected_sha {
        bail!("本地自动适配配置与客户端指纹不匹配");
    }
    parse_hex_rva(&profile.state_offsets.lua_root_rva)?;
    parse_hex_rva(&profile.state_offsets.wrapper_vtable_rva)?;
    parse_hex_rva(&profile.state_offsets.rc4_vtable_rva)?;
    if let Some(rht) = &profile.rpc_handler_type {
        parse_hex_rva(&rht.registered_rva)?;
        if rht.expected == 0 {
            bail!("本地自动适配 rpcHandlerType 配置无效");
        }
    }
    Ok(ClientBuildProfile {
        id: profile.id.clone(),
        image_sha256: profile.image_sha256.clone(),
        build: None,
        state_offsets: profile.state_offsets.clone(),
        code_guards: Vec::new(),
        rpc_handler_type: profile.rpc_handler_type.clone(),
    })
}

pub fn local_adapted_profile_path(data_dir: &Path, image_sha256: &str) -> Result<PathBuf> {
    if !is_sha256_hex(image_sha256) {
        bail!("客户端指纹无效");
    }
    Ok(data_dir
        .join("local-adapted-profiles")
        .join(format!("{image_sha256}.json")))
}

pub fn remove_cached_adapted_profile(data_dir: &Path, image_sha256: &str) {
    if let Ok(path) = local_adapted_profile_path(data_dir, image_sha256) {
        let _ = std::fs::remove_file(path);
    }
}

pub fn load_cached_adapted_profile(
    data_dir: &Path,
    image_sha256: &str,
) -> Option<ClientBuildProfile> {
    let dir = data_dir.join("local-adapted-profiles");
    let file = local_adapted_profile_path(data_dir, image_sha256).ok()?;
    let dir_meta = std::fs::symlink_metadata(&dir).ok()?;
    if dir_meta.file_type().is_symlink() {
        return None;
    }
    let meta = match std::fs::symlink_metadata(&file) {
        Ok(m) => m,
        Err(_) => return None,
    };
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() < 2
        || meta.len() > MAX_CACHE_BYTES
    {
        remove_cached_adapted_profile(data_dir, image_sha256);
        return None;
    }
    let raw = match std::fs::read(&file) {
        Ok(b) => b,
        Err(_) => {
            remove_cached_adapted_profile(data_dir, image_sha256);
            return None;
        }
    };
    match serde_json::from_slice::<ClientBuildProfile>(&raw)
        .and_then(|p| Ok(validate_adapted_profile(&p, image_sha256)))
    {
        Ok(Ok(clean)) => Some(clean),
        _ => {
            remove_cached_adapted_profile(data_dir, image_sha256);
            None
        }
    }
}

pub fn save_cached_adapted_profile(
    data_dir: &Path,
    profile: &ClientBuildProfile,
) -> Result<PathBuf> {
    let clean = validate_adapted_profile(profile, &profile.image_sha256)?;
    let dir = data_dir.join("local-adapted-profiles");
    std::fs::create_dir_all(&dir)?;
    if std::fs::symlink_metadata(&dir)?.file_type().is_symlink() {
        bail!("拒绝写入符号链接缓存目录");
    }
    let file = dir.join(format!("{}.json", clean.image_sha256));
    let tmp = dir.join(format!(
        "{}.{}.tmp",
        clean.image_sha256,
        std::process::id()
    ));
    let body = serde_json::to_vec_pretty(&clean)?;
    std::fs::write(&tmp, body)?;
    if let Err(e) = std::fs::rename(&tmp, &file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(file)
}

#[derive(Debug, Clone)]
pub enum ClientResolveResult {
    Resolved {
        layer: u8,
        source: &'static str,
        profile: ClientBuildProfile,
        approved: Option<VerifiedRemoteDecoder>,
        used_local_adapted: bool,
    },
    WaitingCharacter {
        lua_root_rva: u64,
    },
    NotReady {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

/// Manages Layer 2 remote signed profile cache + 5-minute backoff.
pub struct RemoteProfileResolver {
    cache_dir: PathBuf,
    channel: DecoderChannelConfig,
    last_hash: Option<String>,
    next_allowed: Option<Instant>,
}

impl RemoteProfileResolver {
    pub fn new(data_dir: &Path, channel: DecoderChannelConfig) -> Self {
        Self {
            cache_dir: data_dir.join("decoder-profiles"),
            channel,
            last_hash: None,
            next_allowed: None,
        }
    }

    pub fn resolve<F>(
        &mut self,
        image_sha256: &str,
        descriptor_hashes: &[String],
        schemas: &SchemaProfilesCatalog,
        resources_root: &Path,
        fetcher: F,
    ) -> Result<Option<VerifiedRemoteDecoder>>
    where
        F: FnOnce(&str) -> Result<Option<Vec<u8>>>,
    {
        if !is_sha256_hex(image_sha256) {
            bail!("客户端指纹无效");
        }
        let file = self.cache_dir.join(format!("{image_sha256}.json"));
        if file.exists() {
            if let Ok(raw) = std::fs::read(&file) {
                if let Ok(env) = serde_json::from_slice::<SignedDecoderEnvelope>(&raw) {
                    if let Ok(v) = verify_remote_decoder_envelope(
                        &env,
                        image_sha256,
                        descriptor_hashes,
                        schemas,
                        resources_root,
                        &self.channel.public_key,
                    ) {
                        return Ok(Some(v));
                    }
                }
            }
        }
        if self.last_hash.as_deref() == Some(image_sha256) {
            if let Some(next) = self.next_allowed {
                if Instant::now() < next {
                    return Ok(None);
                }
            }
        }
        self.last_hash = Some(image_sha256.to_string());
        self.next_allowed = Some(Instant::now() + Duration::from_secs(300));

        let url = format!("{}{}.json", self.channel.base_url, image_sha256);
        let Some(bytes) = fetcher(&url)? else {
            return Ok(None);
        };
        if bytes.len() > MAX_REMOTE_PROFILE_BYTES {
            bail!("解码配置过大");
        }
        let env: SignedDecoderEnvelope = serde_json::from_slice(&bytes)?;
        let verified = verify_remote_decoder_envelope(
            &env,
            image_sha256,
            descriptor_hashes,
            schemas,
            resources_root,
            &self.channel.public_key,
        )?;
        let _ = std::fs::create_dir_all(&self.cache_dir);
        let tmp = self
            .cache_dir
            .join(format!("{image_sha256}.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
        Ok(Some(verified))
    }
}

/// Full 3-layer client resolution (Layer 1 built-in -> Layer 2 Ed25519 remote -> Layer 3 local cache / live probe).
pub fn resolve_client_profile_three_layer<FRemote, FAdapt>(
    catalog: &ClientBuildCatalog,
    remote: &mut RemoteProfileResolver,
    descriptor_hashes: &[String],
    schemas: &SchemaProfilesCatalog,
    resources_root: &Path,
    data_dir: &Path,
    image_sha256: &str,
    fetch_remote: FRemote,
    run_auto_adapt: FAdapt,
) -> ClientResolveResult
where
    FRemote: FnOnce(&str) -> Result<Option<Vec<u8>>>,
    FAdapt: FnOnce() -> crate::auto_adapt::AutoAdaptOutcome,
{
    if !is_sha256_hex(image_sha256) {
        return ClientResolveResult::Failed {
            reason: "客户端指纹无效".into(),
        };
    }

    // Layer 1: built-in config/client-build.json
    if let Some(built_in) = catalog.find_by_sha256(image_sha256) {
        return ClientResolveResult::Resolved {
            layer: 1,
            source: "built-in",
            profile: built_in,
            approved: None,
            used_local_adapted: false,
        };
    }

    // Layer 2: Ed25519-signed remote decoder-profiles
    if let Ok(Some(approved)) = remote.resolve(
        image_sha256,
        descriptor_hashes,
        schemas,
        resources_root,
        fetch_remote,
    ) {
        return ClientResolveResult::Resolved {
            layer: 2,
            source: "remote-signed",
            profile: approved.profile.clone(),
            approved: Some(approved),
            used_local_adapted: false,
        };
    }

    // Layer 3a: cached local auto-adapted profile
    if let Some(cached) = load_cached_adapted_profile(data_dir, image_sha256) {
        return ClientResolveResult::Resolved {
            layer: 3,
            source: "local-adapted-cache",
            profile: cached,
            approved: None,
            used_local_adapted: true,
        };
    }

    // Layer 3b: live read-only auto-adapt
    match run_auto_adapt() {
        crate::auto_adapt::AutoAdaptOutcome::Adapted(profile) => {
            match validate_adapted_profile(&profile, image_sha256) {
                Ok(clean) => {
                    let _ = save_cached_adapted_profile(data_dir, &clean);
                    ClientResolveResult::Resolved {
                        layer: 3,
                        source: "local-adapted-live",
                        profile: clean,
                        approved: None,
                        used_local_adapted: true,
                    }
                }
                Err(e) => ClientResolveResult::Failed {
                    reason: e.to_string(),
                },
            }
        }
        crate::auto_adapt::AutoAdaptOutcome::WaitingCharacter { lua_root_rva } => {
            ClientResolveResult::WaitingCharacter { lua_root_rva }
        }
        crate::auto_adapt::AutoAdaptOutcome::NotReady { reason } => {
            ClientResolveResult::NotReady { reason }
        }
        crate::auto_adapt::AutoAdaptOutcome::Failed { reason } => {
            ClientResolveResult::Failed { reason }
        }
    }
}
