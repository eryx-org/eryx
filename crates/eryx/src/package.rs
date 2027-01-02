//! Package extraction and management.
//!
//! This module handles extracting Python packages from various formats:
//! - Standard wheels (`.whl`) - zip files with Python code and native extensions
//! - wasi-wheels tar.gz - archives from the wasi-wheels project
//!
//! # Example
//!
//! ```rust,ignore
//! use eryx::Sandbox;
//!
//! // Pure Python package - works with embedded runtime
//! let sandbox = Sandbox::builder()
//!     .with_embedded_runtime()
//!     .with_package("/path/to/requests-2.31.0-py3-none-any.whl")?
//!     .build()?;
//!
//! // Package with native extensions - auto late-links
//! // (cached automatically in the per-user eryx cache directory)
//! let sandbox = Sandbox::builder()
//!     .with_package("/path/to/numpy-wasi.tar.gz")?
//!     .build()?;
//! ```

use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use crate::error::{Error, ErrorKind};

/// Most bytes a package archive may extract to.
const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;

/// Most entries a package archive may contain.
const MAX_ARCHIVE_ENTRIES: usize = 100_000;

/// The ABI of the native extensions this eryx links: CPython 3.15 on its
/// WASI (wasip2), with the libpython and libc built with its runtime's
/// wasi-sdk (`wasi_sdk_version` in eryx's mise.toml). eryx-recipes' wheels
/// name theirs in `.dist-info/ERYX_ABI` and their platform tag
/// (`wasip2_sdk35_wasm32`), and are published at
/// `https://wheels.eryx.run/<ABI>/simple/`.
pub const WHEEL_ABI: &str = "cp315-wasip2-sdk35";

/// Detected package format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PackageFormat {
    /// Standard Python wheel (.whl) - a zip file.
    Wheel,
    /// Tarball (.tar.gz, .tgz) - used by wasi-wheels.
    TarGz,
    /// Plain directory containing Python files.
    Directory,
}

impl PackageFormat {
    /// Detect the package format from the file path.
    pub fn detect(path: &Path) -> Option<Self> {
        if path.is_dir() {
            return Some(Self::Directory);
        }

        let name = path.file_name()?.to_str()?;
        let lower = name.to_lowercase();

        if lower.ends_with(".whl") {
            Some(Self::Wheel)
        } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            Some(Self::TarGz)
        } else {
            None
        }
    }
}

/// An extracted package ready for use in a sandbox.
#[derive(Debug)]
#[non_exhaustive]
pub struct ExtractedPackage {
    /// Package name (e.g., "numpy").
    pub name: String,
    /// Path to the extracted Python files directory.
    /// This should be mounted at `/site-packages`.
    pub python_path: PathBuf,
    /// Native extensions (.so files) with their dlopen paths.
    /// Empty for pure-Python packages.
    pub native_extensions: Vec<NativeExtension>,
    /// Whether this package has native extensions.
    pub has_native_extensions: bool,
    /// Temp directory handle (kept alive to prevent cleanup).
    #[allow(dead_code)]
    temp_dir: Option<tempfile::TempDir>,
}

/// A native extension (.so file) found in a package.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NativeExtension {
    /// Relative path within the package (e.g., "numpy/core/_multiarray_umath.cpython-315-wasm32-wasi.so").
    /// This will be prefixed with the mount path when building the sandbox.
    pub relative_path: String,
    /// The raw bytes of the .so file.
    pub bytes: Vec<u8>,
}

impl ExtractedPackage {
    /// Extract a package from a file path.
    ///
    /// The format is auto-detected from the file extension.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The format cannot be detected
    /// - The archive cannot be read or extracted
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();

        let format = PackageFormat::detect(path).ok_or_else(|| {
            ErrorKind::Initialization(format!(
                "Cannot detect package format for '{}'. Expected .whl, .tar.gz, or directory.",
                path.display()
            ))
        })?;

