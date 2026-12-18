use std::{
    ffi::OsString,
    fs, io,
    mem::DropGuard,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use windows::{
    Win32::{
        Foundation::ERROR_MORE_DATA,
        System::RestartManager::{
            CCH_RM_SESSION_KEY, RmEndSession, RmGetList, RmRegisterResources, RmShutdown,
            RmStartSession,
        },
    },
    core::{PCWSTR, PWSTR},
};

const LINUX_REMOTE_SERVER: &str = "zed-remote-server-linux-x86_64.gz";
const OLD_LINUX_REMOTE_SERVER: &str = "old\\zed-remote-server-linux-x86_64.gz";
const STAGED_LINUX_REMOTE_SERVER: &str = "install\\zed-remote-server-linux-x86_64.gz";

pub(crate) struct UpdatePaths {
    pub(crate) application_executable: &'static str,
    pub(crate) old_application_executable: &'static str,
    pub(crate) cli_executable: &'static str,
    pub(crate) old_cli_executable: &'static str,
    pub(crate) cli_script: &'static str,
    pub(crate) old_cli_script: &'static str,
    pub(crate) staged_application_executable: &'static str,
    pub(crate) staged_cli_executable: &'static str,
    pub(crate) staged_cli_script: &'static str,
}

pub(crate) fn update_paths() -> &'static UpdatePaths {
    static ZED_PATHS: UpdatePaths = UpdatePaths {
        application_executable: "Zed.exe",
        old_application_executable: "old\\Zed.exe",
        cli_executable: "bin\\Zed.exe",
        old_cli_executable: "old\\bin\\Zed.exe",
        cli_script: "bin\\zed",
        old_cli_script: "old\\bin\\zed",
        staged_application_executable: "install\\Zed.exe",
        staged_cli_executable: "install\\bin\\Zed.exe",
        staged_cli_script: "install\\bin\\zed",
    };
    static PRAXIS_PATHS: UpdatePaths = UpdatePaths {
        application_executable: "Praxis.exe",
        old_application_executable: "old\\Praxis.exe",
        cli_executable: "bin\\praxis.exe",
        old_cli_executable: "old\\bin\\praxis.exe",
        cli_script: "bin\\praxis",
        old_cli_script: "old\\bin\\praxis",
        staged_application_executable: "install\\Praxis.exe",
        staged_cli_executable: "install\\bin\\praxis.exe",
        staged_cli_script: "install\\bin\\praxis",
    };

    if option_env!("RELEASE_CHANNEL") == Some("dev") {
        &PRAXIS_PATHS
    } else {
        &ZED_PATHS
    }
}

