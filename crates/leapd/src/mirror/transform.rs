//! wl_output transforms between the panel's native axes and the upright
//! picture, in normalized coordinates. Matches deniald's
//! `OutputTransform::{native_to_logical, logical_to_native}`, which is how
//! Denial maps a touchscreen onto its output: leap's touchscreen must speak
//! native axes so Denial's mapping lands where the viewer pointed.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Transform {
    #[default]
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

impl Transform {
    /// From wl_output.transform's value.
    pub fn from_wayland(value: u32) -> Self {
        match value {
            1 => Self::Rotate90,
            2 => Self::Rotate180,
            3 => Self::Rotate270,
            4 => Self::Flipped,
            5 => Self::Flipped90,
            6 => Self::Flipped180,
            7 => Self::Flipped270,
            _ => Self::Normal,
        }
    }

    pub fn native_to_logical(self, x: f64, y: f64) -> (f64, f64) {
        match self {
            Self::Normal => (x, y),
            Self::Rotate90 => (1.0 - y, x),
            Self::Rotate180 => (1.0 - x, 1.0 - y),
            Self::Rotate270 => (y, 1.0 - x),
            Self::Flipped => (1.0 - x, y),
            Self::Flipped90 => (y, x),
            Self::Flipped180 => (x, 1.0 - y),
            Self::Flipped270 => (1.0 - y, 1.0 - x),
        }
    }

    pub fn logical_to_native(self, x: f64, y: f64) -> (f64, f64) {
        let inverse = match self {
            Self::Rotate90 => Self::Rotate270,
            Self::Rotate270 => Self::Rotate90,
            other => other,
        };
        inverse.native_to_logical(x, y)
    }

    /// Whether native width becomes logical height.
    pub fn swaps_axes(self) -> bool {
        matches!(
            self,
            Self::Rotate90 | Self::Rotate270 | Self::Flipped90 | Self::Flipped270
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Transform; 8] = [
        Transform::Normal,
        Transform::Rotate90,
        Transform::Rotate180,
        Transform::Rotate270,
        Transform::Flipped,
        Transform::Flipped90,
        Transform::Flipped180,
        Transform::Flipped270,
    ];

    #[test]
    fn logical_to_native_inverts_native_to_logical() {
        for transform in ALL {
            for (x, y) in [(0.1, 0.2), (0.9, 0.3), (0.5, 0.5), (0.0, 1.0)] {
                let (nx, ny) = transform.logical_to_native(x, y);
                let (lx, ly) = transform.native_to_logical(nx, ny);
                assert!(
                    (lx - x).abs() < 1e-12 && (ly - y).abs() < 1e-12,
                    "{transform:?}"
                );
            }
        }
    }
}
