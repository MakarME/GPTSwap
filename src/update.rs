use crate::crypto;
use crate::i18n::local_format;
use crate::i18n::tr;
use serde::Deserialize;
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Read},
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use windows_sys::Win32::System::{
    SystemInformation::GetSystemDirectoryW, Threading::CREATE_NO_WINDOW,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "MakarME/GPTSwap";
const ASSET: &str = "GPTSwap-windows-x64.zip";
const MANIFEST: &str = "GPTSwap-update.json";
const MAX_PACKAGE: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
struct Latest {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    browser_download_url: String,
    size: usize,
    digest: Option<String>,
}

#[derive(Clone)]
pub struct Release {
    pub tag: String,
    url: String,
    size: usize,
    sha256: String,
}

fn version(value: &str) -> Option<[u32; 3]> {
    let parse = |part: &str| -> Option<u32> {
        let value: u32 = part.parse().ok()?;
        (value.to_string() == part).then_some(value)
    };
    let (major, rest) = value.split_once('.')?;
    let (minor, patch) = rest.split_once('.')?;
    Some([parse(major)?, parse(minor)?, parse(patch)?])
}

fn tag_from_redirect(bytes: &[u8]) -> Option<&str> {
    let url = std::str::from_utf8(bytes).ok()?;
    let tag = url
        .strip_prefix("https://github.com/")?
        .strip_prefix(REPO)?
        .strip_prefix("/releases/download/")?
        .strip_suffix(ASSET)?
        .strip_suffix('/')?;
    version(tag.strip_prefix('v')?)?;
    Some(tag)
}

fn release_from_json(bytes: &[u8], installed: &str) -> io::Result<Option<Release>> {
    let response: Latest = serde_json::from_slice(bytes).map_err(|_| {
        io::Error::other(tr(
            "Could not read the GitHub Releases response.",
            "Не удалось прочитать ответ GitHub Releases.",
        ))
    })?;
    let Some(new_version) = response.tag_name.strip_prefix('v').and_then(version) else {
        return Err(io::Error::other(tr(
            "GitHub returned an unsupported version.",
            "GitHub вернул неизвестный номер версии.",
        )));
    };
    let installed = version(installed).ok_or_else(|| {
        io::Error::other(tr(
            "Unknown GPTSwap version.",
            "Неизвестная версия GPTSwap.",
        ))
    })?;
    if response.draft || response.prerelease || new_version <= installed {
        return Ok(None);
    }
    let url = format!(
        "https://github.com/{REPO}/releases/download/{}/{ASSET}",
        response.tag_name
    );
    let asset = response
        .assets
        .into_iter()
        .find(|a| a.name == ASSET && a.state == "uploaded" && a.browser_download_url == url)
        .ok_or_else(|| {
            io::Error::other(tr(
                "The release has no Windows x64 archive.",
                "В релизе нет готового архива Windows x64.",
            ))
        })?;
    if asset.size == 0 || asset.size > MAX_PACKAGE {
        return Err(io::Error::other(tr(
            "Unexpected update archive size.",
            "Неожиданный размер архива обновления.",
        )));
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| {
            io::Error::other(tr(
                "GitHub did not provide an SHA-256 checksum.",
                "GitHub не предоставил SHA-256 архива.",
            ))
        })?
        .to_ascii_lowercase();
    Ok(Some(Release {
        tag: response.tag_name,
        url,
        size: asset.size,
        sha256,
    }))
}

fn system_command(executable: &str) -> io::Result<Command> {
    let mut buffer = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err(io::Error::other(tr(
            "Windows system directory not found.",
            "Не найдена системная папка Windows.",
        )));
    }
    let path = PathBuf::from(OsString::from_wide(&buffer[..length])).join(executable);
    let mut command = Command::new(path);
    command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

fn read_command(command: &mut Command, limit: usize, failure: &'static str) -> io::Result<Vec<u8>> {
    let mut child = command.stdout(Stdio::piped()).spawn()?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped stdout")
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > limit {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if !status.success() || bytes.len() > limit {
        return Err(io::Error::other(failure));
    }
    Ok(bytes)
}

pub(crate) fn fetch(
    url: &str,
    limit: usize,
    seconds: &str,
    error: &'static str,
) -> io::Result<Vec<u8>> {
    let mut command = curl(seconds)?;
    read_command(command.args(["--location", "--", url]), limit, error)
}

fn curl(seconds: &str) -> io::Result<Command> {
    let mut command = system_command("curl.exe")?;
    command.args([
        "-q",
        "--fail",
        "--silent",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "4",
        "--connect-timeout",
        "10",
        "--max-time",
        seconds,
        "--user-agent",
        "GPTSwap",
    ]);
    Ok(command)
}

pub fn check() -> io::Result<Option<Release>> {
    let unavailable = tr(
        "Could not check GitHub for updates. Try again.",
        "Не удалось проверить обновления на GitHub. Попробуйте ещё раз.",
    );
    let redirect = read_command(
        curl("12")?.args([
            "--head",
            "--output",
            "NUL",
            "--write-out",
            "%{redirect_url}",
            "--",
            &format!("https://github.com/{REPO}/releases/latest/download/{ASSET}"),
        ]),
        1024,
        unavailable,
    );
    if let Ok(redirect) = &redirect
        && let Some(tag) = tag_from_redirect(redirect)
    {
        if version(&tag[1..])
            .zip(version(VERSION))
            .is_some_and(|(latest, installed)| latest <= installed)
        {
            return Ok(None);
        }
        let manifest = fetch(
            &format!("https://github.com/{REPO}/releases/download/{tag}/{MANIFEST}"),
            8 * 1024,
            "12",
            unavailable,
        );
        if let Ok(bytes) = manifest {
            return release_from_json(&bytes, VERSION).and_then(|release| {
                release
                    .filter(|release| release.tag == tag)
                    .map(Some)
                    .ok_or_else(|| {
                        io::Error::other(tr(
                            "GitHub returned inconsistent update metadata.",
                            "Данные об обновлении на GitHub не совпадают.",
                        ))
                    })
            });
        }
    }
    let bytes = fetch(
        &format!("https://api.github.com/repos/{REPO}/releases/latest"),
        512 * 1024,
        "20",
        unavailable,
    )?;
    release_from_json(&bytes, VERSION)
}

fn verify_package(release: &Release, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() != release.size || crypto::hex(&crypto::sha256(bytes)?) != release.sha256 {
        return Err(io::Error::other(tr(
            "The update archive did not pass SHA-256 verification.",
            "Архив обновления не прошёл проверку SHA-256.",
        )));
    }
    Ok(())
}

fn is_x64_exe(bytes: &[u8]) -> bool {
    let Some(offset) = bytes.get(60..64) else {
        return false;
    };
    let offset = u32::from_le_bytes(offset.try_into().unwrap()) as usize;
    bytes.starts_with(b"MZ")
        && bytes.get(offset..offset.saturating_add(6)) == Some(b"PE\0\0\x64\x86")
}

pub struct Staged {
    dir: PathBuf,
    target: PathBuf,
    sha256: String,
    handed_off: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.handed_off {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

impl Staged {
    pub fn restart(mut self) -> io::Result<()> {
        crate::update_install::handoff(&self.target, &self.dir, &self.sha256)?;
        self.handed_off = true;
        Ok(())
    }
}

fn stage_package(release: &Release, target: &Path, bytes: &[u8]) -> io::Result<Staged> {
    verify_package(release, bytes)?;
    let installation = target.parent().ok_or_else(|| {
        io::Error::other(tr(
            "GPTSwap installation folder not found.",
            "Не найдена папка GPTSwap.",
        ))
    })?;
    let dir = installation.join(format!(
        "{}{}",
        crate::update_install::STAGE_PREFIX,
        crypto::lease_id()?
    ));
    fs::create_dir(&dir).map_err(|error| {
        io::Error::other(local_format!(
            "Could not create files in the GPTSwap folder. {error}",
            "Нет доступа к папке GPTSwap. {error}"
        ))
    })?;
    let mut staged = Staged {
        dir,
        target: target.to_owned(),
        sha256: String::new(),
        handed_off: false,
    };
    let archive = staged.dir.join(ASSET);
    fs::write(&archive, bytes)?;
    // Stream only this ZIP entry. No paths from the archive are extracted to disk.
    let executable = read_command(
        system_command("tar.exe")?
            .arg("-xOf")
            .arg(&archive)
            .arg("GPTSwap.exe"),
        MAX_PACKAGE,
        tr(
            "Could not extract GPTSwap.exe from the release.",
            "Не удалось распаковать GPTSwap.exe из релиза.",
        ),
    )?;
    if !is_x64_exe(&executable) {
        return Err(io::Error::other(tr(
            "The archive does not contain a Windows x64 GPTSwap.exe.",
            "В архиве нет подходящего GPTSwap.exe для Windows x64.",
        )));
    }
    staged.sha256 = crypto::hex(&crypto::sha256(&executable)?);
    fs::write(staged.dir.join("next.exe"), executable)?;
    fs::remove_file(archive)?;
    Ok(staged)
}

pub fn prepare(release: &Release) -> io::Result<Staged> {
    let target = env::current_exe()?;
    let bytes = fetch(
        &release.url,
        release.size,
        "90",
        tr(
            "Could not download the update from GitHub.",
            "Не удалось скачать архив обновления с GitHub.",
        ),
    )?;
    stage_package(release, &target, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn latest_download_identifies_only_a_stable_tag_for_our_windows_asset() {
        let url = format!("https://github.com/{REPO}/releases/download/v1.4.2/{ASSET}");
        assert_eq!(tag_from_redirect(url.as_bytes()), Some("v1.4.2"));
        for invalid in [
            url.replace("github.com", "example.test"),
            url.replace(REPO, "other/GPTSwap"),
            url.replace("v1.4.2", "v1.4.2-beta"),
            format!("{url}?x=1"),
            url.replace(ASSET, "unrelated.zip"),
        ] {
            assert_eq!(tag_from_redirect(invalid.as_bytes()), None);
        }
    }

    #[test]
    fn only_accepts_newer_stable_releases_with_verified_windows_assets() {
        let digest = crypto::hex(&crypto::sha256(b"fixture").unwrap());
        let mut response = json!({
            "tag_name": "v1.10.0",
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": ASSET, "state": "uploaded",
                "browser_download_url": format!("https://github.com/{REPO}/releases/download/v1.10.0/{ASSET}"),
                "size": 7, "digest": format!("sha256:{digest}")
            }]
        });
        let accepted = release_from_json(response.to_string().as_bytes(), "1.9.0")
            .unwrap()
            .unwrap();
        assert!(verify_package(&accepted, b"fixture").is_ok());
        assert!(verify_package(&accepted, b"changed").is_err());
        assert!(
            release_from_json(response.to_string().as_bytes(), "1.10.0")
                .unwrap()
                .is_none()
        );
        assert!(
            release_from_json(response.to_string().as_bytes(), "2.0.0")
                .unwrap()
                .is_none()
        );
        response["prerelease"] = json!(true);
        assert!(
            release_from_json(response.to_string().as_bytes(), "1.9.0")
                .unwrap()
                .is_none()
        );
        response["prerelease"] = json!(false);
        response["assets"][0]["digest"] = serde_json::Value::Null;
        assert!(release_from_json(response.to_string().as_bytes(), "1.9.0").is_err());
        response["assets"][0]["digest"] = json!(format!("sha256:{digest}"));
        response["assets"][0]["browser_download_url"] = json!("https://example.test/portable.zip");
        assert!(release_from_json(response.to_string().as_bytes(), "1.9.0").is_err());
    }
}
