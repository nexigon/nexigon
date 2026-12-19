//! Open command definitions and resolve executables through trusted directories.

use std::ffi::OsString;
use std::fs::File;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;

#[cfg(unix)]
const MAX_COMMAND_DEFINITIONS: usize = 1024;

#[cfg(unix)]
const MAX_COMMAND_DIRECTORY_ENTRIES: usize = 4096;

#[cfg(unix)]
type CommandDirectoryHandle = nix::dir::Dir;

#[cfg(unix)]
pub(crate) fn open_command_directory(
    directory: &Path,
) -> anyhow::Result<Option<(PathBuf, Vec<OsString>)>> {
    let resolved_directory = match std::fs::canonicalize(directory) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed to inspect commands directory {}",
                            directory.display()
                        )
                    });
                }
                Ok(_) => {}
            }
            return Err(error).with_context(|| {
                format!(
                    "failed to resolve commands directory symlink {}",
                    directory.display()
                )
            });
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to resolve commands directory {}",
                    directory.display()
                )
            });
        }
    };
    let Some(mut handle) = open_secure_directory(&resolved_directory)? else {
        return Ok(None);
    };

    let mut names = Vec::new();
    let mut entry_count = 0usize;
    for entry in handle.iter() {
        entry_count = entry_count
            .checked_add(1)
            .context("command directory entry count overflow")?;
        if entry_count > MAX_COMMAND_DIRECTORY_ENTRIES {
            anyhow::bail!(
                "commands directory exceeds the {MAX_COMMAND_DIRECTORY_ENTRIES} entry limit"
            );
        }
        let entry = entry.context("failed to enumerate commands directory")?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = OsString::from_vec(bytes.to_vec());
        if Path::new(&name)
            .extension()
            .is_none_or(|extension| extension != "toml")
        {
            continue;
        }
        if names.len() >= MAX_COMMAND_DEFINITIONS {
            anyhow::bail!(
                "commands directory exceeds the {MAX_COMMAND_DEFINITIONS} definition limit"
            );
        }
        names.push(name);
    }
    names.sort();
    Ok(Some((resolved_directory, names)))
}

#[cfg(unix)]
fn open_secure_directory(directory: &Path) -> anyhow::Result<Option<CommandDirectoryHandle>> {
    use std::path::Component;

    use nix::dir::Dir;
    use nix::errno::Errno;
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;

    if directory.as_os_str().is_empty() {
        anyhow::bail!("commands directory path must not be empty");
    }

    let mut components = Vec::new();
    for component in directory.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(component) => components.push(component),
            Component::ParentDir => {
                anyhow::bail!("commands directory must not contain parent components")
            }
            Component::Prefix(_) => anyhow::bail!("unsupported commands directory prefix"),
        }
    }

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let base = if directory.is_absolute() { "/" } else { "." };
    let mut handle = Dir::open(base, flags, Mode::empty())
        .with_context(|| format!("failed to open commands directory base {base}"))?;
    validate_directory_security(handle.as_raw_fd(), components.is_empty(), base)?;

    for (index, component) in components.iter().enumerate() {
        let is_final = index + 1 == components.len();
        let next = match Dir::openat(Some(handle.as_raw_fd()), *component, flags, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to open command directory component {:?} without following links",
                        component
                    )
                });
            }
        };
        validate_directory_security(next.as_raw_fd(), is_final, &directory.display().to_string())?;
        handle = next;
    }

    Ok(Some(handle))
}

