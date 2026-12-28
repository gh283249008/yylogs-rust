pub mod channels;
pub mod client_build;
pub mod crypto;
pub mod encounters;
pub mod overlay;
pub mod rdps_policy;
pub mod schema_profiles;

use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use channels::{DecoderChannelConfig, UpdateChannelConfig, UploadClientConfig, UploadFormatLimits};
pub use client_build::{load_build_labels, ClientBuildCatalog};
pub use encounters::{EncounterDisplayNamesConfig, ScopedCatalog};
pub use overlay::{
    ActivityLeadInRule, ActivityLeadInsConfig, MonitorBuffNamesConfig, OverlayBuffsConfig,
    OverlaySchoolsConfig,
};
pub use rdps_policy::{ActiveBaselineProfile, RdpsDisplayConfig, RdpsRouteConfig, RdpsRuleBundle};
pub use schema_profiles::SchemaProfilesCatalog;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_DESCRIPTORS: [&str; 2] = [
    "evidence/p0/runtime-rpc-analysis/common.proto.descriptor.bin",
    "evidence/p0/runtime-rpc-analysis/client_gate.proto.descriptor.bin",
];

#[derive(Debug, Clone)]
pub struct AppConfigBundle {
    pub resources_root: PathBuf,
    pub client_build: ClientBuildCatalog,
    pub build_labels: HashMap<String, String>,
    pub schema_profiles: SchemaProfilesCatalog,
    pub baseline: ActiveBaselineProfile,
    pub rdps_route: RdpsRouteConfig,
    pub rdps_legacy: RdpsRuleBundle,
    pub rdps_v49: RdpsRuleBundle,
    pub rdps_v49_display: RdpsDisplayConfig,
    pub scoped_catalog: ScopedCatalog,
    pub encounter_display_names: EncounterDisplayNamesConfig,
    pub overlay_buffs: OverlayBuffsConfig,
    pub monitor_buff_names: MonitorBuffNamesConfig,
    pub overlay_schools: OverlaySchoolsConfig,
    pub activity_lead_ins: ActivityLeadInsConfig,
    pub decoder_channel: DecoderChannelConfig,
    pub update_channel: UpdateChannelConfig,
    pub upload_format: UploadFormatLimits,
    pub upload_client: UploadClientConfig,
    pub descriptor_hashes: Vec<String>,
}

impl UpdateChannelConfig {
    /// Boot only needs the native channel. Decoding the complete catalog first
    /// would load (and discard) both rule sets before every normal launch.
    pub fn load_native(resources_root: &std::path::Path) -> Result<Self> {
        let channel_file = resources_root.join("config/rust-update-channel.json");
        let update_channel = if channel_file.try_exists()? {
            UpdateChannelConfig::load(&channel_file)?
        } else {
            // The 0.5.12 source tree only has the legacy client channel. Never
            // use it to update a native installation.
            serde_json::from_str(include_str!("../../../ci/rust-update-channel.json"))?
        };
        anyhow::ensure!(update_channel.schema_version == 1
            && update_channel.domain.as_deref() == Some("yysls-rust-update-v1")
            && update_channel.channel.as_deref() == Some("rust-standard"),
            "invalid native standard update channel");
        Ok(update_channel)
    }
}