        match format {
            PackageFormat::Wheel => Self::from_wheel(path),
            PackageFormat::TarGz => Self::from_tar_gz(path),
            PackageFormat::Directory => Self::from_directory(path),
        }
    }

    /// Extract a package from raw bytes.
    ///
    /// The format is specified explicitly since it cannot be detected from bytes alone.
    /// The `name_hint` is used for the package name if one cannot be detected from
    /// the archive contents (e.g., "numpy" or "requests-2.31.0").
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use eryx::package::{ExtractedPackage, PackageFormat};
    ///
    /// // Load from bytes (e.g., downloaded from a URL)
    /// let bytes = download_package("https://example.com/numpy-wasi.tar.gz").await?;
    /// let package = ExtractedPackage::from_bytes(&bytes, PackageFormat::TarGz, "numpy")?;
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The format is `Directory` (directories cannot be loaded from bytes)
    /// - The archive cannot be read or extracted
    pub fn from_bytes(
        bytes: &[u8],
        format: PackageFormat,
        name_hint: impl Into<String>,
    ) -> Result<Self, Error> {
        let name_hint = name_hint.into();

        match format {
            PackageFormat::Wheel => Self::from_wheel_bytes(bytes, &name_hint),
            PackageFormat::TarGz => Self::from_tar_gz_bytes(bytes, &name_hint),
            PackageFormat::Directory => Err(ErrorKind::Initialization(
                "Cannot load directory package from bytes. Use from_path() instead.".to_string(),
            )
            .into()),
        }
    }

    /// Extract a wheel from raw bytes.
    fn from_wheel_bytes(bytes: &[u8], name_hint: &str) -> Result<Self, Error> {
        let cursor = std::io::Cursor::new(bytes);
        Self::from_wheel_reader(cursor, name_hint)
    }

    /// Extract a tar.gz from raw bytes.
    fn from_tar_gz_bytes(bytes: &[u8], name_hint: &str) -> Result<Self, Error> {
        let cursor = std::io::Cursor::new(bytes);
        let decoder = flate2::read::GzDecoder::new(cursor);

        // Create temp directory for extraction
        let temp_dir = tempfile::TempDir::new()
            .map_err(|e| ErrorKind::Initialization(format!("Failed to create temp dir: {e}")))?;

        let extract_path = temp_dir.path();

        unpack_tar(decoder, extract_path)?;

        // Find native extensions and package name
        let (native_extensions, name) = Self::scan_for_extensions(extract_path)?;

        // Use name hint for package name if not found
        let name = name.unwrap_or_else(|| {
            // Handle names like "numpy-wasi" -> "numpy"
            name_hint.split('-').next().unwrap_or(name_hint).to_string()
        });

        let has_native_extensions = !native_extensions.is_empty();

        Ok(Self {
            name,
            python_path: extract_path.to_path_buf(),
            native_extensions,
            has_native_extensions,
            temp_dir: Some(temp_dir),
        })
    }

    /// Extract a standard wheel (.whl) file.
    fn from_wheel(path: &Path) -> Result<Self, Error> {
        let file = std::fs::File::open(path)
            .map_err(|e| ErrorKind::Initialization(format!("Failed to open wheel: {e}")))?;

        // Extract name hint from path (e.g., "requests-2.31.0-py3-none-any.whl" -> "requests")
        let name_hint = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.split('-').next().unwrap_or(s))
            .unwrap_or("unknown");

        Self::from_wheel_reader(file, name_hint)
    }

    /// Extract a wheel from a reader.
    fn from_wheel_reader<R: Read + Seek>(reader: R, name_hint: &str) -> Result<Self, Error> {
        let mut archive = zip::ZipArchive::new(reader)
            .map_err(|e| ErrorKind::Initialization(format!("Failed to read wheel archive: {e}")))?;

        // Create temp directory for extraction
        let temp_dir = tempfile::TempDir::new()
            .map_err(|e| ErrorKind::Initialization(format!("Failed to create temp dir: {e}")))?;

        let extract_path = temp_dir.path();

        if archive.len() > MAX_ARCHIVE_ENTRIES {
            return Err(ErrorKind::Initialization(format!(
                "Archive has {} entries, more than the limit of {MAX_ARCHIVE_ENTRIES}",
                archive.len()
            ))
            .into());
        }
        let mut remaining_bytes = MAX_EXTRACTED_BYTES;

        // Extract all files
        for i in 0..archive.len() {
            let mut file = archive.by_index(i).map_err(|e| {
                ErrorKind::Initialization(format!("Failed to read archive entry: {e}"))
            })?;

            // Reject entries that are absolute or escape the extraction dir
            // (`../`), which would otherwise write anywhere on the host.
            let enclosed = file.enclosed_name().ok_or_else(|| {
                ErrorKind::Initialization(format!(
                    "Archive entry has an unsafe path: {}",
                    file.name().unwrap_or_default()
                ))
            })?;
            let outpath = extract_path.join(enclosed);

            if file.is_symlink() {
                return Err(ErrorKind::Initialization(format!(
                    "Archive entry is a symlink: {}",
                    file.name().unwrap_or_default()
                ))
                .into());
            }

            if file.is_dir() {
                std::fs::create_dir_all(&outpath).map_err(|e| {
                    ErrorKind::Initialization(format!("Failed to create directory: {e}"))
                })?;
            } else {
                if let Some(parent) = outpath.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        ErrorKind::Initialization(format!("Failed to create parent directory: {e}"))
                    })?;
                }

                let mut outfile = std::fs::File::create(&outpath).map_err(|e| {
                    ErrorKind::Initialization(format!("Failed to create file: {e}"))
                })?;

                // Read one byte past the budget so an oversized entry is
                // detected without trusting its declared size.
                let copied =
                    std::io::copy(&mut (&mut file).take(remaining_bytes + 1), &mut outfile)
                        .map_err(|e| {
                            ErrorKind::Initialization(format!("Failed to extract file: {e}"))
                        })?;
                remaining_bytes = remaining_bytes.checked_sub(copied).ok_or_else(|| {
                    ErrorKind::Initialization(format!(
                        "Archive extracts to more than the limit of {MAX_EXTRACTED_BYTES} bytes"
                    ))
                })?;
            }
        }

        // Find native extensions and package name
        let (native_extensions, name) = Self::scan_for_extensions(extract_path)?;

        // Use name hint for package name if not found
        let name = name.unwrap_or_else(|| {
            // Handle names like "requests-2.31.0" -> "requests"
            name_hint.split('-').next().unwrap_or(name_hint).to_string()
        });

        let has_native_extensions = !native_extensions.is_empty();

        Ok(Self {
            name,
            python_path: extract_path.to_path_buf(),
            native_extensions,
            has_native_extensions,
            temp_dir: Some(temp_dir),
        })
    }

    /// Extract a tar.gz archive (wasi-wheels format).
    fn from_tar_gz(path: &Path) -> Result<Self, Error> {
        let file = std::fs::File::open(path)
            .map_err(|e| ErrorKind::Initialization(format!("Failed to open tar.gz: {e}")))?;

        let decoder = flate2::read::GzDecoder::new(file);

        // Create temp directory for extraction
        let temp_dir = tempfile::TempDir::new()
            .map_err(|e| ErrorKind::Initialization(format!("Failed to create temp dir: {e}")))?;

        let extract_path = temp_dir.path();

        unpack_tar(decoder, extract_path)?;

        // Find native extensions and package name
        let (native_extensions, name) = Self::scan_for_extensions(extract_path)?;

        // Use source filename for package name if not found
        let name = name.unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| {
                    // Handle names like "numpy-wasi.tar" -> "numpy"
                    s.split('-').next().unwrap_or(s).to_string()
                })
                .unwrap_or_else(|| "unknown".to_string())
        });

        let has_native_extensions = !native_extensions.is_empty();

        Ok(Self {
            name,
            python_path: extract_path.to_path_buf(),
            native_extensions,
            has_native_extensions,
            temp_dir: Some(temp_dir),
        })
    }

    /// Use a directory directly (no extraction needed).
    fn from_directory(path: &Path) -> Result<Self, Error> {
        if !path.is_dir() {
            return Err(ErrorKind::Initialization(format!(
                "Path is not a directory: {}",
                path.display()
            ))
            .into());
        }

        // Find native extensions and package name
        let (native_extensions, name) = Self::scan_for_extensions(path)?;

        // Use directory name as package name if not found
        let name = name.unwrap_or_else(|| {
            path.file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        });

        let has_native_extensions = !native_extensions.is_empty();

        Ok(Self {
            name,
            python_path: path.to_path_buf(),
            native_extensions,
            has_native_extensions,
            temp_dir: None,
        })
    }

    /// Scan a directory for native extensions (.so files) and try to detect package name.
    fn scan_for_extensions(dir: &Path) -> Result<(Vec<NativeExtension>, Option<String>), Error> {
        check_abi(dir)?;
        let mut extensions = Vec::new();
        let mut package_name = None;

        // Walk the directory tree
        for entry in walkdir::WalkDir::new(dir) {
            let entry = entry
                .map_err(|e| ErrorKind::Initialization(format!("Failed to walk directory: {e}")))?;

            let path = entry.path();

            // Look for .so files (native extensions). Only regular files: the
            // walk does not follow symlinks, and neither should reading them.
            if entry.file_type().is_file() && path.extension().is_some_and(|ext| ext == "so") {
                // Compute the relative path within the package directory
                let relative = path.strip_prefix(dir).map_err(|e| {
                    ErrorKind::Initialization(format!("Failed to compute relative path: {e}"))
                })?;

                let relative_path = relative
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");

                let bytes = std::fs::read(path).map_err(|e| {
                    ErrorKind::Initialization(format!("Failed to read .so file: {e}"))
                })?;

                extensions.push(NativeExtension {
                    relative_path,
                    bytes,
                });
            }

            // Try to detect package name from __init__.py in top-level directories
            if package_name.is_none()
                && path.file_name().is_some_and(|n| n == "__init__.py")
                && path.parent().is_some_and(|p| p.parent() == Some(dir))
            {
                // This is a top-level package
                package_name = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string());
            }
        }

        Ok((extensions, package_name))
    }
}

