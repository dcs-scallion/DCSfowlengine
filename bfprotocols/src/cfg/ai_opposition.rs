//! Hybrid AI opposition: ambient BARCAP (rare offense) + reactive scramble
//! against players only. AI never triggers AI (no cascade).

use serde_derive::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_ambient_interval() -> u32 {
    300
}

fn default_ambient_concurrent() -> u32 {
    1
}

fn default_ambient_sorties() -> u32 {
    2
}

fn default_ambient_offense_hour() -> u32 {
    1
}

fn default_offense_cooldown() -> u64 {
    1800
}

fn default_wave_duration() -> u32 {
    900
}

fn default_min_supply() -> u8 {
    15
}

fn default_reactive_min_threat() -> u32 {
    1
}

fn default_balance_gap() -> u32 {
    2
}

fn default_reactive_concurrent() -> u32 {
    2
}

fn default_reactive_sorties() -> u32 {
    4
}

fn default_reactive_cooldown() -> u64 {
    1200
}

fn default_reactive_duration() -> u32 {
    600
}

fn default_cap_probability() -> f64 {
    0.5
}

fn default_reactive_skill() -> AmbientAiSkill {
    AmbientAiSkill::Good
}

/// Which ambient mission family to fly (maps to a named `actions` entry).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AmbientMissionKind {
    Barcap,
    /// Carrier BARCAP: naval dynamic FARP spawn/RTB only.
    NavyBarcap,
    Sead,
    /// Fixed-wing attack / strike (usually `Attackers`).
    Strike,
    /// Fixed-wing CAS (`Attackers`).
    Cas,
    /// Helicopter attack (`Attackers` helo template).
    HeliAttack,
}

impl AmbientMissionKind {
    pub fn is_offense(self) -> bool {
        !matches!(self, Self::Barcap | Self::NavyBarcap)
    }

    pub fn is_carrier_barcap(self) -> bool {
        matches!(self, Self::NavyBarcap)
    }
}

/// Spawn / RTB hub class for ambient missions.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum AmbientHubKind {
    /// OAB / OLO (and current opposition land hubs). Default.
    #[default]
    Land,
    /// Naval dynamic FARP (mobile ship pad) only — carrier BARCAP.
    Carrier,
}

/// DCS ME AI skill for opposition flight members.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum AmbientAiSkill {
    Average,
    Good,
    High,
    /// Historical default when key omitted (older CFGs).
    #[default]
    Excellent,
    Random,
}

impl AmbientAiSkill {
    /// String written to ME/unit `skill` (Hoggit `addGroup`).
    pub fn as_dcs(self) -> &'static str {
        match self {
            Self::Average => "Average",
            Self::Good => "Good",
            Self::High => "High",
            Self::Excellent => "Excellent",
            Self::Random => "Random",
        }
    }
}

/// Weighted link to an existing side action name (`cfg.actions[side][action]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmbientMissionCfg {
    pub kind: AmbientMissionKind,
    /// Action key under `actions.Red` / `actions.Blue` (e.g. `"fighters"`).
    pub action: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
    /// Land (default) or carrier-only hubs. Carrier is for navy BARCAP templates.
    #[serde(default)]
    pub hub: AmbientHubKind,
    /// AI skill applied to each flight member at spawn / cycle respawn.
    #[serde(default)]
    pub skill: AmbientAiSkill,
}

fn default_weight() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmbientOppositionCfg {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_ambient_interval")]
    pub check_interval_secs: u32,
    #[serde(default = "default_ambient_concurrent")]
    pub max_concurrent_per_side: u32,
    #[serde(default = "default_ambient_sorties")]
    pub max_sorties_per_hour_per_side: u32,
    #[serde(default = "default_ambient_offense_hour")]
    pub max_offense_per_hour_per_side: u32,
    #[serde(default = "default_offense_cooldown")]
    pub offense_cooldown_secs: u64,
    /// Forced one-shot wave length (seconds); overrides action `duration: null`.
    #[serde(default = "default_wave_duration")]
    pub wave_duration_secs: u32,
    /// Weighted mission pool (same action names for Red and Blue).
    #[serde(default)]
    pub missions: Vec<AmbientMissionCfg>,
}

impl Default for AmbientOppositionCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_secs: default_ambient_interval(),
            max_concurrent_per_side: default_ambient_concurrent(),
            max_sorties_per_hour_per_side: default_ambient_sorties(),
            max_offense_per_hour_per_side: default_ambient_offense_hour(),
            offense_cooldown_secs: default_offense_cooldown(),
            wave_duration_secs: default_wave_duration(),
            missions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReactiveOppositionCfg {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub cap_enabled: bool,
    #[serde(default = "default_true")]
    pub helo_enabled: bool,
    /// Action key for reactive fixed-wing CAP (e.g. `"interceptors"`).
    #[serde(default)]
    pub cap_action: String,
    /// Action key for reactive helo response (e.g. `"attack-helicopters"`).
    #[serde(default)]
    pub helo_action: String,
    /// AI skill for reactive fixed-wing CAP.
    #[serde(default = "default_reactive_skill")]
    pub cap_skill: AmbientAiSkill,
    /// AI skill for reactive helicopter response.
    #[serde(default = "default_reactive_skill")]
    pub helo_skill: AmbientAiSkill,
    #[serde(default = "default_reactive_min_threat")]
    pub min_threat: u32,
    /// Player air balance gap; 0 disables balance scramble.
    #[serde(default = "default_balance_gap")]
    pub balance_gap: u32,
    /// Count known airborne players instead of EWR-only (V1 always uses known players).
    #[serde(default = "default_true")]
    pub trigger_on_known_players: bool,
    #[serde(default = "default_reactive_concurrent")]
    pub max_concurrent_per_side: u32,
    #[serde(default = "default_reactive_sorties")]
    pub max_sorties_per_hour_per_side: u32,
    #[serde(default = "default_reactive_cooldown")]
    pub respawn_cooldown_secs: u64,
    #[serde(default = "default_reactive_duration")]
    pub wave_duration_secs: u32,
    /// Chance to answer at once; else delay 2–8 minutes. 1 = always immediate.
    #[serde(default = "default_cap_probability")]
    pub probability: f64,
}

impl Default for ReactiveOppositionCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            cap_enabled: true,
            helo_enabled: true,
            cap_action: String::new(),
            helo_action: String::new(),
            cap_skill: default_reactive_skill(),
            helo_skill: default_reactive_skill(),
            min_threat: default_reactive_min_threat(),
            balance_gap: default_balance_gap(),
            trigger_on_known_players: true,
            max_concurrent_per_side: default_reactive_concurrent(),
            max_sorties_per_hour_per_side: default_reactive_sorties(),
            respawn_cooldown_secs: default_reactive_cooldown(),
            wave_duration_secs: default_reactive_duration(),
            probability: default_cap_probability(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiOppositionCfg {
    #[serde(default)]
    pub enabled: bool,
    /// Refuse ambient/reactive launch while hub munitions readiness is below this %.
    #[serde(default = "default_min_supply")]
    pub min_supply_pct: u8,
    #[serde(default)]
    pub ambient: AmbientOppositionCfg,
    #[serde(default)]
    pub reactive: ReactiveOppositionCfg,
}

impl Default for AiOppositionCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            min_supply_pct: default_min_supply(),
            ambient: AmbientOppositionCfg::default(),
            reactive: ReactiveOppositionCfg::default(),
        }
    }
}
