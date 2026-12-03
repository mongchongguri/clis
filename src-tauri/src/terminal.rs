use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io, iter,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr, slice,
};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
    System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        Threading::{
            CreateProcessW, GetCurrentProcess, OpenProcessToken, CREATE_NEW_CONSOLE,
            CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW,
        },
    },
};

pub(super) fn launch_path() -> Option<OsString> {
    let path = registered_path().or_else(|| env::var_os("PATH"));
    if path.as_deref().and_then(maven_in_path).is_some() {
        return path;
    }

    let Some(maven_bin) = maven_bin() else {
        return path;
    };
    let directories = path.as_deref().into_iter().flat_map(env::split_paths);
    env::join_paths(directories.chain(iter::once(maven_bin)))
        .ok()
        .or(path)
}

pub(super) fn maven_in_path(path: &OsStr) -> Option<PathBuf> {
    env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| ["mvn.cmd", "mvn.exe", "mvn.bat"].map(|name| directory.join(name)))
        .find(|executable| executable.is_file())
}

fn maven_bin() -> Option<PathBuf> {
    if let Some(bin) = ["MAVEN_HOME", "M2_HOME"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|home| PathBuf::from(home).join("bin"))
        .find(|bin| bin.is_absolute() && bin.join("mvn.cmd").is_file())
    {
        return Some(bin);
    }

    let maven_user_home = env::var_os("MAVEN_USER_HOME")
        .filter(|home| Path::new(home).is_absolute())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".m2")))?;
    cached_maven_bin(&maven_user_home.join("wrapper").join("dists"))
}

fn cached_maven_bin(cache: &Path) -> Option<PathBuf> {
    // Wrapper distributions can add a URL hash directory and an extraction directory.
    let distributions = child_dirs(cache).filter_map(|directory| {
        let version = maven_version(&directory)?;
        Some((version, directory))
    });
    distributions
        .flat_map(|(version, distribution)| {
            let deeper = child_dirs(&distribution)
                .flat_map(|directory| iter::once(directory.clone()).chain(child_dirs(&directory)));
            iter::once(distribution)
                .chain(deeper)
                .map(move |directory| (version, directory.join("bin")))
        })
        .filter(|(_, bin)| bin.join("mvn.cmd").is_file())
        .max()
        .map(|(_, bin)| bin)
}

fn child_dirs(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
}

fn maven_version(directory: &Path) -> Option<(bool, [u32; 3])> {
    let name = directory
        .file_name()?
        .to_str()?
        .strip_prefix("apache-maven-")?;
    let name = name.strip_suffix("-bin").unwrap_or(name);
    let (version, stable) = name
        .split_once('-')
        .map_or((name, true), |(v, _)| (v, false));
    let mut parts = version.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        *number = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some((stable, numbers))
}

fn registered_path() -> Option<OsString> {
    // The block belongs to Windows and contains consecutive NUL-terminated UTF-16 strings.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        ) == 0
        {
            return None;
        }

        let mut block = ptr::null_mut();
        let created = CreateEnvironmentBlock(&mut block, token, 0);
        CloseHandle(token);
        if created == 0 {
            return None;
        }

        let mut path = None;
        let mut entry = block.cast::<u16>();
        while *entry != 0 {
            let mut end = entry.add(1);
            while *end != 0 {
                end = end.add(1);
            }
            let chars = slice::from_raw_parts(entry, end.offset_from(entry) as usize);
            if chars.get(4) == Some(&u16::from(b'='))
                && String::from_utf16_lossy(&chars[..4]).eq_ignore_ascii_case("PATH")
            {
                path = Some(OsString::from_wide(&chars[5..]));
                break;
            }
            entry = end.add(1);
        }
        DestroyEnvironmentBlock(block);
        path
    }
}

pub(super) fn open_powershell(
    executable: &Path,
    cwd: &Path,
    path: Option<&OsStr>,
) -> io::Result<()> {
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    // Leave the standard handles unset so Windows binds them to the new console.
    spawn_powershell(executable, cwd, path, " -NoLogo -NoExit", &startup).map(drop)
}

fn spawn_powershell(
    executable: &Path,
    cwd: &Path,
    path: Option<&OsStr>,
    arguments: &str,
    startup: &STARTUPINFOW,
) -> io::Result<OwnedHandle> {
    let program: Vec<_> = executable.as_os_str().encode_wide().chain([0]).collect();
    let directory: Vec<_> = cwd.as_os_str().encode_wide().chain([0]).collect();
    let mut command_line: Vec<_> = "\""
        .encode_utf16()
        .chain(executable.as_os_str().encode_wide())
        .chain("\"".encode_utf16())
        .chain(arguments.encode_utf16())
        .chain([0])
        .collect();
    let environment = path.map(environment_with_path);
    let mut process = PROCESS_INFORMATION::default();

    // All strings and the optional environment block remain alive through CreateProcessW.
    unsafe {
        if CreateProcessW(
            program.as_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NEW_CONSOLE | CREATE_UNICODE_ENVIRONMENT,
            environment
                .as_ref()
                .map_or(ptr::null(), |data| data.as_ptr().cast()),
            directory.as_ptr(),
            startup,
            &mut process,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(process.hThread);
        Ok(OwnedHandle::from_raw_handle(process.hProcess))
    }
}

fn environment_with_path(path: &OsStr) -> Vec<u16> {
    let mut variables: Vec<_> = env::vars_os()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("PATH"))
        .collect();
    variables.push(("PATH".into(), path.to_os_string()));
    variables.sort_by_cached_key(|(name, _)| name.to_string_lossy().to_uppercase());

    let mut block = Vec::new();
    for (name, value) in variables {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{
            GetExitCodeProcess, TerminateProcess, WaitForSingleObject, STARTF_USESHOWWINDOW,
        },
    };

    #[test]
    fn powershell_starts_with_console_handles_and_updated_path() {
        let executable =
            super::super::resolve_powershell().expect("Windows PowerShell is available");
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: 0, // SW_HIDE keeps the test's console out of view.
            ..Default::default()
        };
        let process = spawn_powershell(
            &executable,
            &env::current_dir().unwrap(),
            Some(OsStr::new(r"C:\clis-terminal-test")),
            r#" -NoLogo -NoProfile -Command "if ([Console]::IsInputRedirected -or [Console]::IsOutputRedirected -or $env:Path -ne 'C:\clis-terminal-test') { exit 1 }""#,
            &startup,
        )
        .expect("start PowerShell");

        unsafe {
            let handle = process.as_raw_handle();
            let result = WaitForSingleObject(handle, 15_000);
            if result != WAIT_OBJECT_0 {
                TerminateProcess(handle, 1);
                panic!("PowerShell did not finish its startup check: {result}");
            }
            let mut exit_code = 0;
            assert_ne!(GetExitCodeProcess(handle, &mut exit_code), 0);
            assert_eq!(exit_code, 0);
        }
    }
}
