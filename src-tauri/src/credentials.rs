//! Secrets live in Keychain. The app brokers access for its own OpenSSH sessions.
use crate::ssh::Profile;
#[cfg(target_os = "macos")]
use std::os::unix::net::{UnixListener, UnixStream};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
#[cfg(target_os = "macos")]
use zeroize::Zeroizing;
const SERVICE: &str = "com.duckfollow.ultron.ssh";
pub fn account(profile: &Profile) -> String {
    serde_json::to_string(&(&profile.id, &profile.host, profile.port, &profile.username)).unwrap()
}
fn entry(account: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, account).map_err(|_| "Unable to access macOS Keychain".into())
}
pub fn set(profile: &Profile, password: &str) -> Result<(), String> {
    if password.is_empty() || password.len() > 8192 || password.contains(['\n', '\r', '\0']) {
        return Err("Enter a valid password".into());
    }
    entry(&account(profile))?
        .set_password(password)
        .map_err(|_| "Unable to save the password in macOS Keychain".into())
}
pub fn forget(profile: &Profile) -> Result<(), String> {
    forget_account(&account(profile))
}
fn forget_account(account: &str) -> Result<(), String> {
    match entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("Unable to remove the password from macOS Keychain".into()),
    }
}
pub fn has(profile: &Profile) -> Result<bool, String> {
    match entry(&account(profile))?.get_password() {
        Ok(value) => Ok(!value.is_empty()),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(_) => Err("Unable to access the saved password in macOS Keychain".into()),
    }
}
pub(crate) fn read_optional(profile: &Profile) -> Result<Option<String>, String> {
    match entry(&account(profile))?.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err("Unable to read a saved password from macOS Keychain".into()),
    }
}
pub fn reveal(profile: &Profile) -> Result<String, String> {
    entry(&account(profile))?
        .get_password()
        .map_err(|_| "Unable to read the saved SSH password from macOS Keychain".into())
}
#[cfg(target_os = "macos")]
pub fn authorize(reason: &str) -> Result<bool, String> {
    use objc2::{rc::autoreleasepool, runtime::Bool};
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LAContext, LAPolicy};
    use std::{sync::mpsc::sync_channel, time::Duration};

    autoreleasepool(|_| {
        let context = unsafe { LAContext::new() };
        let policy = LAPolicy::DeviceOwnerAuthentication;
        unsafe { context.canEvaluatePolicy_error(policy) }
            .map_err(|_| "macOS could not authenticate the current user.")?;
        let reason = NSString::from_str(reason);
        let (send, receive) = sync_channel(1);
        let reply = block2::RcBlock::new(move |success: Bool, _: *mut NSError| {
            let _ = send.try_send(success.as_bool());
        });
        // The context and callback stay alive until macOS answers or the request times out.
        unsafe { context.evaluatePolicy_localizedReason_reply(policy, &reason, &reply) };
        let result = receive.recv_timeout(Duration::from_secs(120));
        unsafe { context.invalidate() };
        result.map_err(|_| "macOS authentication did not complete.".into())
    })
}

#[cfg(not(target_os = "macos"))]
pub fn authorize(_reason: &str) -> Result<bool, String> {
    Err("This operation requires macOS authentication.".into())
}

fn confirmation_prompt(prompt: &str, hint: &str) -> bool {
    // OpenSSH's host-key question uses RP_ECHO but does not set the confirm hint.
    // Match its question explicitly so passwords and OTPs stay hidden.
    hint == "confirm"
        || prompt
            .trim_end()
            .ends_with("Are you sure you want to continue connecting (yes/no/[fingerprint])?")
        || prompt
            .trim_end()
            .ends_with("Are you sure you want to continue connecting (yes/no)?")
}
fn prompt_matches(prompt: &str, expected: &str, hint: &str) -> bool {
    hint != "confirm" && prompt.trim() == expected && !expected.is_empty()
}
pub struct Askpass {
    directory: PathBuf,
    executable: PathBuf,
    tty: PathBuf,
    #[cfg(target_os = "macos")]
    listener: Option<UnixListener>,
    #[cfg(target_os = "macos")]
    profile: Profile,
}
impl Askpass {
    #[cfg(target_os = "macos")]
    pub fn prepare(profile: &Profile, executable: &Path, tty: &Path) -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;

