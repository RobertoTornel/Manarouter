use serde::{Deserialize, Serialize};

pub const SESSION_MAX_SECONDS: u64 = 6 * 3600;
pub const WEEKLY_MAX_SECONDS: u64 = 8 * 24 * 3600;
pub const MONTHLY_MAX_SECONDS: u64 = 40 * 24 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowFamily {
    #[serde(rename = "5h")]
    Session5h,
    #[serde(rename = "1w")]
    Weekly1w,
    #[serde(rename = "30d")]
    Monthly30d,
    #[serde(rename = "other")]
    Other {
        secs: u64,
    },
}

impl WindowFamily {
    pub fn from_seconds(seconds: u64) -> Self {
        if seconds <= SESSION_MAX_SECONDS {
            Self::Session5h
        } else if seconds <= WEEKLY_MAX_SECONDS {
            Self::Weekly1w
        } else if seconds <= MONTHLY_MAX_SECONDS {
            Self::Monthly30d
        } else {
            Self::Other { secs: seconds }
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Session5h => "5h".to_owned(),
            Self::Weekly1w => "1w".to_owned(),
            Self::Monthly30d => "30d".to_owned(),
            Self::Other { secs } => format!("other({secs})"),
        }
    }

    pub fn nominal_seconds(&self) -> u64 {
        match self {
            Self::Session5h => 5 * 3600,
            Self::Weekly1w => 7 * 24 * 3600,
            Self::Monthly30d => 30 * 24 * 3600,
            Self::Other { secs } => *secs,
        }
    }

    pub fn observed_seconds(&self) -> Option<u64> {
        match self {
            Self::Other { secs } => Some(*secs),
            Self::Session5h | Self::Weekly1w | Self::Monthly30d => None,
        }
    }

    pub fn is_other(&self) -> bool {
        matches!(self, Self::Other { .. })
    }

    pub fn format_duration(seconds: u64) -> String {
        if seconds.is_multiple_of(86_400) {
            format!("{}d", seconds / 86_400)
        } else if seconds.is_multiple_of(3_600) {
            format!("{}h", seconds / 3_600)
        } else {
            format!("{seconds}s")
        }
    }
}

impl std::fmt::Display for WindowFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session5h => f.write_str("5h"),
            Self::Weekly1w => f.write_str("1w"),
            Self::Monthly30d => f.write_str("30d"),
            Self::Other { secs } => write!(f, "other({secs})"),
        }
    }
}
