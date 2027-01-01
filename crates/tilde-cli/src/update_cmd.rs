//! `tilde update`: download and install the latest GitHub release.

use super::*;

pub(crate) async fn run(args: UpdateArgs) -> Result<ExitCode, String> {
    let client = update::http_client(Duration::from_secs(120))?;
    let release = update::fetch_latest(&client).await?;
    let current = update::current_version();
    if args.check {
        report_check(&release.version, current);
        update::record_checked_version(&release.version);
        return Ok(ExitCode::SUCCESS);
    }
    match apply_release(&client, &release, current).await? {
        ApplyOutcome::UpToDate => println!("tilde {current} is up to date"),
        ApplyOutcome::Updated(to) => println!("updated tilde {current} -> {to}"),
    }
    update::record_checked_version(&release.version);
    Ok(ExitCode::SUCCESS)
}

pub(crate) enum ApplyOutcome {
    UpToDate,
    Updated(String),
}

/// Downloads, verifies and installs `release` when it is newer than `current`.
/// Shared by `tilde update` and the TUI `/update` command.
pub(crate) async fn apply_release(
    client: &reqwest::Client,
    release: &update::Release,
    current: &str,
) -> Result<ApplyOutcome, String> {
    if !update::is_newer(&release.version, current) {
        return Ok(ApplyOutcome::UpToDate);
    }
    let target = update::release_target()
        .ok_or_else(|| "no prebuilt release for this platform and architecture".to_string())?;
    let exe = std::env::current_exe()
        .map_err(|error| format!("cannot locate running binary: {error}"))?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    if homebrew_managed(&exe) {
        return Err(format!(
            "{} is managed by Homebrew; run `brew upgrade tilde`",
            exe.display()
        ));
    }
    let archive_name = update::archive_name(&release.version, target);
    let archive = release
        .asset(&archive_name)
        .ok_or_else(|| format!("release v{} has no {archive_name} asset", release.version))?;
    let checksum_name = format!("{archive_name}.sha256");
    let checksum = release
        .asset(&checksum_name)
        .ok_or_else(|| format!("release v{} has no {checksum_name} asset", release.version))?;
    let expected = update::download_text(client, &checksum.url).await?;
    let bytes = update::download_bytes(client, &archive.url).await?;
    update::verify_sha256(&bytes, &expected)?;
    let temp = extract_dir(&release.version)?;
    let result = install_archive(&bytes, &archive_name, &temp, &release.version, target, &exe);
    let _ = std::fs::remove_dir_all(&temp);
    result?;
    Ok(ApplyOutcome::Updated(release.version.clone()))
}

/// TUI `/update`: installs the latest release and reports the outcome back to
/// the event loop, which restarts into the new binary.
pub(crate) struct CliUpdater;

#[async_trait::async_trait]
impl tilde_tui::Updater for CliUpdater {
    async fn install(&self) -> tilde_tui::UpdateOutcome {
        let current = update::current_version().to_string();
        let result = async {
            let client = update::http_client(Duration::from_secs(120))?;
            let release = update::fetch_latest(&client).await?;
            apply_release(&client, &release, &current).await
        }
        .await;
        match result {
            Ok(ApplyOutcome::UpToDate) => tilde_tui::UpdateOutcome::UpToDate { current },
            Ok(ApplyOutcome::Updated(to)) => {
                update::record_checked_version(&to);
                tilde_tui::UpdateOutcome::Updated { from: current, to }
            }
            Err(error) => tilde_tui::UpdateOutcome::Failed(error),
        }
    }
}

fn report_check(latest: &str, current: &str) {
    if update::is_newer(latest, current) {
        println!("update available: tilde {current} -> {latest}");
        println!("run `tilde update` to install it");
    } else {
        println!("tilde {current} is up to date");
    }
}

fn extract_dir(version: &str) -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "tilde-update-{version}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    Ok(dir)
}

fn homebrew_managed(path: &Path) -> bool {
    let path = path.to_string_lossy();
    path.contains("/Cellar/") || path.contains("/homebrew/") || path.contains("/linuxbrew/")
}

fn install_archive(
    bytes: &[u8],
    archive_name: &str,
    temp: &Path,
    version: &str,
    target: &str,
    exe: &Path,
) -> Result<(), String> {
    let extracted = extract_binary(bytes, archive_name, temp, version, target)?;
    replace_binary(exe, &extracted)
}

fn extract_binary(
    bytes: &[u8],
    archive_name: &str,
    temp: &Path,
    version: &str,
    target: &str,
) -> Result<PathBuf, String> {
    let archive_path = temp.join(archive_name);
    std::fs::write(&archive_path, bytes)
        .map_err(|error| format!("{}: {error}", archive_path.display()))?;
    unpack(&archive_path, temp)?;
    let binary_name = if cfg!(windows) { "tilde.exe" } else { "tilde" };
    let extracted = temp
        .join(format!("tilde-{version}-{target}"))
        .join(binary_name);
    if !extracted.is_file() {
        return Err(format!("archive did not contain {}", extracted.display()));
    }
    Ok(extracted)
}