        // macOS limits Unix socket paths to 103 bytes plus a terminator.
        let directory = Path::new("/tmp").join(format!("ultron-{}", uuid::Uuid::new_v4()));
        let executable = executable
            .canonicalize()
            .map_err(|_| "Unable to resolve SSH helper")?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|_| "Unable to prepare SSH authentication")?;
        let mut config = Self {
            directory,
            executable,
            tty: tty.into(),
            listener: None,
            profile: profile.clone(),
        };
        let listener = UnixListener::bind(config.directory.join("askpass"))
            .map_err(|_| "Unable to create the SSH authentication socket")?;
        listener
            .set_nonblocking(true)
            .map_err(|_| "Unable to configure the SSH authentication socket")?;
        config.listener = Some(listener);
        Ok(config)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn prepare(_profile: &Profile, _executable: &Path, _tty: &Path) -> Result<Self, String> {
        Err("Remembered SSH passwords require macOS Keychain".into())
    }

    pub fn cancel(&self) {
        let _ = fs::remove_dir_all(&self.directory);
    }

    pub fn apply(&self, command: &mut portable_pty::CommandBuilder) {
        command.env("SSH_ASKPASS", &self.executable);
        command.env("SSH_ASKPASS_REQUIRE", "force");
        command.env("ULTRON_ASKPASS_HELPER", "1");
        command.env("ULTRON_ASKPASS_TTY", &self.tty);
        command.env("ULTRON_ASKPASS_DIRECTORY", &self.directory);
    }

    #[cfg(target_os = "macos")]
    pub fn start(&mut self, ssh_pid: u32) -> Result<(), String> {
        let listener = self
            .listener
            .take()
            .ok_or("SSH authentication has already started")?;
        let directory = self.directory.clone();
        let executable = self.executable.clone();
        let profile = self.profile.clone();
        std::thread::Builder::new()
            .name("ultron-ssh-auth".into())
            .spawn(move || serve_askpass(listener, &directory, &executable, &profile, ssh_pid))
            .map_err(|_| "Unable to start SSH authentication".into())
            .map(|_| ())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn start(&mut self, _ssh_pid: u32) -> Result<(), String> {
        Err("Remembered SSH passwords require macOS Keychain".into())
    }
}

