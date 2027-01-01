//! Applying an update (ticket 191): replacing the installed `rite` and
//! `riteui` with a newer release's, and nothing else.
//!
//! **User data is never touched.** The only files written are the two
//! binaries, in the folder they're installed in, their temporary copies
//! beside them, and the previous versions kept as `rite.previous` and
//! `riteui.previous` for [`rollback`] (on Windows `rite.exe`, `riteui.exe`
//! and `rite.exe.previous`: [`file_name`]). No ticket, document, idea, setting,
//! lock or git repository is opened, let alone changed: releases carry no
//! breaking changes (ticket 193), so there is nothing to migrate.
//!
//! - **Only an installer's release install updates itself.** The installer
//!   writes `rite-uninstall` beside `rite` (`install.ps1` on Windows writes
//!   `rite-uninstall.ps1`, ticket 282; 4.x wrote `amd-uninstall`, which is
//!   still read, ticket 312) and records in it how it installed
//!   (`# kanrite install: release` or `source`; 5.0 wrote `# agile-md install: …`, still read). Anything else — a source
//!   build, a package manager's install, an install from before the marker
//!   — is told how to update and left alone ([`install_dir`]).
//! - **Verified before anything is replaced:** each release file's SHA-256
//!   must match the one GitHub publishes for it.
//! - **One release at a time, in order** ([`apply`]): each new `rite` (and
//!   `riteui`) is run once (`--version`) before it's installed, so a failure
//!   at release N leaves release N-1 in place, working.
//! - **Atomic:** each binary is written to a temporary file in the same
//!   folder and renamed over the old one, so an interrupted download, a
//!   full disk or a bad file leaves the old binaries as they were.
//!
//! rite-lib has no HTTP client: the download is a [`Fetch`] the front end
//! supplies (`ureq`), and the tests use a fake.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use crate::update::{Release, Version};

/// The binaries a release zip carries, `rite` first: it must be there;
/// `riteui` is installed when it is.
pub const BINARIES: [&str; 2] = ["rite", "riteui"];

/// What the installer writes beside `rite`, and where it says how: on
/// Windows the uninstaller `install.ps1` writes (ticket 282).
pub const MARKER: &str = if cfg!(windows) {
    "rite-uninstall.ps1"
} else {
    "rite-uninstall"
};

/// The uninstaller's name before the rename (ticket 312). A 4.x install,
/// and one 4.x updated to 5.x, has only this, so it's read when [`MARKER`]
/// isn't there.
pub const OLD_MARKER: &str = if cfg!(windows) {
    "amd-uninstall.ps1"
} else {
    "amd-uninstall"
};

/// The uninstaller in `dir`, by its name or else its old one.
fn marker_in(dir: &Path) -> PathBuf {
    let new = dir.join(MARKER);
    if new.exists() {
        new
    } else {
        dir.join(OLD_MARKER)
    }
}

/// The line in [`MARKER`] that a release install has.
pub const RELEASE_INSTALL: &str = "# kanrite install: release";
/// What installers before the rename (4.x and 5.0) wrote instead; still read,
/// never written (ticket 350).
pub const OLD_RELEASE_INSTALL: &str = "# agile-md install: release";
const SOURCE_INSTALL: &str = "# kanrite install: source";
const OLD_SOURCE_INSTALL: &str = "# agile-md install: source";

/// How to install (or update by hand): the installer, run again. On
/// Windows that's `install.ps1`, in PowerShell (ticket 282).
pub const INSTALL_COMMAND: &str = if cfg!(windows) {
    "irm https://raw.githubusercontent.com/oberiworks-open/rite/v5/install.ps1 | iex"
} else {
    "curl -fsSL https://raw.githubusercontent.com/oberiworks-open/rite/v5/install.sh | bash"
};

/// Downloads a URL's bytes. The front end supplies the network.
pub trait Fetch {
    fn get(&self, url: &str) -> Result<Vec<u8>>;
}

/// The 4.x names, each with its 5.x one. They stay through 5.x (ticket
/// 309): a symlink to the new program, or on Windows a copy of it.
pub const OLD_NAMES: [(&str, &str); 2] = [("amd", "rite"), ("amdui", "riteui")];