#[cfg(unix)]
fn validate_directory_security(
    fd: std::os::fd::RawFd,
    final_directory: bool,
    label: &str,
) -> anyhow::Result<()> {
    let stat = nix::sys::stat::fstat(fd)
        .with_context(|| format!("failed to inspect command directory {label}"))?;
    // Keep this as the platform's native `mode_t`: it is `u16` on Apple
    // targets and `u32` on Linux targets, as are the libc constants below.
    let mode = stat.st_mode;
    if mode & libc::S_IFMT != libc::S_IFDIR {
        anyhow::bail!("command directory component {label} is not a directory");
    }
    validate_trusted_owner(stat.st_uid, label)?;
    let writable = mode & 0o022 != 0;
    let safe_sticky_ancestor =
        !final_directory && stat.st_uid == 0 && mode & libc::S_ISVTX != 0 && mode & 0o002 != 0;
    if writable && !safe_sticky_ancestor {
        anyhow::bail!("command directory component {label} is group- or world-writable");
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn validate_trusted_owner(owner: u32, label: &str) -> anyhow::Result<()> {
    let effective = nix::unistd::geteuid().as_raw();
    if owner != 0 && owner != effective {
        anyhow::bail!(
            "{label} is owned by uid {owner}, expected root or effective uid {effective}"
        );
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn open_command_file(directory: &Path, name: &OsString) -> anyhow::Result<File> {
    let path = std::fs::canonicalize(directory.join(name)).with_context(|| {
        format!(
            "failed to resolve command definition {:?} and its symlink target",
            name
        )
    })?;
    open_trusted_regular_file(&path, &format!("command definition {name:?}"))
}

#[cfg(unix)]
fn open_trusted_regular_file(path: &Path, label: &str) -> anyhow::Result<File> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;

    let parent = path
        .parent()
        .with_context(|| format!("{label} has no parent directory"))?;
    let name = path
        .file_name()
        .with_context(|| format!("{label} has no file name"))?;
    let directory =
        open_secure_directory(parent)?.with_context(|| format!("{label} parent does not exist"))?;
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let fd = nix::fcntl::openat(Some(directory.as_raw_fd()), name, flags, Mode::empty())?;
    let file = unsafe { File::from_raw_fd(fd) };
    let stat = nix::sys::stat::fstat(file.as_raw_fd())?;
    let mode = stat.st_mode;
    if mode & libc::S_IFMT != libc::S_IFREG {
        anyhow::bail!("{label} is not a regular file");
    }
    validate_trusted_owner(stat.st_uid, label)?;
    if mode & 0o022 != 0 {
        anyhow::bail!("{label} is group- or world-writable");
    }
    Ok(file)
}

#[cfg(unix)]
/// Resolve and validate a command handler while retaining its canonical path.
pub(crate) fn resolve_trusted_executable(
    program: &str,
    command_directory: &Path,
) -> anyhow::Result<PathBuf> {
    let program = Path::new(program);
    let program = resolve_handler_program(program, command_directory)?;

    // Resolve links once at load time and retain the resolved program path for
    // execution. The target and every component of its resolved route still have
    // to satisfy the ownership and write-permission policy.
    let resolved = std::fs::canonicalize(&program).with_context(|| {
        format!(
            "failed to resolve command executable {} and its symlink target",
            program.display()
        )
    })?;
    let executable = open_trusted_regular_file(&resolved, "command executable")
        .with_context(|| format!("failed to securely open {}", resolved.display()))?;
    let stat = nix::sys::stat::fstat(executable.as_raw_fd())?;
    if stat.st_mode & 0o111 == 0 {
        anyhow::bail!("command executable {} is not executable", program.display());
    }
    Ok(resolved)
}

#[cfg(unix)]
/// Resolve a configured handler into a candidate path for trust validation.
pub(crate) fn resolve_handler_program(
    program: &Path,
    command_directory: &Path,
) -> anyhow::Result<PathBuf> {
    if program.is_absolute() {
        return Ok(program.to_owned());
    }

    let mut components = program.components();
    if matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none() {
        let search_path = std::env::var_os("PATH")
            .context("failed to resolve command handler because PATH is not set")?;
        for directory in std::env::split_paths(&search_path) {
            let candidate = directory.join(program);
            match std::fs::symlink_metadata(&candidate) {
                Ok(_) => return Ok(candidate),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed to inspect command handler candidate {}",
                            candidate.display()
                        )
                    });
                }
            }
        }
        anyhow::bail!(
            "command handler program {:?} was not found in PATH",
            program.as_os_str()
        );
    }

    Ok(command_directory.join(program))
}

#[cfg(not(unix))]
pub(crate) fn open_command_directory(
    directory: &Path,
) -> anyhow::Result<Option<(PathBuf, Vec<OsString>)>> {
    match std::fs::symlink_metadata(directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("failed to inspect commands directory"),
        Ok(_) => {
            anyhow::bail!("secure external command loading is unsupported on this platform")
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn open_command_file(_directory: &Path, _name: &OsString) -> anyhow::Result<File> {
    anyhow::bail!("secure external command loading is unsupported on this platform")
}

#[cfg(not(unix))]
pub(crate) fn resolve_trusted_executable(
    _program: &str,
    _directory: &Path,
) -> anyhow::Result<PathBuf> {
    anyhow::bail!("secure external command loading is unsupported on this platform")
}
