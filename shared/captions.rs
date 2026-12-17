//! Optional protocol 17 extension. Each update replaces the entire English
//! track, so joining mid-translation needs no history or acknowledgement.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Captions {
    pub media_id: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_id: String,
    /// Start and end in milliseconds, then plain dialogue. Empty withdraws.
    pub cues: Vec<(u64, u64, String)>,
}

impl Captions {
    pub fn valid(&self) -> bool {
        self.cues.len() <= 8192
            && self.cues.iter().all(|(a, b, line)| {
                a < b
                    && *b < 360_000_000
                    && line.len() <= 4096
                    && !line.trim().is_empty()
                    && !line.chars().any(char::is_control)
            })
            && self.cues.iter().map(|c| c.2.len()).sum::<usize>() <= 512 * 1024
    }
}