impl AppConfigBundle {
    pub fn load(resources_root: &Path) -> Result<Self> {
        let client_build = ClientBuildCatalog::load(&resources_root.join("config/client-build.json"))?;
        let build_labels = load_build_labels(&resources_root.join("config/client-build-labels.json"))?;
        let schema_profiles =
            SchemaProfilesCatalog::load(&resources_root.join("config/schema-profiles.json"))?;
        let baseline =
            ActiveBaselineProfile::load(&resources_root.join("config/attribution-baselines.json"))?;
        let rdps_route: RdpsRouteConfig = serde_json::from_slice(&std::fs::read(
            resources_root.join("config/rdps-20261225/route.json"),
        )?)?;
        let rdps_legacy = RdpsRuleBundle::load_legacy(resources_root)?;
        let rdps_v49 = RdpsRuleBundle::load_v49(resources_root, &rdps_route)?;
        let rdps_v49_display: RdpsDisplayConfig = serde_json::from_slice(&std::fs::read(
            resources_root.join("config/rdps-20261225/display.json"),
        )?)?;
        if rdps_v49_display.manifest_sha256 != rdps_route.manifest_sha256 {
            anyhow::bail!("rdps_v49_display_manifest_mismatch");
        }
        let scoped_catalog = ScopedCatalog::load(
            &resources_root.join("evidence/p1/encounter-retest/scoped-catalog.json"),
        )?;
        let encounter_display_names = EncounterDisplayNamesConfig::load(
            &resources_root.join("config/encounter-display-names.json"),
        )?;
        let overlay_buffs =
            OverlayBuffsConfig::load(&resources_root.join("config/overlay-buffs.json"))?;
        let monitor_buff_names =
            MonitorBuffNamesConfig::load(&resources_root.join("config/monitor-buff-names.json"))?;
        let overlay_schools =
            OverlaySchoolsConfig::load(&resources_root.join("config/overlay-schools.json"))?;
        let activity_lead_ins =
            ActivityLeadInsConfig::load(&resources_root.join("config/activity-lead-ins.json"))?;
        let decoder_channel =
            DecoderChannelConfig::load(&resources_root.join("config/decoder-channel.json"))?;
        let update_channel = UpdateChannelConfig::load_native(resources_root)?;
        let upload_format =
            UploadFormatLimits::load(&resources_root.join("config/upload-format.json"))?;
        let upload_client_path = if resources_root.join("config/upload-client.json").exists() {
            resources_root.join("config/upload-client.json")
        } else {
            resources_root.join("package-generator/upload-client.json")
        };
        let upload_client = UploadClientConfig::load(&upload_client_path)?;

        let mut descriptor_hashes = Vec::with_capacity(2);
        for rel in PROTOCOL_DESCRIPTORS {
            let p = resources_root.join(rel);
            if p.exists() {
                descriptor_hashes.push(crypto::sha256_hex(&std::fs::read(&p)?));
            }
        }

        Ok(Self {
            resources_root: resources_root.to_path_buf(),
            client_build,
            build_labels,
            schema_profiles,
            baseline,
            rdps_route,
            rdps_legacy,
            rdps_v49,
            rdps_v49_display,
            scoped_catalog,
            encounter_display_names,
            overlay_buffs,
            monitor_buff_names,
            overlay_schools,
            activity_lead_ins,
            decoder_channel,
            update_channel,
            upload_format,
            upload_client,
            descriptor_hashes,
        })
    }

    pub fn is_current_v49(&self, game_data_manifest: Option<&str>) -> bool {
        game_data_manifest == Some(self.rdps_route.manifest_sha256.as_str())
    }

    pub fn bundle_for_game_data(&self, game_data_manifest: Option<&str>) -> &RdpsRuleBundle {
        if self.is_current_v49(game_data_manifest) {
            &self.rdps_v49
        } else {
            &self.rdps_legacy
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_test_resources() -> Option<PathBuf> {
        if let Ok(env_dir) = std::env::var("YYSLS_RESOURCES_ROOT") {
            let p = PathBuf::from(env_dir);
            if p.join("config/rdps-simple-v1.json").is_file() {
                return Some(p);
            }
        }
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for cand in [
            manifest_dir.join("../../resources"),
            manifest_dir.join("../../../release/YyslsLogs-0.5.12-public/resources"),
        ] {
            if cand.join("config/rdps-simple-v1.json").is_file() {
                return Some(cand);
            }
        }
        None
    }

    #[test]
    fn loads_full_0512_production_configs_and_verifies_all_hashes() {
        let Some(root_buf) = resolve_test_resources() else {
            return;
        };
        let root = root_buf.as_path();
        let bundle = AppConfigBundle::load(root).expect("load 0.5.12 configs");
        assert!((bundle.baseline.profile.physical_penetration - 63.78).abs() < 1e-9);
        assert!((bundle.baseline.profile.attribute_penetration - 30.0).abs() < 1e-9);
        assert_eq!(bundle.schema_profiles.profiles.len(), 9);
        assert_eq!(bundle.descriptor_hashes.len(), 2);
        // Verify all 9 schema dictionaries load and match their SHA-256!
        for (pid, entry) in &bundle.schema_profiles.profiles {
            let bytes = std::fs::read(root.join(&entry.file)).expect(pid);
            assert_eq!(crypto::sha256_hex(&bytes), entry.sha256, "schema {pid}");
        }
        // Verify exact-pair lookup for Win64r r68187 + HD fd03a960...
        let avail = bundle.schema_profiles.resolve_availability(
            "256d4561d15d4d220992d82682a90e6da1c12e7c7d8835160814eed63b3ef7e5",
            Some("fd03a960ec1d04795e420cb9f11eb40c6d3bd5d673409edac2821660de43c78d"),
            None,
        );
        assert!(avail.ok);
        assert_eq!(avail.id.as_deref(), Some("cn-20261225-fd03a9-preset11180"));
    }
}
