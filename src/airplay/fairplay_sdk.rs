//! Windows-only loader for an explicitly supplied, authorized FairPlay SDK DLL.
//!
//! This module verifies the presence of vendor-documented exports without
//! guessing their ABI or invoking them. Loading a DLL executes its loader
//! initialization code; callers must only supply a trusted, authorized SDK.

use libloading::Library;
use std::{
    collections::HashSet,
    ffi::c_void,
    fmt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlaySdkLoadError {
    PathMustBeAbsolute,
    FileNotFound,
    EmptyExportName,
    DuplicateExport(String),
    InvalidExportName(String),
    LibraryLoad(String),
    MissingExport(String),
}

impl fmt::Display for FairPlaySdkLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PathMustBeAbsolute => write!(f, "FairPlay SDK path must be absolute"),
            Self::FileNotFound => write!(f, "FairPlay SDK DLL does not exist or is not a file"),
            Self::EmptyExportName => write!(f, "FairPlay SDK export name cannot be empty"),
            Self::DuplicateExport(name) => write!(f, "duplicate FairPlay SDK export: {name}"),
            Self::InvalidExportName(name) => write!(f, "invalid FairPlay SDK export name: {name}"),
            Self::LibraryLoad(message) => write!(f, "could not load FairPlay SDK DLL: {message}"),
            Self::MissingExport(name) => write!(f, "FairPlay SDK is missing required export: {name}"),
        }
    }
}

impl std::error::Error for FairPlaySdkLoadError {}

/// Owns a loaded vendor DLL after checking the exact exports requested by
/// the vendor-specific adapter. No function pointer escapes this type.
pub struct FairPlaySdkLibrary {
    library: Library,
    path: PathBuf,
    verified_exports: Vec<String>,
}

impl FairPlaySdkLibrary {
    /// Load a trusted SDK DLL and verify all vendor-documented required exports.
    ///
    /// The caller must ensure that the path points to the authorized vendor
    /// binary. Library loading executes native code, so an untrusted path is
    /// equivalent to executing untrusted native code.
    pub fn load(
        path: impl AsRef<Path>,
        required_exports: &[&str],
    ) -> Result<Self, FairPlaySdkLoadError> {
        let path = path.as_ref();
        if !path.is_absolute() {
            return Err(FairPlaySdkLoadError::PathMustBeAbsolute);
        }
        if !path.is_file() {
            return Err(FairPlaySdkLoadError::FileNotFound);
        }

        let mut seen = HashSet::with_capacity(required_exports.len());
        for export in required_exports {
            if export.is_empty() {
                return Err(FairPlaySdkLoadError::EmptyExportName);
            }
            if export.as_bytes().contains(&0) {
                return Err(FairPlaySdkLoadError::InvalidExportName((*export).to_owned()));
            }
            if !seen.insert(*export) {
                return Err(FairPlaySdkLoadError::DuplicateExport((*export).to_owned()));
            }
        }

        // SAFETY: the API requires an explicit absolute path and documents
        // that loading executes native code. Trustworthiness is a caller
        // responsibility; this module never loads a search-path name.
        let library = unsafe { Library::new(path) }
            .map_err(|error| FairPlaySdkLoadError::LibraryLoad(error.to_string()))?;

        for export in required_exports {
            // SAFETY: the symbol is only checked for existence. Its address
            // is never called or exposed, so no ABI assumption is made.
            unsafe {
                library
                    .get::<*mut c_void>(export.as_bytes())
                    .map_err(|_| FairPlaySdkLoadError::MissingExport((*export).to_owned()))?;
            }
        }

        Ok(Self {
            library,
            path: path.to_path_buf(),
            verified_exports: required_exports.iter().map(|name| (*name).to_owned()).collect(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn verified_exports(&self) -> &[String] {
        &self.verified_exports
    }

    pub fn has_export(&self, name: &str) -> bool {
        self.verified_exports.iter().any(|export| export == name)
    }

    /// Dropping this value unloads the DLL after all adapter-owned calls stop.
    pub fn is_loaded(&self) -> bool {
        let _ = &self.library;
        true
    }
}

impl fmt::Debug for FairPlaySdkLibrary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FairPlaySdkLibrary")
            .field("path", &self.path)
            .field("verified_exports", &self.verified_exports)
            .field("loaded", &true)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{FairPlaySdkLibrary, FairPlaySdkLoadError};
    use std::path::PathBuf;

    #[test]
    fn rejects_relative_sdk_path_before_loading() {
        let error = FairPlaySdkLibrary::load("vendor-sdk.dll", &[])
            .expect_err("relative paths must not be searched");
        assert_eq!(error, FairPlaySdkLoadError::PathMustBeAbsolute);
    }

    #[test]
    fn rejects_empty_export_name_before_loading() {
        let path = if cfg!(windows) {
            PathBuf::from("C:/Windows/System32/kernel32.dll")
        } else {
            PathBuf::from("/system/not-used.dll")
        };
        let error = FairPlaySdkLibrary::load(path, &[""])
            .expect_err("empty export names must be rejected");
        assert_eq!(error, FairPlaySdkLoadError::EmptyExportName);
    }

    #[test]
    fn rejects_duplicate_export_names_before_loading() {
        let path = if cfg!(windows) {
            PathBuf::from("C:/Windows/System32/kernel32.dll")
        } else {
            PathBuf::from("/system/not-used.dll")
        };
        let error = FairPlaySdkLibrary::load(path, &["VendorInit", "VendorInit"])
            .expect_err("duplicate exports must be rejected");
        assert_eq!(
            error,
            FairPlaySdkLoadError::DuplicateExport("VendorInit".to_owned())
        );
    }
}