#[cfg(target_os = "macos")]
fn authorized_helper(stream: &UnixStream, executable: &Path, ssh_pid: u32) -> bool {
    use std::{
        ffi::OsStr,
        mem::{size_of, MaybeUninit},
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };

    let mut peer_pid: libc::pid_t = 0;
    let mut length = size_of::<libc::pid_t>() as libc::socklen_t;
    // The kernel supplies the connecting process ID, never the requester.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut peer_pid as *mut libc::pid_t).cast(),
            &mut length,
        )
    };
    if status != 0 || length as usize != size_of::<libc::pid_t>() || peer_pid <= 0 {
        return false;
    }
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let info_size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let count = unsafe {
        libc::proc_pidinfo(
            peer_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            info_size,
        )
    };
    if count != info_size || unsafe { info.assume_init() }.pbi_ppid != ssh_pid {
        return false;
    }

    let mut bytes = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let count =
        unsafe { libc::proc_pidpath(peer_pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if count <= 0 {
        return false;
    }
    let path = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
    Path::new(OsStr::from_bytes(path))
        .canonicalize()
        .is_ok_and(|path| path == executable)
}

#[cfg(target_os = "macos")]
const REQUEST_LIMIT: usize = 16 * 1024;

#[cfg(target_os = "macos")]
fn serve_askpass(
    listener: UnixListener,
    directory: &Path,
    executable: &Path,
    profile: &Profile,
    ssh_pid: u32,
) {
    use std::time::Duration;

    let expected = format!("{}@{}'s password:", profile.username, profile.host);
    let mut attempted = false;
    let mut supplied = false;
    while directory.is_dir() {
        let (mut stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if !authorized_helper(&stream, executable, ssh_pid) {
            continue;
        }
        if stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .is_err()
            || stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .is_err()
        {
            continue;
        }
        let mut request = Vec::new();
        if (&mut stream)
            .take((REQUEST_LIMIT + 1) as u64)
            .read_to_end(&mut request)
            .is_err()
            || request.len() > REQUEST_LIMIT
        {
            continue;
        }
        let Ok((prompt, hint)) = serde_json::from_slice::<(String, String)>(&request) else {
            continue;
        };
        if prompt_matches(&prompt, &expected, &hint) {
            if !attempted {
                attempted = true;
                if let Ok(Some(password)) = read_optional(profile) {
                    let password = Zeroizing::new(password);
                    if !password.is_empty() && !password.contains(['\n', '\r', '\0']) {
                        if directory.is_dir() {
                            supplied = stream
                                .write_all(b"P")
                                .and_then(|_| stream.write_all(password.as_bytes()))
                                .is_ok();
                        }
                        continue;
                    }
                }
            } else if supplied {
                supplied = false;
                let _ = forget(profile);
            }
        }
        if directory.is_dir() {
            let _ = stream.write_all(b"I");
        }
    }
}

impl Drop for Askpass {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}
#[cfg(unix)]
fn read_tty(prompt: &str, confirm: bool) -> Result<String, ()> {
    use std::os::fd::AsRawFd;
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open(std::env::var("ULTRON_ASKPASS_TTY").unwrap_or_else(|_| "/dev/tty".into()))
        .map_err(|_| ())?;
    let fd = tty.as_raw_fd();
    let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
        return Err(());
    }
    let original = unsafe { original.assume_init() };
    struct Restore(i32, libc::termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(self.0, libc::TCSANOW, &self.1);
            }
        }
    }
    let _restore = Restore(fd, original);
    // Askpass is detached from its controlling tty. Poll its private tty handle
    // so closing a pane cancels the helper instead of leaving an orphan reader.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(());
    }
    let mut mode = original;
    mode.c_lflag |= libc::ICANON | libc::ISIG;
    mode.c_iflag |= libc::ICRNL;
    if confirm {
        mode.c_lflag |= libc::ECHO;
    } else {
        mode.c_lflag &= !(libc::ECHO | libc::ECHONL);
    }
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &mode) } != 0 {
        return Err(());
    }
    tty.write_all(prompt.as_bytes()).map_err(|_| ())?;
    tty.flush().map_err(|_| ())?;
    let mut answer = Vec::new();
    let mut byte = [0];
    loop {
        if !helper_active() {
            return Err(());
        }
        match tty.read(&mut byte) {
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::Interrupted =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
                continue;
            }
            Ok(0) | Err(_) => return Err(()),
            Ok(_) => {
                if byte[0] == b'\n' || byte[0] == b'\r' {
                    break;
                }
                if answer.len() >= 8192 {
                    return Err(());
                }
                answer.push(byte[0]);
            }
        }
    }
    if !confirm {
        let _ = tty.write_all(b"\r\n");
    }
    String::from_utf8(answer).map_err(|_| ())
}
#[cfg(not(unix))]
fn read_tty(_prompt: &str, _confirm: bool) -> Result<String, ()> {
    Err(())
}
fn helper_active() -> bool {
    std::env::var_os("ULTRON_ASKPASS_DIRECTORY").is_some_and(|dir| PathBuf::from(dir).is_dir())
}
#[cfg(target_os = "macos")]
pub fn run_askpass() -> i32 {
    use std::net::Shutdown;

    let prompt = std::env::args().nth(1).unwrap_or_default();
    let hint = std::env::var("SSH_ASKPASS_PROMPT").unwrap_or_default();
    let Some(directory) = std::env::var_os("ULTRON_ASKPASS_DIRECTORY") else {
        return 1;
    };
    let Ok(mut stream) = UnixStream::connect(PathBuf::from(directory).join("askpass")) else {
        return 1;
    };
    let Ok(request) = serde_json::to_vec(&(&prompt, &hint)) else {
        return 1;
    };
    if request.len() > REQUEST_LIMIT
        || stream.write_all(&request).is_err()
        || stream.shutdown(Shutdown::Write).is_err()
    {
        return 1;
    }
    let mut response = Zeroizing::new(Vec::new());
    if stream.take(8194).read_to_end(&mut response).is_err() || !helper_active() {
        return 1;
    }
    let value = match response.split_first() {
        Some((b'P', password)) if !password.is_empty() && password.len() <= 8192 => {
            let mut output = std::io::stdout().lock();
            return if output
                .write_all(password)
                .and_then(|_| output.write_all(b"\n"))
                .is_ok()
            {
                0
            } else {
                1
            };
        }
        Some((b'I', [])) => read_tty(&prompt, confirmation_prompt(&prompt, &hint)),
        _ => return 1,
    };
    match value {
        Ok(answer) => {
            let answer = Zeroizing::new(answer);
            i32::from(writeln!(std::io::stdout(), "{}", answer.as_str()).is_err())
        }
        Err(()) => 1,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn run_askpass() -> i32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(target_os = "macos")]
    fn askpass_broker_rejects_a_peer_outside_the_session() {
        let profile: Profile = serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "name": "Fixture",
            "host": "localhost",
            "port": 22,
            "username": "test",
            "identityFile": "",
            "rememberPassword": true
        }))
        .unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut broker = Askpass::prepare(&profile, &executable, Path::new("/dev/null")).unwrap();
        broker.start(std::process::id()).unwrap();
        let mut peer = UnixStream::connect(broker.directory.join("askpass")).unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut response = Vec::new();
        peer.read_to_end(&mut response).unwrap();
        assert!(response.is_empty());
    }

    #[test]
    fn only_exact_login_password_prompts_can_use_keychain() {
        let expected = "dev@127.0.0.1's password:";
        assert!(prompt_matches("dev@127.0.0.1's password: ", expected, ""));
        for prompt in [
            "Password:",
            "Verification code:",
            "OTP:",
            "Enter passphrase for key '/test':",
            "other@127.0.0.1's password:",
        ] {
            assert!(!prompt_matches(prompt, expected, ""));
        }
        assert!(!prompt_matches(expected, expected, "confirm"));
    }
}