/// Finishes an update from 4.x (ticket 311). A 4.x install updates itself
/// by the old names: it takes `amd` and `amdui` from the release zip, which
/// carries the new programs under those names too. So the first 5.x run
/// finds `amd` and no `rite`; this renames each to its new name and leaves
/// the old one as a link to it (a copy on Windows), as install.sh does. The
/// uninstaller 4.x wrote is taught the new names too. Returns the new names
/// put in place; nothing, and no change, for any other folder.
pub fn adopt_new_names(dir: &Path) -> Result<Vec<String>> {
    let mut adopted = Vec::new();
    for (old, new) in OLD_NAMES {
        let old_path = dir.join(file_name(old));
        let new_path = dir.join(file_name(new));
        if new_path.exists() {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&old_path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        fs::rename(&old_path, &new_path)
            .with_context(|| format!("renaming {} to {new}", old_path.display()))?;
        if let Err(err) = keep_old_name(dir, old, new) {
            let _ = fs::rename(&new_path, &old_path);
            return Err(err).with_context(|| format!("keeping {old} as a name for {new}"));
        }
        adopted.push(new.to_string());
    }
    if !adopted.is_empty() {
        teach_uninstaller(dir);
    }
    Ok(adopted)
}

/// `old` as a second name for `new` in `dir`: a relative symlink, or on
/// Windows (no symlinks without developer mode) a copy.
fn keep_old_name(dir: &Path, old: &str, new: &str) -> Result<()> {
    let link = dir.join(file_name(old));
    #[cfg(unix)]
    std::os::unix::fs::symlink(file_name(new), &link)?;
    #[cfg(not(unix))]
    fs::copy(dir.join(file_name(new)), &link)?;
    Ok(())
}

/// On Windows the old names are copies, so after the programs change (an
/// update, a rollback) each copy is replaced with the new program. A copy
/// that is running is moved aside first, as Windows allows. Elsewhere they
/// are symlinks, which follow by themselves.
fn refresh_old_copies(dir: &Path) {
    if !cfg!(windows) {
        return;
    }
    for (old, new) in OLD_NAMES {
        let copy = dir.join(file_name(old));
        let program = dir.join(file_name(new));
        if !copy.exists() || !program.exists() {
            continue;
        }
        let aside = dir.join(format!("{}.old", file_name(old)));
        let _ = fs::remove_file(&aside);
        if fs::rename(&copy, &aside).is_ok() {
            let _ = fs::copy(&program, &copy);
            let _ = fs::remove_file(&aside);
        }
    }
}

/// The uninstaller a 4.x install.sh wrote removes `amd` and `amdui` only;
/// after [`adopt_new_names`] it must remove `rite` and `riteui` too, and the
/// old names, now links that may dangle by the time they're reached. A
/// script that doesn't have the 4.x line is left alone.
fn teach_uninstaller(dir: &Path) {
    const OLD: &str = "for name in amd amdui; do\n  [ -e \"${BIN}/${name}\" ] || continue";
    const NEW: &str = "for name in rite riteui amd amdui; do\n  [ -e \"${BIN}/${name}\" ] || [ -L \"${BIN}/${name}\" ] || continue";
    let path = dir.join(OLD_MARKER);
    if let Ok(text) = fs::read_to_string(&path)
        && text.contains(OLD)
    {
        let _ = fs::write(&path, text.replacen(OLD, NEW, 1));
    }
}

/// The release build for this system, as the release workflow names it,
/// or `None` where there's no build (FreeBSD, say).
pub fn target() -> Option<&'static str> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Some("x86_64-unknown-linux-gnu"),
        ("aarch64", "linux") => Some("aarch64-unknown-linux-gnu"),
        ("x86_64", "macos") => Some("x86_64-apple-darwin"),
        ("aarch64", "macos") => Some("aarch64-apple-darwin"),
        ("x86_64", "windows") => Some("x86_64-pc-windows-msvc"),
        ("aarch64", "windows") => Some("aarch64-pc-windows-msvc"),
        _ => None,
    }
}

/// The release file for a build target.
pub fn asset_name(target: &str) -> String {
    format!("amd-{target}.zip")
}

/// A binary's file name here, in the zip and installed: `rite.exe` on
/// Windows (ticket 281), `rite` everywhere else.
pub fn file_name(bin: &str) -> String {
    format!("{bin}{}", std::env::consts::EXE_SUFFIX)
}

/// Whether the binaries in a folder may be replaced.
#[derive(Debug, PartialEq, Eq)]
pub enum Install {
    /// An installer's release install, in this folder.
    Managed(PathBuf),
    /// Not one rite replaces: what to tell the person, and whether running
    /// the installer ([`INSTALL_COMMAND`]) is the way to update it.
    Unmanaged { why: String, reinstall: bool },
}

/// The line in [`MARKER`] naming the Mac application the installer made
/// (ticket 444), which holds riteui; `rite_dir/riteui` only starts it.
pub const APP_LINE: &str = "# kanrite app: ";