/// Refuse packages in `dir` built for another eryx: a `*.dist-info` whose
/// `ERYX_ABI` isn't [`WHEEL_ABI`]. Their extension modules would fail to link
/// with an unresolved symbol at best. A package without the marker (pure
/// Python, or built elsewhere) isn't checked.
fn check_abi(dir: &Path) -> Result<(), Error> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(package) = name.to_str().and_then(|n| n.strip_suffix(".dist-info")) else {
            continue;
        };
        let Ok(abi) = std::fs::read_to_string(entry.path().join("ERYX_ABI")) else {
            continue;
        };
        let abi = abi.trim();
        if abi != WHEEL_ABI {
            return Err(ErrorKind::Initialization(format!(
                "{package} is built for {abi}, but this eryx needs builds for {WHEEL_ABI} \
                 (https://wheels.eryx.run/{WHEEL_ABI}/simple/)"
            ))
            .into());
        }
    }
    Ok(())
}

/// Extract a tar archive into `dest`, accepting only regular files and
/// directories that stay inside it, within the size and entry limits.
fn unpack_tar<R: Read>(reader: R, dest: &Path) -> Result<(), Error> {
    let extract_error =
        |e: std::io::Error| ErrorKind::Initialization(format!("Failed to extract tar.gz: {e}"));
    let mut archive = tar::Archive::new(reader);
    let mut remaining_bytes = MAX_EXTRACTED_BYTES;

    for (index, entry) in archive.entries().map_err(extract_error)?.enumerate() {
        let mut entry = entry.map_err(extract_error)?;
        let path = entry.path().map_err(extract_error)?.display().to_string();

        if index >= MAX_ARCHIVE_ENTRIES {
            return Err(ErrorKind::Initialization(format!(
                "Archive has more than the limit of {MAX_ARCHIVE_ENTRIES} entries"
            ))
            .into());
        }

        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        if !kind.is_file() && !kind.is_dir() {
            return Err(ErrorKind::Initialization(format!(
                "Archive entry is not a regular file or directory: {path}"
            ))
            .into());
        }

        remaining_bytes = remaining_bytes.checked_sub(entry.size()).ok_or_else(|| {
            ErrorKind::Initialization(format!(
                "Archive extracts to more than the limit of {MAX_EXTRACTED_BYTES} bytes"
            ))
        })?;

        // `unpack_in` refuses (returns false for) paths escaping `dest`.
        if !entry.unpack_in(dest).map_err(extract_error)? {
            return Err(ErrorKind::Initialization(format!(
                "Archive entry has an unsafe path: {path}"
            ))
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_wheel_format() {
        assert_eq!(
            PackageFormat::detect(Path::new("requests-2.31.0-py3-none-any.whl")),
            Some(PackageFormat::Wheel)
        );
    }

    #[test]
    fn detect_tar_gz_format() {
        assert_eq!(
            PackageFormat::detect(Path::new("numpy-wasi.tar.gz")),
            Some(PackageFormat::TarGz)
        );
        assert_eq!(
            PackageFormat::detect(Path::new("package.tgz")),
            Some(PackageFormat::TarGz)
        );
    }

    #[test]
    fn wheel_entry_escaping_extract_dir_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;

        let mut buf = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut buf);
        writer.start_file("../escaped.txt", zip::write::SimpleFileOptions::default())?;
        writer.write_all(b"pwned")?;
        writer.finish()?;
        buf.set_position(0);

        let result = ExtractedPackage::from_wheel_reader(buf, "evil");
        assert!(
            matches!(result.as_ref().map_err(|e| e.kind()), Err(ErrorKind::Initialization(msg)) if msg.contains("unsafe path")),
            "expected unsafe path error, got {:?}",
            result.map(|p| p.name)
        );
        Ok(())
    }

    #[test]
    fn tar_symlink_entry_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        builder.append_link(&mut header, "pkg/evil.so", "/etc/passwd")?;
        let tar = builder.into_inner()?;

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar)?;
        let result = ExtractedPackage::from_tar_gz_bytes(&gz.finish()?, "evil");
        assert!(
            matches!(result.as_ref().map_err(|e| e.kind()), Err(ErrorKind::Initialization(msg)) if msg.contains("not a regular file")),
            "expected symlink rejection, got {:?}",
            result.map(|p| p.name)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_scan_skips_symlinked_extensions() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::TempDir::new()?;
        std::fs::write(dir.path().join("real.so"), b"\0asm")?;
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("link.so"))?;

        let package = ExtractedPackage::from_directory(dir.path())?;
        let names: Vec<_> = package
            .native_extensions
            .iter()
            .map(|ext| ext.relative_path.as_str())
            .collect();
        assert_eq!(names, ["real.so"]);
        Ok(())
    }

    /// A wheel to `from_bytes`, holding `files` (name, contents).
    fn wheel(files: &[(&str, &str)]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut buf);
        for (name, contents) in files {
            writer.start_file(*name, zip::write::SimpleFileOptions::default())?;
            writer.write_all(contents.as_bytes())?;
        }
        writer.finish()?;
        Ok(buf.into_inner())
    }

    /// A wheel whose `ERYX_ABI` isn't this eryx's is refused, saying what it
    /// is and what's needed; one with this eryx's, or none, loads.
    #[test]
    fn wheels_for_another_abi_are_refused() -> Result<(), Box<dyn std::error::Error>> {
        let marked = |abi: &str| {
            wheel(&[
                ("demo/__init__.py", ""),
                ("demo-1.0.dist-info/METADATA", "Name: demo\n"),
                ("demo-1.0.dist-info/ERYX_ABI", abi),
            ])
        };
        // Another CPython, and the same CPython with another wasi-sdk
        for other in ["cp314-wasip2-sdk34", "cp315-wasip2-sdk34"] {
            let result = ExtractedPackage::from_bytes(
                &marked(&format!("{other}\n"))?,
                PackageFormat::Wheel,
                "demo-1.0-x.whl",
            );
            let Err(err) = result else {
                panic!("a {other} wheel loaded");
            };
            let message = err.to_string();
            assert!(
                message.contains(&format!("demo-1.0 is built for {other}"))
                    && message.contains(&format!("needs builds for {WHEEL_ABI}")),
                "{message}"
            );
        }
        ExtractedPackage::from_bytes(
            &marked(&format!("{WHEEL_ABI}\n"))?,
            PackageFormat::Wheel,
            "demo-1.0-x.whl",
        )?;
        let unmarked = wheel(&[
            ("demo/__init__.py", ""),
            ("demo-1.0.dist-info/METADATA", ""),
        ])?;
        ExtractedPackage::from_bytes(&unmarked, PackageFormat::Wheel, "demo-1.0-x.whl")?;
        Ok(())
    }

    /// `WHEEL_ABI` follows the wasi-sdk eryx's runtime is built with.
    #[test]
    fn wheel_abi_is_the_runtimes_wasi_sdk() {
        let mise = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../mise.toml"));
        let sdk = mise
            .lines()
            .find_map(|l| l.strip_prefix("wasi_sdk_version = \"wasi-sdk-"))
            .and_then(|v| v.strip_suffix('"'));
        assert_eq!(
            Some(WHEEL_ABI),
            sdk.map(|s| format!("cp315-wasip2-sdk{s}")).as_deref()
        );
    }

    #[test]
    fn detect_unknown_format() {
        assert_eq!(PackageFormat::detect(Path::new("file.txt")), None);
        assert_eq!(PackageFormat::detect(Path::new("file.zip")), None);
    }
}