#[derive(Debug)]
pub(crate) enum Job {
    CreateDir(&'static str),
    CreateDirIfStaged(&'static str),
    Move(&'static str, &'static str),
    MoveIfExists(&'static str, &'static str),
}

impl Job {
    // Only roll back changes we made. Pre-existing directories must still be
    // there when the original console hosts are moved back into them.
    fn apply(&self, app_dir: &Path) -> io::Result<bool> {
        match self {
            Self::CreateDirIfStaged(name)
                if !app_dir.join("install").join(name).try_exists()? =>
            {
                return Ok(false);
            }
            Self::CreateDir(name) | Self::CreateDirIfStaged(name) => {
                let directory = app_dir.join(name);
                if directory.is_dir() {
                    return Ok(false);
                }
                fs::create_dir(directory)?;
            }
            Self::MoveIfExists(from, _) if !app_dir.join(from).try_exists()? => return Ok(false),
            Self::Move(from, to) | Self::MoveIfExists(from, to) => {
                fs::rename(app_dir.join(from), app_dir.join(to))?;
            }
        }
        Ok(true)
    }

    fn rollback(&self, app_dir: &Path) -> io::Result<()> {
        match self {
            Self::CreateDir(name) | Self::CreateDirIfStaged(name) => {
                fs::remove_dir(app_dir.join(name))
            }
            Self::Move(from, to) | Self::MoveIfExists(from, to) => {
                fs::rename(app_dir.join(to), app_dir.join(from))
            }
        }
    }

    fn apply_with_retry(&self, app_dir: &Path) -> io::Result<bool> {
        let start = Instant::now();
        loop {
            match self.apply(app_dir) {
                Err(error)
                    if error.kind() != io::ErrorKind::NotFound
                        && start.elapsed() < Duration::from_secs(3) =>
                {
                    log::warn!("{self:?} failed, retrying: {error}");
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => return result,
            }
        }
    }
}

pub(crate) fn jobs() -> &'static [Job] {
    static JOBS: LazyLock<Vec<Job>> = LazyLock::new(installation_jobs);
    &JOBS
}

fn installation_jobs() -> Vec<Job> {
    let paths = update_paths();
    vec![
        // Move old files
        // Not deleting because installing new files can fail
        Job::CreateDir("old"),
        Job::Move(
            paths.application_executable,
            paths.old_application_executable,
        ),
        Job::CreateDir(r"old\bin"),
        Job::Move(paths.cli_executable, paths.old_cli_executable),
        Job::Move(paths.cli_script, paths.old_cli_script),
        // ConPTY prefers a legacy host next to conpty.dll over the architecture-specific one.
        Job::MoveIfExists("OpenConsole.exe", r"old\OpenConsole.exe"),
        Job::CreateDir(r"old\x64"),
        Job::CreateDir(r"old\arm64"),
        Job::MoveIfExists(r"x64\OpenConsole.exe", r"old\x64\OpenConsole.exe"),
        Job::MoveIfExists(r"arm64\OpenConsole.exe", r"old\arm64\OpenConsole.exe"),
        Job::Move("conpty.dll", r"old\conpty.dll"),
        // The installer stages the WSL remote server next to the new executable.
        // Leaving the old one in place makes WSL install a server from the
        // previous build.
        Job::MoveIfExists(LINUX_REMOTE_SERVER, OLD_LINUX_REMOTE_SERVER),
        // Copy new files
        Job::Move(
            paths.staged_application_executable,
            paths.application_executable,
        ),
        Job::Move(paths.staged_cli_executable, paths.cli_executable),
        Job::Move(paths.staged_cli_script, paths.cli_script),
        Job::CreateDirIfStaged("x64"),
        Job::CreateDirIfStaged("arm64"),
        Job::MoveIfExists(r"install\x64\OpenConsole.exe", r"x64\OpenConsole.exe"),
        Job::MoveIfExists(r"install\arm64\OpenConsole.exe", r"arm64\OpenConsole.exe"),
        Job::Move(r"install\conpty.dll", "conpty.dll"),
        Job::MoveIfExists(STAGED_LINUX_REMOTE_SERVER, LINUX_REMOTE_SERVER),
    ]
}

fn replace_files(app_dir: &Path, mut on_progress: impl FnMut()) -> Result<()> {
    let mut applied = Vec::new();
    for job in jobs() {
        log::info!("Applying {job:?}");
        match job.apply_with_retry(app_dir) {
            Ok(true) => applied.push(job),
            Ok(false) => {}
            Err(error) => {
                let mut rollback_failed = false;
                for previous in applied.into_iter().rev() {
                    if let Err(rollback_error) = previous.rollback(app_dir) {
                        log::error!("Failed to roll back {previous:?}: {rollback_error}");
                        rollback_failed = true;
                    }
                }
                let status = if rollback_failed {
                    "rollback incomplete"
                } else {
                    "no changes retained"
                };
                return Err(error).with_context(|| format!("Update failed at {job:?}, {status}"));
            }
        }
        on_progress();
    }

    // Only delete the backups once every replacement succeeded.
    for name in ["updates", "install", "old"] {
        let directory = app_dir.join(name);
        if let Err(error) = fs::remove_dir_all(&directory)
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn!("Failed to remove {}: {error}", directory.display());
        }
    }
    Ok(())
}

/// Attempts to use Windows Restart Manager to release file handles held by other processes
/// (e.g., Explorer.exe) on the files we need to move during the update.
///
/// This is a best-effort operation - if it fails, we'll still try the update and rely on
/// the retry logic.
fn release_file_handles(app_dir: &Path) -> Result<()> {
    // Files that commonly get locked by Explorer or other processes
    let paths = update_paths();
    let files_to_release = [
        app_dir.join(paths.application_executable),
        app_dir.join(paths.cli_executable),
        app_dir.join(paths.cli_script),
        app_dir.join("conpty.dll"),
    ];

    log::info!("Attempting to release file handles using Restart Manager...");

    let mut session: u32 = 0;
    let mut session_key = [0u16; CCH_RM_SESSION_KEY as usize + 1];

    let err = unsafe {
        RmStartSession(
            &mut session,
            Some(0),
            PWSTR::from_raw(session_key.as_mut_ptr()),
        )
    };
    if err.is_err() {
        anyhow::bail!("RmStartSession failed: {err:?}");
    }

    let _session_guard = DropGuard::new(session, |session| {
        let error = unsafe { RmEndSession(session) };
        if error.is_err() {
            log::warn!("RmEndSession failed: {error:?}");
        }
    });

    let wide_paths: Vec<Vec<u16>> = files_to_release
        .iter()
        .filter(|path| path.exists())
        .map(|path| {
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .collect();

    if wide_paths.is_empty() {
        return Ok(());
    }

    let pcwstr_paths: Vec<PCWSTR> = wide_paths
        .iter()
        .map(|path| PCWSTR::from_raw(path.as_ptr()))
        .collect();

    let err = unsafe { RmRegisterResources(session, Some(&pcwstr_paths), None, None) };
    if err.is_err() {
        anyhow::bail!("RmRegisterResources failed: {err:?}");
    }

    let mut needed: u32 = 0;
    let mut count: u32 = 0;
    let mut reboot_reasons: u32 = 0;
    let err = unsafe { RmGetList(session, &mut needed, &mut count, None, &mut reboot_reasons) };
    // We only need the count, so a nonempty list won't fit in the supplied buffer.
    if err.is_err() && err != ERROR_MORE_DATA {
        anyhow::bail!("RmGetList failed: {err:?}");
    }
    if needed == 0 {
        log::info!("No processes are holding handles to the files");
        return Ok(());
    }

    log::info!(
        "{} process(es) are holding handles to the files, requesting release...",
        needed
    );

    let err = unsafe { RmShutdown(session, 0, None) };
    if err.is_err() {
        anyhow::bail!("RmShutdown failed: {:?}", err);
    }

    log::info!("Successfully requested handle release");
    Ok(())
}

#[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
fn zed_launch_command(app_dir: &Path, launch_arguments: &[OsString]) -> std::process::Command {
    let mut command =
        std::process::Command::new(app_dir.join(update_paths().application_executable));
    command.args(launch_arguments);
    command
}

pub(crate) fn perform_update(
    app_dir: &Path,
    launch: bool,
    launch_arguments: &[OsString],
    on_progress: impl FnMut(),
) -> Result<()> {
    if let Err(e) = release_file_handles(app_dir) {
        log::warn!("Restart Manager failed (will continue anyway): {}", e);
    }

    replace_files(app_dir, on_progress)?;

    if launch {
        #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
        let _child = zed_launch_command(app_dir, launch_arguments)
            .spawn()
            .context("Failed to launch Zed after update")?;
    }
    log::info!("Update completed successfully");
    Ok(())
}

#[cfg(test)]
mod test {
    use std::{ffi::OsString, fs, path::Path};

    use super::{
        LINUX_REMOTE_SERVER, STAGED_LINUX_REMOTE_SERVER, installation_jobs, jobs, replace_files,
        update_paths, zed_launch_command,
    };

    fn write_update_installation(app_dir: &Path, staged_remote_server: bool) {
        let paths = update_paths();
        let mut files = vec![
            (paths.application_executable, "old"),
            (paths.cli_executable, "old"),
            (paths.cli_script, "old"),
            ("conpty.dll", "old"),
            (LINUX_REMOTE_SERVER, "old"),
            (paths.staged_application_executable, "new"),
            (paths.staged_cli_executable, "new"),
            (paths.staged_cli_script, "new"),
            ("install\\conpty.dll", "new"),
        ];
        if staged_remote_server {
            files.push((STAGED_LINUX_REMOTE_SERVER, "new"));
        }
        for (file, contents) in files {
            let path = app_dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    }

    fn read(app_dir: &Path, file: &str) -> String {
        std::fs::read_to_string(app_dir.join(file)).unwrap()
    }

    #[test]
    fn test_an_update_replaces_the_bundled_wsl_remote_server() {
        let app_dir = tempfile::tempdir().unwrap();
        let app_dir = app_dir.path();
        write_update_installation(app_dir, true);

        replace_files(app_dir, || {}).unwrap();

        assert_eq!(read(app_dir, LINUX_REMOTE_SERVER), "new");
        assert_eq!(read(app_dir, update_paths().application_executable), "new");
        assert!(!app_dir.join("install").exists());
        assert!(!app_dir.join("old").exists());
    }

    #[test]
    fn test_a_rolled_back_update_restores_the_bundled_wsl_remote_server() {
        let app_dir = tempfile::tempdir().unwrap();
        let app_dir = app_dir.path();
        write_update_installation(app_dir, true);

        let jobs = installation_jobs();
        let mut applied = Vec::new();
        for job in &jobs {
            if job.apply(app_dir).unwrap() {
                applied.push(job);
            }
        }
        for job in applied.into_iter().rev() {
            job.rollback(app_dir).unwrap();
        }

        assert_eq!(read(app_dir, LINUX_REMOTE_SERVER), "old");
        assert_eq!(read(app_dir, STAGED_LINUX_REMOTE_SERVER), "new");
    }

    #[test]
    fn test_an_update_without_a_staged_wsl_remote_server_still_succeeds() {
        let app_dir = tempfile::tempdir().unwrap();
        let app_dir = app_dir.path();
        write_update_installation(app_dir, false);

        for job in installation_jobs().iter() {
            job.apply(app_dir).unwrap();
        }

        assert!(!app_dir.join(LINUX_REMOTE_SERVER).exists());
        assert_eq!(read(app_dir, update_paths().application_executable), "new");
    }

    #[test]
    fn test_zed_launch_command_preserves_arguments() {
        let arguments = vec![
            OsString::from("--user-data-dir"),
            OsString::from(r"C:\Zed Data"),
        ];
        let command = zed_launch_command(Path::new(r"C:\Program Files\Zed"), &arguments);

        assert_eq!(
            command.get_program(),
            Path::new(r"C:\Program Files\Zed")
                .join(update_paths().application_executable)
                .as_os_str()
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            arguments
                .iter()
                .map(OsString::as_os_str)
                .collect::<Vec<_>>()
        );
    }

    const REQUIRED: [&str; 4] = ["Zed.exe", "bin/Zed.exe", "bin/zed", "conpty.dll"];

    fn write_installation(directory: &Path, version: &str, hosts: &[&str]) -> anyhow::Result<()> {
        fs::create_dir_all(directory.join("bin"))?;
        for file in REQUIRED {
            fs::write(directory.join(file), version)?;
        }
        for host in hosts {
            let folder = directory.join(host);
            fs::create_dir_all(&folder)?;
            fs::write(folder.join("OpenConsole.exe"), version)?;
        }
        Ok(())
    }

    #[test]
    fn applies_staged_files_and_cleans_up() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        write_installation(app, "old", &["arm64"])?;
        fs::write(app.join("OpenConsole.exe"), "legacy")?;
        write_installation(&app.join("install"), "new", &["x64", "arm64"])?;
        fs::create_dir(app.join("updates"))?;

        let mut progress = 0;
        replace_files(app, || progress += 1)?;
        assert_eq!(progress, jobs().len());
        assert!(!app.join("OpenConsole.exe").try_exists()?);
        for file in REQUIRED
            .into_iter()
            .chain(["x64/OpenConsole.exe", "arm64/OpenConsole.exe"])
        {
            assert_eq!(fs::read_to_string(app.join(file))?, "new");
        }
        for folder in ["old", "install", "updates"] {
            assert!(!app.join(folder).exists());
        }
        Ok(())
    }

    #[test]
    fn missing_executable_leaves_existing_backups_alone() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        write_installation(&app.join("old"), "backup", &["arm64"])?;
        write_installation(&app.join("install"), "new", &["arm64"])?;

        assert!(replace_files(app, || {}).is_err());
        assert_eq!(fs::read_to_string(app.join("old/Zed.exe"))?, "backup");
        assert_eq!(fs::read_to_string(app.join("install/Zed.exe"))?, "new");
        Ok(())
    }

    #[test]
    fn late_failure_restores_existing_directories_and_staged_files() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let app = directory.path();
        let staged = app.join("install");
        write_installation(app, "old", &["x64", "arm64"])?;
        fs::write(app.join("OpenConsole.exe"), "legacy")?;
        write_installation(&staged, "new", &["arm64"])?;
        fs::write(app.join("x64/keep"), "untouched")?;
        fs::remove_file(staged.join("conpty.dll"))?;

        assert!(replace_files(app, || {}).is_err());
        assert_eq!(fs::read_to_string(app.join("OpenConsole.exe"))?, "legacy");
        for file in REQUIRED
            .into_iter()
            .chain(["x64/OpenConsole.exe", "arm64/OpenConsole.exe"])
        {
            assert_eq!(fs::read_to_string(app.join(file))?, "old");
        }
        assert_eq!(fs::read_to_string(app.join("x64/keep"))?, "untouched");
        for file in ["Zed.exe", "bin/Zed.exe", "bin/zed", "arm64/OpenConsole.exe"] {
            assert_eq!(fs::read_to_string(staged.join(file))?, "new");
        }
        assert!(!app.join("old").exists());
        Ok(())
    }
}
