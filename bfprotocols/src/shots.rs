use crate::db::group::{GroupId, UnitId};
use chrono::prelude::*;
use dcso3::{
    coalition::Side,
    net::{SlotId, Ucid},
    object::DcsOid,
    unit::ClassUnit,
    weapon::ClassWeapon,
    String,
};
use serde_derive::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Who {
    AI {
        unit: DcsOid<ClassUnit>,
        side: Side,
        gid: GroupId,
        uid: UnitId,
        ucid: Option<Ucid>, // deployed
    },
    Player {
        unit: DcsOid<ClassUnit>,
        side: Side,
        ucid: Ucid,
        slot: SlotId,
    },
}

impl Who {
    pub fn side(&self) -> &Side {
        match self {
            Self::AI { side, .. } => side,
            Self::Player { side, .. } => side,
        }
    }

    pub fn ucid(&self) -> Option<&Ucid> {
        match self {
            Self::AI { ucid, .. } => ucid.as_ref(),
            Self::Player { ucid, .. } => Some(ucid),
        }
    }

    pub fn gid(&self) -> Option<GroupId> {
        match self {
            Self::AI { gid, .. } => Some(*gid),
            Self::Player { .. } => None,
        }
    }

    pub fn unit(&self) -> &DcsOid<ClassUnit> {
        match self {
            Self::AI { unit, .. } | Self::Player { unit, .. } => unit,
        }
    }

    pub fn uid(&self) -> Option<UnitId> {
        match self {
            Self::AI { uid, .. } => Some(*uid),
            Self::Player { .. } => None,
        }
    }

    pub fn uid_gid(&self) -> Option<(GroupId, UnitId)> {
        match self {
            Self::AI { gid, uid, .. } => Some((*gid, *uid)),
            Self::Player { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dead {
    pub victim: Who,
    pub time: DateTime<Utc>,
    pub shots: Vec<Shot>,
}

impl Dead {
    /// True if any opposing-side shot recorded a hit (player or AI, including objective SAM).
    /// Used to suppress the "shot within 3 minutes without hit" kill-credit fallback when
    /// something else already landed a hit (e.g. SA-2) while a player missile flew past.
    pub fn has_enemy_hit(&self) -> bool {
        let victim_side = self.victim.side();
        self.shots
            .iter()
            .any(|s| s.hit && s.shooter.side() != victim_side)
    }

    /// Non-empty weapon; drops DCS/Lua `"nil"` leftovers.
    pub fn usable_weapon_name(name: &Option<String>) -> Option<&str> {
        name.as_ref()
            .map(|s| s.as_str().trim())
            .filter(|s| !s.is_empty() && *s != "nil")
    }

    /// Prefer this shot's weapon; else same shooter's named prior (Shot often has name, Hit does not).
    pub fn resolve_weapon_name<'a>(&'a self, shot: &'a Shot) -> Option<&'a str> {
        if let Some(w) = Self::usable_weapon_name(&shot.weapon_name) {
            return Some(w);
        }
        let unit = shot.shooter.unit();
        self.shots.iter().rev().find_map(|s| {
            if s.shooter.unit() == unit {
                Self::usable_weapon_name(&s.weapon_name)
            } else {
                None
            }
        })
    }

    /// Copy resolved names onto hit shots missing `weapon_name` (persist for ingest/API).
    pub fn backfill_weapon_names(&mut self) {
        let fills: Vec<(usize, String)> = self
            .shots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.hit && Self::usable_weapon_name(&s.weapon_name).is_none())
            .filter_map(|(i, shot)| {
                let unit = shot.shooter.unit();
                self.shots.iter().rev().find_map(|s| {
                    if s.shooter.unit() == unit {
                        Self::usable_weapon_name(&s.weapon_name).map(|w| (i, String::from(w)))
                    } else {
                        None
                    }
                })
            })
            .collect();
        for (i, w) in fills {
            self.shots[i].weapon_name = Some(w);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Shot {
    pub weapon_name: Option<String>,
    pub weapon: Option<DcsOid<ClassWeapon>>,
    pub shooter: Who,
    #[serde(default)]
    pub shooter_typ: Option<String>,
    pub target: Who,
    pub target_typ: String,
    pub time: DateTime<Utc>,
    pub hit: bool,
}
