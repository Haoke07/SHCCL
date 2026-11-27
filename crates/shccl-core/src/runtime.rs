use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::download::Downloader;
use crate::error::{Error, Result};
use crate::java::{JavaRuntime, detect_java};
use crate::paths::LauncherPaths;
use crate::progress::{Phase, ProgressEvent, ProgressSink};

const ZULU_PACKAGES_URL: &str = "https://api.azul.com/metadata/v1/zulu/packages/";

#[derive(Debug, Deserialize)]
struct ZuluPackageListing {
    package_uuid: String,
    java_version: Vec<u32>,
}

#[derive(Debug, Deserialize)]
struct ZuluPackage {
    download_url: String,
    sha256_hash: String,
    name: String,
}

/// Resolves and installs shared Azul Zulu runtimes under `<root>/runtime`.
#[derive(Clone)]
pub(crate) struct RuntimeManager {
    downloader: Downloader,
}

impl RuntimeManager {
    pub(crate) fn new(downloader: Downloader) -> Self {
        Self { downloader }
    }

    pub(crate) async fn resolve(
        &self,
        paths: &LauncherPaths,
        required: Option<u32>,
        sink: &ProgressSink,
    ) -> Result<JavaRuntime> {
        let required = required.unwrap_or(21);
        let (os, api_arch, cache_arch) = platform()?;
        let runtime_dir = paths
            .runtimes_dir()
            .join(format!("zulu-{required}-{os}-{cache_arch}"));
        if let Some(executable) = find_java(&runtime_dir) {
            if let Ok(java) = detect_java(Some(&executable), Some(required)) {
                return Ok(java);
            }
            // A partial or incompatible cache is never trusted.
            tokio::fs::remove_dir_all(&runtime_dir).await?;
        }

        sink(ProgressEvent::Step {
            phase: Phase::Runtime,
            message: format!("finding Azul Zulu Java {required} for {os}/{cache_arch}"),
        });
        let package = match self.fetch_package(required, os, api_arch, "jre").await {
            Ok(package) => package,
            Err(error) => {
                // Azul does not publish every release as a standalone JRE. A JDK is
                // fully compatible and makes provisioning available on those targets.
                tracing::debug!("Zulu JRE unavailable, falling back to JDK: {error}");
                self.fetch_package(required, os, api_arch, "jdk").await?
            }
        };

        // Azul's package name already includes the archive extension.
        let archive = paths.runtimes_dir().join(&package.name);
        sink(ProgressEvent::Step {
            phase: Phase::Runtime,
            message: format!("downloading {}", package.name),
        });
        self.download_archive(&package, &archive, sink).await?;

        sink(ProgressEvent::Step {
            phase: Phase::Runtime,
            message: format!("installing {}", package.name),
        });
        let extract_root = runtime_dir.with_extension("extracting");
        if extract_root.exists() {
            tokio::fs::remove_dir_all(&extract_root).await?;
        }
        let archive_for_task = archive.clone();
        let extract_for_task = extract_root.clone();
        tokio::task::spawn_blocking(move || extract_zip(&archive_for_task, &extract_for_task))
            .await
            .map_err(|error| {
                Error::Download(format!("runtime extraction task failed: {error}"))
            })??;

        let extracted_java = find_java(&extract_root).ok_or_else(|| {
            Error::Download(format!(
                "{} did not contain a Java executable",
                package.name
            ))
        })?;
        let relative = extracted_java.strip_prefix(&extract_root).map_err(|_| {
            Error::Download("could not determine extracted Java location".to_string())
        })?;
        let staged_java = runtime_dir.join(relative);

        if runtime_dir.exists() {
            tokio::fs::remove_dir_all(&runtime_dir).await?;
        }
        tokio::fs::rename(&extract_root, &runtime_dir).await?;
        let java = detect_java(Some(&staged_java), Some(required))?;
        let _ = tokio::fs::remove_file(&archive).await;
        Ok(java)
    }