/// The folder `rite` is in, for a riteui running from inside KanRite.app:
/// the installer writes it in the app's `Contents/Resources/bin-dir`.
fn app_bin_dir(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    if macos.file_name()? != "MacOS" || contents.file_name()? != "Contents" {
        return None;
    }
    let text = crate::eol::read(contents.join("Resources/bin-dir")).ok()?;
    let dir = text.lines().next()?;
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// The application the install in `dir` has its riteui in, if it's there.
fn app_in(dir: &Path) -> Option<PathBuf> {
    let text = crate::eol::read(marker_in(dir)).ok()?;
    let app = PathBuf::from(text.lines().find_map(|l| l.strip_prefix(APP_LINE))?.trim());
    app.join("Contents/MacOS/riteui").is_file().then_some(app)
}

/// Where `bin` is installed: riteui inside the application when there is one.
fn live_path(dir: &Path, app: Option<&Path>, bin: &str) -> PathBuf {
    match app {
        Some(app) if bin == "riteui" => app.join("Contents/MacOS/riteui"),
        _ => dir.join(file_name(bin)),
    }
}

/// After riteui in `app` changed: the version Finder shows, and the ad hoc
/// signature over the whole application. Neither failing stops it running,
/// so neither fails the update.
fn refresh_app(app: &Path, version: Option<&str>) {
    let plist = app.join("Contents/Info.plist");
    if let Some(version) = version
        && let Ok(text) = fs::read_to_string(&plist)
    {
        let _ = fs::write(&plist, with_version(&text, version));
    }
    if cfg!(target_os = "macos") {
        let _ = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(app)
            .output();
    }
}

/// `plist` with both version strings set to `version`.
fn with_version(plist: &str, version: &str) -> String {
    let mut next_is_version = false;
    let mut out = String::new();
    for line in plist.split_inclusive('\n') {
        match line.split_once("<string>") {
            Some((indent, _)) if next_is_version => {
                out.push_str(&format!("{indent}<string>{version}</string>\n"));
            }
            _ => out.push_str(line),
        }
        next_is_version = line.contains("<key>CFBundleShortVersionString</key>")
            || line.contains("<key>CFBundleVersion</key>");
    }
    out
}

/// Judges the install that `exe` (the running `rite` or `riteui`) belongs to.
pub fn install_dir(exe: &Path) -> Install {
    let from_app = app_bin_dir(exe);
    let Some(dir) = from_app.as_deref().or_else(|| exe.parent()) else {
        return Install::Unmanaged {
            why: "couldn't tell where rite is installed".into(),
            reinstall: true,
        };
    };
    let shown = dir.display();
    match crate::eol::read(marker_in(dir)) {
        // Cargo's bin folder is where `cargo xtask install` and `cargo install`
        // put it (ticket 339). The installer would add a second copy
        // elsewhere, with this one still first on the PATH, so it isn't offered.
        Err(_) if is_cargo_bin(dir, std::env::var_os("CARGO_HOME"), crate::home::dir()) => {
            Install::Unmanaged {
                why: format!(
                    "rite in {shown} was installed with cargo, so it isn't replaced: update                      your clone and run `cargo xtask install` there again"
                ),
                reinstall: false,
            }
        }
        Err(_) => Install::Unmanaged {
            why: format!(
                "rite in {shown} wasn't put there by KanRite's installer, so it isn't replaced: \
                 update it the way you installed it (a package manager, say), or use the installer"
            ),
            reinstall: true,
        },
        Ok(text)
            if text.lines().any(|l| {
                let l = l.trim();
                l == RELEASE_INSTALL || l == OLD_RELEASE_INSTALL
            }) =>
        {
            Install::Managed(dir.to_path_buf())
        }
        Ok(text)
            if text.lines().any(|l| {
                let l = l.trim();
                l == SOURCE_INSTALL || l == OLD_SOURCE_INSTALL
            }) =>
        {
            Install::Unmanaged {
                why: format!(
                    "rite in {shown} was built from source, so it isn't replaced with a release: \
                     update your clone and run ./install.sh there again"
                ),
                reinstall: false,
            }
        }
        Ok(_) => Install::Unmanaged {
            why: format!(
                "rite in {shown} was installed before it could update itself: run the installer \
                 once more, and later updates happen here"
            ),
            reinstall: true,
        },
    }
}

/// Whether the installer's marker in `dir` is from before the rename
/// (ticket 385): the uninstaller is still called `amd-uninstall`, or says
/// `# agile-md install:`. A folder with no marker has no old one.
pub fn old_marker(dir: &Path) -> bool {
    let new = dir.join(MARKER);
    if !new.exists() {
        return dir.join(OLD_MARKER).exists();
    }
    crate::eol::read(&new).is_ok_and(|text| {
        text.lines().any(|l| {
            let l = l.trim();
            l == OLD_RELEASE_INSTALL || l == OLD_SOURCE_INSTALL
        })
    })
}

/// Whether `dir` is Cargo's bin folder: `$CARGO_HOME/bin`, by default
/// `~/.cargo/bin`.
fn is_cargo_bin(dir: &Path, cargo_home: Option<std::ffi::OsString>, home: Option<PathBuf>) -> bool {
    let cargo_bin = match cargo_home.filter(|v| !v.is_empty()) {
        Some(cargo_home) => PathBuf::from(cargo_home).join("bin"),
        None => match home {
            Some(home) => home.join(".cargo").join("bin"),
            None => return false,
        },
    };
    let same = |a: &Path, b: &Path| match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    same(dir, &cargo_bin)
}

/// The releases to apply to go from `current` to the newest, oldest first.
pub fn steps(current: Version, releases: &[Release]) -> Vec<&Release> {
    let mut newer: Vec<&Release> = releases.iter().filter(|r| r.version > current).collect();
    newer.sort_by_key(|r| r.version);
    newer.dedup_by_key(|r| r.version);
    newer
}

/// Where an update has got to, for a front end to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Downloading(Version),
    Installing(Version),
    Installed(Version),
}

/// What [`apply`] did: the release it reached (`None`: none applied), and
/// the one that failed, with why.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub reached: Option<Version>,
    pub failed: Option<(Version, String)>,
}

/// Updates the install in `dir` from `current` to the newest of `releases`,
/// one release at a time ([`steps`]), stopping at the first that fails.
pub fn apply(
    dir: &Path,
    current: Version,
    releases: &[Release],
    fetch: &dyn Fetch,
    progress: &mut dyn FnMut(Step),
) -> Applied {
    let mut applied = Applied::default();
    for release in steps(current, releases) {
        match apply_one(dir, release, fetch, progress) {
            Ok(()) => applied.reached = Some(release.version),
            Err(err) => {
                applied.failed = Some((release.version, format!("{err:#}")));
                break;
            }
        }
    }
    applied
}

