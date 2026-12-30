//! Configuration for split-pane appearance and behavior.

use serde::Deserialize;

use crate::deserialize::tolerant_opt;

pub const DEFAULT_PANE_DIVIDER_WIDTH: u32 = 2;
pub const MIN_PANE_DIVIDER_WIDTH: u32 = 1;
pub const MAX_PANE_DIVIDER_WIDTH: u32 = 8;

pub const DEFAULT_INACTIVE_PANE_DIM: f32 = 0.15;
pub const MAX_INACTIVE_PANE_DIM: f32 = 0.85;

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(default)]
pub struct PanesConfig {
    /// Width (or height) of the divider drawn between split panes, in physical
    /// pixels.
    #[serde(deserialize_with = "deserialize_divider_width")]
    pub divider_width: u32,
    /// Dimming strength applied over unfocused panes when a tab has multiple
    /// panes. `0.0` disables dimming; higher values darken unfocused panes up
    /// to `MAX_INACTIVE_PANE_DIM`.
    #[serde(deserialize_with = "deserialize_inactive_dim")]
    pub inactive_dim: f32,
}

impl Default for PanesConfig {
    fn default() -> Self {
        Self {
            divider_width: DEFAULT_PANE_DIVIDER_WIDTH,
            inactive_dim: DEFAULT_INACTIVE_PANE_DIM,
        }
    }
}

fn deserialize_divider_width<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(width) = tolerant_opt::<D, u32>(deserializer)? else {
        return Ok(DEFAULT_PANE_DIVIDER_WIDTH);
    };
    if !(MIN_PANE_DIVIDER_WIDTH..=MAX_PANE_DIVIDER_WIDTH).contains(&width) {
        warn!(
            "panes.divider_width value {width} out of range [{MIN_PANE_DIVIDER_WIDTH}, \
             {MAX_PANE_DIVIDER_WIDTH}]; clamping"
        );
    }
    Ok(width.clamp(MIN_PANE_DIVIDER_WIDTH, MAX_PANE_DIVIDER_WIDTH))
}

fn deserialize_inactive_dim<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match tolerant_opt::<D, f32>(deserializer)? {
        Some(dim) if dim.is_finite() => {
            if !(0.0..=MAX_INACTIVE_PANE_DIM).contains(&dim) {
                warn!(
                    "panes.inactive_dim value {dim} out of range [0.0, {MAX_INACTIVE_PANE_DIM}]; \
                     clamping"
                );
            }
            Ok(dim.clamp(0.0, MAX_INACTIVE_PANE_DIM))
        }
        Some(dim) => {
            warn!("invalid panes.inactive_dim: {dim}; using default");
            Ok(DEFAULT_INACTIVE_PANE_DIM)
        }
        None => Ok(DEFAULT_INACTIVE_PANE_DIM),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn panes_config_defaults_and_clamps_out_of_range_values() {
        let defaults = Config::parse_embedded("", vec![]).unwrap();
        assert_eq!(defaults.panes, PanesConfig::default());

        let custom =
            Config::parse_embedded("[panes]\ndivider_width = 4\ninactive_dim = 0.25\n", vec![])
                .unwrap();
        assert_eq!(custom.panes.divider_width, 4);
        assert!((custom.panes.inactive_dim - 0.25).abs() < f32::EPSILON);

        let clamped =
            Config::parse_embedded("[panes]\ndivider_width = 0\ninactive_dim = 2.0\n", vec![])
                .unwrap();
        assert_eq!(clamped.panes.divider_width, MIN_PANE_DIVIDER_WIDTH);
        assert!((clamped.panes.inactive_dim - MAX_INACTIVE_PANE_DIM).abs() < f32::EPSILON);

        let negative =
            Config::parse_embedded("[panes]\ndivider_width = 99\ninactive_dim = -0.5\n", vec![])
                .unwrap();
        assert_eq!(negative.panes.divider_width, MAX_PANE_DIVIDER_WIDTH);
        assert_eq!(negative.panes.inactive_dim, 0.0);
    }
}
