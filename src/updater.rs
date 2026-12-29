//! updater.rs — check GitHub releases, download, replace in place, restart.
//! A release is one tested unit: the desktop executable (macOS: the sealed
//! `.app` bundle). The updater always stages and swaps that unit.

use serde::Deserialize;
use std::io::Read;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;

const RELEASES_API: &str = "https://api.github.com/repos/ruibeard/backup-sync-tool/releases/latest";

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String, // e.g. "v0.2.0"
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    /// `sha256:<hex>` of the file, from GitHub.
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Clone)]
pub struct UpdateInfo {
    pub version: String,
    url: String,
    digest: Option<String>,
}

pub enum CheckResult {
    UpdateAvailable(UpdateInfo),
    UpToDate,
    Error(String),
}

pub fn check(current_version: &str) -> CheckResult {
    let release = match fetch_latest_release() {
        Ok(release) => release,
        Err(error) => return CheckResult::Error(error),
    };

    let version = release.tag_name.trim_start_matches('v').to_string();

    if !is_newer(&version, current_version) {
        return CheckResult::UpToDate;
    }

    let asset = match find_asset_for_platform(&release.assets) {
        Some(asset) => asset,
        None => {
            return CheckResult::Error(format!(
                "Release {version} has no asset for this platform ({})",
                std::env::consts::OS
            ));
        }
    };

    CheckResult::UpdateAvailable(UpdateInfo {
        version,
        url: asset.browser_download_url.clone(),
        digest: asset.digest.clone(),
    })
}

fn fetch_latest_release() -> Result<GhRelease, String> {
    let resp = ureq::get(RELEASES_API)
        .set("User-Agent", "backup-sync-tool-updater")
        .timeout(std::time::Duration::from_secs(10))
        .call()
        .map_err(|error| error.to_string())?;

    let body = resp.into_string().map_err(|error| error.to_string())?;
    serde_json::from_str(&body).map_err(|error| format!("Invalid release JSON: {error}"))
}

fn find_asset_for_platform(assets: &[GhAsset]) -> Option<&GhAsset> {
    #[cfg(windows)]
    {
        assets
            .iter()
            .find(|a| a.name == "backupsynctool-windows-amd64.zip")
    }
    #[cfg(target_os = "macos")]
    {
        let arch = std::env::consts::ARCH; // aarch64 | x86_64
        let arch_aliases: &[&str] = match arch {
            "aarch64" => &["aarch64", "arm64"],
            other => &[other],
        };
        for alias in arch_aliases {
            let want = format!("backupsynctool-macos-{alias}.tar.gz");
            if let Some(a) = assets.iter().find(|a| a.name == want) {
                return Some(a);
            }
        }
        None
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = assets;
        None
    }
}

/// Download the release, check it, swap the app and quit. Returns only on failure.
/// `background`: the new version starts hidden, because this one was hidden.
pub fn download_and_replace(update: &UpdateInfo, background: bool) -> Result<(), String> {
    let mut buf = Vec::new();
    ureq::get(&update.url)
        .set("User-Agent", "backup-sync-tool-updater")
        .timeout(std::time::Duration::from_secs(120))
        .call()
        .map_err(|e| e.to_string())?
        .into_reader()
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    verify_digest(&buf, update.digest.as_deref())?;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    replace_windows(&exe, &buf, background)?;
    #[cfg(target_os = "macos")]
    replace_macos(&exe, &buf, background)?;
    std::process::exit(0);
}

/// The download must be the file GitHub holds, byte for byte. Releases from
/// before GitHub stored digests have none to compare.
fn verify_digest(buf: &[u8], digest: Option<&str>) -> Result<(), String> {
    let Some(want) = digest.and_then(|d| d.strip_prefix("sha256:")) else {
        return Ok(());
    };
    let got = hex::encode(ring::digest::digest(&ring::digest::SHA256, buf));
    if got.eq_ignore_ascii_case(want) {
        Ok(())
    } else {
        Err("The downloaded update is damaged. Try again later.".into())
    }
}