/// One release: download, verify, try, then put in place.
fn apply_one(
    dir: &Path,
    release: &Release,
    fetch: &dyn Fetch,
    progress: &mut dyn FnMut(Step),
) -> Result<()> {
    let version = release.version;
    let target = target().ok_or_else(|| anyhow!("there's no release build for this system"))?;
    let name = asset_name(target);
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| anyhow!("{version} has no build for {target}"))?;
    if asset.sha256.is_empty() {
        bail!("{version} has no checksum on GitHub, so it isn't installed");
    }
    progress(Step::Downloading(version));
    let bytes = fetch
        .get(&asset.url)
        .with_context(|| format!("downloading {version}"))?;
    let got = sha256_hex(&bytes);
    if got != asset.sha256 {
        bail!(
            "{version}'s download doesn't match its checksum (damaged, or not what was published); nothing was replaced"
        );
    }
    let files = unzip(&bytes).with_context(|| format!("reading {version}'s download"))?;
    if !files.iter().any(|(n, _)| *n == "rite") {
        bail!("{version}'s download has no rite in it");
    }

    progress(Step::Installing(version));
    // Written beside the live ones (same file system, so the rename is
    // atomic) and each run once before anything is replaced.
    let app = app_in(dir);
    let mut ready = Vec::new();
    let cleanup = |ready: &[(String, PathBuf)]| {
        for (_, tmp) in ready {
            let _ = fs::remove_file(tmp);
        }
    };
    for (bin, data) in &files {
        // Ending `.exe` on Windows, which runs nothing else.
        let live = live_path(dir, app.as_deref(), bin);
        let tmp = live.with_file_name(format!(
            ".{bin}.new-{}{}",
            std::process::id(),
            std::env::consts::EXE_SUFFIX
        ));
        if let Err(err) = write_executable(&tmp, data) {
            cleanup(&ready);
            let _ = fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("writing {}", tmp.display()));
        }
        ready.push((bin.to_string(), tmp));
    }
    for (bin, tmp) in &ready {
        if let Err(err) = runs_as(tmp, version) {
            cleanup(&ready);
            return Err(err).with_context(|| format!("{version}'s {bin} doesn't run here"));
        }
    }
    for (bin, tmp) in &ready {
        let live = live_path(dir, app.as_deref(), bin);
        let previous = dir.join(format!("{}.previous", file_name(bin)));
        // Out of the application it is copied: nothing extra goes inside
        // it, and it may be on another file system.
        let in_app = live.parent() != Some(dir);
        if in_app {
            fs::copy(&live, &previous).with_context(|| format!("keeping {}", live.display()))?;
        } else if live.exists() {
            keep_previous(&live, &previous)?;
        }
        if let Err(err) = fs::rename(tmp, &live) {
            // Put the old one back: a failure here must leave it working.
            if !in_app {
                let _ = fs::rename(&previous, &live);
            }
            cleanup(&ready);
            return Err(err).with_context(|| format!("installing {}", live.display()));
        }
    }
    refresh_old_copies(dir);
    if let Some(app) = &app {
        refresh_app(app, Some(&version.to_string()));
    }
    progress(Step::Installed(version));
    Ok(())
}

/// Renames `live` to `previous`. On Windows a `previous` that is still
/// running (a riteui open across two updates) can't be replaced, so it is
/// moved aside first (ticket 440).
fn keep_previous(live: &Path, previous: &Path) -> Result<()> {
    let keeping = || format!("keeping {} as {}", live.display(), previous.display());
    let Err(err) = fs::rename(live, previous) else {
        return Ok(());
    };
    if !cfg!(windows) || !previous.exists() {
        return Err(err).with_context(keeping);
    }
    fs::rename(previous, spare_name(live)).with_context(keeping)?;
    fs::rename(live, previous).with_context(keeping)
}

