use anyhow::{Context, Result, bail};
use semver::Version;
use std::{
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
};

pub const PROJECT_URL: &str = "https://github.com/MohamedElashri/hntfy";
pub const RUNNING_VERSION: &str = env!("CARGO_PKG_VERSION");
const INSTALLER: &str = include_str!("../packaging/install.sh");
const RELEASE_KEY: &str = include_str!("../packaging/release.pub");

pub async fn available_version() -> Result<Option<Version>> {
    let output = installer(&["--check"]).await?;
    let latest =
        Version::parse(output.trim()).context("The update channel returned an invalid version.")?;
    let running = Version::parse(RUNNING_VERSION)?;
    Ok((latest > running).then_some(latest))
}

pub async fn install(version: &Version) -> Result<()> {
    if user_install_executable().is_none() {
        bail!("This installation is managed outside Hntfy.");
    }
    installer(&["--user", "--expect-version", &version.to_string()]).await?;
    Ok(())
}

pub fn user_install_executable() -> Option<PathBuf> {
    let root = glib::home_dir()
        .join(".local/lib/hntfy")
        .canonicalize()
        .ok()?;
    let running = std::env::current_exe().ok()?;
    let path = root.join("current/hntfy");
    let active = fs::read_link(root.join("current")).ok()?;
    if generation(&active)
        && installed_executable(running.strip_prefix(&root).ok()?)
        && path.is_file()
    {
        Some(path)
    } else {
        None
    }
}

fn installed_executable(path: &Path) -> bool {
    path.file_name() == Some(OsStr::new("hntfy")) && path.parent().is_some_and(generation)
}

fn generation(path: &Path) -> bool {
    let mut parts = path.components();
    let (Some(Component::Normal(directory)), Some(Component::Normal(name)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if directory != "versions" {
        return false;
    }
    let Some((version, checksum)) = name.to_str().and_then(|name| name.split_once('-')) else {
        return false;
    };
    let (checksum, suffix) = checksum.split_once('.').unwrap_or((checksum, ""));
    Version::parse(version).is_ok_and(|version| version.pre.is_empty() && version.build.is_empty())
        && checksum.len() == 64
        && checksum
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

async fn installer(options: &[&str]) -> Result<String> {
    let key = RELEASE_KEY
        .lines()
        .nth(1)
        .context("The release signing key is missing.")?;
    // Execute the installer compiled into Hntfy. Only signed release data is fetched.
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDIN_PIPE
            | gio::SubprocessFlags::STDOUT_PIPE
            | gio::SubprocessFlags::STDERR_PIPE,
    );
    for variable in ["BASH_ENV", "ENV", "BASHOPTS", "SHELLOPTS"] {
        launcher.unsetenv(variable);
    }
    let mut argv = vec![
        "/bin/bash",
        "--noprofile",
        "--norc",
        "-s",
        "--",
        "--public-key",
        key,
    ];
    argv.extend_from_slice(options);
    let argv: Vec<_> = argv.into_iter().map(OsStr::new).collect();
    let process = launcher
        .spawn(&argv)
        .context("Could not start the Hntfy installer.")?;
    let (output, errors) = process
        .communicate_utf8_future(Some(INSTALLER.into()))
        .await?;
    if !process.is_successful() {
        let detail = errors.as_deref().and_then(|errors| {
            errors
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
        });
        if let Some(detail) = detail {
            let detail = detail.strip_prefix("Hntfy installer: ").unwrap_or(detail);
            bail!("{}", detail.chars().take(240).collect::<String>());
        }
        bail!("The Hntfy installer did not finish.");
    }
    Ok(output.unwrap_or_default().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_installer_generations_can_update_in_place() {
        let generation = format!("versions/0.1.1-{}.Ab1234", "a".repeat(64));
        assert!(installed_executable(&Path::new(&generation).join("hntfy")));
        assert!(!installed_executable(Path::new("/usr/bin/hntfy")));
        assert!(!installed_executable(Path::new("versions/untagged/hntfy")));
        assert!(!installed_executable(
            &Path::new(&generation).join("debug/hntfy")
        ));
    }
}