#[cfg(windows)]
fn replace_windows(exe: &Path, buf: &[u8], background: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    // No console window flashes up while the update installs.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let stage = std::env::temp_dir().join(format!("backupsynctool-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    let archive = stage.join("update.zip");
    std::fs::write(&archive, buf).map_err(|e| e.to_string())?;

    // Shell.Application ZIP extraction is present on Windows 7 and avoids
    // depending on Expand-Archive, which was introduced in later PowerShell.
    let app = stage.join("backupsynctool.exe");
    let ps = format!(
        "$zip={zip};$dest={dest};$shell=New-Object -ComObject Shell.Application;\
         $source=$shell.NameSpace($zip);$target=$shell.NameSpace($dest);\
         if(($null -eq $source) -or ($null -eq $target)){{exit 2}};\
         $target.CopyHere($source.Items(),20);\
         for($i=0;$i -lt 300;$i++){{\
           if(Test-Path {app}){{exit 0}};\
           Start-Sleep -Milliseconds 100\
         }};exit 3",
        zip = powershell_literal(&archive),
        dest = powershell_literal(&stage),
        app = powershell_literal(&app),
    );
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|error| format!("Could not extract update bundle: {error}"))?;
    if !status.success() || !app.is_file() {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("The Windows update archive is incomplete or could not be extracted.".into());
    }

    let bat_path = stage.join("install-update.bat");
    let old_app = stage.join("backupsynctool.old.exe");
    std::fs::copy(exe, &old_app)
        .map_err(|error| format!("Could not stage app rollback copy: {error}"))?;

    // The path goes in through the environment: cmd reads a batch file in the
    // old DOS code page, which breaks accents, and expands every "%" in it.
    let bat = "@echo off\r\n\
         ping 127.0.0.1 -n 3 >nul\r\n\
         for /L %%i in (1,1,30) do (\r\n\
           move /y \"%~dp0backupsynctool.exe\" \"%BST_APP%\" >nul 2>&1 && goto app_done\r\n\
           ping 127.0.0.1 -n 2 >nul\r\n\
         )\r\n\
         move /y \"%~dp0backupsynctool.old.exe\" \"%BST_APP%\" >nul 2>&1\r\n\
         :app_done\r\n\
         start \"\" \"%BST_APP%\" %BST_ARGS%\r\n\
         (goto) 2>nul & rmdir /s /q \"%~dp0\"\r\n";
    std::fs::write(&bat_path, bat).map_err(|e| e.to_string())?;

    std::process::Command::new("cmd")
        .arg("/c")
        .arg(&bat_path)
        .env("BST_APP", exe)
        .env("BST_ARGS", if background { "--background" } else { "" })
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(windows)]
fn powershell_literal(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

#[cfg(target_os = "macos")]
fn replace_macos(exe: &Path, buf: &[u8], background: bool) -> Result<(), String> {
    let staged_app = extract_via_system_tar(buf)?;
    let app_root = macos_app_root(exe)?;
    verify_macos_update_app(&staged_app, &app_root)?;

    // Copy the verified bundle beside the installed app before exit. Both
    // final renames are then same-volume directory operations.
    let parent = app_root
        .parent()
        .ok_or_else(|| "The app bundle has no install directory.".to_string())?;
    let prepared = parent.join(format!(
        ".Backup Sync Tool.update-{}.app",
        std::process::id()
    ));
    let rollback = parent.join(format!(
        ".Backup Sync Tool.rollback-{}.app",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&prepared);
    let _ = std::fs::remove_dir_all(&rollback);
    let status = std::process::Command::new("ditto")
        .arg(&staged_app)
        .arg(&prepared)
        .status()
        .map_err(|error| format!("Could not stage the app update: {error}"))?;
    if !status.success() {
        return Err("Could not stage the app update beside the installed app.".into());
    }
    verify_macos_update_app(&prepared, &app_root)?;

    let stage = staged_app
        .parent()
        .ok_or_else(|| "Update staging directory is unavailable.".to_string())?;
    let script_path = stage.join("install-update.sh");
    let script = format!(
        "#!/bin/bash\nset -e\nsleep 1\n\
         mv {current} {rollback}\n\
         if mv {prepared} {current}; then\n\
           open {current}{args}\n\
           rm -rf {rollback} {stage}\n\
         else\n\
           mv {rollback} {current}\n\
           open {current}{args}\n\
           exit 12\n\
         fi\n",
        current = bash_literal(&app_root),
        rollback = bash_literal(&rollback),
        prepared = bash_literal(&prepared),
        stage = bash_literal(stage),
        args = if background { " --args --background" } else { "" },
    );
    std::fs::write(&script_path, script).map_err(|e| e.to_string())?;
    set_executable(&script_path)?;

    std::process::Command::new("bash")
        .arg(&script_path)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn extract_via_system_tar(buf: &[u8]) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("backupsynctool-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tgz = dir.join("update.tar.gz");
    std::fs::write(&tgz, buf).map_err(|e| e.to_string())?;

    let status = std::process::Command::new("tar")
        .args(["-xzf", &tgz.to_string_lossy(), "-C", &dir.to_string_lossy()])
        .status()
        .map_err(|e| format!("tar: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&dir);
        return Err("tar extract failed".into());
    }

    find_app_bundle(&dir)
}

#[cfg(target_os = "macos")]
fn find_app_bundle(root: &Path) -> Result<PathBuf, String> {
    let direct = root.join("Backup Sync Tool.app");
    if direct.join("Contents/MacOS/backupsynctool").is_file() {
        return Ok(direct);
    }
    Err("archive has no complete Backup Sync Tool.app bundle".into())
}

#[cfg(target_os = "macos")]
fn macos_app_root(exe: &Path) -> Result<PathBuf, String> {
    let executable_dir = exe
        .parent()
        .ok_or_else(|| "The running executable has no install directory.".to_string())?;
    if executable_dir.file_name().and_then(|name| name.to_str()) == Some("MacOS") {
        let contents = executable_dir
            .parent()
            .ok_or_else(|| "The app bundle has no Contents directory.".to_string())?;
        let app_root = contents
            .parent()
            .ok_or_else(|| "The app bundle root is unavailable.".to_string())?;
        if app_root.extension().and_then(|ext| ext.to_str()) == Some("app") {
            return Ok(app_root.to_path_buf());
        }
    }
    Err("Auto-update requires the packaged Backup Sync Tool.app.".into())
}

/// The update must have a valid signature from the team that signed the
/// installed app. A local build has no team: any valid signature will do.
#[cfg(target_os = "macos")]
fn verify_macos_update_app(app: &Path, installed: &Path) -> Result<(), String> {
    let mut codesign = std::process::Command::new("codesign");
    codesign.args(["--verify", "--strict"]);
    if let Some(team) = signing_team(installed) {
        codesign.arg(format!(
            "-R=anchor apple generic and certificate leaf[subject.OU] = \"{team}\""
        ));
    }
    let signature = codesign
        .arg(app)
        .status()
        .map_err(|error| format!("Could not verify the update signature: {error}"))?;
    if !signature.success() {
        return Err("The update is not signed by the maker of this app.".into());
    }
    Ok(())
}

/// Apple team that signed `app`; none for a local (ad-hoc) build.
#[cfg(target_os = "macos")]
fn signing_team(app: &Path) -> Option<String> {
    let output = std::process::Command::new("codesign").arg("-dv").arg(app).output().ok()?;
    parse_team(&String::from_utf8_lossy(&output.stderr))
}

#[cfg(target_os = "macos")]
fn parse_team(details: &str) -> Option<String> {
    let team = details.lines().find_map(|l| l.strip_prefix("TeamIdentifier="))?;
    (team != "not set").then(|| team.to_string())
}

#[cfg(target_os = "macos")]
fn bash_literal(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(target_os = "macos")]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .map_err(|e| e.to_string())?
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(|e| e.to_string())
}

/// Releases up to 2026.1.18 were numbered by year; every later number is newer.
fn is_newer(candidate: &str, current: &str) -> bool {
    fn parse(v: &str) -> (u32, u32, u32) {
        let mut parts = v.trim_start_matches('v').splitn(3, '.');
        let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (if major >= 2026 { 0 } else { major }, minor, patch)
    }
    parse(candidate) > parse(current)
}

/// Background-friendly check; returns a short status string for logs/UI.
#[cfg_attr(windows, allow(dead_code))] // macOS shell only
pub fn check_status_line(current_version: &str) -> String {
    match check(current_version) {
        CheckResult::UpToDate => "updater: up to date".into(),
        CheckResult::UpdateAvailable(info) => {
            format!("updater: v{} available — open the app to install it", info.version)
        }
        CheckResult::Error(e) => format!("updater: check failed ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_newer_compares_numbers() {
        assert!(is_newer("2.0.10", "2.0.9"));
        assert!(!is_newer("2.0.9", "2.0.10"));
        assert!(!is_newer("2.0.0", "2.0.0"));
        assert!(is_newer("v2.1.0", "2.0.99"));
    }

    #[test]
    fn year_numbers_are_older() {
        assert!(is_newer("2.0.0", "2026.1.18"));
        assert!(!is_newer("2026.1.18", "2.0.0"));
    }

    #[test]
    fn a_damaged_download_is_refused() {
        let abc = "sha256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        assert!(verify_digest(b"abc", Some(abc)).is_ok());
        assert!(verify_digest(b"abd", Some(abc)).is_err());
        assert!(verify_digest(b"abc", None).is_ok());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn signing_team_is_read_from_codesign() {
        assert_eq!(parse_team("Format=app\nTeamIdentifier=AB12CD34EF\n"), Some("AB12CD34EF".into()));
        assert_eq!(parse_team("Signature=adhoc\nTeamIdentifier=not set\n"), None);
    }

    fn asset(name: &str) -> GhAsset {
        GhAsset {
            name: name.into(),
            browser_download_url: format!("https://example.invalid/{name}"),
            digest: None,
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn mac_repair_selects_only_exact_arch_complete_bundle() {
        let arch = std::env::consts::ARCH;
        let wanted = format!("backupsynctool-macos-{arch}.tar.gz");
        let assets = vec![
            asset("backupsynctool"),
            asset("backupsynctool-macos-wrong.tar.gz"),
            asset(&wanted),
        ];
        assert_eq!(find_asset_for_platform(&assets).unwrap().name, wanted);
        assert!(find_asset_for_platform(&assets[..2]).is_none());
    }

    #[test]
    #[cfg(windows)]
    fn windows_repair_selects_only_complete_zip() {
        let assets = vec![
            asset("backupsynctool.exe"),
            asset("backupsynctool-windows-amd64.zip"),
        ];
        assert_eq!(
            find_asset_for_platform(&assets).unwrap().name,
            "backupsynctool-windows-amd64.zip"
        );
        assert!(find_asset_for_platform(&assets[..1]).is_none());
    }

    #[test]
    #[ignore = "hits GitHub API"]
    fn check_detects_update_when_behind() {
        match check("1.0.0") {
            CheckResult::UpdateAvailable(info) => {
                assert!(!info.url.is_empty());
                assert!(is_newer(&info.version, "1.0.0"));
            }
            CheckResult::UpToDate => panic!("expected update from 1.0.0"),
            CheckResult::Error(e) => panic!("GitHub API error: {e}"),
        }
    }

    #[test]
    #[ignore = "hits GitHub API"]
    fn check_up_to_date_at_current_version() {
        match check(env!("CARGO_PKG_VERSION")) {
            CheckResult::UpToDate => {}
            CheckResult::UpdateAvailable(info) => {
                panic!(
                    "unexpected update v{} while running v{}",
                    info.version,
                    env!("CARGO_PKG_VERSION")
                )
            }
            CheckResult::Error(e) => panic!("GitHub API error: {e}"),
        }
    }
}
