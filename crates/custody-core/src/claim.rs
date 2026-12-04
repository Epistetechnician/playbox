//! Typed reproduction/evidence claim ceiling.

use crate::{CustodyError, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClaimCeiling {
    LocalDevelopmentUnreviewed,
    CrossAgentReproduction,
    MachineAttestedReproduction,
    IndependentHumanReplication,
}

impl ClaimCeiling {
    pub const ORDERED: [Self; 4] = [
        Self::LocalDevelopmentUnreviewed,
        Self::CrossAgentReproduction,
        Self::MachineAttestedReproduction,
        Self::IndependentHumanReplication,
    ];

    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::LocalDevelopmentUnreviewed => 0,
            Self::CrossAgentReproduction => 1,
            Self::MachineAttestedReproduction => 2,
            Self::IndependentHumanReplication => 3,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::LocalDevelopmentUnreviewed => "LocalDevelopmentUnreviewed",
            Self::CrossAgentReproduction => "CrossAgentReproduction",
            Self::MachineAttestedReproduction => "MachineAttestedReproduction",
            Self::IndependentHumanReplication => "IndependentHumanReplication",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "LocalDevelopmentUnreviewed" => Ok(Self::LocalDevelopmentUnreviewed),
            "CrossAgentReproduction" => Ok(Self::CrossAgentReproduction),
            "MachineAttestedReproduction" => Ok(Self::MachineAttestedReproduction),
            "IndependentHumanReplication" => Ok(Self::IndependentHumanReplication),
            _ => Err(CustodyError::Malformed(format!(
                "unknown claim ceiling {text:?}"
            ))),
        }
    }

    #[must_use]
    pub fn allows(self, claimed: Self) -> bool {
        claimed <= self
    }

    #[must_use]
    pub fn capped(self, ceiling: Self) -> Self {
        if self <= ceiling {
            self
        } else {
            ceiling
        }
    }
}

impl PartialOrd for ClaimCeiling {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ClaimCeiling {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl std::fmt::Display for ClaimCeiling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering_is_the_fleet_order() {
        assert!(ClaimCeiling::LocalDevelopmentUnreviewed < ClaimCeiling::CrossAgentReproduction);
        assert!(ClaimCeiling::CrossAgentReproduction < ClaimCeiling::MachineAttestedReproduction);
        assert!(
            ClaimCeiling::MachineAttestedReproduction < ClaimCeiling::IndependentHumanReplication
        );
        assert!(
            ClaimCeiling::CrossAgentReproduction.allows(ClaimCeiling::LocalDevelopmentUnreviewed)
        );
        assert!(
            !ClaimCeiling::CrossAgentReproduction.allows(ClaimCeiling::IndependentHumanReplication)
        );
    }
}