#[cfg(not(windows))]
fn unpack(archive: &Path, dest: &Path) -> Result<(), String> {
    let file =
        std::fs::File::open(archive).map_err(|error| format!("{}: {error}", archive.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.unpack(dest)
        .map_err(|error| format!("cannot extract {}: {error}", archive.display()))
}

#[cfg(windows)]
fn unpack(archive: &Path, dest: &Path) -> Result<(), String> {
    let file =
        std::fs::File::open(archive).map_err(|error| format!("{}: {error}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|error| format!("cannot open {}: {error}", archive.display()))?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| format!("cannot read {}: {error}", archive.display()))?;
        let Some(relative) = entry.enclosed_name() else {
            return Err("archive contains an unsafe path".to_string());
        };
        let path = dest.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        let mut out =
            std::fs::File::create(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(())
}

fn replace_binary(exe: &Path, extracted: &Path) -> Result<(), String> {
    let parent = exe
        .parent()
        .ok_or_else(|| format!("cannot find directory of {}", exe.display()))?;
    let name = exe
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("tilde");
    let staged = parent.join(format!(".{name}.new-{}", std::process::id()));
    if let Err(error) = stage_binary(extracted, &staged) {
        let _ = std::fs::remove_file(&staged);
        return Err(replace_error(exe, error));
    }
    if let Err(error) = swap_binary(&staged, exe) {
        let _ = std::fs::remove_file(&staged);
        return Err(replace_error(exe, error));
    }
    Ok(())
}

fn stage_binary(extracted: &Path, staged: &Path) -> std::io::Result<()> {
    std::fs::copy(extracted, staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn swap_binary(staged: &Path, exe: &Path) -> std::io::Result<()> {
    std::fs::rename(staged, exe)
}

#[cfg(windows)]
fn swap_binary(staged: &Path, exe: &Path) -> std::io::Result<()> {
    let old = exe.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old)?;
    match std::fs::rename(staged, exe) {
        Ok(()) => {
            // The previous binary is locked by this running process on
            // Windows; leave the `.old` file for the next update to clean up.
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::rename(&old, exe);
            Err(error)
        }
    }
}

fn replace_error(exe: &Path, error: std::io::Error) -> String {
    let path = exe.display().to_string();
    let hint = if path.contains("/Cellar/") || path.contains("/homebrew/") {
        "installed via Homebrew; run `brew upgrade tilde`"
    } else if error.kind() == std::io::ErrorKind::PermissionDenied {
        "permission denied; reinstall with the install script or update with sufficient permissions"
    } else {
        return format!("cannot replace {path}: {error}");
    };
    format!("cannot replace {path}: {error} ({hint})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_report_mentions_newer_release() {
        report_check("0.2.0", "0.1.0");
        report_check("0.1.0", "0.1.0");
    }

    #[test]
    fn homebrew_managed_paths_are_detected() {
        assert!(homebrew_managed(Path::new(
            "/opt/homebrew/Cellar/tilde/0.2.0/bin/tilde"
        )));
        assert!(homebrew_managed(Path::new(
            "/usr/local/Cellar/tilde/0.2.0/bin/tilde"
        )));
        assert!(homebrew_managed(Path::new(
            "/home/linuxbrew/.linuxbrew/Cellar/tilde/0.2.0/bin/tilde"
        )));
        assert!(!homebrew_managed(Path::new("/home/dev/.local/bin/tilde")));
        assert!(!homebrew_managed(Path::new("/usr/local/bin/tilde")));
    }

    #[test]
    fn replace_binary_swaps_the_target_file() {
        let dir =
            std::env::temp_dir().join(format!("tilde-update-replace-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("tilde");
        let new_binary = dir.join("new-binary");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new_binary, b"new").unwrap();
        replace_binary(&exe, &new_binary).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".new-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "staged files left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn extract_binary_unpacks_the_release_layout() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let dir =
            std::env::temp_dir().join(format!("tilde-update-extract-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let data = b"#!/bin/sh\necho hi\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                "tilde-0.2.0-x86_64-unknown-linux-gnu/tilde",
                &data[..],
            )
            .unwrap();
        let encoder = builder.into_inner().unwrap();
        let bytes = encoder.finish().unwrap();
        let extracted = extract_binary(
            &bytes,
            "tilde-0.2.0-x86_64-unknown-linux-gnu.tar.gz",
            &dir,
            "0.2.0",
            "x86_64-unknown-linux-gnu",
        )
        .unwrap();
        assert_eq!(std::fs::read(&extracted).unwrap(), data);
        assert!(extract_binary(
            &bytes,
            "tilde-0.2.0-x86_64-unknown-linux-gnu.tar.gz",
            &dir,
            "9.9.9",
            "x86_64-unknown-linux-gnu",
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
