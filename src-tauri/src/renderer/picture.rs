//! How H.264 pictures reach the screen (spec rdp-h264-zero-copy, design
//! "Picture contract"). The rest of the shared contract (the picture, its
//! views and operations) joins it with the tasks that use it.

use std::fmt;

use serde::{Deserialize, Serialize};

/// How the H.264 pictures of a session reach the screen, best first
/// (requirement 4.1). On the wire the variant name in camelCase:
/// `noCopy`, `gpuConversion`, `cpuConversion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PicturePath {
    /// Step 2: the hardware decoder's picture is shown without a copy to
    /// main memory.
    NoCopy,
    /// Step 1: the decoded planes are converted to RGBA on the GPU.
    GpuConversion,
    /// Today's path: the upstream client converts on the CPU.
    CpuConversion,
}

impl fmt::Display for PicturePath {
    /// The names of requirement 6.1.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoCopy => "no copy",
            Self::GpuConversion => "conversion on the GPU",
            Self::CpuConversion => "conversion on the CPU",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_path_has_the_name_the_details_show() {
        assert_eq!(PicturePath::NoCopy.to_string(), "no copy");
        assert_eq!(
            PicturePath::GpuConversion.to_string(),
            "conversion on the GPU"
        );
        assert_eq!(
            PicturePath::CpuConversion.to_string(),
            "conversion on the CPU"
        );
    }
}
