//! Configuration read from `/multiboot/config.json` on the data partition.
//!
//! Unknown fields are ignored so older firmware apps accept newer files.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

/// Path of the configuration file on the data partition.
pub const CONFIG_PATH: &str = "/multiboot/config.json";
pub const CONFIG_VERSION: u32 = 1;

/// How the booted OS finds its medium after `ExitBootServices`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HandoffId {
    /// Nothing survives: fine for EFI tools that never leave boot services.
    FirmwareOnly,
    /// A temporary GPT entry exposes the (contiguous) image as a partition.
    PartitionWindow,
    /// The image is copied to reserved RAM and published via ACPI NFIT.
    RamDisk,
}

impl HandoffId {
    pub const ALL: [HandoffId; 3] = [
        HandoffId::PartitionWindow,
        HandoffId::RamDisk,
        HandoffId::FirmwareOnly,
    ];
    pub fn name(self) -> &'static str {
        match self {
            HandoffId::FirmwareOnly => "firmware-only",
            HandoffId::PartitionWindow => "partition-window",
            HandoffId::RamDisk => "ram-disk",
        }
    }
}

/// How the image is presented in firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// CD when the image has an EFI El Torito entry, disk otherwise.
    #[default]
    Auto,
    /// Optical medium: 2048-byte blocks, El Torito.
    Cd,
    /// Hard disk: 512-byte blocks, embedded MBR/GPT.
    Disk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Scan {
    /// Maximum directory depth searched for images (root = 0).
    pub max_depth: u32,
    /// Directory or file names (case-insensitive) skipped while scanning.
    pub exclude: Vec<String>,
}

impl Default for Scan {
    fn default() -> Self {
        Self {
            max_depth: 4,
            exclude: vec![
                "System Volume Information".into(),
                "$RECYCLE.BIN".into(),
                "multiboot".into(),
            ],
        }
    }
}

/// Per-image settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageConfig {
    /// Path on the data partition, e.g. `/isos/arch.iso` (case-insensitive).
    pub path: String,
    pub title: Option<String>,
    pub handoff: Option<HandoffId>,
    pub mode: Option<Mode>,
    /// Persistence file for a live Linux image (path on the data
    /// partition; see `multiboot persistence`).
    pub persistence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    /// Image selected initially (path on the data partition).
    pub default: Option<String>,
    /// Seconds before booting the default; `None` waits, `0` boots at once.
    pub timeout: Option<u32>,
    /// Handoff strategies tried in order.
    pub handoff_order: Vec<HandoffId>,
    /// Allow writing temporary GPT entries at boot.
    pub partition_window: bool,
    /// Upper bound for the RAM disk strategy, in MiB (`None`: limited by free RAM).
    pub ram_disk_max_mib: Option<u64>,
    pub scan: Scan,
    pub images: Vec<ImageConfig>,
    /// Keep a persistent boot log in `/multiboot/log.txt` (see `mb-journal`).
    pub log: bool,
    /// Also show debug records on screen (they are always logged).
    pub verbose: bool,
    /// Windows Setup: write a temporary answer file that attaches the ISO
    /// (see `mb_image::windows`) before starting a Windows boot manager.
    pub windows_setup: bool,
    /// Height of the menu's text in pixels (UEFI): `None` sizes it for the
    /// screen (about 50 lines), `0` keeps the firmware's console font.
    pub text_height: Option<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            default: None,
            timeout: None,
            handoff_order: HandoffId::ALL.to_vec(),
            partition_window: true,
            ram_disk_max_mib: None,
            scan: Scan::default(),
            images: Vec::new(),
            log: true,
            verbose: false,
            windows_setup: true,
            text_height: None,
        }
    }
}

#[derive(Debug)]
pub struct ParseError(pub String);

impl Config {
    pub fn from_json(bytes: &[u8]) -> Result<Self, ParseError> {
        let cfg: Config =
            serde_json::from_slice(bytes).map_err(|e| ParseError(alloc::format!("{e}")))?;
        if cfg.version > CONFIG_VERSION {
            return Err(ParseError(alloc::format!(
                "unsupported config version {}",
                cfg.version
            )));
        }
        Ok(cfg)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Settings for an image path (case-insensitive ASCII match, leading `/` optional).
    pub fn image(&self, path: &str) -> Option<&ImageConfig> {
        let norm = |p: &str| String::from(p.trim_start_matches('/'));
        self.images
            .iter()
            .find(|i| norm(&i.path).eq_ignore_ascii_case(&norm(path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names shown in logs are the configuration's own spellings.
    #[test]
    fn handoff_names() {
        for h in HandoffId::ALL {
            let json = serde_json::to_string(&h).unwrap();
            assert_eq!(json, alloc::format!("\"{}\"", h.name()));
        }
    }

    #[test]
    fn defaults_and_partial() {
        let c = Config::from_json(
            br#"{"default":"/a.iso","timeout":0,"future_field":1,
            "images":[{"path":"a.iso","handoff":"ram-disk"}]}"#,
        )
        .unwrap();
        assert_eq!(c.timeout, Some(0));
        assert_eq!(c.handoff_order, HandoffId::ALL.to_vec());
        assert_eq!(c.image("/A.ISO").unwrap().handoff, Some(HandoffId::RamDisk));
        assert_eq!(Config::from_json(c.to_json().as_bytes()).unwrap(), c);
        assert!(Config::from_json(br#"{"version":99}"#).is_err());
        assert!(c.windows_setup);
        assert_eq!(c.text_height, None);
        assert_eq!(
            Config::from_json(br#"{"text_height":0}"#)
                .unwrap()
                .text_height,
            Some(0)
        );
        assert!(
            !Config::from_json(br#"{"windows_setup":false}"#)
                .unwrap()
                .windows_setup
        );
    }
}