    async fn fetch_package(
        &self,
        major: u32,
        os: &str,
        arch: &str,
        package_type: &str,
    ) -> Result<ZuluPackage> {
        let url = format!(
            "{ZULU_PACKAGES_URL}?java_version={major}&os={os}&arch={arch}&hw_bitness=64&archive_type=zip&java_package_type={package_type}&latest=true"
        );
        let packages: Vec<ZuluPackageListing> = self.downloader.fetch_json(&url).await?;
        let package = packages
            .into_iter()
            .find(|package| package.java_version.first() == Some(&major))
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "Azul Zulu has no Java {major} {package_type} for {os}/{arch}"
                ))
            })?;
        self.downloader
            .fetch_json(&format!("{ZULU_PACKAGES_URL}{}", package.package_uuid))
            .await
    }

    async fn download_archive(
        &self,
        package: &ZuluPackage,
        archive: &Path,
        sink: &ProgressSink,
    ) -> Result<()> {
        self.downloader
            .download_sha256(
                &package.download_url,
                archive,
                &package.sha256_hash,
                Phase::Runtime,
                sink,
            )
            .await
    }
}

fn platform() -> Result<(&'static str, &'static str, &'static str)> {
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "windows" => "windows",
        "macos" => "macos",
        other => {
            return Err(Error::Unsupported(format!(
                "Zulu runtime download is not supported on {other}"
            )));
        }
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86",
        "aarch64" => "arm",
        other => {
            return Err(Error::Unsupported(format!(
                "Zulu runtime download is not supported on {other}"
            )));
        }
    };
    let cache_arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => unreachable!("platform architecture was validated above"),
    };
    Ok((os, arch, cache_arch))
}

fn java_executable(runtime_dir: &Path) -> PathBuf {
    runtime_dir
        .join("bin")
        .join(if cfg!(windows) { "java.exe" } else { "java" })
}

fn find_java(root: &Path) -> Option<PathBuf> {
    let direct = java_executable(root);
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(root).ok()?.flatten().find_map(|entry| {
        let path = entry.path();
        path.is_dir()
            .then(|| java_executable(&path))
            .filter(|java| java.is_file())
    })
}

fn extract_zip(archive: &Path, destination: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut links = Vec::new();

    // Extract ordinary entries before creating any links. This guarantees no
    // later archive entry can write through a symlink supplied by the archive.
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let enclosed = safe_archive_path(&entry)?;
        let output = destination.join(&enclosed);
        if entry.is_symlink() {
            let mut target = String::new();
            std::io::Read::read_to_string(&mut entry, &mut target)?;
            links.push((enclosed, target));
        } else if entry.is_dir() {
            std::fs::create_dir_all(output)?;
        } else {
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut output_file = std::fs::File::create(&output)?;
            std::io::copy(&mut entry, &mut output_file)?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&output, std::fs::Permissions::from_mode(mode))?;
            }
        }
    }

    for (link, target) in links {
        create_safe_symlink(destination, &link, &target)?;
    }
    Ok(())
}

fn safe_archive_path(entry: &zip::read::ZipFile<'_, std::fs::File>) -> Result<PathBuf> {
    let enclosed = entry.enclosed_name().ok_or_else(|| {
        Error::Download(format!(
            "runtime archive contains unsafe path: {}",
            entry.name()
        ))
    })?;
    if enclosed.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(Error::Download(format!(
            "runtime archive contains unsafe path: {}",
            entry.name()
        )));
    }
    Ok(enclosed)
}

fn create_safe_symlink(destination: &Path, link: &Path, target: &str) -> Result<()> {
    let target = Path::new(target);
    if target.is_absolute()
        || target
            .components()
            .any(|component| matches!(component, Component::Prefix(_)))
    {
        return Err(Error::Download(format!(
            "runtime archive contains absolute symlink target: {} -> {}",
            link.display(),
            target.display()
        )));
    }

    // Normalize the target from the link's parent without touching the file
    // system. A `..` may stay within the runtime root, but can never escape it.
    let mut components: Vec<PathBuf> = link
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(PathBuf::from(value)),
            Component::CurDir => None,
            _ => None,
        })
        .collect();
    for component in target.components() {
        match component {
            Component::Normal(value) => components.push(PathBuf::from(value)),
            Component::CurDir => {}
            Component::ParentDir => {
                if components.pop().is_none() {
                    return Err(Error::Download(format!(
                        "runtime archive symlink escapes runtime root: {} -> {}",
                        link.display(),
                        target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                unreachable!("absolute targets were rejected")
            }
        }
    }

    let output = destination.join(link);
    if output.exists() {
        return Err(Error::Download(format!(
            "runtime archive symlink conflicts with an existing entry: {}",
            link.display()
        )));
    }
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, output)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (output, components);
        Err(Error::Unsupported(
            "Zulu ZIP symlinks are not supported on this platform".to_string(),
        ))
    }
}
