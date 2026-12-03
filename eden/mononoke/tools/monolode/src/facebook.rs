/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Meta-only functionality. Everything under this module is behind the
//! Facebook boundary: it is gated on `fbcode_build` and lives in the
//! `facebook/` directory, which the open-source export excludes.
//!
//! The stub below keeps the command-line surface identical in OSS
//! builds; the buck-backed operations themselves fail with an
//! explanation of what to use instead.

#[cfg(fbcode_build)]
pub(crate) mod buck;
#[cfg(fbcode_build)]
pub(crate) mod prod;

#[cfg(not(fbcode_build))]
pub(crate) mod buck {
    use std::path::Path;
    use std::path::PathBuf;

    use anyhow::Result;
    use anyhow::bail;

    pub(crate) fn find_fbsource_root() -> Result<PathBuf> {
        bail!("buck mode is only available in Meta builds; use --bin-dir or --binaries-file")
    }

    pub(crate) fn buck_mode(_oss: bool, _dev: bool, _mode: Option<&str>) -> String {
        String::new()
    }

    pub(crate) fn buck_build_binaries(
        _fbsource_root: &Path,
        _mode: &str,
    ) -> Result<crate::deployment::Binaries> {
        bail!("buck mode is only available in Meta builds; use --bin-dir or --binaries-file")
    }

    pub(crate) fn buck_build_tools(
        _fbsource_root: &Path,
        _mode: &str,
    ) -> Result<crate::deployment::Binaries> {
        bail!("buck mode is only available in Meta builds; use --bin-dir or --binaries-file")
    }

    pub(crate) fn save_binaries(
        _fbsource_root: &Path,
        _deployment_dir: &Path,
        _mode: &str,
    ) -> Result<crate::deployment::Binaries> {
        bail!("save mode is only available in Meta builds; use --bin-dir or --binaries-file")
    }
}

#[cfg(not(fbcode_build))]
pub(crate) mod prod {
    use std::path::Path;

    use anyhow::Result;
    use anyhow::bail;

    pub(crate) fn prod_binaries(
        _deployment_dir: &Path,
        _tools: crate::deployment::Binaries,
        _force_refetch: bool,
    ) -> Result<crate::deployment::Binaries> {
        bail!("prod mode is only available in Meta builds; use --bin-dir or --binaries-file")
    }

    /// Nothing is mounted without prod mode.
    pub(crate) fn unmount_all(_deployment_dir: &Path) -> Result<()> {
        Ok(())
    }
}