/// A free name to move a program beside `live` to: `<live>.old`, which
/// install.ps1 uses and the uninstaller removes, or `<live>.old-<pid>`
/// (removed too) while a running program holds `.old`.
fn spare_name(live: &Path) -> PathBuf {
    let beside = |suffix: String| {
        let mut name = live.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let old = beside(".old".to_string());
    if fs::remove_file(&old).is_err() && old.exists() {
        return beside(format!(".old-{}", std::process::id()));
    }
    old
}

/// BYTES' SHA-256 as lowercase hex, the form GitHub's `digest` gives. sha2
/// 0.11's digest no longer formats with `{:x}` (ticket 319).
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The binaries in a release zip, by name, `rite` first.
fn unzip(bytes: &[u8]) -> Result<Vec<(&'static str, Vec<u8>)>> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let mut found = Vec::new();
    for bin in BINARIES {
        let Ok(mut file) = archive.by_name(&file_name(bin)) else {
            continue;
        };
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        found.push((bin, data));
    }
    Ok(found)
}

fn write_executable(path: &Path, data: &[u8]) -> Result<()> {
    fs::write(path, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Runs `bin --version` and checks it names `version`.
fn runs_as(bin: &Path, version: Version) -> Result<()> {
    let out = version_output(bin).with_context(|| format!("running {}", bin.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !text.contains(&version.to_string()) {
        bail!(
            "`--version` said {:?}{}",
            text.trim(),
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .map(|l| format!(" ({l})"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// `bin --version`'s output, run as soon as it can be (ticket 265). A file
/// just written can't be run while anything still holds it open for
/// writing, and a process another thread forks in that moment holds the
/// write handle until it execs: Linux says "Text file busy" (ETXTBSY). It
/// clears within milliseconds, so the run is tried again, a few times,
/// as Go's standard library does.
fn version_output(bin: &Path) -> std::io::Result<Output> {
    let mut tries = 0;
    loop {
        match Command::new(bin).arg("--version").output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10 * tries));
            }
            result => return result,
        }
    }
}

/// Renames `previous` over `live`. Windows won't replace a running program,
/// and `live` is the `rite` doing the rollback (ticket 437), but it will
/// rename one: `live` is moved aside first, under the `.old` name install.ps1
/// uses and the uninstaller removes. One still running stays there until
/// the next rollback or install clears it. If `.old` is itself held by a
/// program still running (a riteui open since before an install), the live
/// one goes to `.old-<pid>` instead, which the uninstaller removes too.
fn put_back(previous: &Path, live: &Path) -> Result<()> {
    let restoring = || format!("restoring {}", previous.display());
    if !cfg!(windows) || !live.exists() {
        return fs::rename(previous, live).with_context(restoring);
    }
    let aside = spare_name(live);
    fs::rename(live, &aside).with_context(|| format!("moving {} aside", live.display()))?;
    if let Err(err) = fs::rename(previous, live) {
        // Put it back: a failure here must leave it working.
        let _ = fs::rename(&aside, live);
        return Err(err).with_context(restoring);
    }
    let _ = fs::remove_file(&aside);
    Ok(())
}

/// Moves `previous` into an application over `live`, by a copy beside it and
/// a rename, so it works across file systems and stays atomic.
fn put_in_app(previous: &Path, live: &Path) -> Result<()> {
    let restoring = || format!("restoring {}", previous.display());
    let tmp = live.with_file_name(format!(".riteui.back-{}", std::process::id()));
    if let Err(err) = fs::copy(previous, &tmp).and_then(|_| fs::rename(&tmp, live)) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(restoring);
    }
    let _ = fs::remove_file(previous);
    Ok(())
}

/// Puts the previous `rite` and `riteui` back (`rite update --rollback`),
/// returning which. The rolled-back-from ones are removed.
pub fn rollback(dir: &Path) -> Result<Vec<String>> {
    let mut restored = Vec::new();
    let app = app_in(dir);
    for bin in BINARIES {
        let previous = dir.join(format!("{}.previous", file_name(bin)));
        if previous.exists() {
            let live = live_path(dir, app.as_deref(), bin);
            if live.parent() == Some(dir) {
                put_back(&previous, &live)?;
            } else {
                put_in_app(&previous, &live)?;
                if let Some(app) = &app {
                    let version = version_output(&live).ok().and_then(|out| {
                        String::from_utf8_lossy(&out.stdout)
                            .split_whitespace()
                            .nth(1)
                            .map(str::to_string)
                    });
                    refresh_app(app, version.as_deref());
                }
            }
            restored.push(bin.to_string());
        }
    }
    if restored.is_empty() {
        // The first 5.x, put there by a 4.x update: what it kept is
        // `amd.previous` (ticket 311). The 4.x program goes back under its
        // own name, over the link, and the 5.x one is removed, leaving the
        // folder as 4.x had it.
        for (old, new) in OLD_NAMES {
            let previous = dir.join(format!("{}.previous", file_name(old)));
            if previous.exists() {
                put_back(&previous, &dir.join(file_name(old)))?;
                let _ = fs::remove_file(dir.join(file_name(new)));
                restored.push(old.to_string());
            }
        }
    } else {
        refresh_old_copies(dir);
    }
    if restored.is_empty() {
        bail!(
            "there's no previous version in {} to go back to",
            dir.display()
        );
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::Asset;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};
    use std::io::Write;

    /// A release zip whose `rite` and `riteui` are scripts saying `version`.
    fn release_zip(version: &str) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut out);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o755);
        for bin in BINARIES {
            zip.start_file(bin, options).unwrap();
            write!(zip, "#!/bin/sh\necho \"{bin} {version}\"\n").unwrap();
        }
        zip.finish().unwrap();
        out.into_inner()
    }

    /// Serves URLs from a map, counting what it was asked for.
    struct Fake {
        files: HashMap<String, Vec<u8>>,
        asked: RefCell<Vec<String>>,
    }

    impl Fetch for Fake {
        fn get(&self, url: &str) -> Result<Vec<u8>> {
            self.asked.borrow_mut().push(url.to_string());
            self.files
                .get(url)
                .cloned()
                .ok_or_else(|| anyhow!("no such file {url}"))
        }
    }

    /// Releases for these versions, with `bad` published under a wrong
    /// checksum, and the server holding them.
    fn published(versions: &[&str], bad: Option<&str>) -> (Vec<Release>, Fake) {
        let target = target().expect("tests run on a release target");
        let mut files = HashMap::new();
        let mut releases = Vec::new();
        for version in versions {
            let bytes = release_zip(version);
            let url = format!("https://example.test/{version}/{}", asset_name(target));
            let sha256 = if Some(*version) == bad {
                "0".repeat(64)
            } else {
                sha256_hex(&bytes)
            };
            files.insert(url.clone(), bytes);
            releases.push(Release {
                version: Version::parse(version).unwrap(),
                notes_url: String::new(),
                notes: String::new(),
                assets: vec![Asset {
                    name: asset_name(target),
                    url,
                    sha256,
                }],
            });
        }
        let fake = Fake {
            files,
            asked: RefCell::new(Vec::new()),
        };
        (releases, fake)
    }

    /// An installer's release install of `version`.
    fn installed(version: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for bin in BINARIES {
            write_executable(
                &dir.path().join(bin),
                format!("#!/bin/sh\necho \"{bin} {version}\"\n").as_bytes(),
            )
            .unwrap();
        }
        fs::write(
            dir.path().join(MARKER),
            format!("#!/usr/bin/env bash\n{RELEASE_INSTALL}\n"),
        )
        .unwrap();
        dir
    }

    /// A 4.x install just updated by 4.x to `version`: the new programs
    /// under the old names, 4.x's kept as `.previous`, and the uninstaller
    /// 4.x's install.sh wrote (ticket 311).
    fn updated_by_4x(version: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (old, new) in OLD_NAMES {
            write_executable(
                &dir.path().join(old),
                format!("#!/bin/sh\necho \"{new} {version}\"\n").as_bytes(),
            )
            .unwrap();
            write_executable(
                &dir.path().join(format!("{old}.previous")),
                format!("#!/bin/sh\necho \"{old} 4.9.0\"\n").as_bytes(),
            )
            .unwrap();
        }
        fs::write(
            dir.path().join(OLD_MARKER),
            format!(
                "#!/usr/bin/env bash\n{RELEASE_INSTALL}\nfor name in amd amdui; do\n  [ -e \"${{BIN}}/${{name}}\" ] || continue\n  gone\ndone\n"
            ),
        )
        .unwrap();
        dir
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "the pretend binaries are shell scripts; on Windows scripts/test-install.ps1 updates a real install"
    )]
    fn the_first_5x_run_after_a_4x_update_puts_in_the_new_names() {
        let dir = updated_by_4x("5.0.0");
        assert_eq!(adopt_new_names(dir.path()).unwrap(), ["rite", "riteui"]);
        assert_eq!(version_of(dir.path(), "rite"), "rite 5.0.0");
        assert_eq!(version_of(dir.path(), "riteui"), "riteui 5.0.0");
        // The old names still run the new programs, as links.
        assert_eq!(version_of(dir.path(), "amd"), "rite 5.0.0");
        assert!(
            fs::symlink_metadata(dir.path().join("amd"))
                .unwrap()
                .is_symlink()
        );
        // 4.x's kept programs are untouched, for rollback.
        assert_eq!(version_of(dir.path(), "amd.previous"), "amd 4.9.0");
        // The uninstaller removes the new names, and links that dangle.
        let uninstaller = fs::read_to_string(dir.path().join(OLD_MARKER)).unwrap();
        assert!(
            uninstaller.contains("for name in rite riteui amd amdui; do\n  [ -e \"${BIN}/${name}\" ] || [ -L \"${BIN}/${name}\" ] || continue"),
            "{uninstaller}"
        );
        // Once only: a finished install is left alone.
        assert!(adopt_new_names(dir.path()).unwrap().is_empty());
        // And a 5.x install, or any folder without the old programs, too.
        let fresh = tempfile::tempdir().unwrap();
        assert!(adopt_new_names(fresh.path()).unwrap().is_empty());
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "the pretend binaries are shell scripts; on Windows scripts/test-install.ps1 updates a real install"
    )]
    fn rollback_from_the_first_5x_puts_4x_back_as_it_was() {
        let dir = updated_by_4x("5.0.0");
        adopt_new_names(dir.path()).unwrap();
        assert_eq!(rollback(dir.path()).unwrap(), ["amd", "amdui"]);
        assert_eq!(version_of(dir.path(), "amd"), "amd 4.9.0");
        assert_eq!(version_of(dir.path(), "amdui"), "amdui 4.9.0");
        assert!(
            fs::symlink_metadata(dir.path().join("amd"))
                .unwrap()
                .is_file()
        );
        assert!(!dir.path().join("rite").exists());
        assert!(!dir.path().join("riteui").exists());
        assert!(!dir.path().join("amd.previous").exists());
    }

    /// Ticket 319: the checksum is the lowercase hex GitHub gives, checked
    /// against SHA-256's published answer for "abc".
    #[test]
    fn the_checksum_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// Ticket 265: a program still open for writing somewhere can't be
    /// run ("Text file busy"); the run waits it out rather than failing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_still_open_for_writing_is_run_once_it_is_closed() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("rite");
        let mut file = fs::File::create(&bin).unwrap();
        file.write_all(b"#!/bin/sh\necho rite 9.9.9\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        // Still open for writing: running it now would be refused.
        assert_eq!(
            Command::new(&bin)
                .arg("--version")
                .output()
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::ExecutableFileBusy
        );
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(file);
        });
        let out = version_output(&bin).unwrap();
        closer.join().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "rite 9.9.9");
    }

    fn version_of(dir: &Path, bin: &str) -> String {
        let out = version_output(&dir.join(bin)).unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Every file under `root`, with its bytes.
    fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut all = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    all.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        all
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "the pretend binaries are shell scripts; on Windows scripts/test-install.ps1 updates a real install"
    )]
    fn an_update_goes_one_release_at_a_time_and_touches_only_the_binaries() {
        let dir = installed("4.5.0");
        // A project beside it, with a board, documents and a git repository.
        let project = tempfile::tempdir().unwrap();
        let tickets = project.path().join("acme-tickets");
        fs::create_dir_all(tickets.join("tasks/backlog")).unwrap();
        fs::write(
            tickets.join("tasks/backlog/001-x.md"),
            "---\nid: \"001\"\n---\n",
        )
        .unwrap();
        fs::write(tickets.join(".settings"), "commit = on\n").unwrap();
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&tickets)
            .status()
            .unwrap();
        let before = snapshot(project.path());

        let (releases, fake) = published(&["4.6.0", "4.5.0", "4.7.0"], None);
        let mut seen = Vec::new();
        let applied = apply(
            dir.path(),
            Version::parse("4.5.0").unwrap(),
            &releases,
            &fake,
            &mut |step| seen.push(step),
        );
        assert_eq!(applied.reached, Version::parse("4.7.0"));
        assert_eq!(applied.failed, None);
        // 4.6.0 before 4.7.0, never 4.5.0 again.
        let asked = fake.asked.borrow();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(
            asked[0].contains("/4.6.0/") && asked[1].contains("/4.7.0/"),
            "{asked:?}"
        );
        assert_eq!(seen.last(), Some(&Step::Installed(Version(4, 7, 0))));
        assert_eq!(version_of(dir.path(), "rite"), "rite 4.7.0");
        assert_eq!(version_of(dir.path(), "riteui"), "riteui 4.7.0");
        assert_eq!(version_of(dir.path(), "rite.previous"), "rite 4.6.0");
        // Only the binaries changed, and nothing of the project's.
        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "rite",
                "rite-uninstall",
                "rite.previous",
                "riteui",
                "riteui.previous"
            ]
        );
        assert_eq!(
            snapshot(project.path()),
            before,
            "the project must be byte-identical"
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "the pretend binaries are shell scripts; on Windows scripts/test-install.ps1 updates a real install"
    )]
    fn a_failure_part_way_leaves_the_last_good_release_working() {
        let dir = installed("4.5.0");
        let (releases, fake) = published(&["4.6.0", "4.7.0", "4.8.0"], Some("4.7.0"));
        let applied = apply(
            dir.path(),
            Version::parse("4.5.0").unwrap(),
            &releases,
            &fake,
            &mut |_| {},
        );
        assert_eq!(applied.reached, Version::parse("4.6.0"));
        let (version, why) = applied.failed.unwrap();
        assert_eq!(version, Version(4, 7, 0));
        assert!(why.contains("doesn't match its checksum"), "{why}");
        assert_eq!(version_of(dir.path(), "rite"), "rite 4.6.0");
        // 4.8.0 wasn't even fetched, and no temporary files are left.
        assert_eq!(fake.asked.borrow().len(), 2);
        assert!(
            fs::read_dir(dir.path()).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.'))
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "the pretend binaries are shell scripts; on Windows scripts/test-install.ps1 updates a real install"
    )]
    fn a_failed_download_or_a_binary_that_wont_run_changes_nothing() {
        let dir = installed("4.5.0");
        let (mut releases, fake) = published(&["4.6.0"], None);
        // The file isn't there: a failed download.
        releases[0].assets[0].url = "https://example.test/gone.zip".into();
        let applied = apply(dir.path(), Version(4, 5, 0), &releases, &fake, &mut |_| {});
        assert_eq!(applied.reached, None);
        assert!(applied.failed.unwrap().1.contains("downloading 4.6.0"));
        assert_eq!(version_of(dir.path(), "rite"), "rite 4.5.0");

        // A download that says the wrong version when run.
        let (releases, mut fake) = published(&["4.6.0"], None);
        let url = releases[0].assets[0].url.clone();
        let wrong = release_zip("1.0.0");
        let mut releases = releases;
        releases[0].assets[0].sha256 = sha256_hex(&wrong);
        fake.files.insert(url, wrong);
        let applied = apply(dir.path(), Version(4, 5, 0), &releases, &fake, &mut |_| {});
        assert!(applied.failed.unwrap().1.contains("doesn't run here"));
        assert_eq!(version_of(dir.path(), "rite"), "rite 4.5.0");
        assert!(!dir.path().join("rite.previous").exists());
    }

    #[test]
    fn both_the_new_and_the_pre_rename_marker_lines_are_read() {
        let dir = installed("4.5.0");
        let exe = dir.path().join("rite");
        for (line, managed) in [
            (RELEASE_INSTALL, true),
            (OLD_RELEASE_INSTALL, true),
            (SOURCE_INSTALL, false),
            (OLD_SOURCE_INSTALL, false),
        ] {
            fs::write(
                dir.path().join(MARKER),
                format!("#!/usr/bin/env bash\n{line}\n"),
            )
            .unwrap();
            assert_eq!(
                matches!(install_dir(&exe), Install::Managed(_)),
                managed,
                "{line}"
            );
        }
    }

    #[test]
    fn only_an_installers_release_install_is_replaced() {
        let dir = installed("4.5.0");
        let exe = dir.path().join("rite");
        assert_eq!(
            install_dir(&exe),
            Install::Managed(dir.path().to_path_buf())
        );
        fs::write(
            dir.path().join(MARKER),
            "#!/usr/bin/env bash\n# agile-md install: source\n",
        )
        .unwrap();
        assert!(matches!(
            install_dir(&exe),
            Install::Unmanaged { why, reinstall: false } if why.contains("built from source")
        ));
        fs::write(dir.path().join(MARKER), "#!/usr/bin/env bash\n").unwrap();
        assert!(matches!(
            install_dir(&exe),
            Install::Unmanaged { why, reinstall: true } if why.contains("run the installer")
        ));
        fs::remove_file(dir.path().join(MARKER)).unwrap();
        assert!(matches!(
            install_dir(&exe),
            Install::Unmanaged { why, reinstall: true } if why.contains("wasn't put there")
        ));
        // 4.x's uninstaller, by its old name, still marks a release install
        // (ticket 312); the new name wins when both are there.
        fs::write(
            dir.path().join(OLD_MARKER),
            format!("#!/usr/bin/env bash\n{RELEASE_INSTALL}\n"),
        )
        .unwrap();
        assert_eq!(
            install_dir(&exe),
            Install::Managed(dir.path().to_path_buf())
        );
        fs::write(
            dir.path().join(MARKER),
            "#!/usr/bin/env bash\n# agile-md install: source\n",
        )
        .unwrap();
        assert!(matches!(
            install_dir(&exe),
            Install::Unmanaged {
                reinstall: false,
                ..
            }
        ));
    }

    #[test]
    fn cargos_bin_folder_is_told_to_use_cargo_xtask_install() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("cargo").join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cargo_home = Some(tmp.path().join("cargo").into_os_string());
        // CARGO_HOME names it.
        assert!(is_cargo_bin(&bin, cargo_home.clone(), None));
        assert!(!is_cargo_bin(tmp.path(), cargo_home, None));
        // Else ~/.cargo/bin.
        let home = tmp.path().join("me");
        let dot_cargo = home.join(".cargo").join("bin");
        fs::create_dir_all(&dot_cargo).unwrap();
        assert!(is_cargo_bin(&dot_cargo, None, Some(home)));
        assert!(!is_cargo_bin(&dot_cargo, None, None));
    }

    #[test]
    fn install_ps1s_uninstaller_marks_a_release_install() {
        // Windows PowerShell 5.1 writes UTF-8 with a byte order mark, and
        // CRLF line endings (ticket 282).
        let dir = installed("4.5.0");
        fs::write(
            dir.path().join(MARKER),
            "\u{feff}# agile-md's uninstaller, written by install.ps1 (ticket 282).\r\n\
             # agile-md install: release\r\n#\r\n",
        )
        .unwrap();
        assert_eq!(
            install_dir(&dir.path().join("rite")),
            Install::Managed(dir.path().to_path_buf())
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "the pretend binaries are shell scripts; on Windows scripts/test-install.ps1 updates a real install"
    )]
    fn rollback_puts_the_previous_binaries_back() {
        let dir = installed("4.5.0");
        let (releases, fake) = published(&["4.6.0"], None);
        apply(dir.path(), Version(4, 5, 0), &releases, &fake, &mut |_| {});
        assert_eq!(version_of(dir.path(), "rite"), "rite 4.6.0");
        assert_eq!(rollback(dir.path()).unwrap(), ["rite", "riteui"]);
        assert_eq!(version_of(dir.path(), "rite"), "rite 4.5.0");
        assert!(rollback(dir.path()).is_err(), "nothing left to go back to");
    }

    /// Ticket 281: every system CI builds and tests on has a release
    /// build, Windows included, and its binaries' names.
    #[test]
    fn this_system_has_a_release_build() {
        let target = target().expect("a release build for this system");
        assert!(asset_name(target).starts_with("amd-"));
        let rite = if cfg!(windows) { "rite.exe" } else { "rite" };
        assert_eq!(file_name("rite"), rite);
    }

    #[test]
    fn release_files_carry_githubs_checksum() {
        let json = r#"[{"tag_name":"v4.6.0","html_url":"https://x","draft":false,"prerelease":false,
            "assets":[{"name":"amd-x86_64-unknown-linux-gnu.zip",
                       "browser_download_url":"https://x/rite.zip","digest":"sha256:ABC123"}]}]"#;
        let releases = crate::update::parse_releases(json).unwrap();
        assert_eq!(releases[0].assets[0].sha256, "abc123");
        assert_eq!(releases[0].assets[0].url, "https://x/rite.zip");
    }

    /// A release install whose riteui is in an application, as install.sh
    /// leaves it on a Mac (ticket 444).
    #[cfg(unix)]
    fn app_install() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bin");
        let app = root.path().join("Applications/KanRite.app");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(app.join("Contents/Resources")).unwrap();
        let script = |says: &str| format!("#!/bin/sh\necho \"{says}\"\n");
        write_executable(&dir.join("rite"), script("rite 4.6.0").as_bytes()).unwrap();
        write_executable(&dir.join("riteui"), b"#!/bin/sh\nstarts the app\n").unwrap();
        write_executable(
            &app.join("Contents/MacOS/riteui"),
            script("riteui 4.6.0").as_bytes(),
        )
        .unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            "  <key>CFBundleShortVersionString</key>\n  <string>4.6.0</string>\n",
        )
        .unwrap();
        fs::write(
            app.join("Contents/Resources/bin-dir"),
            format!("{}\n", dir.display()),
        )
        .unwrap();
        fs::write(
            dir.join(MARKER),
            format!("{RELEASE_INSTALL}\n{APP_LINE}{}\n", app.display()),
        )
        .unwrap();
        (root, dir, app)
    }

    #[cfg(unix)]
    #[test]
    fn a_riteui_in_the_application_belongs_to_the_install_it_names() {
        let (_root, dir, app) = app_install();
        assert_eq!(
            install_dir(&app.join("Contents/MacOS/riteui")),
            Install::Managed(dir)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_update_and_a_rollback_change_the_riteui_in_the_application() {
        let (_root, dir, app) = app_install();
        let inside = app.join("Contents/MacOS/riteui");
        let (releases, fake) = published(&["4.7.0"], None);
        let applied = apply(
            &dir,
            Version::parse("4.6.0").unwrap(),
            &releases,
            &fake,
            &mut |_| {},
        );
        assert_eq!(applied.failed, None);
        let says = |p: &Path| String::from_utf8(version_output(p).unwrap().stdout).unwrap();
        assert_eq!(says(&inside).trim(), "riteui 4.7.0");
        // The script that starts the app is left as it is.
        assert!(
            fs::read_to_string(dir.join("riteui"))
                .unwrap()
                .contains("starts the app")
        );
        assert!(
            fs::read_to_string(app.join("Contents/Info.plist"))
                .unwrap()
                .contains("4.7.0")
        );
        assert_eq!(fs::read_dir(app.join("Contents/MacOS")).unwrap().count(), 1);

        assert_eq!(rollback(&dir).unwrap(), ["rite", "riteui"]);
        assert_eq!(says(&inside).trim(), "riteui 4.6.0");
        assert!(!dir.join("riteui.previous").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_application_that_was_thrown_away_leaves_riteui_beside_rite() {
        let (_root, dir, app) = app_install();
        fs::remove_dir_all(&app).unwrap();
        assert_eq!(
            live_path(&dir, app_in(&dir).as_deref(), "riteui"),
            dir.join("riteui")
        );
    }
}
